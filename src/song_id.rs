//! Names the song a live station plays when the station does not.
//!
//! The station's own cues always win. Only while none of them names a song
//! that is still on air (a presenter's show, a jingle, a cue long over)
//! does the radio listen: it keeps the last few seconds of the station's
//! sound, before any break music is mixed in, and every so often asks the
//! platform's recogniser what they are. On macOS that is ShazamKit
//! (`crate::mac_shazam`); other platforms have none and never listen.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

/// A song recognised by its sound.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Song {
    pub artist: String,
    pub title: String,
}

/// What a recogniser made of a stretch of audio.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Recognition {
    Match(Song),
    /// The catalogue knows no song in it: talk, a jingle, an unknown mix.
    NoMatch,
    /// This attempt failed and a later one may not.
    Failed(String),
    /// This build or platform can never recognise songs.
    Unavailable(String),
}

/// Recognises the song in mono audio.
pub trait Recognizer: Send {
    fn recognize(&mut self, mono: &[f32], rate: u32) -> Recognition;
}

/// The platform's recogniser: ShazamKit on macOS, none elsewhere. None
/// too once one has said this build can never recognise, so that is
/// asked and logged once per run.
pub fn recognizer() -> Option<Box<dyn Recognizer>> {
    if UNAVAILABLE.get().is_some() {
        return None;
    }
    #[cfg(target_os = "macos")]
    return Some(Box::new(crate::mac_shazam::ShazamKit::default()));
    #[cfg(not(target_os = "macos"))]
    return None;
}

/// Set once a recogniser has said this build can never recognise.
static UNAVAILABLE: OnceLock<()> = OnceLock::new();

/// How much of the station's sound one attempt sends: ShazamKit asks for
/// at least three seconds and matches best on about ten.
const LISTEN: Duration = Duration::from_secs(10);
/// How long the radio waits after naming a song before checking that it
/// still plays.
const AFTER_MATCH: Duration = Duration::from_secs(60);
/// How long it waits after hearing no song, doubled after every further
/// miss up to `MOST_WAIT`: a presenter talking for an hour costs a few
/// dozen attempts, not hundreds.
const AFTER_MISS: Duration = Duration::from_secs(30);
const MOST_WAIT: Duration = Duration::from_secs(5 * 60);
/// Attempts in a row that hear no song after which what the radio shows,
/// a song it named or a station cue long over, is taken to be over.
const MISSES_TO_FORGET: u32 = 2;
/// How often the listening thread looks whether it should stop or try.
const TICK: Duration = Duration::from_millis(500);

/// What the stream thread shares with the listening thread: the station's
/// latest sound and until when its own cues name the song on air.
pub struct Ear {
    rate: u32,
    /// The latest `LISTEN` of mono sound.
    heard: Mutex<VecDeque<f32>>,
    /// Unix milliseconds until which a station cue names the song.
    announced_until_ms: AtomicU64,
}

impl Ear {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            heard: Mutex::default(),
            announced_until_ms: AtomicU64::new(0),
        }
    }

    /// Keeps the newest `LISTEN` of `stereo`, interleaved left and right.
    pub fn hear(&self, stereo: &[f64]) {
        let keep = self.frames(LISTEN);
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        heard.extend(
            stereo
                .as_chunks::<2>()
                .0
                .iter()
                .map(|[left, right]| ((left + right) * 0.5) as f32),
        );
        let over = heard.len().saturating_sub(keep);
        heard.drain(..over);
    }

    /// Forgets the sound heard so far: the station went to a break or the
    /// stream reconnected, and what came before is not what plays next.
    pub fn forget(&self) {
        self.heard
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// A station cue names the song on air until `until_ms`; zero says it
    /// names none.
    pub fn announce(&self, until_ms: u64) {
        self.announced_until_ms.store(until_ms, Ordering::Relaxed);
    }

    /// No station cue names the song on air at `now_ms`.
    pub fn unannounced(&self, now_ms: u64) -> bool {
        self.announced_until_ms.load(Ordering::Relaxed) <= now_ms
    }

    /// A full `LISTEN` of fresh sound, which it then forgets so the next
    /// attempt hears new sound.
    fn take(&self) -> Option<Vec<f32>> {
        let mut heard = self.heard.lock().unwrap_or_else(PoisonError::into_inner);
        (heard.len() >= self.frames(LISTEN)).then(|| heard.drain(..).collect())
    }

    #[cfg(test)]
    pub(crate) fn take_for_test(&self) -> Option<Vec<f32>> {
        self.take()
    }

    fn frames(&self, length: Duration) -> usize {
        (length.as_secs_f64() * f64::from(self.rate)) as usize
    }
}

