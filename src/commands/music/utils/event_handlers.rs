//! Contains Songbird event handlers specific to the music functionality,
//! primarily for handling track endings and triggering autoplay, and for logging
//! and retrying tracks that fail to play.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::commands::music::audio_sources::{track_metadata::TrackMetadata, youtube::YoutubeApi};
use poise::serenity_prelude as serenity;
use serenity::async_trait;
use songbird::events::EventData;
use songbird::tracks::{PlayError, PlayMode, ReadyState, Track, TrackHandle, TrackState};
use tracing::{error, info, warn};

use super::{
    autoplay_manager::{self},
    music_manager::{MusicManager, RetryPlacement},
};

/// A Songbird event handler that triggers when a track finishes playing.
/// It checks if the queue is empty and if autoplay is enabled, then attempts
/// to find and queue a related song.
pub struct SongEndNotifier {
    /// The Serenity context, handed on to the tracks this handler queues.
    pub ctx: serenity::Context,
    /// The ID of the guild where the event occurred.
    pub guild_id: serenity::GuildId,
    /// A handle to the Songbird voice call.
    pub call: Arc<serenity::prelude::Mutex<songbird::Call>>,
    /// Metadata of the track that just finished.
    pub track_metadata: TrackMetadata,
}

#[async_trait]
impl songbird::EventHandler for SongEndNotifier {
    /// The main action performed when a Songbird event occurs.
    /// This implementation specifically listens for `EventContext::Track` events.
    async fn act(&self, ctx: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        // Check if the event is a track ending event.
        if let songbird::EventContext::Track([(_track_state, _track_handle)]) = ctx {
            // Get the queue for the guild.
            if let Some(queue) = MusicManager::get_queue(&self.guild_id).await {
                // If the queue is now empty, handle the empty queue logic (check autoplay).
                if queue.is_empty() {
                    self.handle_empty_queue().await;
                }
            }
        }
        // Indicate that this handler doesn't need to handle further events for this track.
        None
    }
}

impl SongEndNotifier {
    /// Handles the logic when the queue becomes empty after a track ends.
    /// Checks if autoplay is enabled for the guild and attempts it if so.
    async fn handle_empty_queue(&self) {
        // Check if autoplay is enabled via the AutoplayManager.
        if autoplay_manager::is_autoplay_enabled(self.guild_id).await {
            // Try to find and queue a related song.
            if let Err(e) = self.attempt_autoplay().await {
                // Log any errors during autoplay attempt.
                error!("Autoplay failed: {}", e);
            }
        }
    }

    /// Attempts to find and queue a related song based on the finished track's metadata.
    /// Uses `YoutubeApi::get_related_songs` and adds the first valid result to the queue.
    async fn attempt_autoplay(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        // Check if the finished track has a URL (needed to find related songs).
        if let Some(url) = &self.track_metadata.url {
            // Fetch related songs using the YouTube API implementation.
            let related_songs = YoutubeApi::get_related_songs(url).await?;

            // Iterate through the fetched related songs.
            for metadata in related_songs {
                // Check if the related song has a URL.
                if let Some(song_url) = &metadata.url {
                    // Basic validation: ensure it looks like a YouTube URL.
                    if !YoutubeApi::is_youtube_url(song_url) {
                        warn!("Skipping non-YouTube URL from related songs: {}", song_url);
                        continue;
                    }

                    // Add the valid related song's metadata to the queue.
                    let mut call = self.call.lock().await;
                    // Queued by autoplay: recorded in the song history like any request.
                    MusicManager::add_to_queue(
                        &self.ctx,
                        &mut call,
                        self.guild_id,
                        vec![metadata.clone()],
                    )
                    .await;
                    info!(
                        "Added related song '{}' to queue for guild {}",
                        metadata.title, self.guild_id
                    );

                    // Only add the first valid related song found.
                    break;
                }
            }
        }

        Ok(())
    }
}

/// Which attempt at playing a requested track a Songbird track is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Attempt {
    /// The track as it was queued by the request.
    First,
    /// The one retry of a track whose first attempt failed.
    Retry,
}

/// How long a track's failure handler waits for the lock on the voice call before it
/// lets Songbird's queue move on. Enough for anything that takes the lock in passing.
const CALL_LOCK_WAIT: Duration = Duration::from_millis(250);

