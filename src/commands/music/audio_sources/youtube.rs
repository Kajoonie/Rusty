//! Implements the `AudioApi` trait for fetching metadata from YouTube.
//! Uses `yt-dlp` command-line tool for extracting information.
//! Also includes logic for finding related songs.

use super::related_songs::serp_api::{RealSerpApiSearcher, SerpApiFetcher};
use std::sync::Arc;

use crate::commands::music::{
    audio_sources::related_songs::{
        RelatedSongsFetcher, ytdl::YtDlpFetcher,
    },
    utils::music_manager::MusicError,
};
use regex::Regex;
use serenity::async_trait;
use tracing::info;

use std::process::{Output, Stdio};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::process::Command;
use url::Url;

use super::{AudioApi, AudioSourceResult, PendingTrack, TrackMetadata};

/// How long one `yt-dlp` metadata lookup may take. A lookup normally takes a few seconds.
const YTDLP_TIMEOUT: Duration = Duration::from_secs(30);

/// Regex to match and capture YouTube video URLs (various formats).
static YOUTUBE_REGEX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^((?:https?:)?//)?((?:www|m)\.)?((?:youtube\.com|youtu.be))(/(?:[\w\-]+\?v=|embed/|v/)?)([\w\-]+)(\S+)?$").unwrap()
});

/// The main struct implementing YouTube API logic (via `yt-dlp`).
#[derive(Default)]
pub struct YoutubeApi;


#[async_trait]
impl AudioApi for YoutubeApi {
    /// Implementation of `is_valid_url` for the `AudioApi` trait.
    /// Delegates to the `is_youtube_url` helper function.
    fn is_valid_url(&self, url: &str) -> bool {
        YoutubeApi::is_youtube_url(url)
    }

    /// Implementation of `get_tracks` for the `AudioApi` trait.
    ///
    /// A YouTube URL is one track: playlists specified in the URL are ignored (see
    /// [`YoutubeApi::from_url`]).
    async fn get_tracks(&self, url: &str) -> Result<Vec<PendingTrack>, MusicError> {
        Ok(vec![PendingTrack::Url(url.to_string())])
    }
}

impl YoutubeApi {
    /// Checks if the input string is a valid YouTube URL (watch page or youtu.be).
    pub fn is_youtube_url(query: &str) -> bool {
        // Try parsing the input as a URL.
        match Url::parse(query) {
            Ok(url) => {
                // Check if the host matches known YouTube domains.
                let is_youtube_host = url.host_str().is_some_and(|host| {
                    host == "www.youtube.com" || host == "youtube.com" || host == "m.youtube.com" || host == "music.youtube.com"
                });

                let is_youtu_be_host = url.host_str() == Some("youtu.be");

                // Check if it's a standard watch page, an embedded/legacy link, or a youtu.be link with an ID.
                (is_youtube_host && (url.path().starts_with("/watch") || url.path().starts_with("/v/") || url.path().starts_with("/embed/")))
                    || (is_youtu_be_host && url.path().len() > 1)
            }
            // If parsing fails, it's not a valid URL.
            Err(_) => false,
        }
    }

    /// Fetches metadata for a single YouTube video URL using `yt-dlp`.
    /// Note: This currently ignores playlists specified in the URL
    /// due to the `--no-playlist` flag passed to `yt-dlp`.
    pub async fn from_url(url: &str) -> Result<TrackMetadata, MusicError> {
        info!("Creating YouTube audio source for URL: {}", url);

        // Convert the yt-dlp output (JSON) into TrackMetadata.
        TrackMetadata::try_from(Self::ytdlp_metadata(url).await?)
    }

    /// Fetches metadata for the first YouTube search result for a given search term.
    /// Uses `yt-dlp` with the `ytsearch:` prefix.
    pub async fn from_search(search_term: &str) -> Result<TrackMetadata, MusicError> {
        info!("Creating audio source from search term: {}", search_term);
        // Format the search term for yt-dlp.
        let search_param = format!("ytsearch:{}", search_term);

        // Convert the yt-dlp output for the first search result to TrackMetadata.
        TrackMetadata::try_from(Self::ytdlp_metadata(&search_param).await?)
    }

    /// Runs `yt-dlp` to get the metadata of `target` (a URL or a `ytsearch:` term) as JSON.
    async fn ytdlp_metadata(target: &str) -> Result<Output, MusicError> {
        let mut yt_dlp = Command::new("yt-dlp");
        yt_dlp.args([
            "-j",            // Output as JSON
            "--no-playlist", // Don't process playlists
            "--",
            target,
        ]);

        Self::output_of(yt_dlp, YTDLP_TIMEOUT).await
    }

    /// Runs `command` and waits for its output for at most `limit`.
    ///
    /// The command is run through Tokio and awaited. `yt-dlp` takes seconds, and waiting
    /// for it on a runtime thread would keep everything else on that thread from
    /// running, the gateway heartbeat included. The process is killed if it takes
    /// longer than `limit`, or if the caller stops waiting for it.
    async fn output_of(mut command: Command, limit: Duration) -> Result<Output, MusicError> {
        let output = command.stdin(Stdio::null()).kill_on_drop(true).output();

        match tokio::time::timeout(limit, output).await {
            Ok(output) => output.map_err(|e| {
                MusicError::AudioSourceError(format!("Failed to get video metadata: {}", e))
            }),
            Err(_) => Err(MusicError::AudioSourceError(format!(
                "Failed to get video metadata: the lookup took longer than {} seconds",
                limit.as_secs()
            ))),
        }
    }

