//! Contains Songbird event handlers specific to the music functionality,
//! primarily for handling track endings and triggering autoplay, and for logging
//! tracks that fail to play.

use std::sync::Arc;
use std::time::Duration;

use crate::commands::music::audio_sources::{track_metadata::TrackMetadata, youtube::YoutubeApi};
use poise::serenity_prelude as serenity;
use serenity::async_trait;
use songbird::events::EventData;
use songbird::tracks::{PlayMode, Track, TrackState};
use tracing::{error, info, warn};

use super::{
    autoplay_manager::{self},
    music_manager::MusicManager,
};

/// A Songbird event handler that triggers when a track finishes playing.
/// It checks if the queue is empty and if autoplay is enabled, then attempts
/// to find and queue a related song.
pub struct SongEndNotifier {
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
                    MusicManager::add_to_queue(&mut call, self.guild_id, vec![metadata.clone()])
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

/// A Songbird event handler that logs why a queued track failed.
///
/// Songbird does not log these errors itself. It makes a queued track playable lazily
/// (it runs `yt-dlp`, opens the HTTP stream and probes it), and when that or the later
/// decoding fails it only sets the track's state to `PlayMode::Errored` and fires
/// `TrackEvent::Error` as well as `TrackEvent::End`. The built-in queue then drops the
/// track and moves on, so without this handler a failed track just disappears.
pub struct TrackErrorLogger {
    /// The ID of the guild the track was queued in.
    guild_id: serenity::GuildId,
    /// Metadata of the track this handler is attached to.
    track_metadata: Arc<TrackMetadata>,
}

impl TrackErrorLogger {
    /// Attaches the logger to a track that is about to be queued.
    pub fn attach(
        track: &mut Track,
        guild_id: serenity::GuildId,
        track_metadata: Arc<TrackMetadata>,
    ) {
        track.events.add_event(
            EventData::new(
                songbird::Event::Track(songbird::TrackEvent::Error),
                Self {
                    guild_id,
                    track_metadata,
                },
            ),
            Duration::ZERO,
        );
    }
}

#[async_trait]
impl songbird::EventHandler for TrackErrorLogger {
    /// Called for the track's `TrackEvent::Error`. The state Songbird passes along
    /// already carries the error.
    async fn act(&self, ctx: &songbird::EventContext<'_>) -> Option<songbird::Event> {
        if let songbird::EventContext::Track(tracks) = ctx {
            for (state, _handle) in *tracks {
                error!(
                    "{}",
                    track_error_log_line(self.guild_id, &self.track_metadata, state)
                );
            }
        }

        None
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
    use songbird::tracks::{PlayError, ReadyState};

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

    /// An HTTP status that Songbird got when opening the stream ends up in the line, and
    /// a track that failed part-way through says how far it had got.
    #[test]
    fn test_log_line_for_a_failure_during_playback() {
        let state = TrackState {
            playing: PlayMode::Errored(PlayError::Create(Arc::new(AudioStreamError::Fail(
                "failed with http status code: 403 Forbidden".into(),
            )))),
            ready: ReadyState::Playable,
            position: Duration::from_secs(83),
            ..Default::default()
        };

        let line = track_error_log_line(serenity::GuildId::new(1), &requested_track(), &state);

        assert!(line.contains("ready=Playable position=83s"), "{line}");
        assert!(
            line.contains("detail=Create(Fail(\"failed with http status code: 403 Forbidden\"))"),
            "{line}"
        );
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
