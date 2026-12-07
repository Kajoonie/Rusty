//! Defines the `TrackMetadata` struct, a unified representation of track information
//! from various audio sources, and provides conversion logic.

use crate::commands::music::audio_sources::spotify::SpotifyApi;
use crate::commands::music::audio_sources::youtube::YoutubeApi;
use crate::commands::music::utils::music_manager::MusicError;
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serenity::all::{User, UserId};
use std::process::Output;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tracing::info;
use url::Url;

use super::spotify::SpotifyTrack;

/// Lazily initialized, thread-safe cache for storing fetched `TrackMetadata`.
/// Uses the track's URL as the key. `DashMap` allows concurrent reads/writes.
///
/// Cached entries never carry a requester: the same URL can be requested by someone
/// else next time, so the requester is set on the copy handed to the caller only.
pub static AUDIO_CACHE: LazyLock<Arc<DashMap<Url, TrackMetadata>>> =
    LazyLock::new(|| Arc::new(DashMap::new()));

/// The Discord user who asked for a track.
#[derive(Debug, Clone, PartialEq)]
pub struct Requester {
    /// The user's Discord ID.
    pub id: UserId,
    /// The user's name at the time of the request.
    pub name: String,
}

impl From<&User> for Requester {
    fn from(user: &User) -> Self {
        Self {
            id: user.id,
            name: user.name.clone(),
        }
    }
}

/// Unified representation of metadata for a playable track.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TrackMetadata {
    /// The title of the track.
    pub title: String,
    /// The direct URL to the track, if available (e.g., YouTube video URL).
    pub url: Option<String>,
    /// The duration of the track, if available.
    #[serde(with = "humantime_serde")]
    pub duration: Option<Duration>,
    /// URL to a thumbnail image for the track, if available.
    pub thumbnail: Option<String>,
    /// The name of the user who requested the track, or "Autoplay".
    pub requested_by: Option<String>,
    /// The Discord ID of the user who requested the track. `None` when no user did
    /// (e.g. autoplay).
    pub requested_by_id: Option<UserId>,
}

impl Default for TrackMetadata {
    fn default() -> Self {
        Self {
            title: "Unknown Track".to_string(),
            url: None,
            duration: None,
            thumbnail: None,
            requested_by: None,
            requested_by_id: None,
        }
    }
}

impl TrackMetadata {
    /// Creates `TrackMetadata` from YouTube (`yt-dlp`) output, adding the requester.
    pub fn from_youtube(
        output: Output,
        requester: &Requester,
    ) -> Result<TrackMetadata, MusicError> {
        let mut metadata = Self::try_from(output)?;
        metadata.set_requester(requester);
        Ok(metadata)
    }

    /// Creates `TrackMetadata` from Spotify track info, adding the requester.
    /// This involves searching YouTube for the corresponding track.
    pub fn from_spotify(
        spotify_track: SpotifyTrack,
        requester: &Requester,
    ) -> Result<TrackMetadata, MusicError> {
        let mut metadata = Self::try_from(spotify_track)?;
        metadata.set_requester(requester);
        Ok(metadata)
    }

    /// Records who requested the track: their name and their Discord ID.
    pub fn set_requester(&mut self, requester: &Requester) {
        self.requested_by = Some(requester.name.clone());
        self.requested_by_id = Some(requester.id);
    }
}

/// Converts the output of `yt-dlp --dump-json` into `TrackMetadata`.
impl TryFrom<Output> for TrackMetadata {
    type Error = MusicError;