    /// Extracts the video ID from various YouTube URL formats using regex.
    fn extract_video_id(url: &str) -> AudioSourceResult<String> {
        // Try to match the URL against the regex.
        if let Some(captures) = YOUTUBE_REGEX.captures(url) {
            // Extract the 5th capture group (the video ID).
            if let Some(id) = captures.get(5).map(|m| m.as_str().to_string()) {
                Ok(id)
            } else {
                // Error if ID couldn't be extracted.
                Err(MusicError::AudioSourceError(
                    "Could not extract video ID".to_string(),
                ))
            }
        } else {
            // Error if the URL didn't match the regex.
            Err(MusicError::AudioSourceError(
                "Not a valid YouTube URL".to_string(),
            ))
        }
    }

    /// Fetches a list of related songs for a given YouTube video URL.
    ///
    /// Tries to use the SerpAPI first if the `SERP_API_KEY` environment variable is set.
    /// Falls back to using `yt-dlp` if SerpAPI is unavailable or returns no results.
    pub async fn get_related_songs(url: &str) -> AudioSourceResult<Vec<TrackMetadata>> {
        info!("Fetching related songs for URL: {}", url);

        // Extract the video ID required by the fetchers.
        let video_id = Self::extract_video_id(url)?;

        // Check if SerpAPI key is available.
        if let Ok(serp_api_key) = std::env::var("SERP_API_KEY") {
            // Create the SerpAPI fetcher.
            let real_searcher = Arc::new(RealSerpApiSearcher::new(serp_api_key));
          
            // Specify the generic type for SerpApiFetcher
            let serp_fetcher: SerpApiFetcher<RealSerpApiSearcher> = SerpApiFetcher::new(real_searcher);
            // Attempt to fetch related songs via SerpAPI.
            let related_songs = serp_fetcher.fetch_related_songs(&video_id).await?;

            // If SerpAPI returned results, use them.
            if !related_songs.is_empty() {
                return Ok(related_songs);
            }
        }

        // If SerpAPI failed or is unavailable, use the yt-dlp fetcher.
        let ytdlp_fetcher = YtDlpFetcher::new();
        ytdlp_fetcher.fetch_related_songs(&video_id).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_youtube_url_valid() {
        assert!(YoutubeApi::is_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("http://youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("https://youtu.be/dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("http://youtu.be/dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("https://m.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("https://music.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("https://www.youtube.com/embed/dQw4w9WgXcQ"));
        assert!(YoutubeApi::is_youtube_url("https://www.youtube.com/v/dQw4w9WgXcQ"));
    }

    #[test]
    fn test_is_youtube_url_invalid_domain() {
        assert!(!YoutubeApi::is_youtube_url("https://www.google.com/watch?v=dQw4w9WgXcQ"));
        assert!(!YoutubeApi::is_youtube_url("https://example.com/"));
        assert!(!YoutubeApi::is_youtube_url("https://vimeo.com/123456789"));
    }

    #[test]
    fn test_is_youtube_url_invalid_path() {
        assert!(!YoutubeApi::is_youtube_url("https://www.youtube.com/"));
        assert!(!YoutubeApi::is_youtube_url("https://www.youtube.com/channel/UC1234567890"));
        assert!(!YoutubeApi::is_youtube_url("https://www.youtube.com/playlist?list=PL1234567890"));
        assert!(!YoutubeApi::is_youtube_url("https://www.youtube.com/shorts/dQw4w9WgXcQ"));
        assert!(!YoutubeApi::is_youtube_url("https://youtu.be/"));
    }

    #[test]
    fn test_is_youtube_url_unparseable() {
        assert!(!YoutubeApi::is_youtube_url("not a url"));
        assert!(!YoutubeApi::is_youtube_url(""));
        assert!(!YoutubeApi::is_youtube_url("file:///C:/path/to/file.mp4"));
    }

    /// Tests that run a shell command in place of `yt-dlp`, exercising the real process
    /// handling without it.
    #[cfg(unix)]
    mod fake_ytdlp {
        use super::*;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Instant;

        /// A stand-in for `yt-dlp` that runs `script`.
        fn sh(script: &str) -> Command {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", script]);
            command
        }

        /// The runtime of this test has a single thread, like the bot on a single core:
        /// a lookup that blocked it would keep every other task from running, as it kept
        /// the gateway heartbeat from running. So another task has to get its turns
        /// while the lookup waits for its process.
        #[tokio::test]
        async fn test_waiting_for_a_lookup_leaves_the_runtime_free() {
            let turns = Arc::new(AtomicUsize::new(0));
            let other_task = tokio::spawn({
                let turns = turns.clone();
                async move {
                    loop {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        turns.fetch_add(1, Ordering::SeqCst);
                    }
                }
            });

            let output =
                YoutubeApi::output_of(sh("sleep 0.5; echo found"), Duration::from_secs(30))
                    .await
                    .expect("the command runs");
            other_task.abort();

            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "found");
            // About 50 turns fit in the half second; a blocked runtime gives none.
            assert!(
                turns.load(Ordering::SeqCst) >= 5,
                "the other task only got {} turns",
                turns.load(Ordering::SeqCst)
            );
        }

        #[tokio::test]
        async fn test_lookup_that_takes_too_long_is_given_up_on() {
            let started = Instant::now();

            let result =
                YoutubeApi::output_of(sh("exec sleep 30"), Duration::from_millis(200)).await;

            let error = result.expect_err("the lookup is given up on").to_string();
            assert!(error.contains("took longer than"), "{error}");
            assert!(started.elapsed() < Duration::from_secs(10));
        }

        #[tokio::test]
        async fn test_lookup_that_cannot_be_started_is_an_error() {
            let missing = Command::new("/nonexistent/yt-dlp");

            let result = YoutubeApi::output_of(missing, Duration::from_secs(30)).await;

            let error = result.expect_err("there is nothing to run").to_string();
            assert!(error.contains("Failed to get video metadata"), "{error}");
        }
    }
}
