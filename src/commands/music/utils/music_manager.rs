//! The core manager for music playback functionality.
//! Handles voice connections, queues, track metadata, state management (repeat, queue view),
//! message updates, and interaction with the Songbird library.
//! Provides a globally accessible, thread-safe instance.

use ::serenity::all::{CreateMessage, EditMessage, MessageId, User, UserId};
use poise::{CreateReply, serenity_prelude as serenity};
use rand::seq::SliceRandom;
use serenity::client::Context;
use serenity::model::id::{ChannelId, GuildId};
use serenity::prelude::Mutex as SerenityMutex;
use songbird::input::YoutubeDl;
use songbird::tracks::{Queued, Track, TrackHandle, TrackQueue};
use songbird::{Call, Songbird};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

use crate::Error;
use crate::commands::music::audio_sources::track_metadata::{Requester, TrackMetadata};
use crate::commands::music::audio_sources::{AUDIO_APIS, AudioSource, PendingTrack};
use crate::utils::database::{self, SongHistoryEntry};

use super::button_controls::RepeatState;
use super::embedded_messages::{self, PlayerMessageData};
use super::event_handlers::{Attempt, TrackFailureHandler};
use super::player_repost;

use crate::HTTP_CLIENT;
use tracing::{debug, error, info, warn};

/// Represents errors specific to music operations.
#[derive(Error, Debug)]
pub enum MusicError {
    /// Operation requires being in a guild context.
    #[error("Not in a guild")]
    NotInGuild,

    /// Failed to join the voice channel.
    #[error("Failed to join voice channel: {0}")]
    JoinError(String),

    /// Bot is not currently connected to a voice channel in the guild.
    #[error("Not connected to a voice channel")]
    NotConnected,

    /// Failed to retrieve the Songbird voice manager.
    #[error("Failed to get voice manager")]
    NoVoiceManager,

    /// The user invoking the command is not in a voice channel.
    #[error("User is not in a voice channel")]
    UserNotInVoiceChannel,

    /// Error related to fetching or processing audio source data.
    #[error("Audio source error: {0}")]
    AudioSourceError(String),

    /// Error communicating with an external API (e.g., Spotify, YouTube).
    #[error("External API error: {0}")]
    ExternalApiError(String),

    /// Missing or invalid configuration (e.g., API keys).
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// Expected a queue to exist, but none was found for the guild.
    #[error("No queue")]
    NoQueue,
}

/// A specialized `Result` type for music operations.
pub type MusicResult<T> = Result<T, MusicError>;

/// Where the retry of a failed track ended up in the queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RetryPlacement {
    /// It took the failed track's place at the front of the queue and was started.
    ReplacedCurrent,
    /// It took the failed track's place further back and plays when its turn comes.
    ReplacedQueued,
    /// The failed track had already left the queue, which was empty: it was started.
    StartedInEmptyQueue,
    /// The failed track had already left the queue: it plays after the current track.
    AfterCurrent,
    /// The queue was cleared before the retry was in place. It is not in the queue.
    Dropped,
}

/// What a `/play` request has put into the queue or on its way there.
#[derive(Debug, Clone, PartialEq)]
pub enum Requested {
    /// One track, which is in the queue.
    Track(TrackMetadata),
    /// A playlist or album of this many tracks. They are looked up one at a time, and
    /// each joins the queue once it is found.
    Playlist(usize),
}

/// What the player update task does in one cycle.
///
/// Decided before the player message is redrawn, not after: a track can end while
/// Discord is being asked to edit the message, and a task that only then found the
/// queue empty would stop with that track still shown as playing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UpdateCycle {
    /// Tracks are queued, or are still being looked up for the queue: redraw the
    /// message and run again after the pause.
    Continue,
    /// The queue is empty and nothing is on its way to it: redraw the message once
    /// more, which shows that nothing is playing, and stop.
    LastRedraw,
    /// The bot has left the voice channel, and its player message is deleted with
    /// that: stop without a redraw, which could at most post the message anew.
    Stop,
}

impl UpdateCycle {
    /// Decides the cycle from whether the queue of the guild's voice call is empty
    /// (`None` when the guild has no voice call) and whether tracks of a playlist are
    /// still being looked up for it.
    ///
    /// The queue can run empty while a playlist is looked up (its first tracks are
    /// skipped, or not found): the task then keeps running, as more tracks follow.
    fn decide(queue_is_empty: Option<bool>, loading: bool) -> Self {
        match queue_is_empty {
            None => Self::Stop,
            Some(true) if !loading => Self::LastRedraw,
            Some(_) => Self::Continue,
        }
    }

    /// Whether the player message is redrawn in this cycle.
    fn redraws(self) -> bool {
        self != Self::Stop
    }

    /// Whether the task runs another cycle after this one.
    fn continues(self) -> bool {
        self == Self::Continue
    }
}

/// How many failed tracks the player message shows at most.
const FAILURES_SHOWN: usize = 3;
/// How long a failed track is shown in the player message.
const FAILURE_SHOWN_FOR: Duration = Duration::from_secs(120);

/// Why a track is left out when its lookup on YouTube fails, as shown in the player
/// message.
const LOOKUP_FAILED: &str = "it couldn't be found on YouTube";

/// A track that could not be played, as shown in the player message.
#[derive(Debug, Clone)]
pub struct TrackFailure {
    /// The title of the track.
    pub title: String,
    /// Why it could not be played, in plain words.
    pub reason: &'static str,
    /// When it was given up on.
    pub failed_at: Instant,
}

/// A playlist whose tracks are still being looked up and queued, one at a time, by a
/// task of its own.
///
/// That task owns it. The manager only keeps a weak reference, so a playlist counts as
/// being looked up exactly as long as its task lives, however the task ends.
#[derive(Debug)]
pub struct PlaylistLoad {
    /// How many of its tracks have not been looked up yet.
    remaining: AtomicUsize,
    /// Set when the queue it goes into is cleared: none of its tracks may be queued
    /// from then on.
    cancelled: AtomicBool,
}

impl PlaylistLoad {
    /// Whether the queue was cleared since the playlist was requested.
    fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// How the tracks of a playlist are looked up and where the ones that are found go.
/// The tests have their own, which needs neither `yt-dlp` nor Discord.
trait PlaylistTarget {
    /// Looks a track up on YouTube.
    async fn look_up(&self, track: &PendingTrack) -> Result<TrackMetadata, MusicError>;

    /// Adds a track that was found to the end of the queue. `false` if the queue does
    /// not take the playlist's tracks any more: the track was not added.
    async fn queue(&mut self, metadata: TrackMetadata) -> bool;
}

/// The real [`PlaylistTarget`]: lookups with `yt-dlp`, and the music queue of a guild's
/// voice call.
struct CallQueue {
    /// The Serenity context, handed on to the tracks that are queued.
    ctx: Context,
    /// The Songbird instance, which knows the guild's current voice call.
    songbird: Arc<Songbird>,
    /// The voice call the playlist was requested for.
    call: Arc<SerenityMutex<Call>>,
    /// The ID of the guild.
    guild_id: GuildId,
    /// The playlist that is looked up.
    load: Arc<PlaylistLoad>,
    /// Who requested the playlist.
    requester: Requester,
    /// When the playlist was requested, for the song history.
    requested_at: i64,
}

impl PlaylistTarget for CallQueue {
    async fn look_up(&self, track: &PendingTrack) -> Result<TrackMetadata, MusicError> {
        track.look_up(&self.requester).await
    }

