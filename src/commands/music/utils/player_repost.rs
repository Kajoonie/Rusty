//! Keeps the Music Player message in view while chat scrolls past it.
//!
//! The player message is edited in place, so in a busy channel it scrolls out of view.
//! This module counts the messages posted below it and, once there are enough, lets the
//! player update loop post a fresh player message at the bottom of the channel and
//! delete the old one.
//!
//! Counting happens in the gateway `message` handler and only touches an in-memory map.
//! The move itself happens inside the existing 5-second update loop (see
//! `MusicManager::send_or_update_message`), so nothing moves once playback has ended.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, ChannelId, CreateMessage, GuildId, MessageFlags, MessageId,
};
use tracing::{info, warn};

use super::music_manager::MusicManager;

/// Environment variable holding the number of messages below the player message after
/// which it is reposted. `0` turns reposting off.
pub const REPOST_AFTER_ENV: &str = "MUSIC_PLAYER_REPOST_AFTER";

/// Number of messages used when [`REPOST_AFTER_ENV`] is missing or cannot be parsed.
pub const DEFAULT_REPOST_AFTER: u32 = 3;

/// Minimum time between two reposts of the player message in one guild.
pub const REPOST_COOLDOWN: Duration = Duration::from_secs(30);

/// The configured message limit, read from the environment on first use.
static REPOST_AFTER: LazyLock<u32> = LazyLock::new(|| {
    let raw = std::env::var_os(REPOST_AFTER_ENV).map(|value| value.to_string_lossy().into_owned());
    let limit = parse_repost_after(raw.as_deref());

    if limit == 0 {
        info!("Reposting of the music player message is disabled");
    } else {
        info!(
            "The music player message is reposted after {} messages below it",
            limit
        );
    }

    limit
});

/// Global, thread-safe bookkeeping of every guild's player message.
///
/// A standard (not Tokio) mutex: it is only ever held for a map lookup, never across an
/// `.await`.
static TRACKER: LazyLock<Mutex<RepostTracker>> =
    LazyLock::new(|| Mutex::new(RepostTracker::default()));

/// Locks the global tracker. A poisoned lock is used as is: the tracker holds plain
/// counters, which a panic elsewhere cannot leave half-updated.
fn tracker() -> MutexGuard<'static, RepostTracker> {
    TRACKER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Turns the raw value of [`REPOST_AFTER_ENV`] into the message limit.
///
/// A missing value gives [`DEFAULT_REPOST_AFTER`]. So does a value that is not an
/// unsigned integer, with a warning. `0` is a valid value and disables reposting.
fn parse_repost_after(raw: Option<&str>) -> u32 {
    let Some(raw) = raw else {
        return DEFAULT_REPOST_AFTER;
    };

    match raw.trim().parse::<u32>() {
        Ok(limit) => limit,
        Err(e) => {
            warn!(
                "Ignoring {}={:?} ({}); using the default of {}",
                REPOST_AFTER_ENV, raw, e, DEFAULT_REPOST_AFTER
            );
            DEFAULT_REPOST_AFTER
        }
    }
}

/// Decides whether the player message should be reposted now.
///
/// * `messages_below` - messages posted below the player message so far.
/// * `limit` - messages needed for a repost; `0` disables reposting.
/// * `since_last_attempt` - time since the guild's last repost attempt, `None` if there
///   has been none this session.
fn repost_due(messages_below: u32, limit: u32, since_last_attempt: Option<Duration>) -> bool {
    limit > 0
        && messages_below >= limit
        && since_last_attempt.is_none_or(|elapsed| elapsed >= REPOST_COOLDOWN)
}

/// What is tracked about one guild's player message.
#[derive(Debug, Clone, Copy)]
struct TrackedPlayer {
    /// Channel the player message is in.
    channel_id: ChannelId,
    /// The current player message.
    message_id: MessageId,
    /// Messages posted in that channel after the player message.
    messages_below: u32,
    /// When a repost was last attempted, if it has been this session.
    last_attempt: Option<Instant>,
}

/// Per-guild bookkeeping behind the repost decision. Holds no Discord handles, so it can
/// be tested on its own.
#[derive(Debug, Default)]
struct RepostTracker {
    /// Maps GuildId to what is known about its player message.
    guilds: HashMap<GuildId, TrackedPlayer>,
}

impl RepostTracker {
    /// Records that `message_id` is now the guild's player message and resets the count
    /// of messages below it. The cooldown carries over.
    fn player_message_stored(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        message_id: MessageId,
    ) {
        let last_attempt = self
            .guilds
            .get(&guild_id)
            .and_then(|player| player.last_attempt);

        self.guilds.insert(
            guild_id,
            TrackedPlayer {
                channel_id,
                message_id,
                messages_below: 0,
                last_attempt,
            },
        );
    }

