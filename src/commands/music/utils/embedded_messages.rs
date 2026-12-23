//! Provides functions to generate standardized embeds and replies for music commands.
//! Includes the main player message, status updates, and error messages.

use ::serenity::all::GuildId;
use poise::{CreateReply, serenity_prelude as serenity};
use serenity::all::CreateEmbed;
use songbird::tracks::{PlayMode, TrackQueue};
use std::{sync::Arc, time::Duration};

use crate::commands::music::{
    audio_sources::track_metadata::TrackMetadata,
    utils::{button_controls, format_duration, format_requester, music_manager::MusicError},
};

use super::{
    button_controls::{ButtonData, RepeatState},
    music_manager::{MusicManager, TrackFailure},
};

/// The most characters Discord accepts in an embed description.
const EMBED_DESCRIPTION_MAX_CHARS: usize = 4096;
/// How many upcoming tracks the player message lists at most.
const UPCOMING_TRACKS_SHOWN: usize = 10;
/// Titles longer than this many characters are shortened in the player message, so that
/// the now-playing line and a full list of upcoming tracks fit in one embed description.
const PLAYER_TITLE_MAX_CHARS: usize = 100;
/// The same for a track that could not be played: shorter, to keep its line compact.
const FAILED_TITLE_MAX_CHARS: usize = 60;
/// Room kept free for the "... and N more" line under the upcoming tracks.
const MORE_TRACKS_LINE_MAX_CHARS: usize = 40;

/// Data required to construct the main music player message.
pub struct PlayerMessageData {
    /// The current track queue (optional).
    pub queue: Option<TrackQueue>,
    /// Whether the detailed queue view is currently enabled.
    pub show_queue: bool,
    /// The current repeat state.
    pub repeat_state: RepeatState,
    /// Tracks that could not be played a moment ago, oldest first.
    pub failures: Vec<TrackFailure>,
    /// How many tracks of a playlist are still to be looked up before they join the queue.
    pub pending_lookups: usize,
}

/// Generates a simple text-based progress bar string.
/// Example: `▬▬▬▬🔘▬▬▬▬▬▬▬`
fn format_progress_bar(position: Duration, total: Duration) -> String {
    const BAR_LENGTH: usize = 15;

    // Prevent division by zero if total duration is zero.
    if total.as_secs() == 0 {
        return format!("{}🔘{}", "", "▬".repeat(BAR_LENGTH)); // Return empty progress bar
    }

    // Ensure position wraps around for looped tracks.
    let wrapped_position = Duration::from_secs(position.as_secs() % total.as_secs());
    // Calculate the progress ratio.
    let progress = wrapped_position.as_secs_f64() / total.as_secs_f64();

    // Determine number of filled and empty segments.
    let filled = (progress * BAR_LENGTH as f64).round() as usize;
    let empty = BAR_LENGTH - filled;

    // Construct the bar string.
    format!("{}🔘{}", "▬".repeat(filled), "▬".repeat(empty))
}

/// Extracts common metadata fields (title, URL, formatted duration) from `TrackMetadata`.
fn parse_metadata(metadata: &TrackMetadata) -> (String, String, String) {
    let title = metadata.title.clone();
    let url = metadata.url.clone().unwrap_or_else(|| "#".to_string());
    // Format duration or use default text.
    let duration_str = metadata
        .duration
        .map(format_duration)
        .unwrap_or_else(|| "Unknown duration".to_string());

    (title, url, duration_str)
}

/// Shortens a title to `max_chars` characters, marking the cut with `…`.
fn shorten_title(title: &str, max_chars: usize) -> String {
    let mut short: String = title.chars().take(max_chars).collect();
    if title.chars().count() > max_chars {
        short.push('…');
    }
    short
}

/// Formats a track as a link for the player message: `[Title](url)`, with long titles
/// shortened and `#` as the target when the URL is unknown.
fn format_track_link(metadata: &TrackMetadata) -> String {
    format!(
        "[{}]({})",
        shorten_title(&metadata.title, PLAYER_TITLE_MAX_CHARS),
        metadata.url.as_deref().unwrap_or("#")
    )
}

