//! Contains Songbird event handlers specific to the music functionality:
//! handling track endings to trigger autoplay, and recording tracks in the
//! guild's song history when they start playing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::commands::music::audio_sources::{track_metadata::TrackMetadata, youtube::YoutubeApi};
use crate::utils::database::{self, SongHistoryEntry};
use poise::serenity_prelude as serenity;
use serenity::async_trait;
use songbird::events::EventData;
use songbird::tracks::{PlayMode, ReadyState, Track, TrackState};
use songbird::{Event, EventContext, TrackEvent};
use tracing::{debug, error, info, warn};

use super::{
    autoplay_manager::{self},
    music_manager::MusicManager,
};

/// A Songbird event handler that writes a track to the guild's song history the first
/// time it is actually playing.
///
/// "Playing" means unpaused with its audio ready. Songbird's queue adds every track
/// paused and unpauses it when it reaches the front, and the audio becomes ready either
/// shortly before that (the next track is preloaded) or shortly after. So the handler
/// is attached for both [`TrackEvent::Play`] and [`TrackEvent::Playable`] and records
/// on whichever arrives second. A track that is removed from the queue, or that fails
/// to load, never gets there and is not recorded.
///
/// Both events can fire again later (resuming after a pause, a looped track being read
/// again), so the handler remembers that it has recorded its track and does so once.
#[derive(Clone)]
pub struct HistoryRecorder {
    /// The ID of the guild the track is queued in.
    guild_id: serenity::GuildId,
    /// Metadata of the track this handler is attached to.
    metadata: Arc<TrackMetadata>,
    /// Set once the track has been recorded. Shared by the handler's two registrations.
    recorded: Arc<AtomicBool>,
}

