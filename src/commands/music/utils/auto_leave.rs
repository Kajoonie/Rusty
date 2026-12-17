//! Makes the bot leave its voice channel once nobody is left to listen.
//!
//! Every voice state update of a guild re-evaluates whether the bot is alone. If it is,
//! a check is scheduled for [`LEAVE_DELAY`] later, and the bot leaves if it is still
//! alone then. It does not matter whether it joined for music or for text-to-speech.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use poise::serenity_prelude::{Cache, ChannelId, Context, GuildId, UserId};
use tracing::info;

use super::{component_handlers, music_manager::MusicManager};

/// How long the bot has to be alone before it leaves, so that someone who reconnects or
/// briefly switches channels does not end the session.
const LEAVE_DELAY: Duration = Duration::from_secs(30);

/// The scheduled checks of all guilds. Never held across an `.await`.
static PENDING: LazyLock<Mutex<PendingChecks>> =
    LazyLock::new(|| Mutex::new(PendingChecks::default()));

/// Locks the scheduled checks. A poisoned lock is used as is: it only guards a map.
fn pending() -> MutexGuard<'static, PendingChecks> {
    PENDING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Someone in a voice channel of the guild.
struct VoiceMember {
    user_id: UserId,
    channel_id: ChannelId,
    /// `None` if the cache does not know the member.
    is_bot: Option<bool>,
}

/// Returns the bot's voice channel if no person is in it. `None` if there is one, or if
/// the bot is not in a voice channel.
///
/// Other bots are not people. A member who may or may not be a bot counts as a person,
/// so that the bot never leaves a listener.
fn channel_if_alone(bot_id: UserId, members: &[VoiceMember]) -> Option<ChannelId> {
    let channel_id = members.iter().find(|m| m.user_id == bot_id)?.channel_id;
    let has_listener = members
        .iter()
        .any(|m| m.user_id != bot_id && m.channel_id == channel_id && m.is_bot != Some(true));

    (!has_listener).then_some(channel_id)
}

/// Applies [`channel_if_alone`] to what the cache currently knows about the guild.
fn cached_channel_if_alone(cache: &Cache, guild_id: GuildId) -> Option<ChannelId> {
    let bot_id = cache.current_user().id;
    let guild = cache.guild(guild_id)?;
    let members: Vec<_> = guild
        .voice_states
        .values()
        .filter_map(|state| {
            let member = guild.members.get(&state.user_id).or(state.member.as_ref());
            Some(VoiceMember {
                user_id: state.user_id,
                channel_id: state.channel_id?,
                is_bot: member.map(|member| member.user.bot),
            })
        })
        .collect();

    channel_if_alone(bot_id, &members)
}

/// Keeps track of the one check each guild can have scheduled.
#[derive(Default)]
struct PendingChecks {
    /// Maps GuildId to the channel the bot is alone in and the ID of the check.
    guilds: HashMap<GuildId, (ChannelId, u64)>,
    /// ID of the check scheduled last.
    last_id: u64,
}

impl PendingChecks {
    /// Takes in where the bot is alone now, if it is, and returns the ID of the check to
    /// schedule. `None` if none is needed or the one for this channel is still running.
    /// A check scheduled for anything else is outdated from here on.
    fn update(&mut self, guild_id: GuildId, alone_in: Option<ChannelId>) -> Option<u64> {
        let Some(channel_id) = alone_in else {
            self.guilds.remove(&guild_id);
            return None;
        };
        if matches!(self.guilds.get(&guild_id), Some((pending, _)) if *pending == channel_id) {
            return None;
        }

        self.last_id += 1;
        self.guilds.insert(guild_id, (channel_id, self.last_id));
        Some(self.last_id)
    }

    /// Ends the check `id` and returns whether the bot should leave: the check is not
    /// outdated and the bot is still alone in the same channel.
    fn finish(&mut self, guild_id: GuildId, id: u64, alone_in: Option<ChannelId>) -> bool {
        match self.guilds.get(&guild_id) {
            Some(&(channel_id, pending_id)) if pending_id == id => {
                self.guilds.remove(&guild_id);
                alone_in == Some(channel_id)
            }
            _ => false,
        }
    }
}

/// Schedules or cancels leaving after a voice state of the guild has changed.
pub fn voice_state_changed(ctx: &Context, guild_id: GuildId) {
    let check = {
        // Locked before the cache is read: updates are handled concurrently, and the
        // newest state has to win.
        let mut pending = pending();
        pending.update(guild_id, cached_channel_if_alone(&ctx.cache, guild_id))
    };

    if let Some(id) = check {
        let ctx = ctx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(LEAVE_DELAY).await;
            leave_if_still_alone(&ctx, guild_id, id).await;
        });
    }
}