/// Formats who requested a track as the end of a player message line: ` · <@id>` when
/// the user is known (shown by Discord as the member's name, without notifying them),
/// ` · Name` when only a name is (for example "Autoplay"), and nothing when neither is.
fn format_requester_suffix(metadata: &TrackMetadata) -> String {
    format_requester(
        metadata.requested_by_id.map(|id| id.get()),
        metadata.requested_by.as_deref(),
    )
    .map(|requester| format!(" · {requester}"))
    .unwrap_or_default()
}

/// Formats the first line of the player message: the current track and its requester,
/// e.g. `**Now Playing:** [Title](https://...) · <@123>`.
fn format_now_playing_line(metadata: &TrackMetadata) -> String {
    format!(
        "**Now Playing:** {}{}\n",
        format_track_link(metadata),
        format_requester_suffix(metadata)
    )
}

/// Formats one line of the upcoming tracks: position, linked title, duration when known
/// and requester, e.g. ``2. [Title](https://...) `3:45` · <@123>``.
fn format_queue_line(position: usize, metadata: &TrackMetadata) -> String {
    let duration = metadata
        .duration
        .map(|duration| format!(" `{}`", format_duration(duration)))
        .unwrap_or_default();

    format!(
        "{}. {}{}{}\n",
        position,
        format_track_link(metadata),
        duration,
        format_requester_suffix(metadata)
    )
}

/// Formats the tracks that could not be played, one line each under a blank line, e.g.
/// `⚠️ Couldn't play **Title**: YouTube refused the download.` Empty without failures.
///
/// The titles are made safe for Discord, so they cannot end the bold early.
fn format_failures(failures: &[TrackFailure]) -> String {
    if failures.is_empty() {
        return String::new();
    }

    let mut section = serenity::MessageBuilder::new();
    section.push("\n");
    for failure in failures {
        section
            .push("⚠️ Couldn't play ")
            .push_bold_safe(shorten_title(&failure.title, FAILED_TITLE_MAX_CHARS))
            .push_line(format!(": {}.", failure.reason));
    }
    section.build()
}

/// Formats the line that says a playlist is still being looked up, e.g.
/// `⏳ Looking up 63 more tracks…`. Empty when none is.
fn format_pending_lookups(pending: usize) -> String {
    match pending {
        0 => String::new(),
        1 => "⏳ Looking up 1 more track…\n".to_string(),
        _ => format!("⏳ Looking up {pending} more tracks…\n"),
    }
}

/// Formats the "Upcoming Tracks" section of the player message.
///
/// * `upcoming` - every track waiting in the queue (not the one playing), in order.
/// * `max_chars` - how much room is left in the embed description.
///
/// At most [`UPCOMING_TRACKS_SHOWN`] tracks are listed, and fewer if the next line would
/// not fit in `max_chars`; the tracks left out are counted in a closing "... and N more"
/// line. Returns an empty string when there is nothing to list or no room for a list.
fn format_upcoming_tracks(upcoming: &[Arc<TrackMetadata>], max_chars: usize) -> String {
    let mut section = String::from("\n**Upcoming Tracks:**\n");
    let mut used = section.chars().count();

    if upcoming.is_empty() || used + MORE_TRACKS_LINE_MAX_CHARS > max_chars {
        return String::new();
    }

    let mut shown = 0;
    for (index, metadata) in upcoming.iter().take(UPCOMING_TRACKS_SHOWN).enumerate() {
        let line = format_queue_line(index + 1, metadata);
        let line_chars = line.chars().count();
        if used + line_chars + MORE_TRACKS_LINE_MAX_CHARS > max_chars {
            break;
        }

        section.push_str(&line);
        used += line_chars;
        shown += 1;
    }

    // Indicate if there are more tracks beyond the ones listed.
    if upcoming.len() > shown {
        section.push_str(&format!("... and {} more\n", upcoming.len() - shown));
    }

    section
}