    async fn queue(&mut self, metadata: TrackMetadata) -> bool {
        let mut call = self.call.lock().await;

        // Looked at with the call locked: whoever clears the queue cancels the playlist
        // first and then waits for the call, so a track is either queued before the
        // clearing or not at all. The bot may also have left the voice channel since,
        // which leaves this call behind.
        let wanted = !self.load.is_cancelled()
            && self
                .songbird
                .get(self.guild_id)
                .is_some_and(|current| Arc::ptr_eq(&current, &self.call));
        if wanted {
            MusicManager::add_to_queue(
                &self.ctx,
                &mut call,
                self.guild_id,
                vec![metadata],
                self.requested_at,
            );
        }

        wanted
    }
}

/// Central struct managing the state of music playback across guilds.
#[derive(Default)]
pub struct MusicManager {
    /// Maps GuildId to the corresponding Songbird `TrackQueue`.
    queues: HashMap<GuildId, TrackQueue>,
    /// Maps GuildId to the `ChannelId` where the player message is located.
    channel_ids: HashMap<GuildId, ChannelId>,
    /// Maps GuildId to the `MessageId` of the active player message.
    message_ids: HashMap<GuildId, MessageId>,
    /// Maps GuildId to whether the detailed queue view is shown (true) or hidden (false).
    show_queue: HashMap<GuildId, bool>,
    /// Maps GuildId to the handle of the task responsible for periodically updating the player message.
    update_tasks: HashMap<GuildId, JoinHandle<()>>,
    /// Maps GuildId to the current repeat state (`Disabled` or `Track`).
    repeat_state: HashMap<GuildId, RepeatState>,
    /// Maps GuildId to its last failed tracks, oldest first, at most [`FAILURES_SHOWN`].
    failures: HashMap<GuildId, VecDeque<TrackFailure>>,
    /// Maps GuildId to the playlists whose tracks are still being looked up.
    loads: HashMap<GuildId, Vec<Weak<PlaylistLoad>>>,
}


/// Global, thread-safe instance of the `MusicManager`.
/// Lazily initialized and wrapped in `Arc<Mutex>` for safe concurrent access.
static MUSIC_MANAGER: LazyLock<Arc<Mutex<MusicManager>>> =
    LazyLock::new(|| Arc::new(Mutex::new(MusicManager::default())));

/// Provides read-only access to the global `MusicManager` within a closure.
pub async fn with_manager<F, R>(f: F) -> R
where
    F: FnOnce(&MusicManager) -> R,
{
    // Lock the mutex to get access.
    let manager = MUSIC_MANAGER.lock().await;
    // Execute the closure with the manager reference.
    f(&manager)
}

/// Provides mutable access to the global `MusicManager` within a closure.
pub async fn with_manager_mut<F, R>(f: F) -> R
where
    F: FnOnce(&mut MusicManager) -> R,
{
    // Lock the mutex to get mutable access.
    let mut manager = MUSIC_MANAGER.lock().await;
    // Execute the closure with the mutable manager reference.
    f(&mut manager)
}

impl MusicManager {
    /// Retrieves the global Songbird instance from the Serenity context's type map.
    pub async fn get_songbird(ctx: &Context) -> MusicResult<Arc<Songbird>> {
        songbird::get(ctx).await.ok_or(MusicError::NoVoiceManager)
    }

    /// Retrieves the Songbird `Call` handler for a specific guild, if one exists.
    /// Returns `MusicError::NotConnected` if the bot is not in a voice channel in that guild.
    pub async fn get_call(
        ctx: &Context,
        guild_id: GuildId,
    ) -> MusicResult<Arc<SerenityMutex<Call>>> {
        // Get the global Songbird instance.
        let songbird = Self::get_songbird(ctx).await?;
        // Get the call handler for the guild.
        songbird.get(guild_id).ok_or(MusicError::NotConnected)
    }

    /// Retrieves a clone of the `TrackQueue` for a given guild, if it exists in the manager.
    pub async fn get_queue(guild_id: &GuildId) -> Option<TrackQueue> {
        with_manager(|m| m.queues.get(guild_id).cloned()).await
    }

    /// Stores or updates the `TrackQueue` for a given guild in the manager.
    pub async fn store_queue(guild_id: GuildId, queue: TrackQueue) {
        with_manager_mut(|m| m.queues.insert(guild_id, queue)).await;
    }

    /// Retrieves the `MessageId` of the player message for a given guild, if stored.
    pub async fn get_message_id(guild_id: GuildId) -> Option<MessageId> {
        with_manager(|m| m.message_ids.get(&guild_id).copied()).await
    }

    /// Stores or updates the `MessageId` of the player message for a given guild.
    pub async fn store_message_id(guild_id: GuildId, message_id: MessageId) {
        with_manager_mut(|m| m.message_ids.insert(guild_id, message_id)).await;
    }

    /// Retrieves the `ChannelId` where the player message is located for a given guild, if stored.
    pub async fn get_channel_id(guild_id: GuildId) -> Option<ChannelId> {
        with_manager(|m| m.channel_ids.get(&guild_id).copied()).await
    }

    /// Stores or updates the `ChannelId` of the player message for a given guild.
    pub async fn store_channel_id(guild_id: GuildId, channel_id: ChannelId) {
        with_manager_mut(|m| m.channel_ids.insert(guild_id, channel_id)).await;
    }

    /// Stores the `JoinHandle` for the player message update task for a given guild.
    pub async fn store_update_task(guild_id: GuildId, task: JoinHandle<()>) {
        with_manager_mut(|m| m.update_tasks.insert(guild_id, task)).await;
    }

    /// Removes and returns the `JoinHandle` for the update task for a given guild, if it exists.
    pub async fn drop_update_task(guild_id: &GuildId) -> Option<JoinHandle<()>> {
        with_manager_mut(|m| m.update_tasks.remove(guild_id)).await
    }

    /// Retrieves the current `RepeatState` for a given guild, defaulting to `Disabled` if not set.
    pub async fn get_repeat_state(guild_id: GuildId) -> RepeatState {
        with_manager(|m| {
            m.repeat_state
                .get(&guild_id)
                .cloned()
                .unwrap_or(RepeatState::Disabled)
        })
        .await
    }

    /// Sets the `RepeatState` for a given guild.
    pub async fn set_repeat_state(guild_id: GuildId, state: RepeatState) {
        with_manager_mut(|m| m.repeat_state.insert(guild_id, state)).await;
    }

    /// Remembers a track that could not be played, for the player message to show. It is
    /// only stored: the next regular redraw picks it up.
    pub async fn record_failure(guild_id: GuildId, title: String, reason: &'static str) {
        let failure = TrackFailure {
            title,
            reason,
            failed_at: Instant::now(),
        };
        with_manager_mut(|m| {
            let failures = m.failures.entry(guild_id).or_default();
            failures.push_back(failure);
            if failures.len() > FAILURES_SHOWN {
                failures.pop_front();
            }
        })
        .await;
    }

    /// The failures of a guild that are still recent enough at `now` to be shown.
    fn recent_failures(&self, guild_id: &GuildId, now: Instant) -> Vec<TrackFailure> {
        self.failures
            .get(guild_id)
            .into_iter()
            .flatten()
            .filter(|failure| now.duration_since(failure.failed_at) < FAILURE_SHOWN_FOR)
            .cloned()
            .collect()
    }

    /// Registers a playlist of the guild of which `remaining` tracks are still to be
    /// looked up. The playlist is forgotten when the returned value is dropped.
    async fn begin_load(guild_id: GuildId, remaining: usize) -> Arc<PlaylistLoad> {
        let load = Arc::new(PlaylistLoad {
            remaining: AtomicUsize::new(remaining),
            cancelled: AtomicBool::new(false),
        });
        with_manager_mut(|m| {
            let loads = m.loads.entry(guild_id).or_default();
            // The playlists that are done are only cleared away here.
            loads.retain(|load| load.strong_count() > 0);
            loads.push(Arc::downgrade(&load));
        })
        .await;

        load
    }

    /// Stops the playlists of the guild that are still being looked up: none of their
    /// remaining tracks is queued. For when the guild's queue is cleared.
    ///
    /// A lookup that is running is not interrupted, but its track is dropped.
    pub async fn cancel_loads(guild_id: &GuildId) {
        with_manager_mut(|m| m.cancel_loads_of(guild_id)).await;
    }

    /// Marks the guild's playlists as cancelled and forgets them.
    fn cancel_loads_of(&mut self, guild_id: &GuildId) {
        let loads = self.loads.remove(guild_id).unwrap_or_default();
        for load in loads.iter().filter_map(Weak::upgrade) {
            load.cancelled.store(true, Ordering::SeqCst);
        }
    }

    /// How many tracks of the guild's playlists are still to be looked up.
    fn pending_lookups(&self, guild_id: &GuildId) -> usize {
        self.loads
            .get(guild_id)
            .into_iter()
            .flatten()
            .filter_map(Weak::upgrade)
            .map(|load| load.remaining.load(Ordering::SeqCst))
            .sum()
    }