impl HistoryRecorder {
    /// Creates a recorder for one track that has not been recorded yet.
    fn new(guild_id: serenity::GuildId, metadata: Arc<TrackMetadata>) -> Self {
        Self {
            guild_id,
            metadata,
            recorded: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Attaches a recorder to a track that is about to be added to the music queue.
    pub fn attach(track: &mut Track, guild_id: serenity::GuildId, metadata: Arc<TrackMetadata>) {
        let recorder = Self::new(guild_id, metadata);

        for event in [TrackEvent::Play, TrackEvent::Playable] {
            track.events.add_event(
                EventData::new(Event::Track(event), recorder.clone()),
                Duration::ZERO,
            );
        }
    }

    /// Decides whether the track should be written to the history now: it is playing
    /// and has not been recorded before. Returns `true` at most once per track.
    fn should_record(&self, state: &TrackState) -> bool {
        let is_playing = state.playing == PlayMode::Play && state.ready == ReadyState::Playable;

        // `swap` returns the previous value, so only the first caller sees `false`.
        is_playing && !self.recorded.swap(true, Ordering::SeqCst)
    }

    /// Builds the history entry for this handler's track.
    fn history_entry(&self, played_at: i64) -> SongHistoryEntry {
        SongHistoryEntry {
            title: self.metadata.title.clone(),
            url: self.metadata.url.clone(),
            duration_secs: self.metadata.duration.map(|duration| duration.as_secs()),
            requester_id: self.metadata.requested_by_id.map(|id| id.get()),
            requester_name: self.metadata.requested_by.clone(),
            played_at,
        }
    }

    /// Writes the track to the guild's history in the background.
    ///
    /// rusqlite is synchronous, so the write runs on Tokio's blocking pool and is not
    /// waited for: Songbird's event task carries on at once. A failure is logged and
    /// otherwise ignored, so the history can never get in the way of playback.
    fn record(&self) {
        let guild_id = self.guild_id;
        let entry = self.history_entry(chrono::Utc::now().timestamp());

        tokio::task::spawn_blocking(
            move || match database::record_song_played(guild_id, &entry) {
                Ok(()) => debug!(
                    "Recorded '{}' in the song history of guild {}",
                    entry.title, guild_id
                ),
                Err(e) => warn!(
                    "Failed to record '{}' in the song history of guild {}: {}",
                    entry.title, guild_id, e
                ),
            },
        );
    }
}

#[async_trait]
impl songbird::EventHandler for HistoryRecorder {
    /// Called for the track's `Play` and `Playable` events.
    async fn act(&self, ctx: &EventContext<'_>) -> Option<Event> {
        if let EventContext::Track(tracks) = ctx
            && tracks
                .iter()
                .any(|(state, _handle)| self.should_record(state))
        {
            self.record();
        }

        // Stay attached; `recorded` keeps later events from recording the track again.
        None
    }
}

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
                    MusicManager::add_to_queue(&mut call, self.guild_id, metadata.clone()).await;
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

#[cfg(test)]
mod tests {
    use super::*;
    use poise::serenity_prelude::{GuildId, UserId};

    /// Test helper: a recorder for a track requested by a user.
    fn recorder() -> HistoryRecorder {
        HistoryRecorder::new(
            GuildId::new(1),
            Arc::new(TrackMetadata {
                title: "Test Song".to_string(),
                url: Some("https://www.youtube.com/watch?v=abc".to_string()),
                duration: Some(Duration::from_millis(215_900)),
                thumbnail: None,
                requested_by: Some("alice".to_string()),
                requested_by_id: Some(UserId::new(42)),
            }),
        )
    }

    /// Test helper: the state Songbird reports for a track.
    fn state(playing: PlayMode, ready: ReadyState) -> TrackState {
        TrackState {
            playing,
            ready,
            ..Default::default()
        }
    }

    #[test]
    fn test_queued_track_is_not_recorded_until_it_plays() {
        let recorder = recorder();

        // Waiting in the queue: paused, whether or not it has been preloaded.
        assert!(!recorder.should_record(&state(PlayMode::Pause, ReadyState::Uninitialised)));
        assert!(!recorder.should_record(&state(PlayMode::Pause, ReadyState::Playable)));
        // At the front of the queue but still loading.
        assert!(!recorder.should_record(&state(PlayMode::Play, ReadyState::Uninitialised)));
        assert!(!recorder.should_record(&state(PlayMode::Play, ReadyState::Preparing)));

        // Loaded and unpaused: it is playing.
        assert!(recorder.should_record(&state(PlayMode::Play, ReadyState::Playable)));
    }

    #[test]
    fn test_track_is_recorded_only_once() {
        let recorder = recorder();
        let playing = state(PlayMode::Play, ReadyState::Playable);

        assert!(recorder.should_record(&playing));

        // Resuming after a pause fires `Play` again; a looped track fires `Playable`
        // again when it is read from the start.
        assert!(!recorder.should_record(&state(PlayMode::Pause, ReadyState::Playable)));
        assert!(!recorder.should_record(&playing));
        assert!(!recorder.should_record(&playing));
    }

    #[test]
    fn test_both_registrations_share_the_recorded_flag() {
        let for_play = recorder();
        let for_playable = for_play.clone();
        let playing = state(PlayMode::Play, ReadyState::Playable);

        assert!(for_playable.should_record(&playing));
        assert!(!for_play.should_record(&playing));
    }

    #[test]
    fn test_failed_or_stopped_track_is_not_recorded() {
        let recorder = recorder();

        assert!(!recorder.should_record(&state(PlayMode::Stop, ReadyState::Playable)));
        assert!(!recorder.should_record(&state(PlayMode::End, ReadyState::Playable)));
    }

    #[test]
    fn test_history_entry_from_metadata() {
        assert_eq!(
            recorder().history_entry(1_700_000_000),
            SongHistoryEntry {
                title: "Test Song".to_string(),
                url: Some("https://www.youtube.com/watch?v=abc".to_string()),
                duration_secs: Some(215),
                requester_id: Some(42),
                requester_name: Some("alice".to_string()),
                played_at: 1_700_000_000,
            }
        );
    }

    #[test]
    fn test_history_entry_for_autoplay_has_a_name_but_no_user() {
        let recorder = HistoryRecorder::new(
            GuildId::new(1),
            Arc::new(TrackMetadata {
                requested_by: Some("Autoplay".to_string()),
                ..Default::default()
            }),
        );

        let entry = recorder.history_entry(0);
        assert_eq!(entry.requester_id, None);
        assert_eq!(entry.requester_name.as_deref(), Some("Autoplay"));
        assert_eq!(entry.url, None);
        assert_eq!(entry.duration_secs, None);
    }
}