/// Leaves the guild's voice channel, with the same clean-up as the eject button, if the
/// check `id` still holds.
async fn leave_if_still_alone(ctx: &Context, guild_id: GuildId, id: u64) {
    let call = MusicManager::get_call(ctx, guild_id).await;
    if let Ok(call) = &call {
        // The call is locked while a long playlist is queued, and leaving has to wait for
        // that. Wait before looking, as someone may come back in the meantime.
        drop(call.lock().await);
    }

    let alone = {
        let mut pending = pending();
        pending.finish(guild_id, id, cached_channel_if_alone(&ctx.cache, guild_id))
    };

    if alone && call.is_ok() {
        info!(
            "Leaving the voice channel in guild {}: nobody else is in it",
            guild_id
        );
        component_handlers::leave_and_clean_up(ctx, guild_id, None).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BOT: UserId = UserId::new(1);
    const GUILD: GuildId = GuildId::new(1);
    const CHANNEL: ChannelId = ChannelId::new(10);
    const OTHER_CHANNEL: ChannelId = ChannelId::new(20);

    /// The channel the bot is alone in, with the bot in `CHANNEL` next to `others`.
    fn alone_with(others: &[(ChannelId, Option<bool>)]) -> Option<ChannelId> {
        let mut members = vec![VoiceMember {
            user_id: BOT,
            channel_id: CHANNEL,
            is_bot: Some(true),
        }];
        members.extend(
            (2..)
                .zip(others)
                .map(|(id, &(channel_id, is_bot))| VoiceMember {
                    user_id: UserId::new(id),
                    channel_id,
                    is_bot,
                }),
        );

        channel_if_alone(BOT, &members)
    }

    #[test]
    fn test_alone_without_people_in_the_same_channel() {
        assert_eq!(alone_with(&[]), Some(CHANNEL));
        assert_eq!(alone_with(&[(CHANNEL, Some(true))]), Some(CHANNEL));
        assert_eq!(alone_with(&[(OTHER_CHANNEL, Some(false))]), Some(CHANNEL));
    }

    #[test]
    fn test_not_alone_with_a_person_or_an_unknown_member() {
        assert_eq!(
            alone_with(&[(CHANNEL, Some(true)), (CHANNEL, Some(false))]),
            None
        );
        assert_eq!(alone_with(&[(CHANNEL, None)]), None);
    }

    #[test]
    fn test_not_alone_when_not_in_voice() {
        let person = VoiceMember {
            user_id: UserId::new(2),
            channel_id: CHANNEL,
            is_bot: Some(false),
        };
        assert_eq!(channel_if_alone(BOT, &[person]), None);
        assert_eq!(channel_if_alone(BOT, &[]), None);
    }

    #[test]
    fn test_repeated_updates_schedule_one_check() {
        let mut pending = PendingChecks::default();
        let id = pending.update(GUILD, Some(CHANNEL)).unwrap();

        assert_eq!(pending.update(GUILD, Some(CHANNEL)), None);
        assert!(pending.finish(GUILD, id, Some(CHANNEL)));
        assert!(!pending.finish(GUILD, id, Some(CHANNEL)));
    }

    #[test]
    fn test_check_does_nothing_when_no_longer_alone() {
        let mut pending = PendingChecks::default();
        let id = pending.update(GUILD, Some(CHANNEL)).unwrap();

        assert!(!pending.finish(GUILD, id, None));
        // The next time the bot is alone a new check can be scheduled.
        assert!(pending.update(GUILD, Some(CHANNEL)).is_some());
    }

    #[test]
    fn test_outdated_check_does_nothing() {
        let mut pending = PendingChecks::default();
        let first = pending.update(GUILD, Some(CHANNEL)).unwrap();

        // Someone came back, or the session ended, and the bot is alone again later.
        pending.update(GUILD, None);
        let second = pending.update(GUILD, Some(CHANNEL)).unwrap();
        assert!(!pending.finish(GUILD, first, Some(CHANNEL)));

        // Being moved to another empty channel starts the wait again.
        let third = pending.update(GUILD, Some(OTHER_CHANNEL)).unwrap();
        assert!(!pending.finish(GUILD, second, Some(OTHER_CHANNEL)));
        assert!(pending.finish(GUILD, third, Some(OTHER_CHANNEL)));
    }
}