    /// Removes all stored state (queue, message ID, channel ID, repeat state, failures,
    /// playlists being looked up) for a given guild.
    /// Typically called when the bot leaves a voice channel or stops playback.
    pub async fn drop_all(guild_id: &GuildId) {
        with_manager_mut(|m| {
            m.queues.remove(guild_id);
            m.message_ids.remove(guild_id);
            m.channel_ids.remove(guild_id);
            m.repeat_state.remove(guild_id);
            m.failures.remove(guild_id);
            m.cancel_loads_of(guild_id);
        })
        .await;
        // Also forget the count of messages below the player message and its cooldown.
        player_repost::clear(guild_id);
    }

    /// Convenience method to get the `TrackHandle` of the currently playing track for a guild.
    /// Returns `None` if no queue exists or if the queue is empty/stopped.
    pub async fn get_current_track(guild_id: &GuildId) -> Option<TrackHandle> {
        // Get the queue.
        let queue = Self::get_queue(guild_id).await?;
        // Get the current track from the queue.
        queue.current()
    }

    /// Sends a new player message and stores its ID and channel ID.
    async fn send_and_store_new_message(
        http: Arc<serenity::Http>,
        guild_id: GuildId,
        channel_id: ChannelId,
        reply: CreateReply,
    ) -> Result<MessageId, Error> {
        // Build the message content.
        let create_message = CreateMessage::new()
            .embeds(reply.embeds)
            .components(reply.components.unwrap_or_default());

        // Send the message.
        let message = channel_id.send_message(http, create_message).await?;

        // Store IDs in the manager.
        Self::store_channel_id(guild_id, channel_id).await;
        Self::store_message_id(guild_id, message.id).await;
        // Start counting the messages posted below the new player message from zero.
        player_repost::player_message_stored(guild_id, channel_id, message.id);

        Ok(message.id)
    }

    /// Fetches the necessary data required to build the player message embed.
    pub async fn get_player_message_data(guild_id: &GuildId) -> PlayerMessageData {
        // Access the manager to get queue, show_queue, repeat_state, failures and the
        // number of tracks still being looked up.
        let (queue, show_queue, repeat_state, failures, pending_lookups) = with_manager(|m| {
            (
                m.queues.get(guild_id).cloned(),
                m.show_queue.get(guild_id).copied().unwrap_or(true),
                m.repeat_state
                    .get(guild_id)
                    .copied()
                    .unwrap_or(RepeatState::Disabled),
                m.recent_failures(guild_id, Instant::now()),
                m.pending_lookups(guild_id),
            )
        })
        .await;

        // Construct the data struct.
        PlayerMessageData {
            queue,
            show_queue,
            repeat_state,
            failures,
            pending_lookups,
        }
    }

    /// Sends a new player message or updates an existing one.
    ///
    /// Checks if a message ID is stored for the guild. If yes, attempts to edit it.
    /// If editing fails (e.g., message deleted) or no ID is stored, sends a new message
    /// and stores the new ID.
    pub async fn send_or_update_message(
        http: Arc<serenity::Http>,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) -> Result<MessageId, Error> {
        // Flip the boolean value.
        // Generate the message content (embeds + components).
        let reply = embedded_messages::music_player_message(guild_id).await?;

        // If chat has pushed the player message up, post a fresh one at the bottom of the
        // channel instead of editing it. On `None` nothing was moved: edit as usual.
        if let Some(message_id) =
            player_repost::repost_if_due(&http, guild_id, channel_id, &reply).await
        {
            return Ok(message_id);
        }

        // Check if an existing message ID is stored.
        let message_id = match Self::get_message_id(guild_id).await {
            Some(message_id) => {
                // Attempt to edit the existing message.
                debug!("Found existing message ID, attempting to update.");
                let message = EditMessage::new()
                    .embeds(reply.embeds.clone())
                    .components(reply.components.clone().unwrap_or_default());

                let result = channel_id
                    .edit_message(http.clone(), message_id, message)
                    .await;

                // If editing failed, send a new message instead.
                if result.is_err() {
                    debug!("Failed to update existing message, sending new one.");
                    Self::send_and_store_new_message(http, guild_id, channel_id, reply).await?
                } else {
                    // Return the existing (successfully edited) message ID.
                    message_id
                }
            }
            None => {
                // No existing message ID, send a new one.
                debug!("No existing message ID, sending new one.");
                Self::send_and_store_new_message(http, guild_id, channel_id, reply).await?
            }
        };

        Ok(message_id)
    }

    /// Toggles the `show_queue` state for a given guild.
    pub async fn toggle_queue_view(guild_id: GuildId) {
        with_manager_mut(|m| {
        // Get mutable access to the show_queue map, insert default (true) if not present.
            let current_state = m.show_queue.entry(guild_id).or_insert(true);
            // Flip the boolean value.
            *current_state = !*current_state;
            info!(
                "Toggled queue view for guild {}: {}",
                guild_id, *current_state
            );
        })
        .await;
    }

    /// Shuffles the track queue for a given guild, keeping the currently playing track (if any) at the front.
    pub async fn shuffle_queue(guild_id: &GuildId) {
        with_manager_mut(|m| {
            if let Some(queue) = m.queues.get(guild_id) {
                if queue.len() <= 1 {
                    return;
                }

                let mut rng = rand::rng();

                queue.modify_queue(|q| {
                    // Keep the first track (currently playing)
                    let current = q.pop_front();

                    // Convert remaining queue to Vec for shuffling
                    let mut remaining: Vec<_> = q.drain(..).collect();
                    remaining.shuffle(&mut rng);

                    // Put back the current track
                    if let Some(current_track) = current {
                        q.push_back(current_track);
                    }

                    // Add shuffled tracks back
                    q.extend(remaining);
                });
            }
        })
        .await;
    }

    /// Spawns and manages a background task that periodically updates the player message.
    /// Stops any existing update task for the guild before starting a new one.
    /// The task runs every 5 seconds and stops automatically if the queue becomes empty
    /// (and no playlist is still being looked up for it) or the bot leaves the voice
    /// channel. Before it stops for an empty queue it redraws the message once more, so
    /// that the message shows nothing is playing.
    async fn start_update_task(
        ctx: &Context,
        http: Arc<serenity::Http>,
        guild_id: GuildId,
        channel_id: ChannelId,
    ) {
        Self::stop_update_task(guild_id).await;

        // Clone context for use in the async task.
        let ctx = Arc::new(ctx.clone());

        info!("Starting update task for guild {}", guild_id);

        // Spawn the asynchronous task.
        let task = tokio::spawn(async move {
            // Loop indefinitely until a break condition is met.
            loop {
                // Check if the task should continue running. This is decided before the
                // redraw and acted on after it: a queue found empty here is drawn as
                // "nothing playing" below, and a queue that empties during the redraw is
                // found empty, and drawn so, by the next cycle.
                //
                // Whether a playlist is still being looked up is asked first: it is done
                // once its last track is in the queue, so the queue looked at after a
                // "no" already has everything the playlist had to add.
                let loading = with_manager(|m| m.pending_lookups(&guild_id) > 0).await;
                let queue_is_empty = match Self::get_call(&ctx, guild_id).await {
                    // Continue if a call handler exists and its queue is not empty.
                    Ok(call_handler) => Some(call_handler.lock().await.queue().is_empty()),
                    // Stop if no call handler exists (bot left channel).
                    Err(_) => {
                        info!(
                            "Stopping update task for guild {} as no call is available.",
                            guild_id
                        );
                        None
                    }
                };
                let cycle = UpdateCycle::decide(queue_is_empty, loading);
                let should_continue = cycle.continues();

                debug!(
                    "Update task continue check for guild {}: {}",
                    guild_id, should_continue
                );

                if cycle.redraws() {
                    debug!("Attempting to send/update message for guild {}", guild_id);

                    // Create a new scope for the lock to ensure it's released after use
                    let message_result =
                        Self::send_or_update_message(http.clone(), guild_id, channel_id).await;

                    // Log success or warning on failure.
                    match message_result {
                        Ok(_) => {
                            info!("Successfully updated player message for guild {}", guild_id)
                        }
                        Err(e) => {
                            warn!(
                                "Error updating music player message for guild {}: {}",
                                guild_id, e
                            );
                        }
                    }
                }

                // If the loop should not continue, break out.
                if !should_continue {
                    info!(
                        "Stopping update task for guild {} as no track is playing.",
                        guild_id
                    );
                    break;
                }

                debug!("Update task sleeping for 5s for guild {}", guild_id);
                // Wait before the next update attempt.
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            }
            info!("Update task loop finished for guild {}", guild_id);
        });

        // Store the handle of the newly spawned task.
        Self::store_update_task(guild_id, task).await;
    }

