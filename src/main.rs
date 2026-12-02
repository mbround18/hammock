mod autojoin;
mod captions;
mod config;
mod session;
mod summaries;
mod telemetry;
mod transcription;
mod utils;
mod voice;

use std::{
    env,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use anyhow::{Context as _, anyhow, bail};
use async_trait::async_trait;
use dashmap::DashMap;
use dotenvy::dotenv;
use futures_util::StreamExt;
use poise::{FrameworkOptions, builtins, serenity_prelude as serenity};
use reqwest::Client as HttpClient;
use tokio::{fs, io::AsyncWriteExt, process::Command, sync::oneshot, time::timeout};
use tracing_subscriber::{EnvFilter, fmt, layer::SubscriberExt, util::SubscriberInitExt};

use crate::{
    captions::{CaptionSink, SessionSummary},
    config::BotConfig,
    session::{FinishIo, FinishOutcome, SessionInfo, Sessions, finish_session},
    summaries::OpenAiSummarizer,
    telemetry::{AppMetrics, InviteTracker, spawn_http_server},
    transcription::{TranscriptionHandle, spawn_worker},
    utils::resolve_user_name,
    voice::{
        CaptionPipeline, CaptionPipelineConfig, SpeakerUpdateReceiver, SpeakerUpdateSender,
        attach_caption_pipeline, roster::VoiceRoster, speaker_update_channel,
    },
};
use serenity::{
    Client as DiscordClient,
    gateway::ActivityData,
    model::{
        id::{ChannelId, GuildId, UserId},
        permissions::Permissions,
        prelude::{Mentionable, OnlineStatus},
    },
    prelude::GatewayIntents,
};
use songbird::{
    Call, Config as SongbirdConfig, SerenityInit,
    driver::{
        Channels as DecodeChannels, CryptoMode, DecodeConfig, DecodeMode,
        SampleRate as DecodeSampleRate,
    },
    events::{Event, EventContext, EventHandler, TrackEvent},
    input::File as SongbirdFile,
};

type Error = anyhow::Error;
type Data = Arc<BotState>;
type BotContext<'a> = poise::Context<'a, Data, Error>;
type CallLock = Arc<tokio::sync::Mutex<Call>>;

const WHISPER_CPP_BASE_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";
const INVITE_SCOPES: &str = "bot%20applications.commands";
const ENTRY_SOUND_TIMEOUT: Duration = Duration::from_secs(30);
/// A join that never completes would hold the per-guild lock forever, so bound it.
const JOIN_TIMEOUT: Duration = Duration::from_secs(30);
const LEAVE_VOICE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a finishing session waits for queued transcription before closing the file.
const TRANSCRIBE_DRAIN_LIMIT: Duration = Duration::from_secs(120);
const DEFAULT_SWEEP_SECS: u64 = 15;
const MIN_SWEEP_SECS: u64 = 5;

/// Seconds between empty-channel sweeps: `AUTO_SWEEP_SECS`, default 15, never below 5.
/// The sweep reads only the gateway cache and local state, so a short interval costs no API calls.
fn parse_sweep_interval(raw: Option<&str>) -> Duration {
    let secs = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_SWEEP_SECS)
        .max(MIN_SWEEP_SECS);
    Duration::from_secs(secs)
}

pub struct BotState {
    chunk_samples: usize,
    sample_rate: u32,
    chunk_duration: Duration,
    transcriber: TranscriptionHandle,
    speaker_updates: SpeakerUpdateSender,
    caption_sink: Arc<CaptionSink>,
    entry_sound_path: PathBuf,
    entry_sound_volume: f32,
    summarizer: Option<OpenAiSummarizer>,
    include_transcripts_with_summary: bool,
    active_calls: DashMap<GuildId, ChannelId>,
    /// Voice channels that start a recording when a person joins. Empty disables auto-join.
    auto_join_channels: Vec<u64>,
    /// Calls that auto-join started. Only these are ended automatically while still recording.
    auto_calls: DashMap<GuildId, ChannelId>,
    /// Serializes joins, leaves and finishes per guild.
    guild_locks: DashMap<GuildId, Arc<tokio::sync::Mutex<()>>>,
    pipelines: DashMap<GuildId, CaptionPipeline>,
    /// Recording sessions, with the text channel each one reports to.
    sessions: Sessions,
    /// Segments recorded since the bot joined this guild's voice channel, for file naming.
    segments: DashMap<GuildId, u32>,
    voice_rosters: DashMap<GuildId, Arc<VoiceRoster>>,
    metrics: Arc<AppMetrics>,
}

struct BotStateConfig {
    chunk_samples: usize,
    sample_rate: u32,
    chunk_duration: Duration,
    transcriber: TranscriptionHandle,
    speaker_updates: SpeakerUpdateSender,
    caption_sink: Arc<CaptionSink>,
    entry_sound_path: PathBuf,
    entry_sound_volume: f32,
    summarizer: Option<OpenAiSummarizer>,
    include_transcripts_with_summary: bool,
    auto_join_channels: Vec<u64>,
    metrics: Arc<AppMetrics>,
}