    /// Counts a newly posted message if it landed below the guild's player message.
    ///
    /// Only messages in the player's channel with an id greater than the player
    /// message's are counted. Ids are time ordered, so this leaves out the player message
    /// itself and anything older. Together with the reset in
    /// [`Self::player_message_stored`] it also makes the order in which a new player
    /// message's gateway event and its stored id arrive irrelevant: the count ends at 0
    /// either way.
    fn record_message(&mut self, guild_id: GuildId, channel_id: ChannelId, message_id: MessageId) {
        if let Some(player) = self.guilds.get_mut(&guild_id)
            && player.channel_id == channel_id
            && message_id > player.message_id
        {
            player.messages_below = player.messages_below.saturating_add(1);
        }
    }

    /// Starts a repost if one is due and returns the id of the message to replace.
    ///
    /// Due means the guild's player message is in `channel_id`, at least `limit` messages
    /// were posted below it and the cooldown has passed (see [`repost_due`]). Starting
    /// the repost starts the cooldown, so a repost that then fails is not retried on
    /// every tick.
    fn begin_repost(
        &mut self,
        guild_id: GuildId,
        channel_id: ChannelId,
        limit: u32,
        now: Instant,
    ) -> Option<MessageId> {
        let player = self.guilds.get_mut(&guild_id)?;
        let since_last_attempt = player
            .last_attempt
            .map(|last| now.saturating_duration_since(last));

        if player.channel_id != channel_id
            || !repost_due(player.messages_below, limit, since_last_attempt)
        {
            return None;
        }

        player.last_attempt = Some(now);
        Some(player.message_id)
    }

    /// Forgets everything about a guild, cooldown included.
    fn clear(&mut self, guild_id: &GuildId) {
        self.guilds.remove(guild_id);
    }
}

/// Counts a message that was just posted in a guild channel.
///
/// Called for every guild message the bot sees, so it does nothing but a map lookup.
pub fn record_message(guild_id: GuildId, channel_id: ChannelId, message_id: MessageId) {
    if *REPOST_AFTER == 0 {
        return;
    }

    tracker().record_message(guild_id, channel_id, message_id);
}

/// Records that a new player message was sent and stored for a guild.
pub fn player_message_stored(guild_id: GuildId, channel_id: ChannelId, message_id: MessageId) {
    tracker().player_message_stored(guild_id, channel_id, message_id);
}

/// Removes all repost state for a guild.
pub fn clear(guild_id: &GuildId) {
    tracker().clear(guild_id);
}

