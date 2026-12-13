//! The one path every recording session takes when it ends: `/stop`, `/leave`, auto-leave, the
//! empty-channel sweep and a voice disconnect event all call `finish_session`.
//!
//! The session record stores which text channel the transcript and summary go to, so no exit path
//! needs the context of the command that started the recording.

use async_trait::async_trait;
use dashmap::DashMap;
use serenity::model::id::{ChannelId, GuildId};

/// Where a recording session lives. Stored when the session starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionInfo {
    pub voice_channel: ChannelId,
    /// The text channel that gets the transcript and summary.
    pub text_channel: ChannelId,
}

#[derive(Default)]
pub struct Sessions {
    active: DashMap<GuildId, SessionInfo>,
    /// Sessions taken for finishing and not yet published, with their text channel.
    finishing: DashMap<GuildId, ChannelId>,
}

impl Sessions {
    pub fn begin(&self, guild_id: GuildId, info: SessionInfo) {
        self.active.insert(guild_id, info);
    }

    pub fn get(&self, guild_id: GuildId) -> Option<SessionInfo> {
        self.active.get(&guild_id).map(|e| e.value().clone())
    }

    /// Text channel of a session that is being finished right now, if any.
    pub fn finishing_text_channel(&self, guild_id: GuildId) -> Option<ChannelId> {
        self.finishing.get(&guild_id).map(|e| *e.value())
    }

    /// Removes the session so exactly one caller finishes it.
    fn take_for_finish(&self, guild_id: GuildId) -> Option<SessionInfo> {
        let (_, info) = self.active.remove(&guild_id)?;
        self.finishing.insert(guild_id, info.text_channel);
        Some(info)
    }

    fn done(&self, guild_id: GuildId) {
        self.finishing.remove(&guild_id);
    }
}

