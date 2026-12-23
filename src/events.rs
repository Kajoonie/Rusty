//! This module handles Discord gateway events: interactions and, for the music
//! feature, newly posted messages and voice state changes.

#[cfg(feature = "music")]
use serenity::all::ComponentInteraction;
use serenity::async_trait;
use serenity::model::application::Interaction;
#[cfg(feature = "music")]
use serenity::model::channel::Message;
#[cfg(feature = "music")]
use serenity::model::voice::VoiceState;
use serenity::prelude::*;
#[cfg(feature = "music")]
use tracing::error;

#[cfg(feature = "music")]
use crate::commands::music::utils::{auto_leave, component_handlers, player_repost};

/// The main event handler struct for the bot.
///
/// Implements the `serenity::prelude::EventHandler` trait to receive and process events.
pub struct Handler;

#[async_trait]
impl serenity::prelude::EventHandler for Handler {
    /// Called when a new interaction is created (e.g., slash command, button press).
    ///
    /// Currently, it only handles component interactions (like buttons) whose custom IDs
    /// start with "music_", delegating them to `music_component_interaction`.
    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        #[cfg(feature = "music")]
        if let Interaction::Component(mut component) = interaction {
            if component.data.custom_id.starts_with("music_") {
                music_component_interaction(&ctx, &mut component).await;
            }
        }

        // Without the music feature there are no components to handle.
        #[cfg(not(feature = "music"))]
        let _ = (ctx, interaction);
    }

    /// Called when a message is posted in a channel the bot can see.
    ///
    /// Counts guild messages posted below the music player message, so that the player
    /// update loop can move the player back to the bottom of the channel. This runs for
    /// every message, so it only does an in-memory lookup and makes no requests.
    #[cfg(feature = "music")]
    async fn message(&self, _ctx: Context, new_message: Message) {
        if let Some(guild_id) = new_message.guild_id {
            player_repost::record_message(guild_id, new_message.channel_id, new_message.id);
        }
    }

    /// Called when someone, the bot included, joins, leaves or moves between voice
    /// channels. The cache already has the new state.
    ///
    /// Lets the bot leave its voice channel once it is alone there.
    #[cfg(feature = "music")]
    async fn voice_state_update(&self, ctx: Context, _old: Option<VoiceState>, new: VoiceState) {
        if let Some(guild_id) = new.guild_id {
            auto_leave::voice_state_changed(&ctx, guild_id);
        }
    }
}

/// Handle component interactions for components with identities starting with "music_"
#[cfg(feature = "music")]
async fn music_component_interaction(ctx: &Context, component: &mut ComponentInteraction) {
    if let Err(e) = component_handlers::handle_interaction(ctx, component).await {
        error!("Error handling component interaction: {}", e);
    }
}
