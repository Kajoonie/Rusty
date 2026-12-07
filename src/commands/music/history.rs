//! Defines the `/history` command for viewing the songs that were requested in a guild.

use std::time::{Duration, Instant};

use poise::CreateReply;
use poise::serenity_prelude as serenity;
use serenity::{
    ComponentInteractionCollector, CreateActionRow, CreateButton, CreateEmbed, CreateEmbedFooter,
    CreateInteractionResponse, CreateInteractionResponseMessage,
};
use tracing::{debug, error, warn};

use super::*;
use crate::commands::music::utils::{self, embedded_messages, music_manager::MusicError};
use crate::utils::database::{self, SongHistoryEntry};

/// Whether the history is shown only to the user who asked for it.
/// Set to `false` to post it in the channel for everyone instead.
const HISTORY_REPLY_EPHEMERAL: bool = true;
/// How many songs are shown on one page. The `page` option's description and the README
/// mention this number too.
const HISTORY_PAGE_SIZE: usize = 10;
/// How long the page buttons keep working after the command was run. Kept below the
/// 15 minutes Discord allows for editing a reply, so the buttons can be removed afterwards.
const HISTORY_BUTTON_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// Titles longer than this many characters are shortened, so a page always fits in one embed.
const HISTORY_TITLE_MAX_CHARS: usize = 100;

/// Shows the songs requested in this server, newest first.
///
/// Songs are recorded when they are added to the queue, whether or not they end up
/// being played, and the newest [`database::SONG_HISTORY_LIMIT`] are kept per guild,
/// across restarts. Ten songs are shown per page; the buttons under the reply move
/// between pages, and `page` picks the page to open.
#[poise::command(slash_command, guild_only, category = "Music")]
pub async fn history(
    ctx: Context<'_>,
    #[description = "Page to open (10 songs per page, newest first)"]
    #[min = 1]
    page: Option<usize>,
) -> CommandResult {
    // Ensure the command is used within a guild.
    let guild_id = ctx.guild_id().ok_or(MusicError::NotInGuild)?;

    // rusqlite is synchronous, so read the history off the async worker threads.
    let entries = tokio::task::spawn_blocking(move || database::get_song_history(guild_id))
        .await
        .map_err(|e| e.to_string())
        .and_then(|result| result.map_err(|e| e.to_string()));

    let entries = match entries {
        Ok(entries) => entries,
        Err(e) => {
            error!("Failed to read song history for guild {}: {}", guild_id, e);
            ctx.send(embedded_messages::generic_error(
                "Could not load the song history.",
            ))
            .await?;
            return Ok(());
        }
    };

    if entries.is_empty() {
        ctx.send(
            CreateReply::default()
                .content("No songs have been requested here yet. Request one with `/play`.")
                .ephemeral(HISTORY_REPLY_EPHEMERAL),
        )
        .await?;
        return Ok(());
    }

    let pages = page_count(entries.len());
    // `page` is 1-based; a page past the end opens the last one.
    let mut current = page.map_or(0, |page| page.saturating_sub(1)).min(pages - 1);

    // The button IDs start with this invocation's ID, so two open histories never mix.
    let ctx_id = ctx.id();
    let prev_button_id = format!("{ctx_id}prev");
    let next_button_id = format!("{ctx_id}next");
    let buttons = |current: usize| page_buttons(&prev_button_id, &next_button_id, current, pages);

    let mut reply = CreateReply::default()
        .embed(history_embed(&entries, current))
        .ephemeral(HISTORY_REPLY_EPHEMERAL);
    if pages > 1 {
        reply = reply.components(buttons(current));
    }
    let reply_handle = ctx.send(reply).await?;

    // Everything fits on one page: there are no buttons to wait for.
    if pages == 1 {
        return Ok(());
    }

    // Handle presses of the page buttons until they expire. The pages are built from the
    // entries read above, so positions do not shift if another song is requested meanwhile.
    let expires_at = Instant::now() + HISTORY_BUTTON_LIFETIME;
    while let Some(remaining) = expires_at.checked_duration_since(Instant::now()) {
        let Some(press) = ComponentInteractionCollector::new(ctx)
            .filter(move |press| press.data.custom_id.starts_with(&ctx_id.to_string()))
            .timeout(remaining)
            .await
        else {
            break;
        };

        if press.data.custom_id == next_button_id {
            current = (current + 1).min(pages - 1);
        } else if press.data.custom_id == prev_button_id {
            current = current.saturating_sub(1);
        } else {
            // Not one of this reply's buttons.
            continue;
        }

        // Show the new page in place. A failed update (e.g. Discord gave up on the press)
        // is not worth failing the command for; the next press tries again.
        if let Err(e) = press
            .create_response(
                ctx.serenity_context(),
                CreateInteractionResponse::UpdateMessage(
                    CreateInteractionResponseMessage::new()
                        .embed(history_embed(&entries, current))
                        .components(buttons(current)),
                ),
            )
            .await
        {
            warn!("Could not update the song history page: {}", e);
        }
    }

    // The buttons are no longer handled, so take them off the reply. This fails when the
    // user has already dismissed the reply, which is fine.
    if let Err(e) = reply_handle
        .edit(
            ctx,
            CreateReply::default()
                .embed(history_embed(&entries, current))
                .components(Vec::new()),
        )
        .await
    {
        debug!("Could not remove the song history buttons: {}", e);
    }

    Ok(())
}

