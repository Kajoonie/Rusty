//! Keeps the failed lookup of a queued track back until the track is started.
//!
//! Songbird's queue makes the next track playable a few seconds before the current one
//! ends (it runs `yt-dlp` and opens the HTTP stream). When that fails, Songbird must not
//! hear of it while the current track is still playing. Two things in Songbird (its
//! `next` branch, commit 1417416; the same code is in 0.6.1) go wrong together otherwise:
//!
//! * While the current track's Opus packets are passed through unchanged, which is the
//!   normal case for audio from YouTube, the mixer does not look at the tracks behind it
//!   (`mix_tracks` returns after a track that was passed through). It finds the failed
//!   lookup in the very pass in which the current track ends, however long ago it failed.
//! * The mixer then drops both tracks in one pass and reports each to the event thread
//!   under the index it has after the earlier removal (`audio_commands_events`), while
//!   the event thread still has both. With the failed track last in the mixer's list,
//!   as in a queue of two, both reports land on the track that ended: its `End` handlers
//!   run twice with the other track's error, those of the failed track never run, and
//!   every later track event of the call goes to the wrong track, so Songbird's queue
//!   no longer advances.
//!
//! A track built by [`track_holding_failure`] therefore keeps a failed lookup to itself
//! until Songbird reports that the track was started. Songbird's queue starts a track
//! only once the track before it is gone, so the failure then reaches Songbird for a
//! track that is alone at the front of the queue, and is reported for that track.
//!
//! Only the lookup is covered. A stream that opens but cannot be parsed still fails
//! inside Songbird, and two tracks can end in the same mixer pass for other reasons.
//! That takes a fix in Songbird's mixer (report every finished track before removing
//! any), after which this module is no longer needed.

use std::time::Duration;

use poise::serenity_prelude::async_trait;
use songbird::events::{Event, EventContext, EventData, EventHandler, TrackEvent};
use songbird::input::{AudioStream, AudioStreamError, AuxMetadata, Compose, Input};
use songbird::tracks::Track;
use symphonia::core::io::MediaSource;
use tokio::sync::watch;

/// A lazily created input that reports a failed creation only once its track has been
/// started. See the [module documentation](self) for why.
///
/// A successful creation is handed on at once, so preloading works as before. Only
/// asynchronous creation is held, which is how Songbird creates an input that asks for
/// it (`should_create_async`), as `YoutubeDl` does.
pub(super) struct HeldFailure<C> {
    /// The input that is created.
    input: C,
    /// Becomes `true` when the track is started. Closed when the track is gone.
    started: watch::Receiver<bool>,
}

/// A Songbird event handler that tells a track's [`HeldFailure`] input that the track
/// was started. It listens for `TrackEvent::Play`, which Songbird fires when a paused
/// track is played, and every queued track is added paused.
///
/// Songbird drops the handler together with the track, which lets go of a failure that
/// is still held for a track that was never started.
pub(super) struct TrackStarted {
    /// Set to `true` when the track is started.
    started: watch::Sender<bool>,
}

/// Wraps `input` so that its failed creation is held back, and returns it with the
/// handler that releases the failure. The handler has to be added to the input's track
/// for `TrackEvent::Play`; [`track_holding_failure`] does both.
fn hold_failure<C>(input: C) -> (HeldFailure<C>, TrackStarted) {
    let (started_tx, started_rx) = watch::channel(false);

    (
        HeldFailure {
            input,
            started: started_rx,
        },
        TrackStarted {
            started: started_tx,
        },
    )
}

/// Builds a Songbird track that plays `input` and keeps a failed creation of it back
/// until the track is started.
///
/// The track is built paused, which is what Songbird's queue makes of a track anyway.
/// Starting it is then always a `TrackEvent::Play`: a track that is added already
/// playing gets no such event, and its failure would never be reported.
pub(super) fn track_holding_failure<C>(input: C) -> Track
where
    C: Compose + 'static,
{
    let (input, started) = hold_failure(input);

    let mut track = Track::from(Input::Lazy(Box::new(input))).pause();
    track.events.add_event(
        EventData::new(Event::Track(TrackEvent::Play), started),
        Duration::ZERO,
    );
    track
}

#[async_trait]
impl EventHandler for TrackStarted {
    /// Called for the track's `TrackEvent::Play`.
    async fn act(&self, _ctx: &EventContext<'_>) -> Option<Event> {
        // Works without a receiver too: Songbird drops an input whose creation failed.
        self.started.send_replace(true);
        None
    }
}