impl BotState {
    fn new(config: BotStateConfig) -> Self {
        let BotStateConfig {
            chunk_samples,
            sample_rate,
            chunk_duration,
            transcriber,
            speaker_updates,
            caption_sink,
            entry_sound_path,
            entry_sound_volume,
            summarizer,
            include_transcripts_with_summary,
            auto_join_channels,
            metrics,
        } = config;
        Self {
            chunk_samples,
            sample_rate,
            chunk_duration,
            transcriber,
            speaker_updates,
            caption_sink,
            entry_sound_path,
            entry_sound_volume,
            summarizer,
            include_transcripts_with_summary,
            active_calls: DashMap::new(),
            auto_join_channels,
            auto_calls: DashMap::new(),
            guild_locks: DashMap::new(),
            pipelines: DashMap::new(),
            sessions: Sessions::default(),
            segments: DashMap::new(),
            voice_rosters: DashMap::new(),
            metrics,
        }
    }

    fn speaker_updates(&self) -> SpeakerUpdateSender {
        self.speaker_updates.clone()
    }

    fn entry_sound_volume(&self) -> f32 {
        self.entry_sound_volume
    }

    fn summarizer(&self) -> Option<OpenAiSummarizer> {
        self.summarizer.clone()
    }

    fn include_transcripts_with_summary(&self) -> bool {
        self.include_transcripts_with_summary
    }

    fn roster(&self, guild_id: GuildId) -> Arc<VoiceRoster> {
        self.voice_rosters
            .entry(guild_id)
            .or_insert_with(|| Arc::new(VoiceRoster::new(guild_id)))
            .clone()
    }

    fn guild_lock(&self, guild_id: GuildId) -> Arc<tokio::sync::Mutex<()>> {
        self.guild_locks.entry(guild_id).or_default().clone()
    }

    fn track_call(&self, guild_id: GuildId, channel_id: ChannelId) {
        self.active_calls.insert(guild_id, channel_id);
    }

    fn take_call_channel(&self, guild_id: GuildId) -> Option<ChannelId> {
        self.active_calls
            .remove(&guild_id)
            .map(|(_, channel)| channel)
    }

    pub fn connected_guilds(&self) -> usize {
        self.active_calls.len()
    }

    pub fn connected_channels(&self) -> usize {
        self.active_calls.len()
    }

    pub fn active_participants(&self) -> usize {
        self.active_calls
            .iter()
            .filter_map(|entry| {
                self.voice_rosters
                    .get(entry.key())
                    .map(|roster| roster.value().participant_count())
            })
            .sum()
    }

