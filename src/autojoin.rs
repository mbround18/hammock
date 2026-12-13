//! Pure decision logic for auto-joining watched voice channels.
//!
//! Channel IDs are plain `u64` here so the logic stays free of Discord types and is easy to test.

use anyhow::{Context, bail};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoAction {
    Join(u64),
    Leave,
    None,
}

/// Who owns the bot's current connection in a guild.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CallOrigin {
    /// Auto-join started the recording.
    Auto,
    /// A person started the recording with `/join` or `/start`, and it is still running.
    Manual,
    /// Connected with no recording: paused with `/stop`, or a join that never finished.
    Untracked,
}

/// Recording state of the bot in one guild, as seen by the slash commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    /// Not in a voice channel.
    Disconnected,
    /// Connected and recording a segment.
    Recording(u64),
    /// Connected with no recording (paused by `/stop`, or an orphaned connection).
    Paused(u64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StopPlan {
    /// Close the current segment, keep the connection.
    Finish,
    NotRecording,
    NotConnected,
}

pub fn plan_stop(phase: Phase) -> StopPlan {
    match phase {
        Phase::Recording(_) => StopPlan::Finish,
        Phase::Paused(_) => StopPlan::NotRecording,
        Phase::Disconnected => StopPlan::NotConnected,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StartPlan {
    /// Start a new segment in this channel (joining it if the bot is elsewhere or not connected).
    Record(u64),
    AlreadyRecording,
    NeedVoiceChannel,
}

/// `/start`: resume in the channel the bot is in, else join the caller's channel.
pub fn plan_start(phase: Phase, caller_channel: Option<u64>) -> StartPlan {
    match phase {
        Phase::Recording(_) => StartPlan::AlreadyRecording,
        Phase::Paused(channel) => StartPlan::Record(channel),
        Phase::Disconnected => {
            caller_channel.map_or(StartPlan::NeedVoiceChannel, StartPlan::Record)
        }
    }
}

/// Parses `AUTO_JOIN_CHANNEL_IDS` (comma-separated). Empty or blank means disabled.
pub fn parse_channel_ids(raw: &str) -> anyhow::Result<Vec<u64>> {
    let mut ids = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let id: u64 = part
            .parse()
            .with_context(|| format!("Invalid channel ID in AUTO_JOIN_CHANNEL_IDS: {part:?}"))?;
        if id == 0 {
            bail!("Invalid channel ID in AUTO_JOIN_CHANNEL_IDS: 0");
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

/// Decides what to do for one guild after a voice-state change by a human.
///
/// The function looks at current state, not at the event delta, so running it again is harmless.
/// - `bot_call`: the channel the bot is in or joining in this guild (tracked call or its own voice
///   state), if any.
/// - `origin`: who owns that call. Calls started with `/join` or `/start` and still recording
///   ([`CallOrigin::Manual`]) are never ended automatically. A call that auto-join started, or a
///   connection with no recording (paused with `/stop`, or left over from a failed join), is ended
///   once no humans remain.
/// - `humans_in`: number of non-bot users currently in a channel.
/// - `event_channel`: the channel the user moved into, if any.
pub fn decide(
    watched: &[u64],
    bot_call: Option<u64>,
    origin: CallOrigin,
    humans_in: impl Fn(u64) -> usize,
    event_channel: Option<u64>,
) -> AutoAction {
    if watched.is_empty() {
        return AutoAction::None;
    }
    if let Some(call) = bot_call {
        return if origin != CallOrigin::Manual && humans_in(call) == 0 {
            AutoAction::Leave
        } else {
            AutoAction::None
        };
    }
    match event_channel {
        Some(channel) if watched.contains(&channel) && humans_in(channel) >= 1 => {
            AutoAction::Join(channel)
        }
        _ => AutoAction::None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 100;
    const B: u64 = 200;

    #[test]
    fn parse_handles_blank_spaces_and_duplicates() {
        assert_eq!(parse_channel_ids("").unwrap(), Vec::<u64>::new());
        assert_eq!(parse_channel_ids("  , ").unwrap(), Vec::<u64>::new());
        assert_eq!(parse_channel_ids("100, 200 ,100").unwrap(), vec![100, 200]);
    }

    #[test]
    fn parse_rejects_garbage() {
        assert!(parse_channel_ids("abc").is_err());
        assert!(parse_channel_ids("100,x").is_err());
        assert!(parse_channel_ids("0").is_err());
    }

    #[test]
    fn disabled_when_nothing_watched() {
        assert_eq!(
            decide(&[], None, CallOrigin::Untracked, |_| 1, Some(A)),
            AutoAction::None
        );
        assert_eq!(
            decide(&[], Some(A), CallOrigin::Auto, |_| 0, None),
            AutoAction::None
        );
    }

    #[test]
    fn joins_when_first_human_enters_watched_channel() {
        assert_eq!(
            decide(&[A], None, CallOrigin::Untracked, |_| 1, Some(A)),
            AutoAction::Join(A)
        );
    }

    #[test]
    fn ignores_unwatched_channel_or_empty_channel() {
        assert_eq!(
            decide(&[A], None, CallOrigin::Untracked, |_| 1, Some(B)),
            AutoAction::None
        );
        assert_eq!(
            decide(&[A], None, CallOrigin::Untracked, |_| 0, Some(A)),
            AutoAction::None
        );
        assert_eq!(
            decide(&[A], None, CallOrigin::Untracked, |_| 1, None),
            AutoAction::None
        );
    }

    #[test]
    fn does_not_join_when_already_in_a_call_in_the_guild() {
        assert_eq!(
            decide(&[A], Some(B), CallOrigin::Untracked, |_| 1, Some(A)),
            AutoAction::None
        );
        // Bot auto-joined B earlier and B is now empty: leave, do not hop to A.
        assert_eq!(
            decide(
                &[A, B],
                Some(B),
                CallOrigin::Auto,
                |c| usize::from(c == A),
                Some(A)
            ),
            AutoAction::Leave
        );
    }

    #[test]
    fn does_not_double_join_same_channel() {
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Auto, |_| 2, Some(A)),
            AutoAction::None
        );
    }

    #[test]
    fn leaves_only_when_auto_call_is_empty() {
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Auto, |_| 0, None),
            AutoAction::Leave
        );
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Auto, |_| 1, None),
            AutoAction::None
        );
    }

    #[test]
    fn orphaned_connection_in_empty_channel_leaves() {
        // A join step that died before the call was tracked leaves the bot in the channel with no
        // owner. When the last human leaves, that connection must still end.
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Untracked, |_| 0, None),
            AutoAction::Leave
        );
    }

    #[test]
    fn paused_bot_does_not_restart_while_humans_remain() {
        // /stop leaves the bot connected and untracked. A human event must neither rejoin nor leave.
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Untracked, |_| 2, Some(A)),
            AutoAction::None
        );
    }

    #[test]
    fn paused_bot_leaves_when_everyone_leaves() {
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Untracked, |_| 0, None),
            AutoAction::Leave
        );
    }

    #[test]
    fn stop_plans() {
        assert_eq!(plan_stop(Phase::Recording(A)), StopPlan::Finish);
        assert_eq!(plan_stop(Phase::Paused(A)), StopPlan::NotRecording);
        assert_eq!(plan_stop(Phase::Disconnected), StopPlan::NotConnected);
    }

    #[test]
    fn start_plans() {
        assert_eq!(
            plan_start(Phase::Recording(A), Some(B)),
            StartPlan::AlreadyRecording
        );
        // Paused: resume where the bot is, even when the caller is elsewhere or not in voice.
        assert_eq!(plan_start(Phase::Paused(A), Some(B)), StartPlan::Record(A));
        assert_eq!(plan_start(Phase::Paused(A), None), StartPlan::Record(A));
        assert_eq!(
            plan_start(Phase::Disconnected, Some(B)),
            StartPlan::Record(B)
        );
        assert_eq!(
            plan_start(Phase::Disconnected, None),
            StartPlan::NeedVoiceChannel
        );
    }

    #[test]
    fn pause_then_resume_then_pause_cycle() {
        // Recording -> /stop -> Paused -> /start -> Recording -> /start is refused.
        let mut phase = Phase::Recording(A);
        assert_eq!(plan_stop(phase), StopPlan::Finish);
        phase = Phase::Paused(A);
        assert_eq!(plan_stop(phase), StopPlan::NotRecording);
        assert_eq!(plan_start(phase, None), StartPlan::Record(A));
        phase = Phase::Recording(A);
        assert_eq!(plan_start(phase, None), StartPlan::AlreadyRecording);
    }

    #[test]
    fn never_ends_manual_calls() {
        assert_eq!(
            decide(&[A], Some(A), CallOrigin::Manual, |_| 0, None),
            AutoAction::None
        );
    }

    #[test]
    fn human_moving_out_of_auto_call_to_unwatched_channel_leaves() {
        // Bot is in A (auto), the last human moved to B (unwatched): A is empty.
        assert_eq!(
            decide(
                &[A],
                Some(A),
                CallOrigin::Auto,
                |c| usize::from(c == B),
                Some(B)
            ),
            AutoAction::Leave
        );
    }

    #[test]
    fn no_rejoin_loop_after_leave() {
        // After leaving, the channel is empty; a stray event must not rejoin.
        assert_eq!(
            decide(&[A], None, CallOrigin::Untracked, |_| 0, Some(A)),
            AutoAction::None
        );
    }
}