    /// Stops the background player message update task for a guild, if it's running.
    async fn stop_update_task(guild_id: GuildId) {
        // Remove the task handle from the manager.
        if let Some(task) = Self::drop_update_task(&guild_id).await {
            info!("Aborting update task for guild {}", guild_id); // Changed log message slightly
            task.abort();
        } else {
            info!("No active update task found to stop for guild {}", guild_id); // Added log for case where no task exists
        }
    }

    /// Starts the player message update task again, in the channel of the guild's
    /// player message. For when the queue got a track again without a `/play`, after
    /// the update task may have stopped because the queue was empty. Does nothing if
    /// the guild has no player message.
    pub async fn resume_player_updates(ctx: &Context, guild_id: GuildId) {
        if let Some(channel_id) = Self::get_channel_id(guild_id).await {
            Self::start_update_task(ctx, ctx.http.clone(), guild_id, channel_id).await;
        }
    }

    /// Makes the bot leave the voice channel for a given guild.
    pub async fn leave_channel(ctx: &Context, guild_id: GuildId) -> MusicResult<()> {
        // Get the Songbird instance.
        let songbird = Self::get_songbird(ctx).await?;

        // Check if the bot is actually connected in this guild.
        if songbird.get(guild_id).is_none() {
            return Err(MusicError::NotConnected);
        }

        // Attempt to remove the call handler (leave the channel).
        songbird
            .remove(guild_id)
            .await
            .map_err(|_| MusicError::JoinError("Failed to leave voice channel".to_string()))?;

        Ok(())
    }

    /// Finds the voice channel ID that a given user is currently in within a specific guild.
    /// Uses the Serenity cache.
    /// Gets the `ChannelId` of the voice channel a user is currently in.
    /// Returns `UserNotInVoiceChannel` if the user is not in a voice channel in the specified guild.
    pub fn get_user_voice_channel(
        ctx: &Context,
        guild_id: GuildId,
        user_id: serenity::UserId,
    ) -> MusicResult<ChannelId> {
        // Get guild data from cache.
        let guild = ctx.cache.guild(guild_id).ok_or(MusicError::NotInGuild)?;

        // Get the user's voice state from the guild data.
        let voice_state = guild
            .voice_states
            .get(&user_id)
            .ok_or(MusicError::UserNotInVoiceChannel)?;

        // Extract the channel ID from the voice state.
        let channel_id = voice_state
            .channel_id
            .ok_or(MusicError::UserNotInVoiceChannel)?;

        Ok(channel_id)
    }

    /// High-level function to process a `/play` request.
    ///
    /// 1. Ensures the bot is joined to the user's voice channel.
    /// 2. Lists the tracks behind the user's input (URL or search query).
    /// 3. Looks the first track up on YouTube and adds it to the guild's queue and to its
    ///    song history, so playback starts.
    /// 4. Leaves the rest of a playlist to a task of its own, which looks the tracks up
    ///    one at a time and queues each as it is found (see [`Self::load_tracks`]).
    /// 5. Starts the player message update task.
    /// 6. Returns what was requested, for the reply.
    ///
    /// Nothing here waits for more than one lookup: a playlist of any length takes as
    /// long to answer as a single track.
    pub async fn process_play_request(
        ctx: &Context,
        guild_id: GuildId,
        channel_id: ChannelId,
        user: &User,
        input: String,
    ) -> Result<Requested, MusicError> {
        // Get songbird manager
        let manager = songbird::get(ctx)
            .await
            .expect("Songbird Voice client placed in scope at initialization.")
            .clone();

        Self::try_join_voice(ctx, &manager, guild_id, user.id).await?;

        let requester = Requester::from(user);
        let mut pending = VecDeque::from(Self::pending_tracks(&input).await?);
        let number_of_tracks = pending.len();
        let first = pending
            .pop_front()
            .ok_or_else(|| MusicError::AudioSourceError("Nothing to play was found".to_string()))?;
        // One request, one time, however long the lookups of a playlist take.
        let requested_at = chrono::Utc::now().timestamp();

        let first = match first.look_up(&requester).await {
            Ok(metadata) => Some(metadata),
            // The only track: the request has failed.
            Err(e) if pending.is_empty() => return Err(e),
            // One of several: it is left out, like any later track that is not found.
            Err(e) => {
                Self::lookup_failed(guild_id, &first, &e).await;
                None
            }
        };

        let call = manager.get(guild_id).ok_or(MusicError::NotConnected)?;
        let queue = {
            let mut handler = call.lock().await;
            if let Some(metadata) = first.clone() {
                Self::add_to_queue(ctx, &mut handler, guild_id, vec![metadata], requested_at);
            }
            handler.queue().clone()
        };
        Self::store_queue(guild_id, queue).await;

        if !pending.is_empty() {
            Self::load_in_background(
                ctx,
                manager,
                call,
                guild_id,
                pending,
                requester,
                requested_at,
            )
            .await;
        }

        Self::start_update_task(ctx, ctx.http.clone(), guild_id, channel_id).await;

        Ok(match first {
            Some(metadata) if number_of_tracks == 1 => Requested::Track(metadata),
            _ => Requested::Playlist(number_of_tracks),
        })
    }

    pub fn play_success_response(requested: Requested) -> CreateReply {
        let reply_content = match requested {
            Requested::Track(metadata) => format!("✅ Added to queue: {}", metadata.title),
            Requested::Playlist(number_of_tracks) => format!(
                "✅ Adding playlist with {} tracks: each joins the queue as it is found on YouTube",
                number_of_tracks
            ),
        };

        embedded_messages::generic_success("Music", &reply_content)
    }

    /// Starts the task that looks up the rest of a playlist (`pending`, in playlist
    /// order) and queues its tracks on `call`, the guild's voice call.
    ///
    /// The lookups take seconds each, so for a long playlist the task runs for minutes.
    /// It holds no lock while it waits for one, and locks the call only for the moment
    /// it takes to queue a track.
    async fn load_in_background(
        ctx: &Context,
        songbird: Arc<Songbird>,
        call: Arc<SerenityMutex<Call>>,
        guild_id: GuildId,
        pending: VecDeque<PendingTrack>,
        requester: Requester,
        requested_at: i64,
    ) {
        let load = Self::begin_load(guild_id, pending.len()).await;
        let mut target = CallQueue {
            ctx: ctx.clone(),
            songbird,
            call,
            guild_id,
            load: load.clone(),
            requester,
            requested_at,
        };

        tokio::spawn(async move {
            Self::load_tracks(&load, guild_id, pending, &mut target).await;
            info!(
                "The lookups of a playlist for guild {} have ended",
                guild_id
            );
        });
    }