    async fn prepare_roster(
        &self,
        ctx: &serenity::Context,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Arc<VoiceRoster> {
        let roster = self.roster(guild_id);
        let bot_id = ctx.cache.current_user().id;
        let initial_users = ctx
            .cache
            .guild(guild_id)
            .map(|guild| {
                guild
                    .voice_states
                    .iter()
                    .filter_map(|(user_id, state)| {
                        if *user_id == bot_id {
                            return None;
                        }
                        (state.channel_id == Some(channel_id)).then_some(*user_id)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        roster.reset(channel_id, initial_users).await;
        roster
    }

    async fn clear_roster(&self, guild_id: GuildId) {
        if let Some(roster) = self.voice_rosters.get(&guild_id) {
            roster.value().clone().clear().await;
        }
    }

    async fn handle_voice_state_update(
        self: &Arc<Self>,
        ctx: &serenity::Context,
        old: Option<&serenity::model::prelude::VoiceState>,
        new: &serenity::model::prelude::VoiceState,
    ) {
        let Some(guild_id) = new
            .guild_id
            .or_else(|| old.and_then(|state| state.guild_id))
        else {
            return;
        };
        let bot_id = ctx.cache.current_user().id;
        if new.user_id == bot_id {
            // The bot was disconnected or moved out of the recording channel (kicked, channel
            // deleted, Discord dropped the voice session). Finish the session it left behind.
            if let Some(session) = self.sessions.get(guild_id)
                && new.channel_id != Some(session.voice_channel)
            {
                tracing::info!(%guild_id, "Bot left its recording channel; finishing the session");
                tokio::spawn(finish_locked(Arc::clone(self), ctx.clone(), guild_id, true));
            }
            return;
        }

        if !self.auto_join_channels.is_empty() && !is_bot_state(new) {
            tokio::spawn(auto_reconcile(
                Arc::clone(self),
                ctx.clone(),
                guild_id,
                new.channel_id,
            ));
        }

        let Some(call_channel) = self.active_calls.get(&guild_id).map(|entry| *entry.value())
        else {
            return;
        };

        let roster = self.roster(guild_id);
        let old_channel = old.and_then(|state| state.channel_id);
        let new_channel = new.channel_id;

        if new_channel == Some(call_channel) && old_channel != Some(call_channel) {
            roster.note_join(call_channel, new.user_id).await;
        } else if old_channel == Some(call_channel) && new_channel != Some(call_channel) {
            roster.note_leave(new.user_id).await;
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenv().ok();

    // rustls 0.23 panics at the first TLS use when both the ring and aws-lc-rs backends are
    // compiled in (reqwest and songbird pull in one each) and no default provider is chosen.
    // The first voice connection hits that panic, so choose ring once, before anything uses TLS.
    rustls::crypto::ring::default_provider()
        .install_default()
        .map_err(|_| anyhow!("a rustls crypto provider was already installed"))?;

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let allow_udp_errors = env::var("ALLOW_SONGBIRD_UDP_ERRORS").ok().as_deref() == Some("1");
    let udp_rx_filter = tracing_subscriber::filter::FilterFn::new(move |meta| {
        if meta.target().contains("songbird::driver::tasks::udp_rx") {
            allow_udp_errors
        } else {
            true
        }
    });

    tracing_subscriber::registry()
        .with(env_filter)
        .with(udp_rx_filter)
        .with(fmt::layer())
        .init();

    let config = BotConfig::from_env()?;
    // Ensure captions folder exists on startup
    if let Err(e) = std::fs::create_dir_all(&config.caption_dir) {
        tracing::error!(?e, "Failed to create caption output directory");
    }
    let metrics = Arc::new(AppMetrics::new());
    let invite_tracker = InviteTracker::default();
    let (speaker_updates, speaker_rx) = speaker_update_channel();
    let speaker_rx = Arc::new(StdMutex::new(Some(speaker_rx)));
    ensure_model_available(&config).await?;
    let caption_sink = Arc::new(CaptionSink::new(config.caption_dir.clone()));
    let transcriber = spawn_worker(
        config.whisper_model_path.clone(),
        caption_sink.clone(),
        config.whisper_language.clone(),
        config.whisper_use_gpu,
        config.whisper_gpu_device,
        Arc::clone(&metrics),
    )?;
    let summarizer = config
        .openai_api_key
        .as_ref()
        .map(|key| OpenAiSummarizer::new(key.clone(), config.openai_model.clone()));
    if summarizer.is_some() {
        let transcript_policy = if config.include_transcripts_with_summary {
            "will"
        } else {
            "will not"
        };
        tracing::info!(
            include_transcripts_with_summary = config.include_transcripts_with_summary,
            "OpenAI summaries enabled; transcripts {transcript_policy} accompany summaries"
        );
    } else {
        tracing::info!("OpenAI summaries disabled (OPENAPI_KEY not set)");
    }
    if config.auto_join_channel_ids.is_empty() {
        tracing::info!("Auto-join disabled (AUTO_JOIN_CHANNEL_IDS not set)");
    } else {
        tracing::info!(channels = ?config.auto_join_channel_ids, "Auto-join enabled");
    }
    let data = Arc::new(BotState::new(BotStateConfig {
        chunk_samples: config.chunk_samples(),
        sample_rate: config.sample_rate,
        chunk_duration: config.chunk_duration,
        transcriber,
        speaker_updates: speaker_updates.clone(),
        caption_sink,
        entry_sound_path: config.entry_sound_path.clone(),
        entry_sound_volume: config.entry_sound_volume,
        summarizer,
        include_transcripts_with_summary: config.include_transcripts_with_summary,
        auto_join_channels: config.auto_join_channel_ids.clone(),
        metrics: Arc::clone(&metrics),
    }));

    let _http_server = spawn_http_server(
        config.http_bind_addr,
        Arc::clone(&data),
        metrics,
        invite_tracker.clone(),
    )?;

    let intents = GatewayIntents::GUILDS
        | GatewayIntents::GUILD_MESSAGES
        | GatewayIntents::MESSAGE_CONTENT
        | GatewayIntents::GUILD_VOICE_STATES;

    let songbird_config = SongbirdConfig::default()
        .crypto_mode(CryptoMode::XChaCha20Poly1305)
        .decode_mode(DecodeMode::Decode(DecodeConfig::new(
            DecodeChannels::Mono,
            sample_rate_from(config.sample_rate),
        )));

    let framework = poise::Framework::builder()
        .options(FrameworkOptions {
            commands: vec![join(), leave(), stop(), start(), ping()],
            event_handler: |framework, event| {
                Box::pin(async move {
                    if let serenity::FullEvent::VoiceStateUpdate { old, new } = event {
                        framework
                            .user_data
                            .handle_voice_state_update(
                                framework.serenity_context,
                                old.as_ref(),
                                new,
                            )
                            .await;
                    }
                    Ok(())
                })
            },
            ..Default::default()
        })
        .setup(move |ctx, ready, framework| {
            let data = Arc::clone(&data);
            let speaker_rx = Arc::clone(&speaker_rx);
            let invite_tracker = invite_tracker.clone();
            Box::pin(async move {
                tracing::info!("{} is connected", ready.user.name);
                if !data.auto_join_channels.is_empty() {
                    tokio::spawn(auto_sweep(Arc::clone(&data), ctx.clone()));
                }
                if let Some(rx) = speaker_rx.lock().unwrap().take() {
                    tokio::spawn(run_presence_task(ctx.clone(), rx));
                }
                builtins::register_globally(ctx, &framework.options().commands).await?;
                let invite = build_invite_url(ready.user.id);
                invite_tracker.set(invite.clone());
                tracing::info!("Invite URL: {invite}");
                Ok(data)
            })
        })
        .build();

    let mut client = DiscordClient::builder(&config.discord_token, intents)
        .framework(framework)
        .register_songbird_from_config(songbird_config)
        .await
        .context("creating Discord client")?;

    client.start().await.context("Discord client shutdown")?;

    Ok(())
}

#[poise::command(slash_command, guild_only)]
async fn join(
    ctx: BotContext<'_>,
    #[description = "Voice channel to join (defaults to your current channel)"] channel: Option<
        ChannelId,
    >,
    #[description = "Optional title for the generated notes"] title: Option<String>,
) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(());
    };

    ctx.defer().await?;

    let session_title = title.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    });

    let target_channel = if let Some(id) = channel {
        id
    } else if let Some(channel_id) =
        current_voice_channel(ctx.serenity_context(), guild_id, ctx.author().id).await
    {
        channel_id
    } else {
        ctx.say("Join a voice channel first or supply a channel ID")
            .await?;
        return Ok(());
    };

    let state = Arc::clone(ctx.data());
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;
    let (_, response) = start_listening(
        &state,
        ctx.serenity_context(),
        guild_id,
        target_channel,
        ctx.channel_id(),
        session_title,
    )
    .await;
    ctx.say(response).await?;

    Ok(())
}

/// Joins `target_channel`, arms the caption pipeline and opens a session file.
/// `text_channel` is where the transcript and summary are posted when the session ends.
/// Shared by `/join`, `/start` and auto-join; callers hold the guild lock. Returns whether a call
/// is now tracked, and the message to post.
async fn start_listening(
    state: &Arc<BotState>,
    sctx: &serenity::Context,
    guild_id: GuildId,
    target_channel: ChannelId,
    text_channel: ChannelId,
    session_title: Option<String>,
) -> (bool, String) {
    let Some(manager) = songbird::get(sctx).await else {
        return (false, "Voice client not initialised".to_string());
    };
    let manager = manager.clone();

    let handler_lock = match timeout(JOIN_TIMEOUT, manager.join(guild_id, target_channel)).await {
        Ok(Ok(lock)) => lock,
        Ok(Err(err)) => return (false, format!("Failed to join: {err:?}")),
        Err(_) => {
            return (
                false,
                format!("Failed to join: timed out after {JOIN_TIMEOUT:?}"),
            );
        }
    };

    // Segments after the first in one stay get a "part N" title so each file name is distinct
    // even when /stop and /start happen within the same second.
    let segment = {
        let mut entry = state.segments.entry(guild_id).or_insert(0);
        *entry += 1;
        *entry
    };
    let session_title = session_title.or_else(|| (segment > 1).then(|| format!("part {segment}")));

    let entry_sound_path = state.entry_sound_path.clone();
    let entry_sound_volume = state.entry_sound_volume();
    if let Err(err) = play_entry_sound(&handler_lock, &entry_sound_path, entry_sound_volume).await {
        tracing::warn!(?err, "Entry sound playback failed");
    }
    if let Err(err) = self_mute_call(&handler_lock).await {
        tracing::warn!(?err, "Failed to self-mute after joining");
    }

    let roster = state.prepare_roster(sctx, guild_id, target_channel).await;

    match attach_caption_pipeline(
        &handler_lock,
        CaptionPipelineConfig {
            guild_id,
            channel_id: target_channel,
            chunk_samples: state.chunk_samples,
            sample_rate: state.sample_rate,
            transcriber: state.transcriber.clone(),
            speaker_updates: Some(state.speaker_updates()),
            ctx: sctx.clone(),
            caption_sink: state.caption_sink.clone(),
            silence_flush: state.chunk_duration,
            roster,
        },
    )
    .await
    {
        Ok(pipeline) => {
            state.pipelines.insert(guild_id, pipeline);
        }
        Err(err) => return (false, format!("Failed to arm caption pipeline: {err:?}")),
    }

    state.track_call(guild_id, target_channel);
    state.sessions.begin(
        guild_id,
        SessionInfo {
            voice_channel: target_channel,
            text_channel,
        },
    );
    if let Err(err) =
        state
            .caption_sink
            .start_session(guild_id, target_channel, session_title.clone())
    {
        tracing::error!(?err, "Failed to initialise caption session file");
        return (
            true,
            "Joined, but failed to prepare the caption log on disk".to_string(),
        );
    }
    let mut response = format!("Listening in {}", target_channel.mention());
    state.metrics.record_session_started();
    if let Some(title) = session_title.as_ref() {
        response.push_str(&format!(" — notes titled \"{}\"", title));
    }
    (true, response)
}

async fn play_entry_sound(call_lock: &CallLock, path: &Path, volume: f32) -> anyhow::Result<()> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    if !path.exists() {
        bail!("Entry sound missing at {}", path.display());
    }

    let input = SongbirdFile::new(path.to_path_buf());
    let handle = {
        let mut call = call_lock.lock().await;
        call.play_only_input(input.into())
    };
    if let Err(err) = handle.set_volume(volume) {
        tracing::warn!(?err, "Failed to set entry sound volume");
    }
    handle
        .make_playable_async()
        .await
        .map_err(|err| anyhow!("Entry track not playable: {err:?}"))?;

    let (tx, rx) = oneshot::channel();
    let notifier = TrackCompletionNotifier::new(tx);
    handle
        .add_event(Event::Track(TrackEvent::End), notifier)
        .map_err(|err| anyhow!("Failed to attach entry track observer: {err:?}"))?;

    timeout(ENTRY_SOUND_TIMEOUT, rx)
        .await
        .map_err(|_| anyhow!("Entry sound timed out after {:?}", ENTRY_SOUND_TIMEOUT))?
        .map_err(|_| anyhow!("Entry sound notifier dropped before completion"))?;

    Ok(())
}

async fn self_mute_call(call_lock: &CallLock) -> anyhow::Result<()> {
    let mut call = call_lock.lock().await;
    call.mute(true)
        .await
        .map_err(|err| anyhow!("Failed to self-mute: {err:?}"))?;
    Ok(())
}

struct TrackCompletionNotifier {
    tx: StdMutex<Option<oneshot::Sender<()>>>,
}

impl TrackCompletionNotifier {
    fn new(tx: oneshot::Sender<()>) -> Self {
        Self {
            tx: StdMutex::new(Some(tx)),
        }
    }
}

#[async_trait]
impl EventHandler for TrackCompletionNotifier {
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if matches!(ctx, EventContext::Track(_))
            && let Some(tx) = self.tx.lock().unwrap().take()
        {
            let _ = tx.send(());
        }

        None
    }
}

#[poise::command(slash_command, guild_only)]
async fn leave(ctx: BotContext<'_>) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(());
    };