/// What is done about a queued track that failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FailureAction {
    /// Queue it once more, with a fresh lookup.
    Retry,
    /// Leave it out and tell the channel.
    GiveUp,
}

/// Decides what to do about a queued track that has ended in the state `playing`.
///
/// `None` when it did not fail (it played to its end, was skipped or was stopped). A
/// failed first attempt is retried; a failed retry is given up on, so a track is
/// retried exactly once.
fn failure_action(attempt: Attempt, playing: &PlayMode) -> Option<FailureAction> {
    match (playing, attempt) {
        (PlayMode::Errored(_), Attempt::First) => Some(FailureAction::Retry),
        (PlayMode::Errored(_), Attempt::Retry) => Some(FailureAction::GiveUp),
        _ => None,
    }
}

/// Whether the error in `state` is the error of another track.
///
/// Songbird can mix up two tracks that end in the same pass of its mixer (the
/// [`held_failure`](super::held_failure) module has the details). A track that played
/// to its end then gets its `TrackEvent::End` with the other track's error in its
/// state, as if it had failed itself.
///
/// The mix-up that was seen is with a track that could not be made playable, and that
/// can be told apart. Songbird makes a track playable once, before it plays: a `Create`
/// or `Parse` error of its own is reported while the track is still `Preparing`. A
/// track that is `Playable` cannot have such an error. (Seeking makes a track playable
/// anew, but Songbird sets it back to `Preparing` first.)
fn is_another_tracks_error(state: &TrackState) -> bool {
    matches!(
        &state.playing,
        PlayMode::Errored(PlayError::Create(_) | PlayError::Parse(_))
    ) && state.ready == ReadyState::Playable
}

/// Remembers whether the failure of one track has been dealt with.
///
/// Songbird runs a track's `End` handlers once. When it mixes up two tracks (see
/// [`is_another_tracks_error`]) it can run them again, and a track must never be
/// retried twice. Clones share the memory.
#[derive(Clone, Default)]
struct DealtWith(Arc<AtomicBool>);

impl DealtWith {
    /// `true` the first time it is asked, `false` every time after that.
    fn first_time(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }
}

/// A Songbird event handler that deals with a queued track that fails: it logs why,
/// retries the track once, and tells the channel if the retry fails as well.
///
/// Songbird does not log these errors itself. It makes a queued track playable lazily
/// (it runs `yt-dlp`, opens the HTTP stream and probes it), and when that or the later
/// decoding fails it only sets the track's state to `PlayMode::Errored` and fires
/// `TrackEvent::Error` as well as `TrackEvent::End`. The built-in queue then drops the
/// track and moves on, so without this handler a failed track just disappears.
///
/// YouTube often refuses a download that works a moment later with a new stream URL,
/// which is what a retry gets: it is a new track for the same URL, so Songbird runs
/// `yt-dlp` again.
///
/// The handler listens for `TrackEvent::End`, not `TrackEvent::Error`, because of when
/// Songbird's queue reacts. The queue advances in its own `End` handler, which it adds
/// when the track is queued. Handlers for one event run in the order they were added
/// and are awaited one by one, so this handler, added before the track is queued, is
/// done before the queue looks at the failed track. Songbird does not define whether
/// `Error` handlers run before or after `End` handlers.
///
/// Two guards keep a mix-up inside Songbird from being acted on. A track is dealt with
/// at most once, however often Songbird runs this handler for it, and an error that
/// cannot be the track's own (see [`is_another_tracks_error`]) is logged and otherwise
/// ignored: the track played to its end, so it is not retried.
#[derive(Clone)]
pub struct TrackFailureHandler {
    /// The Serenity context: the way to the voice call, and to Discord for the notice.
    ctx: serenity::Context,
    /// The ID of the guild the track was queued in.
    guild_id: serenity::GuildId,
    /// Metadata of the track this handler is attached to.
    track_metadata: Arc<TrackMetadata>,
    /// Whether the track is the original or its retry.
    attempt: Attempt,
    /// Whether the track's failure has been dealt with already.
    dealt_with: DealtWith,
}