/// Returns how many pages are needed to show `total` songs (at least one).
fn page_count(total: usize) -> usize {
    total.div_ceil(HISTORY_PAGE_SIZE).max(1)
}

/// Formats who requested a song: a mention when the user's ID is known, otherwise the
/// name that was stored (for example "Autoplay").
fn format_requester(entry: &SongHistoryEntry) -> String {
    utils::format_requester(entry.requester_id, entry.requester_name.as_deref())
        .unwrap_or_else(|| "unknown".to_string())
}

/// Formats one history line: position, title (a link when the URL is known), requester
/// and the time of the request as a relative timestamp, which Discord renders in the
/// viewer's own time, e.g.
/// `3. [Title](https://...) · <@123> · <t:1700000000:R>`.
fn format_history_line(position: usize, entry: &SongHistoryEntry) -> String {
    let mut title: String = entry.title.chars().take(HISTORY_TITLE_MAX_CHARS).collect();
    if entry.title.chars().count() > HISTORY_TITLE_MAX_CHARS {
        title.push('…');
    }
    let title = match &entry.url {
        Some(url) => format!("[{title}]({url})"),
        None => title,
    };

    format!(
        "{position}. {title} · {} · <t:{}:R>",
        format_requester(entry),
        entry.requested_at
    )
}