    ctx.defer().await?;

    let state = Arc::clone(ctx.data());
    if let Some(text) = state.sessions.finishing_text_channel(guild_id) {
        ctx.say(already_finishing(text)).await?;
        return Ok(());
    }
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;
    let io = LiveFinish::new(&state, ctx.serenity_context());
    finish_session(&io, &state.sessions, guild_id, true).await;
    ctx.say("Left voice channel").await?;

    Ok(())
}

fn already_finishing(text_channel: ChannelId) -> String {
    format!(
        "The recording has ended and is being transcribed. The transcript and summary will be posted in {}.",
        text_channel.mention()
    )
}

/// Stops recording and transcribing but keeps the bot in the voice channel.
#[poise::command(slash_command, guild_only)]
async fn stop(ctx: BotContext<'_>) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(());
    };

    ctx.defer().await?;

    let state = Arc::clone(ctx.data());
    if let Some(text) = state.sessions.finishing_text_channel(guild_id) {
        ctx.say(already_finishing(text)).await?;
        return Ok(());
    }
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;
    match autojoin::plan_stop(current_phase(&state, ctx.serenity_context(), guild_id).await) {
        autojoin::StopPlan::NotConnected => {
            ctx.say("I'm not in a voice channel.").await?;
        }
        autojoin::StopPlan::NotRecording => {
            ctx.say("I'm not recording. Use /start to begin a new segment.")
                .await?;
        }
        autojoin::StopPlan::Finish => {
            let io = LiveFinish::new(&state, ctx.serenity_context());
            finish_session(&io, &state.sessions, guild_id, false).await;
            ctx.say(
                "Stopped recording. I'm still in the voice channel. Use /start to record again.",
            )
            .await?;
        }
    }
    Ok(())
}