    /// Looks up the tracks of a playlist one at a time, in order, and hands each one
    /// that is found to `target`, so the queue gets them in playlist order.
    ///
    /// * A track whose lookup fails is left out and shown in the player message as a
    ///   failed track; the tracks behind it are still looked up.
    /// * Once the playlist is cancelled (see [`Self::cancel_loads`]) nothing more is
    ///   looked up or queued, not even a track whose lookup was running at the time.
    ///   Neither is anything once `target` has refused a track.
    ///
    /// The lookups are not run side by side on purpose: each is a `yt-dlp` process that
    /// asks YouTube for a video, and a burst of them invites rate limiting.
    async fn load_tracks(
        load: &PlaylistLoad,
        guild_id: GuildId,
        pending: impl IntoIterator<Item = PendingTrack>,
        target: &mut impl PlaylistTarget,
    ) {
        for track in pending {
            if load.is_cancelled() {
                return;
            }

            let found = target.look_up(&track).await;
            // The lookup took seconds: the queue may have been cleared since.
            if load.is_cancelled() {
                return;
            }

            match found {
                Ok(metadata) => {
                    if !target.queue(metadata).await {
                        return;
                    }
                }
                Err(e) => Self::lookup_failed(guild_id, &track, &e).await,
            }

            // Counted as looked up only now, with the track in the queue or its failure
            // noted: the player update task relies on that order.
            load.remaining.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Leaves out a track of a playlist whose lookup on YouTube failed: logs why and
    /// leaves a note for the player message, as for a track that fails to play.
    async fn lookup_failed(guild_id: GuildId, track: &PendingTrack, error: &MusicError) {
        warn!(
            "Left out a playlist track in guild {}, its lookup failed: name={:?} error={:?}",
            guild_id,
            track.name(),
            error.to_string()
        );

        Self::record_failure(guild_id, track.name().to_string(), LOOKUP_FAILED).await;
    }

    /// Adds tracks of one request to the end of the guild's music queue, in order, and
    /// records them in the guild's song history as requested at `requested_at`.
    ///
    /// Each track's metadata is attached to it as its `user_data`. A track is recorded
    /// once it is in the queue, whether or not it is ever played; a track that cannot be
    /// queued (its metadata has no URL) is skipped and not recorded. A playlist comes
    /// through here one track at a time, in playlist order, so it appears in the history
    /// in queue order, all of it with the time of the request.
    ///
    /// Everything that goes into the music queue (`/play`, the search button, autoplay)
    /// comes through here, and nothing else writes to the history, so a track is recorded
    /// exactly once. Text-to-speech clips are played outside the queue and never get here.
    /// Neither does the retry of a failed track (see [`Self::queue_retry`]): its request
    /// is in the history already.
    ///
    /// Nothing here waits, so the lock on `call` is held only briefly. In particular
    /// the tracks are queued with their preload time given: `Call::enqueue` would run
    /// `yt-dlp` once per track to find it, with the call locked all the while.
    pub fn add_to_queue(
        ctx: &Context,
        call: &mut Call,
        guild_id: GuildId,
        tracks: Vec<TrackMetadata>,
        requested_at: i64,
    ) {
        let mut queued = Vec::with_capacity(tracks.len());

        for (metadata, mut track) in Self::queue_tracks(tracks) {
            // Songbird reports a track that fails to load or play only as an event.
            // The handler must be on the track before Songbird queues it.
            TrackFailureHandler::attach(
                &mut track,
                ctx,
                guild_id,
                metadata.clone(),
                Attempt::First,
            );
            call.enqueue_with_preload(track, Self::preload_time(metadata.duration));
            // In the queue now, so it belongs in the history.
            queued.push(metadata);
        }

        Self::record_requested(guild_id, Self::history_entries(&queued, requested_at));
    }

    /// Builds the Songbird tracks for a request, in order, each carrying its metadata as
    /// `user_data`. Metadata without a URL has nothing to play from: it is left out
    /// (with a warning), so it reaches neither the queue nor the history.
    fn queue_tracks(tracks: Vec<TrackMetadata>) -> Vec<(Arc<TrackMetadata>, Track)> {
        tracks
            .into_iter()
            .filter_map(|metadata| {
                let metadata = Arc::new(metadata);
                let Some(track) = Self::track_for(&metadata) else {
                    warn!("Track metadata is missing a URL: {}", metadata.title);
                    return None;
                };
                Some((metadata, track))
            })
            .collect()
    }

    /// Builds a new Songbird track that plays `metadata`'s URL and carries `metadata` as
    /// its `user_data`. `None` if the metadata has no URL.
    ///
    /// Songbird looks the URL up with `yt-dlp` when the track is made playable, so
    /// every track built here gets a stream URL of its own.
    pub(super) fn track_for(metadata: &Arc<TrackMetadata>) -> Option<Track> {
        let url = metadata.url.clone()?;
        let mut track = Track::from(YoutubeDl::new(HTTP_CLIENT.clone(), url));
        track.user_data = metadata.clone();
        Some(track)
    }

    /// The position in a track of the given length at which Songbird should start
    /// loading the track behind it: 5 seconds before the end, as Songbird itself
    /// chooses in `Call::enqueue`. `None` (no preloading) if the length is unknown.
    pub(super) fn preload_time(duration: Option<Duration>) -> Option<Duration> {
        duration.map(|duration| duration.saturating_sub(Duration::from_secs(5)))
    }

    /// Puts `retry`, a fresh copy of the track `failed`, into the queue in the place
    /// of `failed`, and says where it ended up.
    ///
    /// The retry is not recorded in the song history and must carry its failure
    /// handler already. Nothing here waits, so the lock on `call` is held only briefly.
    ///
    /// Songbird attaches the handlers that advance its queue only to a track that goes
    /// through `enqueue`, which also puts the track at the back. So the retry is queued
    /// that way first, with the preload time given as in [`Self::add_to_queue`], and is
    /// then moved into place.
    pub(super) fn queue_retry(
        call: &mut Call,
        failed: &TrackHandle,
        retry: Track,
        preload_time: Option<Duration>,
    ) -> RetryPlacement {
        let retry = call.enqueue_with_preload(retry, preload_time);

        call.queue()
            .modify_queue(|queue| Self::place_retry(queue, failed, &retry))
    }

    /// Moves `retry` from wherever it is in the queue to the place of `failed`.
    ///
    /// * `failed` is still in the queue (the normal case): the retry replaces it. A
    ///   failed track is finished, so Songbird's queue will neither start nor drop
    ///   whatever is in its place: a retry that lands at the front is started here.
    /// * `failed` is gone (Songbird's queue has moved on, or it was removed): the retry
    ///   goes directly behind the current track, which is not interrupted. In an empty
    ///   queue it is the current track; Songbird started it when it was queued.
    ///
    /// Called with the queue locked, so Songbird's queue cannot advance half-way.
    fn place_retry(
        queue: &mut VecDeque<Queued>,
        failed: &TrackHandle,
        retry: &TrackHandle,
    ) -> RetryPlacement {
        let position_of = |queue: &VecDeque<Queued>, track: &TrackHandle| {
            queue
                .iter()
                .position(|queued| queued.uuid() == track.uuid())
        };

        // Out first, so the positions below are those of the queue without the retry.
        let Some(retry) = position_of(queue, retry).and_then(|index| queue.remove(index)) else {
            return RetryPlacement::Dropped;
        };

        match position_of(queue, failed) {
            Some(index) => {
                // The failed track's handle is dead: there is nothing left to stop.
                queue[index] = retry;
                if index == 0 {
                    drop(queue[0].play());
                    RetryPlacement::ReplacedCurrent
                } else {
                    RetryPlacement::ReplacedQueued
                }
            }
            None if queue.is_empty() => {
                // Already started by Songbird if the queue was empty when it went in;
                // this covers a queue that only emptied since.
                drop(retry.play());
                queue.push_back(retry);
                RetryPlacement::StartedInEmptyQueue
            }
            None => {
                queue.insert(1, retry);
                RetryPlacement::AfterCurrent
            }
        }
    }

    /// Builds the history entries for tracks that were just added to the queue: one per
    /// track, in the order given, all with the same request time.
    fn history_entries(queued: &[Arc<TrackMetadata>], requested_at: i64) -> Vec<SongHistoryEntry> {
        queued
            .iter()
            .map(|metadata| SongHistoryEntry {
                title: metadata.title.clone(),
                url: metadata.url.clone(),
                duration_secs: metadata.duration.map(|duration| duration.as_secs()),
                requester_id: metadata.requested_by_id.map(|id| id.get()),
                requester_name: metadata.requested_by.clone(),
                requested_at,
            })
            .collect()
    }

    /// Writes the entries of one request to the guild's song history in the background.
    ///
    /// rusqlite is synchronous, so the write runs on Tokio's blocking pool and is not
    /// waited for: the request carries on at once. All entries go in one write, so they
    /// keep their order. A failure is logged and otherwise ignored, so the history can
    /// never get in the way of queueing or playback.
    fn record_requested(guild_id: GuildId, entries: Vec<SongHistoryEntry>) {
        if entries.is_empty() {
            return;
        }

        tokio::task::spawn_blocking(move || {
            match database::record_songs_requested(guild_id, &entries) {
                Ok(()) => debug!(
                    "Recorded {} requested song(s) in the song history of guild {}",
                    entries.len(),
                    guild_id
                ),
                Err(e) => warn!(
                    "Failed to record {} requested song(s) in the song history of guild {}: {}",
                    entries.len(),
                    guild_id,
                    e
                ),
            }
        });
    }

    /// Lists the tracks behind the user's input, without looking any of them up.
    ///
    /// If it's a URL, it iterates through `AUDIO_APIS` to find a handler.
    /// If it's not a URL, it is one track: the first result of a YouTube search.
    async fn pending_tracks(input: &str) -> Result<Vec<PendingTrack>, MusicError> {
        match input {
            url if AudioSource::is_url(url) => {
                for api_handler in AUDIO_APIS.iter() {
                    if api_handler.is_valid_url(url) {
                        return api_handler.get_tracks(url).await;
                    }
                }
                Err(MusicError::AudioSourceError(format!(
                    "Unable to resolve URL to valid provider: {}",
                    url
                )))
            }
            query => Ok(vec![PendingTrack::search(query)]),
        }
    }

    /// Gets the user's current voice channel and joins it using Songbird.
    async fn try_join_voice(
        ctx: &Context,
        manager: &Songbird,
        guild_id: GuildId,
        user_id: UserId,
    ) -> Result<(), MusicError> {
        // Get the user's voice channel ID
        let channel_id = match Self::get_user_voice_channel(ctx, guild_id, user_id) {
            Ok(id) => id,
            Err(_) => return Err(MusicError::UserNotInVoiceChannel),
        };

        // Join the voice channel if not already connected, or get the existing call
        if manager.get(guild_id).is_none() {
            // Not connected, attempt to join
            if let Err(err) = manager.join(guild_id, channel_id).await {
                error!(
                    "Failed to join voice channel {} for guild {}: {}",
                    channel_id, guild_id, err
                );
                return Err(MusicError::JoinError(err.to_string()));
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    

    // Helper to create a dummy GuildId for testing
    fn test_guild_id() -> GuildId {
        GuildId::new(1)
    }

    #[tokio::test]
    async fn test_toggle_queue_view() {
        let guild_id = test_guild_id();

        // Initial state should default to true (or whatever the default is, let's assume true)
        let initial_state =
            with_manager(|m| m.show_queue.get(&guild_id).copied().unwrap_or(true)).await;
        assert!(initial_state, "Initial state should be true");

        // Toggle 1: true -> false
        MusicManager::toggle_queue_view(guild_id).await;
        let state_after_toggle1 =
            with_manager(|m| m.show_queue.get(&guild_id).copied().unwrap()).await;
        assert!(
            !state_after_toggle1,
            "State after first toggle should be false"
        );

        // Toggle 2: false -> true
        MusicManager::toggle_queue_view(guild_id).await;
        let state_after_toggle2 =
            with_manager(|m| m.show_queue.get(&guild_id).copied().unwrap()).await;
        assert!(
            state_after_toggle2,
            "State after second toggle should be true"
        );

        // Clean up state for other tests if necessary (though LazyLock persists)
        with_manager_mut(|m| m.show_queue.remove(&guild_id)).await;
    }

    #[test]
    fn test_update_cycle_with_tracks_queued_redraws_and_continues() {
        for loading in [false, true] {
            let cycle = UpdateCycle::decide(Some(false), loading);

            assert!(cycle.redraws());
            assert!(cycle.continues());
        }
    }

    /// The last redraw is what replaces the finished track with "nothing playing".
    #[test]
    fn test_update_cycle_with_an_empty_queue_redraws_once_more_and_stops() {
        let cycle = UpdateCycle::decide(Some(true), false);

        assert!(cycle.redraws());
        assert!(!cycle.continues());
    }

    /// The queue can run empty before the rest of a playlist is looked up. The task
    /// must not stop then: nothing would start it again when the next track is queued.
    #[test]
    fn test_update_cycle_with_an_empty_queue_continues_while_a_playlist_is_looked_up() {
        let cycle = UpdateCycle::decide(Some(true), true);

        assert!(cycle.redraws());
        assert!(cycle.continues());
    }

    /// Without a voice call the player message is gone: a redraw would post a new one.
    #[test]
    fn test_update_cycle_without_a_call_stops_without_a_redraw() {
        for loading in [false, true] {
            let cycle = UpdateCycle::decide(None, loading);

            assert!(!cycle.redraws());
            assert!(!cycle.continues());
        }
    }

    #[tokio::test]
    async fn test_repeat_state() {
        let guild_id = test_guild_id();

        // Initial state should be Disabled
        let initial_state = MusicManager::get_repeat_state(guild_id).await;
        assert_eq!(initial_state, RepeatState::Disabled);

        // Set to Track
        MusicManager::set_repeat_state(guild_id, RepeatState::Track).await;
        let state_track = MusicManager::get_repeat_state(guild_id).await;
        assert_eq!(state_track, RepeatState::Track);

        // Set back to Disabled
        MusicManager::set_repeat_state(guild_id, RepeatState::Disabled).await;
        let state_disabled = MusicManager::get_repeat_state(guild_id).await;
        assert_eq!(state_disabled, RepeatState::Disabled);

        // Clean up
        with_manager_mut(|m| m.repeat_state.remove(&guild_id)).await;
    }

    /// Test helper: a track requested by a user.
    fn requested_track(title: &str) -> TrackMetadata {
        TrackMetadata {
            title: title.to_string(),
            url: Some(format!("https://www.youtube.com/watch?v={title}")),
            duration: Some(std::time::Duration::from_millis(215_900)),
            thumbnail: None,
            requested_by: Some("alice".to_string()),
            requested_by_id: Some(UserId::new(42)),
        }
    }

    /// Test helper: the title of the metadata a Songbird track carries.
    fn attached_title(track: &Track) -> String {
        track
            .user_data
            .clone()
            .downcast::<TrackMetadata>()
            .expect("the metadata is attached as user data")
            .title
            .clone()
    }

    #[test]
    fn test_queue_tracks_keeps_order_and_attaches_metadata() {
        let playlist = vec![
            requested_track("first"),
            requested_track("second"),
            requested_track("third"),
        ];

        let queued = MusicManager::queue_tracks(playlist.clone());

        assert_eq!(queued.len(), 3);
        for ((metadata, track), expected) in queued.iter().zip(&playlist) {
            assert_eq!(metadata.as_ref(), expected);
            assert_eq!(attached_title(track), expected.title);
        }
    }

    /// A track that cannot be queued (e.g. a playlist entry that was not found) produces
    /// no Songbird track and no history entry; the rest of the request is unaffected.
    #[test]
    fn test_unqueueable_track_is_neither_queued_nor_recorded() {
        let playlist = vec![
            requested_track("first"),
            TrackMetadata::default(),
            requested_track("third"),
        ];

        let (queued, tracks): (Vec<_>, Vec<_>) =
            MusicManager::queue_tracks(playlist).into_iter().unzip();

        let queued_titles: Vec<String> = tracks.iter().map(attached_title).collect();
        assert_eq!(queued_titles, ["first", "third"]);

        // The history gets exactly the tracks that were queued: one entry each, same order.
        let entries = MusicManager::history_entries(&queued, 1_700_000_000);
        let recorded_titles: Vec<&str> = entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(recorded_titles, queued_titles);
    }

    #[test]
    fn test_track_for_carries_the_same_metadata() {
        let metadata = Arc::new(requested_track("abc"));

        let track = MusicManager::track_for(&metadata).expect("the metadata has a URL");

        let attached = track
            .user_data
            .clone()
            .downcast::<TrackMetadata>()
            .expect("the metadata is attached as user data");
        assert!(Arc::ptr_eq(&attached, &metadata));
    }

    #[test]
    fn test_track_for_needs_a_url() {
        assert!(MusicManager::track_for(&Arc::new(TrackMetadata::default())).is_none());
    }

    #[test]
    fn test_preload_time_is_five_seconds_before_the_end() {
        let secs = std::time::Duration::from_secs;

        assert_eq!(MusicManager::preload_time(Some(secs(213))), Some(secs(208)));
        // Shorter than the lead time: the next track is loaded from the start.
        assert_eq!(MusicManager::preload_time(Some(secs(3))), Some(secs(0)));
        // Unknown length: no preloading, as in Songbird.
        assert_eq!(MusicManager::preload_time(None), None);
    }

    /// Test helper: a Songbird call that is not connected to anything, with its own
    /// scheduler so nothing outlives the test's runtime. Tracks queued on it never
    /// progress, but its queue is the real one.
    fn unconnected_call() -> Call {
        use songbird::driver::{Scheduler, SchedulerConfig};

        let config =
            songbird::Config::default().scheduler(Scheduler::new(SchedulerConfig::default()));
        Call::standalone_from_config(GuildId::new(1), UserId::new(2), config)
    }

    /// Test helper: a track for `title` that is not in any queue yet.
    fn track_titled(title: &str) -> Track {
        MusicManager::track_for(&Arc::new(requested_track(title))).expect("has a URL")
    }

    /// Test helper: queues a track the way Songbird does it, at the back.
    fn enqueue(call: &mut Call, title: &str) -> TrackHandle {
        call.enqueue_with_preload(track_titled(title), None)
    }

    /// Test helper: the titles in the call's queue, front first.
    fn queued_titles(call: &Call) -> Vec<String> {
        call.queue()
            .current_queue()
            .iter()
            .map(|track| track.data::<TrackMetadata>().title.clone())
            .collect()
    }

    #[tokio::test]
    async fn test_retry_takes_the_place_of_a_failed_current_track() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");
        enqueue(&mut call, "second");
        enqueue(&mut call, "third");

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::ReplacedCurrent);
        assert_eq!(queued_titles(&call), ["retry", "second", "third"]);
    }

    /// The failed track is replaced, never removed first: the queue is not empty at any
    /// point, so the player update task has no reason to stop.
    #[tokio::test]
    async fn test_retry_of_the_only_track_is_the_current_track() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::ReplacedCurrent);
        assert_eq!(queued_titles(&call), ["retry"]);
    }

    /// A track can fail while it is preloaded, behind the track that is still playing.
    #[tokio::test]
    async fn test_retry_takes_the_place_of_a_failed_upcoming_track() {
        let mut call = unconnected_call();
        enqueue(&mut call, "playing");
        let failed = enqueue(&mut call, "failed");
        enqueue(&mut call, "third");

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::ReplacedQueued);
        assert_eq!(queued_titles(&call), ["playing", "retry", "third"]);
    }