/// Asynchronously generates the main music player `CreateReply` (embed + components).
/// Fetches current state (queue, track info, repeat state, etc.) from `MusicManager`
/// and constructs the appropriate embed and buttons.
pub async fn music_player_message(guild_id: GuildId) -> Result<CreateReply, MusicError> {
    // Initialize the embed with a default color.
    let mut embed = CreateEmbed::new().color(0x00ff00); // Green color

    // Fetch necessary data from the MusicManager.
    let data = MusicManager::get_player_message_data(&guild_id).await;

    // Ensure the queue exists.
    let queue = data.queue.ok_or(MusicError::NoQueue)?;

    // Get the currently playing track handle (if any).
    let current_track_opt = queue.current();

    // Get queue display and content status.
    let show_queue = data.show_queue;
    let has_queue = !queue.is_empty();

    // Initialize state variables for button logic.
    let mut is_playing = false;
    let mut no_track = false;

    // Process if a track is currently loaded.
    if let Some(track_handle) = &current_track_opt {
        // Get metadata attached to the track handle.
        let metadata: Arc<TrackMetadata> = track_handle.data();

        // Get playback info (position, playing state).
        match track_handle.get_info().await {
            Ok(track_info) => {
                // Update playing state.
                is_playing = track_info.playing == PlayMode::Play;

                // Build the main embed content.
                embed = embed.title("🎵 Music Player");

                // Add thumbnail if available
                if let Some(thumbnail) = &metadata.thumbnail {
                    embed = embed.thumbnail(thumbnail);
                }

                // Start description with 'Now Playing' and who requested the track.
                let mut description = format_now_playing_line(&metadata);

                // Calculate and format progress bar and time.
                let duration = metadata.duration.unwrap_or(Duration::from_secs(0));
                let position = track_info.position;
                let progress = format_progress_bar(position, duration);

                // Position / Duration
                let wrapped_position = Duration::from_secs(position.as_secs() % duration.as_secs());
                let pos_str = format_duration(wrapped_position);
                let dur_str = format_duration(duration);
                // Add progress bar and time to description.
                description.push_str(&format!("{} `{}/{}`\n\n", progress, pos_str, dur_str));

                // Add queue summary if not empty.
                if !queue.is_empty() {
                    // Calculate remaining time in current track.
                    let remaining_in_current_track = duration.saturating_sub(position);

                    // Calculate total duration of the rest of the queue.
                    let queue_duration: Duration = queue
                        .current_queue()
                        .iter()
                        .skip(1) // Ignore head of queue, currently-playing song
                        .filter_map(|track| {
                            let metadata: Arc<TrackMetadata> = track.data();
                            metadata.duration
                        })
                        .sum();

                    // Format total remaining duration.
                    let total_duration_str =
                        format_duration(queue_duration + remaining_in_current_track);
                    // Add queue summary line.
                    description.push_str(&format!(
                        "**Queue:** {} tracks (`{}` remaining)\n",
                        queue.len() - 1, // Ignore head of queue, currently-playing song
                        total_duration_str
                    ));
                } else {
                    // Add empty queue message.
                    description.push_str("**Queue:** Empty\n");
                }

                // Say that more tracks are on their way while a playlist is looked up.
                description.push_str(&format_pending_lookups(data.pending_lookups));

                // Say which tracks could not be played. Before the upcoming tracks, which
                // get the room that is left.
                description.push_str(&format_failures(&data.failures));

                // Add detailed upcoming tracks if toggled and queue has items.
                if show_queue && queue.len() > 1 {
                    // Again, > 1 rather than !is_empty() to ignore head of queue
                    let upcoming: Vec<Arc<TrackMetadata>> = queue
                        .current_queue()
                        .iter()
                        .skip(1) // Ignore head of queue
                        .map(|track| track.data())
                        .collect();
                    // List the next tracks with their requesters, within what is left
                    // of the description.
                    let room =
                        EMBED_DESCRIPTION_MAX_CHARS.saturating_sub(description.chars().count());
                    description.push_str(&format_upcoming_tracks(&upcoming, room));
                }

                // Set the constructed description on the embed.
                embed = embed.description(description);
            }
            Err(songbird::error::ControlError::Finished) => {
                // Handle the case where the track just finished during the update.
                no_track = true;
            }
            Err(e) => {
                // Handle other track info errors.
                return Err(MusicError::AudioSourceError(e.to_string()));
            }
        }
    } else {
        // No track handle exists.
        no_track = true;
    }

    if no_track {
        // Set description for when nothing is playing. A track that could not be played
        // may be why, and tracks of a playlist may still be on their way.
        embed = embed.description(format!(
            "**🔇 Nothing playing or queued.**\n{}{}",
            format_pending_lookups(data.pending_lookups),
            format_failures(&data.failures)
        ));
    }

    // Get the current repeat state.
    let repeat_state = data.repeat_state;

    // Prepare data for button state generation.
    let button_data = ButtonData {
        is_playing,
        has_queue,
        show_queue,
        no_track,
        repeat_state,
    };

    // Build the final reply with the embed and stateful buttons.
    let reply = CreateReply::default()
        .embed(embed)
        .components(button_controls::stateful_interaction_buttons(button_data));

    Ok(reply)
}