/// Starts a new recording segment in the channel the bot is in, or in yours if it is not connected.
#[poise::command(slash_command, guild_only)]
async fn start(
    ctx: BotContext<'_>,
    #[description = "Optional title for the generated notes"] title: Option<String>,
) -> Result<(), Error> {
    let Some(guild_id) = ctx.guild_id() else {
        return Ok(());
    };

    ctx.defer().await?;

    let state = Arc::clone(ctx.data());
    let session_title = title
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;
    let caller_channel = current_voice_channel(ctx.serenity_context(), guild_id, ctx.author().id)
        .await
        .map(ChannelId::get);
    let phase = current_phase(&state, ctx.serenity_context(), guild_id).await;
    match autojoin::plan_start(phase, caller_channel) {
        autojoin::StartPlan::AlreadyRecording => {
            ctx.say("Already recording. Use /stop to end this segment.")
                .await?;
        }
        autojoin::StartPlan::NeedVoiceChannel => {
            ctx.say("I'm not in a voice channel. Join one first, then run /start.")
                .await?;
        }
        autojoin::StartPlan::Record(raw) => {
            let (_, response) = start_listening(
                &state,
                ctx.serenity_context(),
                guild_id,
                ChannelId::new(raw),
                ctx.channel_id(),
                session_title,
            )
            .await;
            ctx.say(response).await?;
        }
    }
    Ok(())
}

struct Post {
    content: String,
    attachment: Option<(String, Vec<u8>)>,
}

/// Finish path wired to Discord, songbird and the Whisper queue. Used through `finish_session`.
struct LiveFinish<'a> {
    state: &'a Arc<BotState>,
    sctx: &'a serenity::Context,
}

impl<'a> LiveFinish<'a> {
    fn new(state: &'a Arc<BotState>, sctx: &'a serenity::Context) -> Self {
        Self { state, sctx }
    }
}