/// Moves the player message to the bottom of the channel if enough messages have been
/// posted below it.
///
/// Sends `reply` as a new, silent player message, stores its id, then deletes the old
/// message. Returns the new message's id, or `None` if no repost was due or the new
/// message could not be sent. In both `None` cases the old message is still the player
/// message and the caller should edit it as usual.
pub async fn repost_if_due(
    http: &serenity::Http,
    guild_id: GuildId,
    channel_id: ChannelId,
    reply: &CreateReply,
) -> Option<MessageId> {
    // The lock is released at the end of this statement, before any request is made.
    let old_message_id =
        tracker().begin_repost(guild_id, channel_id, *REPOST_AFTER, Instant::now())?;

    // Same content as a regular player message, sent without a notification.
    let create_message = CreateMessage::new()
        .embeds(reply.embeds.clone())
        .components(reply.components.clone().unwrap_or_default())
        .flags(MessageFlags::SUPPRESS_NOTIFICATIONS);

    let new_message = match channel_id.send_message(http, create_message).await {
        Ok(message) => message,
        Err(e) => {
            warn!(
                "Failed to repost the player message for guild {}, keeping the old one: {}",
                guild_id, e
            );
            return None;
        }
    };

    // Store the new message before deleting the old one, so the stored id always points
    // at a message that exists.
    MusicManager::store_message_id(guild_id, new_message.id).await;
    player_message_stored(guild_id, channel_id, new_message.id);

    if let Err(e) = channel_id.delete_message(http, old_message_id).await {
        warn!(
            "Failed to delete the old player message {} in channel {}: {}",
            old_message_id, channel_id, e
        );
    }

    info!(
        "Reposted the player message for guild {} at the bottom of channel {}",
        guild_id, channel_id
    );

    Some(new_message.id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUILD: GuildId = GuildId::new(1);
    const OTHER_GUILD: GuildId = GuildId::new(2);
    const CHANNEL: ChannelId = ChannelId::new(10);
    const OTHER_CHANNEL: ChannelId = ChannelId::new(11);
    /// The player message. Higher ids are newer messages.
    const PLAYER: MessageId = MessageId::new(100);
    const LIMIT: u32 = 3;

    /// Test helper: a tracker whose guild has a player message with `count` messages
    /// posted below it.
    fn tracker_with_messages_below(count: u64) -> RepostTracker {
        let mut tracker = RepostTracker::default();
        tracker.player_message_stored(GUILD, CHANNEL, PLAYER);
        for offset in 1..=count {
            tracker.record_message(GUILD, CHANNEL, MessageId::new(PLAYER.get() + offset));
        }
        tracker
    }

    /// Test helper: the number of messages counted below a guild's player message.
    fn messages_below(tracker: &RepostTracker, guild_id: GuildId) -> Option<u32> {
        tracker
            .guilds
            .get(&guild_id)
            .map(|player| player.messages_below)
    }

    #[test]
    fn repost_is_due_once_the_limit_is_reached() {
        assert!(!repost_due(0, LIMIT, None));
        assert!(!repost_due(2, LIMIT, None));
        assert!(repost_due(3, LIMIT, None));
        assert!(repost_due(4, LIMIT, None));
    }

    #[test]
    fn a_limit_of_zero_disables_reposting() {
        assert!(!repost_due(0, 0, None));
        assert!(!repost_due(1_000, 0, None));
        assert!(!repost_due(u32::MAX, 0, Some(REPOST_COOLDOWN * 10)));
    }

    #[test]
    fn repost_waits_for_the_cooldown() {
        assert!(!repost_due(LIMIT, LIMIT, Some(Duration::ZERO)));
        assert!(!repost_due(LIMIT, LIMIT, Some(Duration::from_secs(29))));
        assert!(repost_due(LIMIT, LIMIT, Some(Duration::from_secs(30))));
        assert!(repost_due(LIMIT, LIMIT, Some(Duration::from_secs(31))));
    }

    #[test]
    fn the_cooldown_is_thirty_seconds_and_the_default_limit_three() {
        assert_eq!(REPOST_COOLDOWN, Duration::from_secs(30));
        assert_eq!(DEFAULT_REPOST_AFTER, 3);
    }

    #[test]
    fn tracker_reposts_only_when_enough_messages_are_below() {
        let now = Instant::now();

        let mut tracker = tracker_with_messages_below(2);
        assert_eq!(tracker.begin_repost(GUILD, CHANNEL, LIMIT, now), None);

        // The third message reaches the limit; the message to replace is the player.
        tracker.record_message(GUILD, CHANNEL, MessageId::new(103));
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, now),
            Some(PLAYER)
        );
    }

    #[test]
    fn tracker_never_reposts_when_the_limit_is_zero() {
        let mut tracker = tracker_with_messages_below(50);
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, 0, Instant::now()),
            None
        );
    }

    #[test]
    fn first_repost_of_a_session_is_not_held_back_by_the_cooldown() {
        // The player message was only just stored, and the limit is already reached.
        let mut tracker = tracker_with_messages_below(3);
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, Instant::now()),
            Some(PLAYER)
        );
    }

    #[test]
    fn cooldown_blocks_a_second_repost_and_allows_it_after_thirty_seconds() {
        let start = Instant::now();
        let mut tracker = tracker_with_messages_below(3);

        // First move: the new player message is stored, which resets the count.
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start),
            Some(PLAYER)
        );
        let reposted = MessageId::new(200);
        tracker.player_message_stored(GUILD, CHANNEL, reposted);

        // Chat pushes the new message up again straight away.
        for id in 201..=203 {
            tracker.record_message(GUILD, CHANNEL, MessageId::new(id));
        }

        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + Duration::from_secs(29)),
            None
        );
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + Duration::from_secs(30)),
            Some(reposted)
        );
    }

    #[test]
    fn failed_repost_keeps_the_count_and_is_retried_after_the_cooldown() {
        let start = Instant::now();
        let mut tracker = tracker_with_messages_below(3);

        // The attempt starts, but sending fails: no new message id is stored.
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start),
            Some(PLAYER)
        );
        assert_eq!(messages_below(&tracker, GUILD), Some(3));

        // Not retried on the next tick, but retried once the cooldown has passed.
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + Duration::from_secs(5)),
            None
        );
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + REPOST_COOLDOWN),
            Some(PLAYER)
        );
    }

    #[test]
    fn counter_resets_when_a_new_player_message_is_stored() {
        let mut tracker = tracker_with_messages_below(5);
        assert_eq!(messages_below(&tracker, GUILD), Some(5));

        tracker.player_message_stored(GUILD, CHANNEL, MessageId::new(200));

        assert_eq!(messages_below(&tracker, GUILD), Some(0));
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, Instant::now()),
            None
        );
    }

    #[test]
    fn new_player_message_is_never_counted_in_either_arrival_order() {
        let new_player = MessageId::new(200);

        // Its gateway event arrives before its id is stored: counted against the old
        // player message, then wiped by the reset.
        let mut tracker = tracker_with_messages_below(0);
        tracker.record_message(GUILD, CHANNEL, new_player);
        tracker.player_message_stored(GUILD, CHANNEL, new_player);
        assert_eq!(messages_below(&tracker, GUILD), Some(0));

        // Its gateway event arrives after its id is stored: not greater, not counted.
        let mut tracker = tracker_with_messages_below(0);
        tracker.player_message_stored(GUILD, CHANNEL, new_player);
        tracker.record_message(GUILD, CHANNEL, new_player);
        assert_eq!(messages_below(&tracker, GUILD), Some(0));
    }

    #[test]
    fn messages_in_another_channel_are_not_counted() {
        let mut tracker = tracker_with_messages_below(0);

        tracker.record_message(GUILD, OTHER_CHANNEL, MessageId::new(101));

        assert_eq!(messages_below(&tracker, GUILD), Some(0));
    }

    #[test]
    fn messages_not_newer_than_the_player_message_are_not_counted() {
        let mut tracker = tracker_with_messages_below(0);

        // The player message itself, and one posted before it.
        tracker.record_message(GUILD, CHANNEL, PLAYER);
        tracker.record_message(GUILD, CHANNEL, MessageId::new(99));

        assert_eq!(messages_below(&tracker, GUILD), Some(0));
    }

    #[test]
    fn messages_in_a_guild_without_a_player_message_are_not_counted() {
        let mut tracker = tracker_with_messages_below(0);

        tracker.record_message(OTHER_GUILD, CHANNEL, MessageId::new(101));

        // Nothing is created for the other guild, and the first guild is untouched.
        assert_eq!(messages_below(&tracker, OTHER_GUILD), None);
        assert_eq!(messages_below(&tracker, GUILD), Some(0));
        assert_eq!(
            tracker.begin_repost(OTHER_GUILD, CHANNEL, LIMIT, Instant::now()),
            None
        );
    }

    #[test]
    fn guilds_are_counted_separately() {
        let mut tracker = tracker_with_messages_below(3);
        tracker.player_message_stored(OTHER_GUILD, OTHER_CHANNEL, PLAYER);

        assert_eq!(messages_below(&tracker, GUILD), Some(3));
        assert_eq!(messages_below(&tracker, OTHER_GUILD), Some(0));
    }

    #[test]
    fn repost_is_not_started_from_another_channel() {
        // The update loop runs for a channel the player message is not in.
        let mut tracker = tracker_with_messages_below(3);
        assert_eq!(
            tracker.begin_repost(GUILD, OTHER_CHANNEL, LIMIT, Instant::now()),
            None
        );
    }

    #[test]
    fn clear_forgets_the_guild_and_its_cooldown() {
        let start = Instant::now();
        let mut tracker = tracker_with_messages_below(3);
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start),
            Some(PLAYER)
        );

        tracker.clear(&GUILD);

        // Nothing is tracked, so nothing is counted or reposted.
        tracker.record_message(GUILD, CHANNEL, MessageId::new(101));
        assert_eq!(messages_below(&tracker, GUILD), None);
        assert_eq!(tracker.begin_repost(GUILD, CHANNEL, LIMIT, start), None);

        // A new session starts without a cooldown.
        let mut tracker = tracker_with_messages_below(3);
        assert_eq!(
            tracker.begin_repost(GUILD, CHANNEL, LIMIT, start + Duration::from_secs(1)),
            Some(PLAYER)
        );
    }

    #[test]
    fn missing_variable_gives_the_default() {
        assert_eq!(parse_repost_after(None), DEFAULT_REPOST_AFTER);
    }

    #[test]
    fn valid_values_are_used() {
        assert_eq!(parse_repost_after(Some("1")), 1);
        assert_eq!(parse_repost_after(Some("10")), 10);
        assert_eq!(parse_repost_after(Some(" 5 ")), 5);
    }

    #[test]
    fn zero_is_kept_as_zero() {
        assert_eq!(parse_repost_after(Some("0")), 0);
    }

    #[test]
    fn garbage_gives_the_default() {
        for raw in ["", "abc", "-1", "3.5", "three", "99999999999"] {
            assert_eq!(
                parse_repost_after(Some(raw)),
                DEFAULT_REPOST_AFTER,
                "value {:?}",
                raw
            );
        }
    }
}