/// When to ask next, from what the last attempts answered.
#[derive(Debug, Default)]
struct Pace {
    misses: u32,
}

impl Pace {
    /// How long to wait after `recognition`, or None to stop for good.
    fn after(&mut self, recognition: &Recognition) -> Option<Duration> {
        match recognition {
            Recognition::Match(_) => {
                self.misses = 0;
                Some(AFTER_MATCH)
            }
            Recognition::NoMatch | Recognition::Failed(_) => {
                let wait = AFTER_MISS.saturating_mul(1 << self.misses.min(8));
                self.misses += 1;
                Some(wait.min(MOST_WAIT))
            }
            Recognition::Unavailable(_) => None,
        }
    }

    /// The station named the song itself: start over when it stops.
    fn reset(&mut self) {
        self.misses = 0;
    }
}

/// What the listening thread asks the radio to show.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Shown {
    /// The song the radio recognised.
    Song(Song),
    /// No song plays: show the station alone.
    Nothing,
}

/// Listens to `ear` until `stop` is set, and passes what it recognises to
/// `show`, which shows it unless a station cue has named a song since.
pub fn listen(
    mut recognizer: Box<dyn Recognizer>,
    ear: Arc<Ear>,
    stop: Arc<AtomicBool>,
    show: impl Fn(Shown) + Send + 'static,
) {
    let spawned = thread::Builder::new()
        .name("live-radio-song-id".into())
        .spawn(move || {
            let mut listener = Listener::default();
            while !stopped_within(&stop, TICK) {
                let now = Instant::now();
                let unannounced = ear.unannounced(crate::live_radio::unix_ms());
                let Some(heard) = listener.due(now, unannounced).then(|| ear.take()).flatten()
                else {
                    continue;
                };
                let recognition = recognizer.recognize(&heard, ear.rate);
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                match listener.heard(&recognition, Instant::now()) {
                    Step::Show(shown) => show(shown),
                    Step::Wait => {}
                    Step::Quit => {
                        log::info!("live radio: songs cannot be recognised: {recognition:?}");
                        let _ = UNAVAILABLE.set(());
                        return;
                    }
                }
            }
        });
    if let Err(error) = spawned {
        log::warn!("live radio: could not listen for songs: {error}");
    }
}

/// What the listening thread does after an attempt.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Show(Shown),
    Wait,
    Quit,
}

/// The listening thread's decisions, apart from its clock and recogniser.
#[derive(Debug, Default)]
struct Listener {
    pace: Pace,
    next: Option<Instant>,
    /// Attempts in a row that heard no song; failed ones say nothing.
    no_songs: u32,
    /// The listener has said no song plays, and has heard none since.
    cleared: bool,
}

impl Listener {
    /// Whether to ask now. While the station names the song itself the
    /// listener starts over, so it asks as soon as the station stops.
    fn due(&mut self, now: Instant, unannounced: bool) -> bool {
        if !unannounced {
            self.pace.reset();
            self.next = None;
            self.no_songs = 0;
            self.cleared = false;
            return false;
        }
        self.next.is_none_or(|next| now >= next)
    }

    fn heard(&mut self, recognition: &Recognition, now: Instant) -> Step {
        let Some(wait) = self.pace.after(recognition) else {
            return Step::Quit;
        };
        self.next = Some(now + wait);
        match recognition {
            Recognition::Match(song) => {
                log::info!("live radio: recognised {} by {}", song.title, song.artist);
                self.no_songs = 0;
                self.cleared = false;
                Step::Show(Shown::Song(song.clone()))
            }
            Recognition::NoMatch => {
                self.no_songs += 1;
                if self.no_songs >= MISSES_TO_FORGET && !self.cleared {
                    self.cleared = true;
                    Step::Show(Shown::Nothing)
                } else {
                    Step::Wait
                }
            }
            Recognition::Failed(error) => {
                log::debug!("live radio: recognition failed: {error}");
                Step::Wait
            }
            Recognition::Unavailable(_) => Step::Quit,
        }
    }
}