#[async_trait]
impl FinishIo for LiveFinish<'_> {
    async fn leave_voice(&self, guild_id: GuildId) -> Result<(), String> {
        let Some(manager) = songbird::get(self.sctx).await else {
            return Err("Voice client not initialised".to_string());
        };
        match timeout(LEAVE_VOICE_TIMEOUT, manager.remove(guild_id)).await {
            // "Not connected" counts as success, for example after Discord dropped the session.
            Ok(Ok(())) | Ok(Err(songbird::error::JoinError::NoCall)) => {
                self.state.segments.remove(&guild_id);
                Ok(())
            }
            Ok(Err(err)) => Err(err.to_string()),
            Err(_) => Err(format!("timed out after {LEAVE_VOICE_TIMEOUT:?}")),
        }
    }

    async fn stop_capture(&self, guild_id: GuildId) {
        let state = self.state;
        if let Some(manager) = songbird::get(self.sctx).await
            && let Some(call) = manager.get(guild_id)
        {
            // Stop receiving audio; with /stop the connection itself stays up.
            call.lock().await.remove_all_global_events();
        }
        state.auto_calls.remove(&guild_id);
        state.speaker_updates.clear();
        state.clear_roster(guild_id).await;
        if let Some((_, pipeline)) = state.pipelines.remove(&guild_id) {
            pipeline.flush_all().await;
        }
        state.take_call_channel(guild_id);
    }

    async fn drain(&self) -> bool {
        let drained = self.state.transcriber.drain(TRANSCRIBE_DRAIN_LIMIT).await;
        if !drained {
            tracing::warn!("Transcription queue did not drain before closing the session");
        }
        drained
    }

    async fn close_and_publish(&self, guild_id: GuildId, info: &SessionInfo) {
        let summary = match self
            .state
            .caption_sink
            .end_session(guild_id, info.voice_channel)
        {
            Ok(summary) => summary,
            Err(err) => {
                tracing::error!(?err, "Failed to finalize caption session");
                None
            }
        };
        self.state.metrics.record_session_completed();
        let Some(summary) = summary else {
            return;
        };
        for post in transcript_posts(self.state, &summary).await {
            post_to_channel(self.sctx, info.text_channel, post).await;
        }
    }
}

/// Takes the guild lock, then finishes the session. For callers that do not hold it already.
async fn finish_locked(
    state: Arc<BotState>,
    sctx: serenity::Context,
    guild_id: GuildId,
    leave: bool,
) -> FinishOutcome {
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;
    let io = LiveFinish::new(&state, &sctx);
    finish_session(&io, &state.sessions, guild_id, leave).await
}

/// Builds the transcript upload and the summary message that follow a finished session.
async fn transcript_posts(state: &BotState, summary: &SessionSummary) -> Vec<Post> {
    let mut posts = Vec::new();
    let label = transcript_label(summary);
    if !transcript_has_lines(&summary.file_path) {
        posts.push(Post {
            content: format!("No speech was captured in {label}, so there is no summary."),
            attachment: None,
        });
        return posts;
    }
    let summarizer = state.summarizer();
    let should_upload_transcript = summarizer.is_none() || state.include_transcripts_with_summary();

    if should_upload_transcript {
        match std::fs::read_to_string(&summary.file_path) {
            Ok(contents) => {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&contents) {
                    let minified = serde_json::to_string(&json).unwrap_or(contents);
                    posts.push(Post {
                        content: format!("{} ({})", label, summary.duration_hms()),
                        attachment: Some((format!("{}.json", label), minified.into_bytes())),
                    });
                } else {
                    tracing::warn!("Failed to parse caption JSON before upload");
                }
            }
            Err(err) => {
                tracing::error!(?err, "Failed reading caption file for upload")
            }
        }
    } else {
        tracing::info!(
            %label,
            "Skipping transcript upload because INCLUDE_TRANSCRIPTS_WITH_SUMMARY is disabled"
        );
    }

    if let Some(summarizer) = summarizer {
        match summarizer
            .summarize_transcript(&summary.file_path, &label)
            .await
        {
            Ok(text) => posts.push(Post {
                content: format!("Summary for {}:\n{}", label, text),
                attachment: None,
            }),
            Err(err) => tracing::error!(?err, "OpenAI transcript summary failed"),
        }
    }
    posts
}

/// True when the caption file holds at least one transcribed line. Unreadable files count as
/// non-empty so the normal path reports the real error.
fn transcript_has_lines(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .and_then(|json| {
            json.get("transcriptions")?
                .as_array()
                .map(|a| !a.is_empty())
        })
        .unwrap_or(true)
}

fn is_bot_state(state: &serenity::model::prelude::VoiceState) -> bool {
    state.member.as_ref().is_some_and(|member| member.user.bot)
}