    /// If the queue has already moved on from the failed track, the retry does not
    /// interrupt the track that is playing now: it goes right behind it.
    #[tokio::test]
    async fn test_retry_goes_next_when_the_failed_track_has_left_the_queue() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");
        enqueue(&mut call, "playing");
        enqueue(&mut call, "third");
        drop(call.queue().dequeue(0));

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::AfterCurrent);
        assert_eq!(queued_titles(&call), ["playing", "retry", "third"]);
    }

    #[tokio::test]
    async fn test_retry_goes_last_behind_a_single_playing_track() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");
        enqueue(&mut call, "playing");
        drop(call.queue().dequeue(0));

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::AfterCurrent);
        assert_eq!(queued_titles(&call), ["playing", "retry"]);
    }

    #[tokio::test]
    async fn test_retry_starts_an_empty_queue() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");
        drop(call.queue().dequeue(0));

        let placement = MusicManager::queue_retry(&mut call, &failed, track_titled("retry"), None);

        assert_eq!(placement, RetryPlacement::StartedInEmptyQueue);
        assert_eq!(queued_titles(&call), ["retry"]);
    }

    /// The queue can be cleared (the eject button) between the retry being queued and
    /// it being moved into place. It is then gone, and the queue is left alone.
    #[tokio::test]
    async fn test_retry_that_was_removed_again_is_dropped() {
        let mut call = unconnected_call();
        let failed = enqueue(&mut call, "failed");
        enqueue(&mut call, "second");
        let retry = enqueue(&mut call, "retry");
        drop(call.queue().dequeue(2));

        let placement = call
            .queue()
            .modify_queue(|queue| MusicManager::place_retry(queue, &failed, &retry));

        assert_eq!(placement, RetryPlacement::Dropped);
        assert_eq!(queued_titles(&call), ["failed", "second"]);
    }

    /// Test helper: the description of the guild's player message.
    async fn player_description(guild_id: GuildId) -> String {
        let reply = embedded_messages::music_player_message(guild_id)
            .await
            .expect("the guild has a queue");
        let embed = serde_json::to_value(&reply.embeds[0]).expect("serializable");
        embed["description"].as_str().expect("is set").to_string()
    }

    /// The last track failed: the idle message says so, until the session ends.
    #[tokio::test]
    async fn test_idle_player_shows_the_last_failures_until_dropped() {
        let guild_id = GuildId::new(101);
        MusicManager::store_queue(guild_id, TrackQueue::default()).await;
        for title in ["first", "second", "third", "fourth"] {
            MusicManager::record_failure(guild_id, title.to_string(), "it failed to load").await;
        }

        assert_eq!(
            player_description(guild_id).await,
            "**🔇 Nothing playing or queued.**\n\n\
             ⚠️ Couldn't play **second**: it failed to load.\n\
             ⚠️ Couldn't play **third**: it failed to load.\n\
             ⚠️ Couldn't play **fourth**: it failed to load.\n"
        );

        MusicManager::drop_all(&guild_id).await;
        let data = MusicManager::get_player_message_data(&guild_id).await;
        assert!(data.failures.is_empty());
    }

    #[tokio::test]
    async fn test_failure_is_shown_for_two_minutes() {
        let guild_id = GuildId::new(103);
        MusicManager::record_failure(guild_id, "abc".to_string(), "it failed to load").await;

        let shown_after = async |secs| {
            with_manager(|m| {
                let now = m.failures[&guild_id][0].failed_at + Duration::from_secs(secs);
                m.recent_failures(&guild_id, now).len()
            })
            .await
        };
        assert_eq!(shown_after(0).await, 1);
        assert_eq!(shown_after(119).await, 1);
        assert_eq!(shown_after(120).await, 0);
        MusicManager::drop_all(&guild_id).await;
    }

    /// Test helper: a [`PlaylistTarget`] that finds tracks by their name alone and
    /// queues them on a voice call that is not connected to anything.
    struct TestTarget {
        guild_id: GuildId,
        call: Call,
        /// The names of the tracks whose lookup fails.
        not_found: Vec<&'static str>,
        /// The name of the track during whose lookup the guild's queue is cleared.
        cleared_during: Option<&'static str>,
        /// How many tracks the queue takes before it refuses the next one.
        takes: usize,
        /// What was looked up, in order: the track's name, and how many lookups the
        /// player message counted as outstanding at that time.
        looked_up: std::sync::Mutex<Vec<(String, usize)>>,
    }

    impl TestTarget {
        fn new(guild_id: GuildId) -> Self {
            Self {
                guild_id,
                call: unconnected_call(),
                not_found: Vec::new(),
                cleared_during: None,
                takes: usize::MAX,
                looked_up: std::sync::Mutex::new(Vec::new()),
            }
        }

        /// The names of the tracks that were looked up, in order.
        fn looked_up(&self) -> Vec<String> {
            let looked_up = self.looked_up.lock().unwrap();
            looked_up.iter().map(|(name, _)| name.clone()).collect()
        }
    }

    impl PlaylistTarget for TestTarget {
        async fn look_up(&self, track: &PendingTrack) -> Result<TrackMetadata, MusicError> {
            let name = track.name();
            let outstanding = with_manager(|m| m.pending_lookups(&self.guild_id)).await;
            self.looked_up
                .lock()
                .unwrap()
                .push((name.to_string(), outstanding));

            if self.cleared_during == Some(name) {
                MusicManager::cancel_loads(&self.guild_id).await;
            }

            if self.not_found.contains(&name) {
                Err(MusicError::AudioSourceError("no results".to_string()))
            } else {
                Ok(requested_track(name))
            }
        }

        async fn queue(&mut self, metadata: TrackMetadata) -> bool {
            if self.takes == 0 {
                return false;
            }
            self.takes -= 1;

            let track = MusicManager::track_for(&Arc::new(metadata)).expect("has a URL");
            self.call.enqueue_with_preload(track, None);
            true
        }
    }

    /// Test helper: a playlist of tracks that are searched for by these names.
    fn playlist(names: &[&str]) -> Vec<PendingTrack> {
        names
            .iter()
            .map(|name| PendingTrack::search(name))
            .collect()
    }

    /// Test helper: looks up `names` as a playlist of the target's guild.
    async fn load_playlist(target: &mut TestTarget, names: &[&str]) {
        let guild_id = target.guild_id;
        let load = MusicManager::begin_load(guild_id, names.len()).await;
        MusicManager::load_tracks(&load, guild_id, playlist(names), target).await;
    }

    #[tokio::test]
    async fn test_playlist_is_queued_in_playlist_order() {
        let mut target = TestTarget::new(GuildId::new(201));

        load_playlist(&mut target, &["first", "second", "third", "fourth"]).await;

        assert_eq!(
            queued_titles(&target.call),
            ["first", "second", "third", "fourth"]
        );
    }

    /// One lookup at a time: a track is in the queue before the next one is looked up,
    /// and the player message counts down the lookups that are left.
    #[tokio::test]
    async fn test_playlist_is_looked_up_one_track_at_a_time() {
        let guild_id = GuildId::new(202);
        let mut target = TestTarget::new(guild_id);

        load_playlist(&mut target, &["first", "second", "third"]).await;

        let looked_up = target.looked_up.lock().unwrap().clone();
        assert_eq!(
            looked_up,
            [
                ("first".to_string(), 3),
                ("second".to_string(), 2),
                ("third".to_string(), 1)
            ]
        );
        assert_eq!(with_manager(|m| m.pending_lookups(&guild_id)).await, 0);
    }

    /// A track that is not found is left out and shown like a track that failed to
    /// play. The tracks behind it are still looked up and queued.
    #[tokio::test]
    async fn test_track_that_is_not_found_does_not_stop_the_playlist() {
        let guild_id = GuildId::new(203);
        let mut target = TestTarget::new(guild_id);
        target.not_found = vec!["second", "fourth"];

        load_playlist(
            &mut target,
            &["first", "second", "third", "fourth", "fifth"],
        )
        .await;

        assert_eq!(queued_titles(&target.call), ["first", "third", "fifth"]);
        assert_eq!(target.looked_up().len(), 5);

        MusicManager::store_queue(guild_id, TrackQueue::default()).await;
        assert_eq!(
            player_description(guild_id).await,
            "**🔇 Nothing playing or queued.**\n\n\
             ⚠️ Couldn't play **second**: it couldn't be found on YouTube.\n\
             ⚠️ Couldn't play **fourth**: it couldn't be found on YouTube.\n"
        );
        MusicManager::drop_all(&guild_id).await;
    }

    /// The queue is cleared (the bot is ejected or leaves) while the third track is
    /// looked up: that track is found, but not queued, and the rest is not looked up.
    #[tokio::test]
    async fn test_cleared_queue_gets_no_more_tracks_of_a_playlist() {
        let mut target = TestTarget::new(GuildId::new(204));
        target.cleared_during = Some("third");

        load_playlist(
            &mut target,
            &["first", "second", "third", "fourth", "fifth"],
        )
        .await;

        assert_eq!(queued_titles(&target.call), ["first", "second"]);
        assert_eq!(target.looked_up(), ["first", "second", "third"]);
    }

    /// A track that is not found while the queue is cleared is not reported either:
    /// the failure would outlive the session it belongs to.
    #[tokio::test]
    async fn test_cleared_queue_gets_no_failure_of_a_playlist() {
        let guild_id = GuildId::new(205);
        let mut target = TestTarget::new(guild_id);
        target.cleared_during = Some("first");
        target.not_found = vec!["first"];

        load_playlist(&mut target, &["first", "second"]).await;

        assert_eq!(target.looked_up(), ["first"]);
        let data = MusicManager::get_player_message_data(&guild_id).await;
        assert!(data.failures.is_empty());
    }

    /// The real queue refuses a track when the bot has left its voice call: the
    /// playlist ends there.
    #[tokio::test]
    async fn test_playlist_ends_when_the_queue_takes_no_more() {
        let mut target = TestTarget::new(GuildId::new(206));
        target.takes = 2;

        load_playlist(&mut target, &["first", "second", "third", "fourth"]).await;

        assert_eq!(queued_titles(&target.call), ["first", "second"]);
        assert_eq!(target.looked_up(), ["first", "second", "third"]);
    }

    /// Leaving the voice channel ends with `drop_all`: playlists must not survive it.
    #[tokio::test]
    async fn test_drop_all_cancels_the_playlists_of_the_guild_only() {
        let (guild_id, other_guild_id) = (GuildId::new(207), GuildId::new(208));
        let load = MusicManager::begin_load(guild_id, 4).await;
        let other_load = MusicManager::begin_load(other_guild_id, 2).await;

        MusicManager::drop_all(&guild_id).await;

        assert!(load.is_cancelled());
        assert!(!other_load.is_cancelled());
        assert_eq!(with_manager(|m| m.pending_lookups(&guild_id)).await, 0);
        assert_eq!(
            with_manager(|m| m.pending_lookups(&other_guild_id)).await,
            2
        );
    }

    /// A playlist counts as being looked up for as long as its task holds it, and two
    /// playlists of a guild add up.
    #[tokio::test]
    async fn test_pending_lookups_follow_the_playlists_that_are_alive() {
        let guild_id = GuildId::new(209);
        let first = MusicManager::begin_load(guild_id, 4).await;
        let second = MusicManager::begin_load(guild_id, 3).await;
        assert_eq!(with_manager(|m| m.pending_lookups(&guild_id)).await, 7);

        drop(first);
        assert_eq!(with_manager(|m| m.pending_lookups(&guild_id)).await, 3);

        drop(second);
        assert_eq!(with_manager(|m| m.pending_lookups(&guild_id)).await, 0);
    }

    /// The idle message says that tracks are on their way: the first tracks of a
    /// playlist may not have been found, or may have been skipped already.
    #[tokio::test]
    async fn test_idle_player_shows_the_lookups_that_are_left() {
        let guild_id = GuildId::new(210);
        MusicManager::store_queue(guild_id, TrackQueue::default()).await;
        let load = MusicManager::begin_load(guild_id, 12).await;

        assert_eq!(
            player_description(guild_id).await,
            "**🔇 Nothing playing or queued.**\n⏳ Looking up 12 more tracks…\n"
        );

        drop(load);
        MusicManager::drop_all(&guild_id).await;
    }

    /// Test helper: the description of the reply to a `/play`.
    fn play_reply(requested: Requested) -> String {
        let reply = MusicManager::play_success_response(requested);
        let embed = serde_json::to_value(&reply.embeds[0]).expect("serializable");
        embed["description"].as_str().expect("is set").to_string()
    }

    #[test]
    fn test_play_reply_names_a_single_track() {
        assert_eq!(
            play_reply(Requested::Track(requested_track("abc"))),
            "✅ Added to queue: abc"
        );
    }

    /// A playlist is answered before its tracks are in the queue, and says so.
    #[test]
    fn test_play_reply_for_a_playlist_says_its_tracks_are_on_their_way() {
        assert_eq!(
            play_reply(Requested::Playlist(100)),
            "✅ Adding playlist with 100 tracks: each joins the queue as it is found on YouTube"
        );
    }

    #[test]
    fn test_history_entry_from_requested_track() {
        let queued = [Arc::new(requested_track("abc"))];

        assert_eq!(
            MusicManager::history_entries(&queued, 1_700_000_000),
            vec![SongHistoryEntry {
                title: "abc".to_string(),
                url: Some("https://www.youtube.com/watch?v=abc".to_string()),
                duration_secs: Some(215),
                requester_id: Some(42),
                requester_name: Some("alice".to_string()),
                requested_at: 1_700_000_000,
            }]
        );
    }

    #[test]
    fn test_history_entry_for_autoplay_has_a_name_but_no_user() {
        let queued = [Arc::new(TrackMetadata {
            requested_by: Some("Autoplay".to_string()),
            requested_by_id: None,
            ..requested_track("related")
        })];

        let entries = MusicManager::history_entries(&queued, 0);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].requester_id, None);
        assert_eq!(entries[0].requester_name.as_deref(), Some("Autoplay"));
    }

    /// A playlist gives one entry per queued track, in queue order, with one request time.
    #[test]
    fn test_history_entries_follow_queue_order_once_each() {
        let queued: Vec<Arc<TrackMetadata>> = ["first", "second", "third"]
            .into_iter()
            .map(|title| Arc::new(requested_track(title)))
            .collect();

        let entries = MusicManager::history_entries(&queued, 1_700_000_000);

        let titles: Vec<&str> = entries.iter().map(|e| e.title.as_str()).collect();
        assert_eq!(titles, ["first", "second", "third"]);
        assert!(entries.iter().all(|e| e.requested_at == 1_700_000_000));
    }

    #[test]
    fn test_history_entries_for_nothing_queued() {
        assert!(MusicManager::history_entries(&[], 1_700_000_000).is_empty());
    }
}