impl TrackFailureHandler {
    /// Attaches the handler to a track that is about to be queued. It has to be
    /// attached before that: see the note on ordering on [`TrackFailureHandler`].
    pub fn attach(
        track: &mut Track,
        ctx: &serenity::Context,
        guild_id: serenity::GuildId,
        track_metadata: Arc<TrackMetadata>,
        attempt: Attempt,
    ) {
        track.events.add_event(
            EventData::new(
                songbird::Event::Track(songbird::TrackEvent::End),
                Self {
                    ctx: ctx.clone(),
                    guild_id,
                    track_metadata,
                    attempt,
                    dealt_with: DealtWith::default(),
                },
            ),
            Duration::ZERO,
        );
    }

    /// Queues a fresh copy of the failed track in its place.
    ///
    /// Runs inside the event handler, so before Songbird's queue has dropped the failed
    /// track. Normally the voice call is free and the retry is put in place right here:
    /// the queue then finds the retry where the failed track was and has nothing to do.
    ///
    /// The call can be locked for a long time (tracks are being added to the queue,
    /// one `yt-dlp` lookup each), and Songbird's queue cannot move on while this
    /// handler waits. So after [`CALL_LOCK_WAIT`] the handler returns and the retry is
    /// queued from a task of its own once the call is free. The queue has then moved
    /// on, and the retry plays after the track that is current by then.
    async fn retry(&self, failed: &TrackHandle) {
        let call = match songbird::get(&self.ctx).await {
            Some(songbird) => songbird.get(self.guild_id).map(|call| (songbird, call)),
            None => None,
        };
        let Some((songbird, call)) = call else {
            self.not_retried("the bot has left the voice channel");
            return;
        };

        let Some(mut track) = MusicManager::track_for(&self.track_metadata) else {
            self.not_retried("it has no URL");
            return;
        };
        Self::attach(
            &mut track,
            &self.ctx,
            self.guild_id,
            self.track_metadata.clone(),
            Attempt::Retry,
        );
        let preload_time = MusicManager::preload_time(self.track_metadata.duration);

        if let Ok(mut locked) = tokio::time::timeout(CALL_LOCK_WAIT, call.lock()).await {
            let placement = MusicManager::queue_retry(&mut locked, failed, track, preload_time);
            drop(locked);
            self.retry_queued(placement).await;
            return;
        }

        let (handler, failed) = (self.clone(), failed.clone());
        tokio::spawn(async move {
            let placement = {
                let mut locked = call.lock().await;
                // The bot may have left the voice channel while this was waiting.
                let still_connected = songbird
                    .get(handler.guild_id)
                    .is_some_and(|current| Arc::ptr_eq(&current, &call));
                still_connected
                    .then(|| MusicManager::queue_retry(&mut locked, &failed, track, preload_time))
            };

            match placement {
                Some(placement) => handler.retry_queued(placement).await,
                None => handler.not_retried("the bot has left the voice channel"),
            }
        });
    }

    /// Logs where the retry ended up and makes sure the player message follows it.
    async fn retry_queued(&self, placement: RetryPlacement) {
        if placement == RetryPlacement::Dropped {
            self.not_retried("the queue was cleared");
            return;
        }

        info!(
            "{}",
            retry_log_line(self.guild_id, &self.track_metadata, placement)
        );

        // The player update task stops when it finds the queue empty, and this queue
        // was empty until the retry went in.
        if placement == RetryPlacement::StartedInEmptyQueue {
            MusicManager::resume_player_updates(&self.ctx, self.guild_id).await;
        }
    }

    /// Logs that a failed track is not retried, and why.
    fn not_retried(&self, why: &str) {
        warn!(
            "{}",
            not_retried_log_line(self.guild_id, &self.track_metadata, why)
        );
    }