// --- Simple Ephemeral Messages ---

/// Creates an ephemeral reply indicating the autoplay status.
pub fn autoplay_status(enabled: bool) -> CreateReply {
    CreateReply::default()
        .embed(
            CreateEmbed::new()
                .title(if enabled {
                    "🔄 Autoplay Enabled"
                } else {
                    "⏹️ Autoplay Disabled"
                })
                .description(if enabled {
                    "I will automatically play related songs when the queue is empty"
                } else {
                    "I will stop playing when the queue is empty"
                })
                .color(if enabled { 0x00ff00 } else { 0xff0000 }), // Green/Red
        )
        .ephemeral(true)
}

/// Creates a generic ephemeral success reply.
pub fn generic_success(title: &str, description: &str) -> CreateReply {
    CreateReply::default()
        .embed(
            CreateEmbed::new()
                .title(title)
                .description(description)
                .color(0x00ff00), // Green color
        )
        .ephemeral(true)
}

/// Creates a generic ephemeral error reply.
pub fn generic_error(description: &str) -> CreateReply {
    CreateReply::default()
        .embed(
            CreateEmbed::new()
                .title("❌ Error")
                .description(description)
                .color(0xff0000), // Red color
        )
        .ephemeral(true)
}

/// Creates an ephemeral error reply indicating the queue is empty.
pub fn queue_is_empty() -> CreateReply {
    CreateReply::default().embed(
        CreateEmbed::new()
            .title("❌ Error")
            .description("The queue is empty")
            .color(0xff0000),
    )
}

/// Creates an ephemeral error reply indicating an invalid queue position was provided.
pub fn invalid_queue_position(queue_length: usize) -> CreateReply {
    CreateReply::default().embed(
        CreateEmbed::new()
            .title("❌ Error")
            .description(format!(
                "Invalid position. The queue has {} tracks",
                queue_length - 1
            ))
            .color(0xff0000),
    )
}