/// What the finish path does to the outside world. The live implementation talks to Discord,
/// songbird and Whisper; tests use a recording fake.
#[async_trait]
pub trait FinishIo: Send + Sync {
    /// Leaves the voice channel. Must treat "not connected" as success.
    async fn leave_voice(&self, guild_id: GuildId) -> Result<(), String>;
    /// Stops receiving audio, flushes partly filled buffers and clears per-call state.
    async fn stop_capture(&self, guild_id: GuildId);
    /// Waits for queued transcription. Returns whether it drained.
    async fn drain(&self) -> bool;
    /// Closes the transcript file and posts transcript and summary to `info.text_channel`.
    async fn close_and_publish(&self, guild_id: GuildId, info: &SessionInfo);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FinishOutcome {
    /// No session was recording (it may have been finished by someone else already).
    NothingToFinish,
    Finished(SessionInfo),
}

/// Ends the session for `guild_id` exactly once. With `leave` the bot also leaves voice.
/// A failure to leave voice never stops the transcript from being finished.
pub async fn finish_session<I: FinishIo>(
    io: &I,
    sessions: &Sessions,
    guild_id: GuildId,
    leave: bool,
) -> FinishOutcome {
    if leave && let Err(err) = io.leave_voice(guild_id).await {
        // The bot may already be disconnected. The transcript still has to be finished.
        tracing::warn!(%guild_id, %err, "Leaving voice failed; finishing the session anyway");
    }
    let Some(info) = sessions.take_for_finish(guild_id) else {
        return FinishOutcome::NothingToFinish;
    };
    io.stop_capture(guild_id).await;
    io.drain().await;
    io.close_and_publish(guild_id, &info).await;
    sessions.done(guild_id);
    FinishOutcome::Finished(info)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const GUILD: GuildId = GuildId::new(1);
    const VOICE: ChannelId = ChannelId::new(10);
    const TEXT: ChannelId = ChannelId::new(20);

    fn info() -> SessionInfo {
        SessionInfo {
            voice_channel: VOICE,
            text_channel: TEXT,
        }
    }

    struct Fake {
        sessions: Arc<Sessions>,
        log: Mutex<Vec<String>>,
        leave_result: Result<(), String>,
        drain_delay: Duration,
    }

    impl Fake {
        fn new(sessions: Arc<Sessions>) -> Self {
            Self {
                sessions,
                log: Mutex::new(Vec::new()),
                leave_result: Ok(()),
                drain_delay: Duration::ZERO,
            }
        }
        fn push(&self, line: impl Into<String>) {
            self.log.lock().unwrap().push(line.into());
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        fn count(&self, line: &str) -> usize {
            self.log().iter().filter(|l| l.as_str() == line).count()
        }
    }

    #[async_trait]
    impl FinishIo for Fake {
        async fn leave_voice(&self, _: GuildId) -> Result<(), String> {
            self.push("leave");
            self.leave_result.clone()
        }
        async fn stop_capture(&self, _: GuildId) {
            self.push("flush");
        }
        async fn drain(&self) -> bool {
            // While draining, a racing /stop must be able to see the session is being finished.
            if self.sessions.finishing_text_channel(GUILD) == Some(TEXT) {
                self.push("finishing-visible");
            }
            tokio::time::sleep(self.drain_delay).await;
            self.push("drain");
            true
        }
        async fn close_and_publish(&self, _: GuildId, info: &SessionInfo) {
            self.push(format!("publish->{}", info.text_channel));
        }
    }

    fn started() -> (Arc<Sessions>, Fake) {
        let sessions = Arc::new(Sessions::default());
        sessions.begin(GUILD, info());
        let fake = Fake::new(Arc::clone(&sessions));
        (sessions, fake)
    }

    /// The bot has disconnected (or the voice leave errors) and the session must still be
    /// finished and published, not left open for a later /stop.
    #[tokio::test]
    async fn auto_leave_finishes_session_even_when_voice_leave_errors() {
        let (sessions, mut fake) = started();
        fake.leave_result = Err("gateway could not be contacted".into());
        let outcome = finish_session(&fake, &sessions, GUILD, true).await;
        assert_eq!(outcome, FinishOutcome::Finished(info()));
        assert_eq!(fake.count("publish->20"), 1);
        assert!(sessions.get(GUILD).is_none());
        assert!(sessions.finishing_text_channel(GUILD).is_none());
    }

    #[tokio::test]
    async fn publishes_to_the_stored_text_channel_in_order() {
        let (sessions, fake) = started();
        finish_session(&fake, &sessions, GUILD, true).await;
        assert_eq!(
            fake.log(),
            [
                "leave",
                "flush",
                "finishing-visible",
                "drain",
                "publish->20"
            ]
        );
    }

    #[tokio::test]
    async fn racing_finishes_publish_exactly_once() {
        let (sessions, mut fake) = started();
        fake.drain_delay = Duration::from_millis(50);
        let (a, b) = tokio::join!(
            finish_session(&fake, &sessions, GUILD, true),
            finish_session(&fake, &sessions, GUILD, false),
        );
        let finished = [a, b]
            .iter()
            .filter(|o| matches!(o, FinishOutcome::Finished(_)))
            .count();
        assert_eq!(finished, 1);
        assert_eq!(fake.count("publish->20"), 1);
    }

    #[tokio::test]
    async fn finishing_twice_in_a_row_publishes_once() {
        let (sessions, fake) = started();
        finish_session(&fake, &sessions, GUILD, false).await;
        let second = finish_session(&fake, &sessions, GUILD, true).await;
        assert_eq!(second, FinishOutcome::NothingToFinish);
        assert_eq!(fake.count("publish->20"), 1);
    }

    #[tokio::test]
    async fn a_new_session_can_start_after_finishing() {
        let (sessions, fake) = started();
        finish_session(&fake, &sessions, GUILD, false).await;
        sessions.begin(GUILD, info());
        finish_session(&fake, &sessions, GUILD, false).await;
        assert_eq!(fake.count("publish->20"), 2);
    }

    #[tokio::test]
    async fn leaving_without_a_session_only_leaves_voice() {
        let sessions = Arc::new(Sessions::default());
        let fake = Fake::new(Arc::clone(&sessions));
        let outcome = finish_session(&fake, &sessions, GUILD, true).await;
        assert_eq!(outcome, FinishOutcome::NothingToFinish);
        assert_eq!(fake.log(), ["leave"]);
    }
}