    /// Gives up on a track whose retry failed too: logs it and posts a short notice in
    /// the channel of the player message.
    ///
    /// The notice is sent from a task of its own, so Songbird's queue is not held up by
    /// a request to Discord and moves on to the next track at once.
    fn give_up(&self, playing: &PlayMode) {
        warn!("{}", gave_up_log_line(self.guild_id, &self.track_metadata));

        let notice = failure_notice(&self.track_metadata.title, playing);
        let (ctx, guild_id) = (self.ctx.clone(), self.guild_id);

        tokio::spawn(async move {
            let Some(channel_id) = MusicManager::get_channel_id(guild_id).await else {
                warn!(
                    "No player message channel is known for guild {}, not posting: {}",
                    guild_id, notice
                );
                return;
            };

            // Sent without a notification, like the player message itself, and with
            // mentions switched off: the title is free text.
            let message = serenity::CreateMessage::new()
                .content(notice)
                .allowed_mentions(serenity::CreateAllowedMentions::new())
                .flags(serenity::MessageFlags::SUPPRESS_NOTIFICATIONS);

            if let Err(e) = channel_id.send_message(&ctx.http, message).await {
                warn!(
                    "Failed to post the failed track notice in channel {} of guild {}: {}",
                    channel_id, guild_id, e
                );
            }
        });
    }
}

#[async_trait]
impl songbird::EventHandler for TrackFailureHandler {
    /// Called for the track's `TrackEvent::End`, which Songbird fires for a failed
    /// track too. The state it passes along carries the error.
    async fn act(&self, ctx: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        if let songbird::EventContext::Track(tracks) = ctx {
            for (state, handle) in *tracks {
                let Some(action) = failure_action(self.attempt, &state.playing) else {
                    continue;
                };

                if !self.dealt_with.first_time() {
                    warn!(
                        "{}",
                        ran_again_log_line(self.guild_id, &self.track_metadata)
                    );
                    continue;
                }

                if is_another_tracks_error(state) {
                    error!(
                        "{}",
                        another_tracks_error_log_line(self.guild_id, &self.track_metadata, state)
                    );
                    continue;
                }

                error!(
                    "{}",
                    track_error_log_line(self.guild_id, &self.track_metadata, state)
                );

                match action {
                    FailureAction::Retry => self.retry(handle).await,
                    FailureAction::GiveUp => self.give_up(&state.playing),
                }
            }
        }

        None
    }
}

/// Says in plain words why a track failed, for the notice in the channel.
///
/// Everything in the music queue is downloaded from YouTube, and an HTTP 403 for the
/// audio stream is YouTube refusing that download. Anything else is not told apart.
fn failure_reason(playing: &PlayMode) -> &'static str {
    match playing {
        PlayMode::Errored(PlayError::Create(e))
            if e.to_string().contains("http status code: 403") =>
        {
            "YouTube refused the download"
        }
        _ => "it failed to load",
    }
}

/// Builds the notice posted in the channel when a track is given up on.
///
/// The title is made safe for Discord: it cannot end the bold early or ping `@everyone`.
/// The error itself stays in the log.
fn failure_notice(title: &str, playing: &PlayMode) -> String {
    serenity::MessageBuilder::new()
        .push("Couldn't play ")
        .push_bold_safe(title)
        .push(format!(": {}. Skipped.", failure_reason(playing)))
        .build()
}

/// Names a track in a log line by its title and URL. Free text is quoted and escaped,
/// and the requester is left out on purpose, as in [`track_error_log_line`].
fn track_log_fields(metadata: &TrackMetadata) -> String {
    format!(
        "title={:?} url={:?}",
        metadata.title,
        metadata.url.as_deref().unwrap_or("<none>")
    )
}

/// Builds the log line for a failed track that was queued again.
fn retry_log_line(
    guild_id: serenity::GuildId,
    metadata: &TrackMetadata,
    placement: RetryPlacement,
) -> String {
    format!(
        "Retrying music track in guild {} with a fresh lookup: {} placement={:?}",
        guild_id,
        track_log_fields(metadata),
        placement
    )
}

/// Builds the log line for a track that is given up on because its retry failed too.
fn gave_up_log_line(guild_id: serenity::GuildId, metadata: &TrackMetadata) -> String {
    format!(
        "Gave up on music track in guild {}, its retry failed too: {}",
        guild_id,
        track_log_fields(metadata)
    )
}

/// Builds the log line for a failed track that could not be queued again.
fn not_retried_log_line(
    guild_id: serenity::GuildId,
    metadata: &TrackMetadata,
    why: &str,
) -> String {
    format!(
        "Music track in guild {} is not retried ({}): {}",
        guild_id,
        why,
        track_log_fields(metadata)
    )
}