#[async_trait]
impl<C> Compose for HeldFailure<C>
where
    C: Compose,
{
    fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        self.input.create()
    }

    async fn create_async(
        &mut self,
    ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
        let created = self.input.create_async().await;

        if created.is_err() {
            // An error here means the handler was dropped, and with it the track:
            // nobody is waiting for the failure any more, so it can go out as well.
            let _ = self.started.wait_for(|started| *started).await;
        }

        created
    }

    fn should_create_async(&self) -> bool {
        self.input.should_create_async()
    }

    /// Songbird's `Call::enqueue` reads the track's length from here to decide when to
    /// preload the track behind it.
    async fn aux_metadata(&mut self) -> Result<AuxMetadata, AudioStreamError> {
        self.input.aux_metadata().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use songbird::tracks::PlayMode;
    use std::io::Cursor;
    use tokio_test::{assert_ready, task};

    /// Test helper: an input whose lookup ends the way it is told to.
    struct Lookup {
        /// Whether YouTube refuses the download.
        refused: bool,
    }

    #[async_trait]
    impl Compose for Lookup {
        fn create(&mut self) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
            Err(AudioStreamError::Unsupported)
        }

        async fn create_async(
            &mut self,
        ) -> Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError> {
            if self.refused {
                return Err(AudioStreamError::Fail(
                    "failed with http status code: 403 Forbidden".into(),
                ));
            }

            Ok(AudioStream {
                input: Box::new(Cursor::new(Vec::new())),
            })
        }

        fn should_create_async(&self) -> bool {
            true
        }

        async fn aux_metadata(&mut self) -> Result<AuxMetadata, AudioStreamError> {
            Ok(AuxMetadata {
                duration: Some(Duration::from_secs(213)),
                ..Default::default()
            })
        }
    }

    /// Test helper: tells the handler that its track was started, as Songbird does.
    async fn start_track(started: &TrackStarted) {
        started.act(&EventContext::Track(&[])).await;
    }

    /// Test helper: the message of the error a creation ended with.
    fn error_of(created: Result<AudioStream<Box<dyn MediaSource>>, AudioStreamError>) -> String {
        match created {
            Ok(_) => panic!("the lookup was expected to fail"),
            Err(e) => e.to_string(),
        }
    }

    /// The case from production: the track is preloaded behind a playing track, and
    /// YouTube refuses its download. Songbird hears of it when the track is started.
    #[tokio::test]
    async fn test_failed_lookup_is_held_until_the_track_is_started() {
        let (mut input, started) = hold_failure(Lookup { refused: true });
        let mut creation = task::spawn(input.create_async());

        assert!(creation.poll().is_pending());
        // Still held, however often Songbird's task is polled.
        assert!(creation.poll().is_pending());

        start_track(&started).await;

        assert!(creation.is_woken());
        assert_eq!(
            error_of(assert_ready!(creation.poll())),
            "failed to create audio: failed with http status code: 403 Forbidden"
        );
    }

    /// A track at the front of the queue is started before its lookup has finished.
    #[tokio::test]
    async fn test_failed_lookup_of_a_started_track_is_reported_at_once() {
        let (mut input, started) = hold_failure(Lookup { refused: true });
        start_track(&started).await;

        let mut creation = task::spawn(input.create_async());

        assert!(assert_ready!(creation.poll()).is_err());
    }

    /// A track that is removed or cleared from the queue is never started. Songbird
    /// drops its handlers, and the lookup must not wait forever.
    #[tokio::test]
    async fn test_failed_lookup_is_let_go_when_the_track_is_gone() {
        let (mut input, started) = hold_failure(Lookup { refused: true });
        let mut creation = task::spawn(input.create_async());
        assert!(creation.poll().is_pending());

        drop(started);

        assert!(creation.is_woken());
        assert!(assert_ready!(creation.poll()).is_err());
    }

    /// Preloading is untouched: a stream that could be opened is handed to Songbird
    /// while the track before it is still playing.
    #[tokio::test]
    async fn test_successful_lookup_is_not_held() {
        let (mut input, _started) = hold_failure(Lookup { refused: false });

        let mut creation = task::spawn(input.create_async());

        assert!(assert_ready!(creation.poll()).is_ok());
    }

    /// A track is built paused, so that starting it is reported as `TrackEvent::Play`.
    #[test]
    fn test_track_is_built_paused() {
        let track = track_holding_failure(Lookup { refused: true });

        assert_eq!(track.playing, PlayMode::Pause);
    }

    /// Songbird asks the input for the track's length when the track is queued.
    #[tokio::test]
    async fn test_metadata_comes_from_the_wrapped_input() {
        let (mut input, _started) = hold_failure(Lookup { refused: true });

        let metadata = input.aux_metadata().await.expect("the input has metadata");

        assert_eq!(metadata.duration, Some(Duration::from_secs(213)));
        assert!(input.should_create_async());
    }
}