/// Auto-join / auto-leave for the channels in `AUTO_JOIN_CHANNEL_IDS`. Runs one at a time per
/// guild and re-reads the cache under the lock, so bursts of events cannot double-join or
/// double-leave.
async fn auto_reconcile(
    state: Arc<BotState>,
    ctx: serenity::Context,
    guild_id: GuildId,
    event_channel: Option<ChannelId>,
) {
    if state.sessions.finishing_text_channel(guild_id).is_some() {
        // A finish is already running; do not queue behind it.
        return;
    }
    let lock = state.guild_lock(guild_id);
    let _guard = lock.lock().await;

    let bot_id = ctx.cache.current_user().id;
    // Where the bot really is: the cache voice state, else the voice client's own connection.
    let connected_channel = bot_channel(&ctx, guild_id).await;
    let (action, call_channel) = {
        let Some(guild) = ctx.cache.guild(guild_id) else {
            return;
        };
        let tracked = state
            .active_calls
            .get(&guild_id)
            .map(|entry| *entry.value());
        let bot_call = tracked.or(connected_channel);
        let origin = match (tracked, state.auto_calls.get(&guild_id).map(|e| *e.value())) {
            (None, _) => autojoin::CallOrigin::Untracked,
            (Some(t), Some(a)) if t == a => autojoin::CallOrigin::Auto,
            _ => autojoin::CallOrigin::Manual,
        };
        let humans_in = |channel: u64| {
            guild
                .voice_states
                .values()
                .filter(|s| {
                    s.channel_id.map(ChannelId::get) == Some(channel)
                        && s.user_id != bot_id
                        && !is_bot_state(s)
                })
                .count()
        };
        let action = autojoin::decide(
            &state.auto_join_channels,
            bot_call.map(ChannelId::get),
            origin,
            humans_in,
            event_channel.map(ChannelId::get),
        );
        (action, bot_call)
    };

    match action {
        autojoin::AutoAction::None => {}
        autojoin::AutoAction::Join(raw) => {
            let channel = ChannelId::new(raw);
            tracing::info!(%guild_id, %channel, "Auto-join: first human entered watched channel");
            // The voice channel's own text chat gets the announcement, transcript and summary.
            let (joined, message) =
                start_listening(&state, &ctx, guild_id, channel, channel, None).await;
            if joined {
                state.auto_calls.insert(guild_id, channel);
            } else {
                // Drop any half-open voice connection so a later attempt starts clean.
                if let Some(manager) = songbird::get(&ctx).await {
                    let _ = manager.remove(guild_id).await;
                }
                tracing::warn!(%guild_id, %channel, %message, "Auto-join failed");
            }
            post_to_channel(
                &ctx,
                channel,
                Post {
                    content: message,
                    attachment: None,
                },
            )
            .await;
        }
        autojoin::AutoAction::Leave => {
            let Some(channel) = call_channel else {
                return;
            };
            tracing::info!(%guild_id, %channel, "Auto-leave: channel has no humans left");
            let io = LiveFinish::new(&state, &ctx);
            finish_session(&io, &state.sessions, guild_id, true).await;
        }
    }
}

/// Posts to a channel's chat (a voice channel has its own text chat).
async fn post_to_channel(ctx: &serenity::Context, channel: ChannelId, post: Post) {
    use poise::serenity_prelude::{CreateAttachment, CreateMessage};
    let mut message = CreateMessage::new().content(post.content);
    if let Some((name, bytes)) = post.attachment {
        message = message.add_file(CreateAttachment::bytes(bytes, name));
    }
    if let Err(err) = channel.send_message(&ctx.http, message).await {
        tracing::warn!(?err, %channel, "Failed to post to channel");
    }
}

/// Where the bot is connected in a guild, from the cache or the voice client.
async fn bot_channel(ctx: &serenity::Context, guild_id: GuildId) -> Option<ChannelId> {
    let bot_id = ctx.cache.current_user().id;
    let cached = ctx
        .cache
        .guild(guild_id)
        .and_then(|guild| guild.voice_states.get(&bot_id).and_then(|s| s.channel_id));
    if cached.is_some() {
        return cached;
    }
    let call = songbird::get(ctx).await?.get(guild_id)?;
    let guard = call.lock().await;
    guard
        .current_channel()
        .map(|channel| ChannelId::new(channel.0.get()))
}

async fn current_phase(
    state: &BotState,
    ctx: &serenity::Context,
    guild_id: GuildId,
) -> autojoin::Phase {
    if let Some(channel) = state.active_calls.get(&guild_id).map(|e| e.value().get()) {
        return autojoin::Phase::Recording(channel);
    }
    match bot_channel(ctx, guild_id).await {
        Some(channel) => autojoin::Phase::Paused(channel.get()),
        None => autojoin::Phase::Disconnected,
    }
}

/// Safety net for missed voice events: re-checks every guild on a timer so a bot left alone in a
/// channel still leaves.
async fn auto_sweep(state: Arc<BotState>, ctx: serenity::Context) {
    let interval = parse_sweep_interval(env::var("AUTO_SWEEP_SECS").ok().as_deref());
    tracing::info!(
        interval_secs = interval.as_secs(),
        "Auto-leave sweep running"
    );
    loop {
        tokio::time::sleep(interval).await;
        for guild_id in ctx.cache.guilds() {
            auto_reconcile(Arc::clone(&state), ctx.clone(), guild_id, None).await;
        }
    }
}

#[poise::command(slash_command)]
async fn ping(ctx: BotContext<'_>) -> Result<(), Error> {
    ctx.say("Pong!").await?;
    Ok(())
}

async fn current_voice_channel(
    ctx: &serenity::Context,
    guild_id: GuildId,
    user_id: UserId,
) -> Option<ChannelId> {
    let guild = ctx.cache.guild(guild_id)?;
    guild
        .voice_states
        .get(&user_id)
        .and_then(|state| state.channel_id)
}

fn sample_rate_from(value: u32) -> DecodeSampleRate {
    match value {
        8_000 => DecodeSampleRate::Hz8000,
        12_000 => DecodeSampleRate::Hz12000,
        16_000 => DecodeSampleRate::Hz16000,
        24_000 => DecodeSampleRate::Hz24000,
        48_000 => DecodeSampleRate::Hz48000,
        _ => DecodeSampleRate::Hz16000,
    }
}