/// Builds the text of one page of the history.
///
/// * `entries` - the guild's whole history, newest first.
/// * `page` - the 0-based page to format.
fn format_history_page(entries: &[SongHistoryEntry], page: usize) -> String {
    entries
        .iter()
        .enumerate()
        .skip(page * HISTORY_PAGE_SIZE)
        .take(HISTORY_PAGE_SIZE)
        .map(|(index, entry)| format_history_line(index + 1, entry))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Builds the footer text, e.g. `Page 2 of 3 · 25 songs`.
fn format_history_footer(page: usize, total: usize) -> String {
    format!(
        "Page {} of {} · {} {}",
        page + 1,
        page_count(total),
        total,
        if total == 1 { "song" } else { "songs" }
    )
}

/// Builds the embed for one 0-based page of the history.
fn history_embed(entries: &[SongHistoryEntry], page: usize) -> CreateEmbed {
    CreateEmbed::new()
        .title("🕘 Song history")
        .description(format_history_page(entries, page))
        .footer(CreateEmbedFooter::new(format_history_footer(
            page,
            entries.len(),
        )))
        .color(0x00ff00) // Green color
}

/// Builds the previous/next buttons, disabling the one that has nowhere to go.
fn page_buttons(prev_id: &str, next_id: &str, page: usize, pages: usize) -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(prev_id).emoji('◀').disabled(page == 0),
        CreateButton::new(next_id)
            .emoji('▶')
            .disabled(page + 1 >= pages),
    ])]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test helper: a history entry requested by a known user.
    fn entry(title: &str) -> SongHistoryEntry {
        SongHistoryEntry {
            title: title.to_string(),
            url: Some(format!("https://youtu.be/{title}")),
            duration_secs: Some(180),
            requester_id: Some(42),
            requester_name: Some("someone".to_string()),
            requested_at: 1_700_000_000,
        }
    }

    /// Test helper: `count` entries titled `song1` (newest) to `song<count>` (oldest).
    fn entries(count: usize) -> Vec<SongHistoryEntry> {
        (1..=count).map(|i| entry(&format!("song{i}"))).collect()
    }

    #[test]
    fn test_page_count() {
        assert_eq!(page_count(0), 1);
        assert_eq!(page_count(1), 1);
        assert_eq!(page_count(10), 1);
        assert_eq!(page_count(11), 2);
        assert_eq!(page_count(100), 10);
    }

    #[test]
    fn test_format_history_line_with_user() {
        assert_eq!(
            format_history_line(3, &entry("abc")),
            "3. [abc](https://youtu.be/abc) · <@42> · <t:1700000000:R>"
        );
    }

    #[test]
    fn test_format_history_line_without_url_or_user_id() {
        let autoplay = SongHistoryEntry {
            url: None,
            requester_id: None,
            requester_name: Some("Autoplay".to_string()),
            ..entry("abc")
        };
        assert_eq!(
            format_history_line(1, &autoplay),
            "1. abc · Autoplay · <t:1700000000:R>"
        );

        let nobody = SongHistoryEntry {
            requester_name: None,
            ..autoplay
        };
        assert_eq!(
            format_history_line(1, &nobody),
            "1. abc · unknown · <t:1700000000:R>"
        );
    }

    #[test]
    fn test_format_history_line_shortens_long_titles() {
        let long = SongHistoryEntry {
            url: None,
            ..entry(&"é".repeat(HISTORY_TITLE_MAX_CHARS + 1))
        };
        let line = format_history_line(1, &long);
        let expected_title = format!("{}…", "é".repeat(HISTORY_TITLE_MAX_CHARS));
        assert!(line.starts_with(&format!("1. {expected_title} · ")));

        // A title of exactly the limit is left alone.
        let exact = SongHistoryEntry {
            url: None,
            ..entry(&"é".repeat(HISTORY_TITLE_MAX_CHARS))
        };
        assert!(!format_history_line(1, &exact).contains('…'));
    }

    #[test]
    fn test_format_history_page_splits_and_numbers_entries() {
        let entries = entries(25);

        let first = format_history_page(&entries, 0);
        let first_lines: Vec<&str> = first.lines().collect();
        assert_eq!(first_lines.len(), 10);
        assert!(first_lines[0].starts_with("1. [song1]("));
        assert!(first_lines[9].starts_with("10. [song10]("));

        let last = format_history_page(&entries, 2);
        let last_lines: Vec<&str> = last.lines().collect();
        assert_eq!(last_lines.len(), 5);
        assert!(last_lines[0].starts_with("21. [song21]("));
        assert!(last_lines[4].starts_with("25. [song25]("));

        // A page past the end is empty rather than a panic.
        assert_eq!(format_history_page(&entries, 3), "");
    }

    #[test]
    fn test_full_page_fits_in_an_embed_description() {
        // Discord rejects embed descriptions over 4096 characters.
        let worst_case: Vec<SongHistoryEntry> = (0..HISTORY_PAGE_SIZE)
            .map(|_| SongHistoryEntry {
                url: Some(format!(
                    "https://www.youtube.com/watch?v={}",
                    "x".repeat(200)
                )),
                requester_id: Some(u64::MAX),
                ..entry(&"w".repeat(500))
            })
            .collect();

        assert!(format_history_page(&worst_case, 0).chars().count() <= 4096);
    }

    #[test]
    fn test_format_history_footer() {
        assert_eq!(format_history_footer(0, 1), "Page 1 of 1 · 1 song");
        assert_eq!(format_history_footer(1, 25), "Page 2 of 3 · 25 songs");
        assert_eq!(format_history_footer(9, 100), "Page 10 of 10 · 100 songs");
    }
}