/// Builds the log line for a track whose failure handler was run again by Songbird.
fn ran_again_log_line(guild_id: serenity::GuildId, metadata: &TrackMetadata) -> String {
    format!(
        "Songbird reported the end of a failed music track in guild {} again, ignored: {}",
        guild_id,
        track_log_fields(metadata)
    )
}

/// Builds the log line for a track that played to its end and was handed the error of
/// another track (see [`is_another_tracks_error`]). The track's own state is logged
/// with it, as in [`track_error_log_line`].
fn another_tracks_error_log_line(
    guild_id: serenity::GuildId,
    metadata: &TrackMetadata,
    state: &TrackState,
) -> String {
    let track = format!(
        "Music track in guild {} ended and is not retried, Songbird gave it the error of \
         another track that ended at the same time: {} ready={:?} position={:?}",
        guild_id,
        track_log_fields(metadata),
        state.ready,
        state.position,
    );

    match &state.playing {
        PlayMode::Errored(e) => format!("{track} error={:?} detail={:?}", e.to_string(), e),
        other => format!("{track} playing={other:?}"),
    }
}

/// Builds the log line for a failed track: where it failed, which track it was, how far
/// it had got, and the error.
///
/// The error is written twice: as its message, and in its `Debug` form, which keeps the
/// structure of the inner error (e.g. the cause of a failed HTTP request). Free text is
/// quoted and escaped, so the multi-line stderr of `yt-dlp` stays on one line. The
/// requester is left out on purpose.
fn track_error_log_line(
    guild_id: serenity::GuildId,
    metadata: &TrackMetadata,
    state: &TrackState,
) -> String {
    let track = format!(
        "Music track failed in guild {}: title={:?} url={:?} ready={:?} position={:?}",
        guild_id,
        metadata.title,
        metadata.url.as_deref().unwrap_or("<none>"),
        state.ready,
        state.position,
    );

    match &state.playing {
        PlayMode::Errored(e) => format!("{track} error={:?} detail={:?}", e.to_string(), e),
        // Not expected for an error event; say what the state was instead of nothing.
        other => format!("{track} error=<not in the track state> playing={other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use songbird::input::AudioStreamError;
    use songbird::tracks::ReadyState;

    /// Test helper: a track requested by a user.
    fn requested_track() -> TrackMetadata {
        TrackMetadata {
            title: "Rick Astley - \"Never Gonna Give You Up\"".to_string(),
            url: Some("https://www.youtube.com/watch?v=dQw4w9WgXcQ".to_string()),
            duration: Some(Duration::from_secs(213)),
            thumbnail: None,
            requested_by: Some("alice".to_string()),
            requested_by_id: Some(serenity::UserId::new(4242)),
        }
    }

    /// Test helper: the state Songbird reports for a track that failed with `error`
    /// while it was being made playable.
    fn failed_while_preparing(error: PlayError) -> TrackState {
        TrackState {
            playing: PlayMode::Errored(error),
            ready: ReadyState::Preparing,
            ..Default::default()
        }
    }

    /// Test helper: the error Songbird builds when `yt-dlp` exits with a failure.
    fn yt_dlp_failure() -> PlayError {
        let stderr = "WARNING: [youtube] dQw4w9WgXcQ: Signature extraction failed\n\
                      ERROR: [youtube] dQw4w9WgXcQ: Sign in to confirm you're not a bot\n";

        PlayError::Create(Arc::new(AudioStreamError::Fail(
            format!("yt-dlp failed with non-zero status code: {stderr}").into(),
        )))
    }

    #[test]
    fn test_log_line_for_a_yt_dlp_failure() {
        let line = track_error_log_line(
            serenity::GuildId::new(81384788765712384),
            &requested_track(),
            &failed_while_preparing(yt_dlp_failure()),
        );

        assert_eq!(
            line,
            "Music track failed in guild 81384788765712384: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" \
             url=\"https://www.youtube.com/watch?v=dQw4w9WgXcQ\" \
             ready=Preparing position=0ns \
             error=\"runtime error while playing track: input creation [failed to create \
             audio: yt-dlp failed with non-zero status code: WARNING: [youtube] \
             dQw4w9WgXcQ: Signature extraction failed\\nERROR: [youtube] dQw4w9WgXcQ: Sign \
             in to confirm you're not a bot\\n]\" \
             detail=Create(Fail(\"yt-dlp failed with non-zero status code: WARNING: \
             [youtube] dQw4w9WgXcQ: Signature extraction failed\\nERROR: [youtube] \
             dQw4w9WgXcQ: Sign in to confirm you're not a bot\\n\"))"
        );
    }

    /// The stderr of `yt-dlp` has several lines; the log entry must not.
    #[test]
    fn test_log_line_is_a_single_line() {
        let mut metadata = requested_track();
        metadata.title = "Two\nlines".to_string();

        let line = track_error_log_line(
            serenity::GuildId::new(1),
            &metadata,
            &failed_while_preparing(yt_dlp_failure()),
        );

        assert_eq!(line.lines().count(), 1, "{line}");
    }

    #[test]
    fn test_log_line_leaves_the_requester_out() {
        let line = track_error_log_line(
            serenity::GuildId::new(1),
            &requested_track(),
            &failed_while_preparing(yt_dlp_failure()),
        );

        assert!(!line.contains("alice"), "{line}");
        assert!(!line.contains("4242"), "{line}");
    }

    /// An HTTP status that Songbird got when opening the stream ends up in the line.
    #[test]
    fn test_log_line_for_a_refused_download() {
        let state = TrackState {
            playing: refused_download(),
            ready: ReadyState::Preparing,
            ..Default::default()
        };

        let line = track_error_log_line(serenity::GuildId::new(1), &requested_track(), &state);

        assert!(line.contains("ready=Preparing position=0ns"), "{line}");
        assert!(
            line.contains("detail=Create(Fail(\"failed with http status code: 403 Forbidden\"))"),
            "{line}"
        );
    }

    /// A track that failed part-way through says how far it had got.
    #[test]
    fn test_log_line_for_a_failure_during_playback() {
        let line = track_error_log_line(
            serenity::GuildId::new(1),
            &requested_track(),
            &failed_while_playing(Duration::from_secs(83)),
        );

        assert!(line.contains("ready=Playable position=83s"), "{line}");
        assert!(
            line.contains("detail=Decode(DecodeError(\"bad frame\"))"),
            "{line}"
        );
    }

    /// Test helper: the state Songbird reports for a track whose stream could not be
    /// decoded any further at `position`.
    fn failed_while_playing(position: Duration) -> TrackState {
        TrackState {
            playing: PlayMode::Errored(PlayError::Decode(Arc::new(
                symphonia::core::errors::Error::DecodeError("bad frame"),
            ))),
            ready: ReadyState::Playable,
            position,
            ..Default::default()
        }
    }

    /// Test helper: the state Songbird handed the track that had played to its end in
    /// production, when the download of the track behind it was refused.
    fn ended_with_the_next_tracks_error() -> TrackState {
        TrackState {
            playing: refused_download(),
            ready: ReadyState::Playable,
            position: Duration::from_millis(203_580),
            ..Default::default()
        }
    }

    /// The case from production: the track played all 203.58 s of its length, and its
    /// state carried the refused download of the track that was preloaded behind it.
    #[test]
    fn test_lookup_error_of_a_playable_track_is_another_tracks() {
        assert!(is_another_tracks_error(&ended_with_the_next_tracks_error()));

        // A stream that could not be parsed is not the error of a playable track either.
        let unparsed = TrackState {
            playing: PlayMode::Errored(PlayError::Parse(Arc::new(
                symphonia::core::errors::Error::Unsupported("format"),
            ))),
            ..ended_with_the_next_tracks_error()
        };
        assert!(is_another_tracks_error(&unparsed));
    }

    /// A track's own failures are told apart from that: a lookup fails before the track
    /// is playable, and a playable track fails with a decoding error.
    #[test]
    fn test_own_errors_are_not_another_tracks() {
        for own in [
            failed_while_preparing(yt_dlp_failure()),
            TrackState {
                playing: refused_download(),
                ready: ReadyState::Preparing,
                ..Default::default()
            },
            failed_while_playing(Duration::from_secs(83)),
        ] {
            assert!(!is_another_tracks_error(&own), "{own:?}");
        }
    }

    /// A track that did not fail has no error at all, its own or another's.
    #[test]
    fn test_track_without_an_error_has_not_another_tracks() {
        for playing in [PlayMode::End, PlayMode::Stop, PlayMode::Play] {
            let state = TrackState {
                playing,
                ready: ReadyState::Playable,
                position: Duration::from_secs(83),
                ..Default::default()
            };

            assert!(!is_another_tracks_error(&state), "{state:?}");
        }
    }

    /// In production Songbird ran the handler twice for one track, 0.1 ms apart, and
    /// each run queued a retry. Only the first run may act, also for a handler that was
    /// cloned for the task that queues the retry.
    #[test]
    fn test_a_track_is_dealt_with_once() {
        let dealt_with = DealtWith::default();
        let clone = dealt_with.clone();

        assert!(dealt_with.first_time());
        assert!(!dealt_with.first_time());
        assert!(!clone.first_time());

        // Another track has a memory of its own.
        assert!(DealtWith::default().first_time());
    }

    #[test]
    fn test_another_tracks_error_log_line() {
        assert_eq!(
            another_tracks_error_log_line(
                serenity::GuildId::new(7),
                &requested_track(),
                &ended_with_the_next_tracks_error(),
            ),
            "Music track in guild 7 ended and is not retried, Songbird gave it the error of \
             another track that ended at the same time: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" \
             url=\"https://www.youtube.com/watch?v=dQw4w9WgXcQ\" \
             ready=Playable position=203.58s \
             error=\"runtime error while playing track: input creation [failed to create \
             audio: failed with http status code: 403 Forbidden]\" \
             detail=Create(Fail(\"failed with http status code: 403 Forbidden\"))"
        );
    }

    #[test]
    fn test_ran_again_log_line() {
        assert_eq!(
            ran_again_log_line(serenity::GuildId::new(7), &requested_track()),
            "Songbird reported the end of a failed music track in guild 7 again, ignored: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" \
             url=\"https://www.youtube.com/watch?v=dQw4w9WgXcQ\""
        );
    }

    /// Test helper: the play mode of a track whose download YouTube refused.
    fn refused_download() -> PlayMode {
        PlayMode::Errored(PlayError::Create(Arc::new(AudioStreamError::Fail(
            "failed with http status code: 403 Forbidden".into(),
        ))))
    }

    #[test]
    fn test_first_failure_is_retried() {
        assert_eq!(
            failure_action(Attempt::First, &refused_download()),
            Some(FailureAction::Retry)
        );
        assert_eq!(
            failure_action(Attempt::First, &PlayMode::Errored(yt_dlp_failure())),
            Some(FailureAction::Retry)
        );
    }

    /// Exactly one retry: when the retry fails as well, the track is given up on.
    #[test]
    fn test_failed_retry_is_given_up_on() {
        assert_eq!(
            failure_action(Attempt::Retry, &refused_download()),
            Some(FailureAction::GiveUp)
        );
    }

    /// The handler listens for every track end. A track that played to its end, was
    /// skipped or was stopped is not a failure, on either attempt.
    #[test]
    fn test_track_that_did_not_fail_needs_nothing() {
        for attempt in [Attempt::First, Attempt::Retry] {
            for playing in [
                PlayMode::End,
                PlayMode::Stop,
                PlayMode::Play,
                PlayMode::Pause,
            ] {
                assert_eq!(failure_action(attempt, &playing), None, "{playing:?}");
            }
        }
    }

    #[test]
    fn test_reason_for_a_refused_download() {
        assert_eq!(
            failure_reason(&refused_download()),
            "YouTube refused the download"
        );
    }

    #[test]
    fn test_reason_for_any_other_failure_is_generic() {
        let decode_error = PlayMode::Errored(PlayError::Decode(Arc::new(
            symphonia::core::errors::Error::DecodeError("bad frame"),
        )));
        // Another status than 403 is not a refusal.
        let server_error = PlayMode::Errored(PlayError::Create(Arc::new(AudioStreamError::Fail(
            "failed with http status code: 500 Internal Server Error".into(),
        ))));

        for playing in [
            PlayMode::Errored(yt_dlp_failure()),
            decode_error,
            server_error,
            PlayMode::End,
        ] {
            assert_eq!(failure_reason(&playing), "it failed to load", "{playing:?}");
        }
    }

    #[test]
    fn test_notice_for_a_refused_download() {
        assert_eq!(
            failure_notice(
                "Cartel - Deadbeat Drag (Official Music Video)",
                &refused_download()
            ),
            "Couldn't play **Cartel - Deadbeat Drag (Official Music Video)**: \
             YouTube refused the download. Skipped."
        );
    }

    /// The notice gives the reason in plain words and never the raw error.
    #[test]
    fn test_notice_for_another_failure_does_not_show_the_error() {
        let notice = failure_notice("Some Song", &PlayMode::Errored(yt_dlp_failure()));

        assert_eq!(
            notice,
            "Couldn't play **Some Song**: it failed to load. Skipped."
        );
        assert!(!notice.contains("yt-dlp"), "{notice}");
        assert!(!notice.contains("Sign in"), "{notice}");
    }

    /// A title is free text from YouTube: it must not end the bold early or ping anyone.
    #[test]
    fn test_notice_keeps_the_title_inside_the_bold_and_pings_nobody() {
        let notice = failure_notice("**LOUD** @everyone", &refused_download());

        assert!(!notice.contains("@everyone"), "{notice}");
        assert_eq!(notice.matches("**").count(), 2, "{notice}");
        assert!(notice.starts_with("Couldn't play **"), "{notice}");
        assert!(
            notice.ends_with("**: YouTube refused the download. Skipped."),
            "{notice}"
        );
    }

    #[test]
    fn test_retry_log_line() {
        assert_eq!(
            retry_log_line(
                serenity::GuildId::new(81384788765712384),
                &requested_track(),
                RetryPlacement::ReplacedCurrent,
            ),
            "Retrying music track in guild 81384788765712384 with a fresh lookup: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" \
             url=\"https://www.youtube.com/watch?v=dQw4w9WgXcQ\" placement=ReplacedCurrent"
        );
    }

    #[test]
    fn test_gave_up_log_line() {
        assert_eq!(
            gave_up_log_line(serenity::GuildId::new(7), &requested_track()),
            "Gave up on music track in guild 7, its retry failed too: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" \
             url=\"https://www.youtube.com/watch?v=dQw4w9WgXcQ\""
        );
    }

    #[test]
    fn test_not_retried_log_line() {
        assert_eq!(
            not_retried_log_line(
                serenity::GuildId::new(7),
                &TrackMetadata {
                    url: None,
                    ..requested_track()
                },
                "the bot has left the voice channel",
            ),
            "Music track in guild 7 is not retried (the bot has left the voice channel): \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" url=\"<none>\""
        );
    }

    #[test]
    fn test_retry_log_lines_are_single_lines_and_leave_the_requester_out() {
        let guild_id = serenity::GuildId::new(1);
        let mut metadata = requested_track();
        metadata.title = "Two\nlines".to_string();

        let lines = [
            retry_log_line(guild_id, &metadata, RetryPlacement::AfterCurrent),
            gave_up_log_line(guild_id, &metadata),
            not_retried_log_line(guild_id, &metadata, "the queue was cleared"),
            ran_again_log_line(guild_id, &metadata),
            another_tracks_error_log_line(guild_id, &metadata, &ended_with_the_next_tracks_error()),
        ];

        for line in lines {
            assert_eq!(line.lines().count(), 1, "{line}");
            assert!(!line.contains("alice"), "{line}");
            assert!(!line.contains("4242"), "{line}");
        }
    }

    /// The error event should always come with an errored state. If it ever does not,
    /// the line still names the track and shows the state it was given.
    #[test]
    fn test_log_line_without_an_error_in_the_state() {
        let metadata = TrackMetadata {
            url: None,
            ..requested_track()
        };

        let line = track_error_log_line(
            serenity::GuildId::new(7),
            &metadata,
            &TrackState {
                playing: PlayMode::End,
                ..Default::default()
            },
        );

        assert_eq!(
            line,
            "Music track failed in guild 7: \
             title=\"Rick Astley - \\\"Never Gonna Give You Up\\\"\" url=\"<none>\" \
             ready=Uninitialised position=0ns error=<not in the track state> playing=End"
        );
    }
}
