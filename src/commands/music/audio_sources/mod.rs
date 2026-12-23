//! This module defines the structure and traits for handling different audio sources.
//! It includes implementations for specific sources like YouTube and Spotify (if enabled),
//! and provides a common interface (`AudioApi`) for finding the tracks behind a URL.

/// Submodule for finding related songs, potentially used by autoplay.
pub(crate) mod related_songs;
/// Submodule implementing the `AudioApi` trait for Spotify.
pub(crate) mod spotify;
/// Submodule defining the `TrackMetadata` struct used across audio sources.
pub(crate) mod track_metadata;
/// Submodule implementing the `AudioApi` trait for YouTube.
pub(crate) mod youtube;

use crate::commands::music::utils::music_manager::MusicError;
use serenity::async_trait;
use spotify::SpotifyApi;
use std::sync::LazyLock;
use track_metadata::{Requester, TrackMetadata};
use url::Url;
use youtube::YoutubeApi;

/// A specialized `Result` type for operations within the `audio_sources` module.
pub type AudioSourceResult<T> = Result<T, MusicError>;

/// Lazily initialized static array holding instances of available `AudioApi` implementations.
/// This allows iterating over all supported APIs to find one that matches a given URL.
pub static AUDIO_APIS: LazyLock<[Box<dyn AudioApi>; 2]> =
    LazyLock::new(|| [Box::new(YoutubeApi), Box::new(SpotifyApi)]);

/// A requested track that has not been looked up on YouTube yet.
///
/// Listing the tracks of a request is quick (a Spotify playlist is a few requests to
/// Spotify), while each lookup runs `yt-dlp` and takes seconds. So a request is first
/// turned into these, and they are looked up one at a time by whoever queues them.
#[derive(Debug, Clone, PartialEq)]
pub enum PendingTrack {
    /// A YouTube URL.
    Url(String),
    /// Something to search YouTube for: the first result is the track.
    Search {
        /// The search terms.
        query: String,
        /// What to call the track if the search finds nothing.
        name: String,
    },
}

impl PendingTrack {
    /// A track to search YouTube for, known by its search terms.
    pub fn search(query: &str) -> Self {
        Self::Search {
            query: query.to_string(),
            name: query.to_string(),
        }
    }

    /// What to call the track while it has no metadata, e.g. when its lookup failed.
    pub fn name(&self) -> &str {
        match self {
            Self::Url(url) => url,
            Self::Search { name, .. } => name,
        }
    }

    /// Looks the track up on YouTube with `yt-dlp` and names `requester` as the one who
    /// asked for it. Waits for `yt-dlp` without blocking the runtime.
    pub async fn look_up(&self, requester: &Requester) -> Result<TrackMetadata, MusicError> {
        let mut metadata = match self {
            Self::Url(url) => YoutubeApi::from_url(url).await?,
            Self::Search { query, .. } => YoutubeApi::from_search(query).await?,
        };
        metadata.set_requester(requester);
        Ok(metadata)
    }
}

/// Trait defining the common interface for all audio source APIs (e.g., YouTube, Spotify).
/// Requires `Send + Sync` to be safely used across async tasks.
#[async_trait]
pub trait AudioApi: Send + Sync {
    /// Checks if the given URL string is valid and recognized by this specific audio API implementation.
    fn is_valid_url(&self, url: &str) -> bool;

    /// Asynchronously lists the tracks behind the given URL, in order, without looking
    /// any of them up on YouTube (see [`PendingTrack`]).
    ///
    /// # Arguments
    ///
    /// * `url` - The URL to list (e.g., YouTube video, Spotify track/album/playlist).
    ///
    /// # Returns
    ///
    /// A `Result` containing at least one `PendingTrack` on success, or a `MusicError` on
    /// failure.
    async fn get_tracks(&self, url: &str) -> Result<Vec<PendingTrack>, MusicError>;
}

/// A utility struct providing general helper functions related to audio sources.
pub struct AudioSource;

impl AudioSource {
    /// Performs a basic check if the input string can be parsed as a URL.
    /// Does not validate if the URL is actually reachable or supported by any specific API.
    pub fn is_url(input: &str) -> bool {
        Url::parse(input).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pending_search_is_known_by_its_search_terms() {
        let track = PendingTrack::search("never gonna give you up");

        assert_eq!(
            track,
            PendingTrack::Search {
                query: "never gonna give you up".to_string(),
                name: "never gonna give you up".to_string(),
            }
        );
        assert_eq!(track.name(), "never gonna give you up");
    }

    #[test]
    fn test_pending_url_is_known_by_its_url() {
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

        assert_eq!(PendingTrack::Url(url.to_string()).name(), url);
    }

    /// A YouTube URL is one track, and listing it does not run `yt-dlp`.
    #[tokio::test]
    async fn test_youtube_url_lists_as_one_pending_track() {
        let url = "https://www.youtube.com/watch?v=dQw4w9WgXcQ";

        let tracks = YoutubeApi.get_tracks(url).await.expect("is listed");

        assert_eq!(tracks, [PendingTrack::Url(url.to_string())]);
    }
}