/// Creates an ephemeral reply confirming a track was removed from the queue.
pub fn track_removed(metadata: &TrackMetadata, position: usize) -> CreateReply {
    // Extract metadata for the message.
    let (title, url, _) = parse_metadata(metadata);

    CreateReply::default().embed(
        CreateEmbed::new()
            .title("🗑️ Track Removed")
            .description(format!(
                "Removed [{}]({}) from position #{}",
                title, url, position
            ))
            .color(0x00ff00),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use poise::serenity_prelude::UserId;

    /// Test helper: a track requested by a known user.
    fn track(title: &str) -> TrackMetadata {
        TrackMetadata {
            title: title.to_string(),
            url: Some(format!("https://youtu.be/{title}")),
            duration: Some(Duration::from_secs(225)),
            thumbnail: None,
            requested_by: Some("alice".to_string()),
            requested_by_id: Some(UserId::new(42)),
        }
    }

    #[test]
    fn test_format_pending_lookups_counts_the_tracks_on_their_way() {
        assert_eq!(format_pending_lookups(0), "");
        assert_eq!(format_pending_lookups(1), "⏳ Looking up 1 more track…\n");
        assert_eq!(
            format_pending_lookups(63),
            "⏳ Looking up 63 more tracks…\n"
        );
    }

    /// Test helper: the same track as queued by autoplay, which has a name but no user.
    fn autoplay_track(title: &str) -> TrackMetadata {
        TrackMetadata {
            requested_by: Some("Autoplay".to_string()),
            requested_by_id: None,
            ..track(title)
        }
    }

    /// Test helper: `count` queued tracks titled `song1` to `song<count>`.
    fn upcoming(count: usize) -> Vec<Arc<TrackMetadata>> {
        (1..=count)
            .map(|i| Arc::new(track(&format!("song{i}"))))
            .collect()
    }

    /// Test helper: the longest line a queued YouTube track can realistically produce.
    fn worst_case_track() -> TrackMetadata {
        TrackMetadata {
            title: "w".repeat(500),
            url: Some(format!(
                "https://www.youtube.com/watch?v={}",
                "x".repeat(11)
            )),
            duration: Some(Duration::from_secs(359_999)),
            thumbnail: None,
            requested_by: Some("n".repeat(32)),
            requested_by_id: Some(UserId::new(u64::MAX)),
        }
    }

    #[test]
    fn test_format_queue_line_mentions_the_requester() {
        assert_eq!(
            format_queue_line(3, &track("abc")),
            "3. [abc](https://youtu.be/abc) `3:45` · <@42>\n"
        );
    }

    #[test]
    fn test_format_queue_line_without_requester_id_shows_the_name() {
        assert_eq!(
            format_queue_line(1, &autoplay_track("abc")),
            "1. [abc](https://youtu.be/abc) `3:45` · Autoplay\n"
        );
    }

    #[test]
    fn test_format_queue_line_without_requester_duration_or_url() {
        let bare = TrackMetadata {
            title: "abc".to_string(),
            ..Default::default()
        };

        assert_eq!(format_queue_line(1, &bare), "1. [abc](#)\n");
    }

    #[test]
    fn test_format_queue_line_shortens_long_titles() {
        let long = track(&"é".repeat(PLAYER_TITLE_MAX_CHARS + 1));
        let expected_title = format!("[{}…](", "é".repeat(PLAYER_TITLE_MAX_CHARS));
        assert!(format_queue_line(1, &long).contains(&expected_title));

        let exact = track(&"é".repeat(PLAYER_TITLE_MAX_CHARS));
        assert!(!format_queue_line(1, &exact).contains('…'));
    }

    #[test]
    fn test_format_now_playing_line_with_and_without_requester_id() {
        assert_eq!(
            format_now_playing_line(&track("abc")),
            "**Now Playing:** [abc](https://youtu.be/abc) · <@42>\n"
        );
        assert_eq!(
            format_now_playing_line(&autoplay_track("abc")),
            "**Now Playing:** [abc](https://youtu.be/abc) · Autoplay\n"
        );

        let nobody = TrackMetadata {
            requested_by: None,
            requested_by_id: None,
            ..track("abc")
        };
        assert_eq!(
            format_now_playing_line(&nobody),
            "**Now Playing:** [abc](https://youtu.be/abc)\n"
        );
    }

    /// Test helper: a track that YouTube refused just now.
    fn refused(title: &str) -> TrackFailure {
        TrackFailure {
            title: title.to_string(),
            reason: "YouTube refused the download",
            failed_at: std::time::Instant::now(),
        }
    }

    #[test]
    fn test_format_failures_gives_each_its_own_line() {
        assert_eq!(format_failures(&[]), "");
        assert_eq!(
            format_failures(&[refused("one"), refused("two")]),
            "\n⚠️ Couldn't play **one**: YouTube refused the download.\n\
             ⚠️ Couldn't play **two**: YouTube refused the download.\n"
        );
    }

    /// A title is free text from YouTube: it must not end the bold early or ping anyone,
    /// and a long one is cut.
    #[test]
    fn test_format_failures_escapes_and_shortens_titles() {
        let line = format_failures(&[refused("**LOUD** @everyone")]);
        assert!(!line.contains("@everyone"), "{line}");
        assert_eq!(line.matches("**").count(), 2, "{line}");

        let line = format_failures(&[refused(&"é".repeat(FAILED_TITLE_MAX_CHARS + 1))]);
        let expected_title = format!("**{}…**:", "é".repeat(FAILED_TITLE_MAX_CHARS));
        assert!(line.contains(&expected_title), "{line}");
    }

    #[test]
    fn test_format_upcoming_tracks_lists_every_track_of_a_short_queue() {
        let queue = vec![Arc::new(track("one")), Arc::new(autoplay_track("two"))];

        assert_eq!(
            format_upcoming_tracks(&queue, EMBED_DESCRIPTION_MAX_CHARS),
            "\n**Upcoming Tracks:**\n\
             1. [one](https://youtu.be/one) `3:45` · <@42>\n\
             2. [two](https://youtu.be/two) `3:45` · Autoplay\n"
        );
    }

    #[test]
    fn test_format_upcoming_tracks_counts_tracks_beyond_the_first_ten() {
        let exactly_ten = format_upcoming_tracks(&upcoming(10), EMBED_DESCRIPTION_MAX_CHARS);
        assert!(exactly_ten.contains("10. [song10]"));
        assert!(!exactly_ten.contains("more"));

        let section = format_upcoming_tracks(&upcoming(25), EMBED_DESCRIPTION_MAX_CHARS);
        assert!(section.contains("10. [song10]"));
        assert!(!section.contains("song11"));
        assert!(section.ends_with("... and 15 more\n"));
    }

    #[test]
    fn test_format_upcoming_tracks_for_an_empty_queue() {
        assert_eq!(format_upcoming_tracks(&[], EMBED_DESCRIPTION_MAX_CHARS), "");
    }

    /// With the requester on every line, the now-playing line, three failed tracks and ten
    /// of the longest lines a track can produce still fit in one embed description with
    /// room to spare.
    #[test]
    fn test_full_upcoming_list_fits_in_an_embed_description() {
        let now_playing = format_now_playing_line(&worst_case_track());
        // The progress bar and queue summary lines between the two are short; allow 200.
        let failures = format_failures(&vec![refused(&worst_case_track().title); 3]);
        let room = EMBED_DESCRIPTION_MAX_CHARS
            - now_playing.chars().count()
            - failures.chars().count()
            - 200;

        let worst_case: Vec<Arc<TrackMetadata>> =
            (0..50).map(|_| Arc::new(worst_case_track())).collect();
        let section = format_upcoming_tracks(&worst_case, room);

        assert!(section.chars().count() <= room);
        // Nothing had to be dropped to make it fit.
        assert!(section.contains("\n10. ["));
        assert!(section.ends_with("... and 40 more\n"));
    }

    /// If the lines were ever longer than expected, the list is cut short rather than
    /// sent to Discord over the limit.
    #[test]
    fn test_format_upcoming_tracks_never_exceeds_the_room_given() {
        let queue = upcoming(25);
        let full = format_upcoming_tracks(&queue, EMBED_DESCRIPTION_MAX_CHARS);

        for room in 0..=full.chars().count() + MORE_TRACKS_LINE_MAX_CHARS {
            let section = format_upcoming_tracks(&queue, room);
            assert!(section.chars().count() <= room, "over the limit at {room}");
        }

        // Room for the heading and three lines only: the other 22 tracks are counted.
        let three_lines: usize = (1..=3)
            .map(|i| format_queue_line(i, &queue[i - 1]).chars().count())
            .sum();
        let room =
            "\n**Upcoming Tracks:**\n".chars().count() + three_lines + MORE_TRACKS_LINE_MAX_CHARS;
        let section = format_upcoming_tracks(&queue, room);
        assert!(section.contains("3. [song3]"));
        assert!(!section.contains("song4"));
        assert!(section.ends_with("... and 22 more\n"));
    }
}