    fn try_from(value: Output) -> Result<Self, Self::Error> {
        // Convert stdout bytes to string.
        let metadata_str = String::from_utf8_lossy(&value.stdout);
        // Parse the string as JSON.
        let metadata_json: serde_json::Value =
            serde_json::from_str(&metadata_str).map_err(|e| {
                MusicError::AudioSourceError(format!("Failed to parse video metadata: {}", e))
            })?;

        // Extract fields, providing defaults if missing.
        let title = metadata_json["title"]
            .as_str()
            .unwrap_or("Unknown Title")
            .to_string();

        let duration = metadata_json["duration"]
            .as_f64()
            .map(Duration::from_secs_f64);

        let thumbnail = metadata_json["thumbnail"].as_str().map(|s| s.to_string());

        let url_str = metadata_json["webpage_url"].as_str().map(|s| s.to_string());

        // Create metadata with extracted information
        let metadata = TrackMetadata {
            title,
            url: url_str.clone(),
            duration,
            thumbnail,
            requested_by: None,
            requested_by_id: None,
        };

        // If a valid URL was extracted, attempt to cache the metadata.
        // This happens before any requester is set (see `AUDIO_CACHE`).
        if let Some(url) = url_str {
            // Parse the URL string.
            if let Ok(url) = Url::parse(&url) {
                // Insert into the cache.
                AUDIO_CACHE.insert(url, metadata.clone());
            }
        }

        Ok(metadata)
    }
}

/// Converts Spotify track information into `TrackMetadata` by searching YouTube.
///
/// This conversion is lossy as it relies on finding a matching track on YouTube.
/// It constructs a search query from the Spotify track name and artists.
impl TryFrom<SpotifyTrack> for TrackMetadata {
    type Error = MusicError;

    fn try_from(value: SpotifyTrack) -> Result<Self, Self::Error> {
        // Generate a YouTube search query from the Spotify track details.
        let search_query = SpotifyApi::get_youtube_search_query(&value);
        info!("Searching YouTube for Spotify track: {}", search_query);
        // Perform the YouTube search and return the resulting metadata (or error).
        YoutubeApi::from_search(&search_query)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::ExitStatus;

    /// Test helper: what `yt-dlp -j` prints for a video, wrapped as a process output.
    fn ytdlp_output(url: &str) -> Output {
        let json = serde_json::json!({
            "title": "Test Song",
            "duration": 215.0,
            "thumbnail": "https://example.com/thumb.jpg",
            "webpage_url": url,
        });

        Output {
            status: ExitStatus::default(),
            stdout: json.to_string().into_bytes(),
            stderr: Vec::new(),
        }
    }

    fn requester(id: u64, name: &str) -> Requester {
        Requester {
            id: UserId::new(id),
            name: name.to_string(),
        }
    }

    #[test]
    fn test_from_youtube_sets_requester_name_and_id() {
        let url = "https://www.youtube.com/watch?v=requester01";
        let metadata = TrackMetadata::from_youtube(ytdlp_output(url), &requester(42, "alice"))
            .expect("metadata should parse");

        assert_eq!(metadata.title, "Test Song");
        assert_eq!(metadata.url.as_deref(), Some(url));
        assert_eq!(metadata.duration, Some(Duration::from_secs(215)));
        assert_eq!(metadata.requested_by.as_deref(), Some("alice"));
        assert_eq!(metadata.requested_by_id, Some(UserId::new(42)));
    }

    /// The same URL requested by two users must name each one, and the cached copy must
    /// not remember either of them.
    #[test]
    fn test_requester_is_not_cached_with_the_metadata() {
        let url = "https://www.youtube.com/watch?v=requester02";

        let first = TrackMetadata::from_youtube(ytdlp_output(url), &requester(1, "alice")).unwrap();
        let second = TrackMetadata::from_youtube(ytdlp_output(url), &requester(2, "bob")).unwrap();

        assert_eq!(first.requested_by_id, Some(UserId::new(1)));
        assert_eq!(second.requested_by.as_deref(), Some("bob"));
        assert_eq!(second.requested_by_id, Some(UserId::new(2)));

        let cached = AUDIO_CACHE
            .get(&Url::parse(url).unwrap())
            .expect("metadata should be cached by URL");
        assert_eq!(cached.requested_by, None);
        assert_eq!(cached.requested_by_id, None);
    }

    #[test]
    fn test_default_metadata_has_no_requester() {
        let metadata = TrackMetadata::default();
        assert_eq!(metadata.requested_by, None);
        assert_eq!(metadata.requested_by_id, None);
    }
}