async fn run_presence_task(ctx: serenity::Context, mut rx: SpeakerUpdateReceiver) {
    apply_presence(&ctx, current_speaker(&rx)).await;
    while rx.changed().await.is_ok() {
        apply_presence(&ctx, current_speaker(&rx)).await;
    }
    apply_presence(&ctx, None).await;
}

fn current_speaker(rx: &SpeakerUpdateReceiver) -> Option<UserId> {
    {
        let borrow = rx.borrow();
        *borrow
    }
}

async fn apply_presence(ctx: &serenity::Context, speaker: Option<UserId>) {
    let activity_label = match speaker {
        Some(user_id) => {
            let name = resolve_user_name(ctx, user_id).await;
            format!("Listening to: {name}")
        }
        None => "Listening for speakers".to_string(),
    };

    ctx.set_presence(
        Some(ActivityData::listening(activity_label)),
        OnlineStatus::Online,
    );
}

fn build_invite_url(bot_id: UserId) -> String {
    let permissions = invite_permissions().bits();
    format!(
        "https://discord.com/api/oauth2/authorize?client_id={}&permissions={permissions}&scope={INVITE_SCOPES}",
        bot_id.get()
    )
}

fn invite_permissions() -> Permissions {
    Permissions::VIEW_CHANNEL
        | Permissions::SEND_MESSAGES
        | Permissions::CONNECT
        | Permissions::SPEAK
        | Permissions::USE_VAD
}

fn transcript_label(summary: &SessionSummary) -> String {
    match summary.title.as_deref() {
        Some(title) => format!("{} - {} - Transcription log", summary.date_label(), title),
        None => format!("{} - Transcription log", summary.date_label()),
    }
}

async fn ensure_model_available(config: &BotConfig) -> anyhow::Result<()> {
    if config.whisper_model_path.exists() {
        return Ok(());
    }

    if let Ok(cli_path) = config.locate_whisper_cli() {
        if let Err(err) = attempt_cli_download(&cli_path, config).await {
            tracing::warn!("Whisper CLI download attempt failed: {err:?}");
        }

        if config.whisper_model_path.exists() {
            return Ok(());
        }
    }

    download_model_via_http(config).await?;

    if !config.whisper_model_path.exists() {
        bail!(
            "Failed to download Whisper model to {}",
            config.whisper_model_path.display()
        );
    }

    Ok(())
}

async fn attempt_cli_download(cli_path: &Path, config: &BotConfig) -> anyhow::Result<()> {
    let download_dir = config
        .whisper_model_path
        .parent()
        .map(|parent| parent.to_path_buf())
        .unwrap_or_else(|| PathBuf::from("."));

    fs::create_dir_all(&download_dir)
        .await
        .with_context(|| format!("creating model directory {}", download_dir.display()))?;

    let placeholder = download_dir.join(".whisper-download-placeholder.wav");
    fs::write(&placeholder, &[])
        .await
        .with_context(|| format!("creating placeholder {}", placeholder.display()))?;

    let status = Command::new(cli_path)
        .arg(&placeholder)
        .arg("--model")
        .arg(config.whisper_model_name())
        .arg("--model_dir")
        .arg(&download_dir)
        .arg("--output_dir")
        .arg(&download_dir)
        .arg("--device")
        .arg("cpu")
        .arg("--verbose")
        .arg("False")
        .status()
        .await
        .context("running whisper CLI for model download")?;

    let _ = fs::remove_file(&placeholder).await;

    if status.success() || config.whisper_model_path.exists() {
        return Ok(());
    }

    bail!("Whisper CLI exited with status {status}")
}

async fn download_model_via_http(config: &BotConfig) -> anyhow::Result<()> {
    let parent = config
        .whisper_model_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .await
        .with_context(|| format!("creating model directory {}", parent.display()))?;

    let url = model_download_url(config.whisper_model_name());
    let tmp_path = config.whisper_model_path.with_extension("download");
    let client = HttpClient::new();

    let response = client
        .get(&url)
        .send()
        .await
        .with_context(|| format!("downloading Whisper model from {url}"))?
        .error_for_status()
        .with_context(|| format!("unexpected response downloading Whisper model from {url}"))?;

    let mut file = fs::File::create(&tmp_path)
        .await
        .with_context(|| format!("creating {}", tmp_path.display()))?;

    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("reading bytes from {url}"))?;
        file.write_all(&chunk)
            .await
            .with_context(|| format!("writing to {}", tmp_path.display()))?;
    }

    file.flush()
        .await
        .with_context(|| format!("flushing {}", tmp_path.display()))?;

    fs::rename(&tmp_path, &config.whisper_model_path)
        .await
        .with_context(|| {
            format!(
                "moving {} to {}",
                tmp_path.display(),
                config.whisper_model_path.display()
            )
        })?;

    Ok(())
}

fn model_download_url(model_name: &str) -> String {
    format!("{WHISPER_CPP_BASE_URL}/ggml-{model_name}.bin?download=1")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sweep_interval_defaults_to_15_seconds_and_has_a_floor() {
        assert_eq!(parse_sweep_interval(None), Duration::from_secs(15));
        assert_eq!(parse_sweep_interval(Some("junk")), Duration::from_secs(15));
        assert_eq!(parse_sweep_interval(Some("30")), Duration::from_secs(30));
        assert_eq!(parse_sweep_interval(Some("1")), Duration::from_secs(5));
    }
}