/// Sleeps for `length`, or less once `stop` is set. Returns whether to stop.
fn stopped_within(stop: &AtomicBool, length: Duration) -> bool {
    thread::sleep(length);
    stop.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn song(title: &str) -> Song {
        Song {
            artist: "Phonique".into(),
            title: title.into(),
        }
    }

    #[test]
    fn the_ear_keeps_the_latest_listen_of_mono_sound_and_hands_it_over_once() {
        let ear = Ear::new(4);
        // 12 seconds at 4 Hz, stereo: the first two seconds fall away.
        let stereo: Vec<f64> = (0..48)
            .flat_map(|i| [f64::from(i), f64::from(i) + 1.0])
            .collect();
        ear.hear(&stereo[..20]);
        assert_eq!(ear.take(), None, "under ten seconds is not enough");
        ear.hear(&stereo[20..]);
        let heard = ear.take().unwrap();
        assert_eq!(heard.len(), 40);
        assert_eq!(heard[0], 8.5);
        assert_eq!(ear.take(), None, "the next attempt hears new sound");
        ear.hear(&stereo);
        ear.forget();
        assert_eq!(ear.take(), None);
    }

    #[test]
    fn a_station_cue_holds_the_ear_until_its_song_ends() {
        let ear = Ear::new(44_100);
        assert!(ear.unannounced(1_000));
        ear.announce(5_000);
        assert!(!ear.unannounced(4_999));
        assert!(ear.unannounced(5_000));
        ear.announce(0);
        assert!(ear.unannounced(1_000));
    }

    #[test]
    fn misses_wait_longer_each_time_and_a_match_starts_over() {
        let mut pace = Pace::default();
        let waits: Vec<_> = (0..6)
            .map(|_| pace.after(&Recognition::NoMatch).unwrap().as_secs())
            .collect();
        assert_eq!(waits, [30, 60, 120, 240, 300, 300]);
        assert_eq!(
            pace.after(&Recognition::Match(song("x"))),
            Some(AFTER_MATCH)
        );
        assert_eq!(
            pace.after(&Recognition::Failed("x".into())),
            Some(AFTER_MISS)
        );
        assert_eq!(pace.after(&Recognition::Unavailable("x".into())), None);
    }

    #[test]
    fn the_listener_asks_only_while_the_station_names_no_song() {
        let mut listener = Listener::default();
        let now = Instant::now();
        assert!(!listener.due(now, false));
        assert!(listener.due(now, true));
        assert_eq!(
            listener.heard(&Recognition::Match(song("Feel What You Want")), now),
            Step::Show(Shown::Song(song("Feel What You Want")))
        );
        assert!(!listener.due(now + AFTER_MATCH - Duration::from_secs(1), true));
        assert!(listener.due(now + AFTER_MATCH, true));
        // A station cue: as soon as it is over, ask again.
        assert!(!listener.due(now, false));
        assert!(listener.due(now, true));
    }

    #[test]
    fn what_shows_is_taken_back_only_after_misses_in_a_row() {
        let mut listener = Listener::default();
        let now = Instant::now();
        // The station's jingle or a song long over, through a talk show.
        assert!(listener.due(now, true));
        assert_eq!(listener.heard(&Recognition::NoMatch, now), Step::Wait);
        assert_eq!(
            listener.heard(&Recognition::NoMatch, now),
            Step::Show(Shown::Nothing)
        );
        listener.heard(&Recognition::Match(song("Time")), now);
        // One miss is a quiet passage or a presenter over the intro.
        assert_eq!(listener.heard(&Recognition::NoMatch, now), Step::Wait);
        assert_eq!(
            listener.heard(&Recognition::NoMatch, now),
            Step::Show(Shown::Nothing)
        );
        // Nothing left to take back.
        assert_eq!(listener.heard(&Recognition::NoMatch, now), Step::Wait);
        // A failed attempt says nothing of the song, nor breaks a run.
        listener.heard(&Recognition::Match(song("Time")), now);
        assert_eq!(listener.heard(&Recognition::NoMatch, now), Step::Wait);
        for _ in 0..3 {
            assert_eq!(
                listener.heard(&Recognition::Failed("offline".into()), now),
                Step::Wait
            );
        }
        assert_eq!(
            listener.heard(&Recognition::NoMatch, now),
            Step::Show(Shown::Nothing)
        );
    }

    #[test]
    fn a_build_that_can_never_recognise_stops_listening() {
        let mut listener = Listener::default();
        assert_eq!(
            listener.heard(
                &Recognition::Unavailable("no entitlement".into()),
                Instant::now()
            ),
            Step::Quit
        );
    }
}
