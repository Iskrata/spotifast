//! Music for the live radio's advert breaks: songs from Spotify's song
//! radios for the station's recent songs, played by a private librespot
//! player whose sound goes into the radio's break mix instead of to an
//! output. The player is no Connect device and has no queue the interface
//! shows; only the radio starts and stops it. Without a Spotify session, or
//! without a match for any of the station's songs, a break is silent.
//!
//! The radio names each song it puts on air ([`BreakMusic::seed`]); a task
//! on the runtime finds the song on Spotify and resolves its radio. The
//! break plays the radios of the last 20 songs in turn, the
//! newest song's first, so the music follows what the station has been
//! playing lately rather than one song. A song the station aired, or one a
//! break already played, is never played again (a radio starts with its
//! own seed, which the station has just played). The first song is loaded
//! paused, so a break starts with music at once. The song it finds also
//! lends the radio its album cover and the Spotify track to like
//! ([`BreakMusic::matched`]).

use std::collections::{HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use librespot_core::{Session, SpotifyUri};
use librespot_playback::audio_backend::{Sink, SinkResult};
use librespot_playback::config::PlayerConfig;
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::NoOpVolume;
use librespot_playback::player::{Player, PlayerEvent};
use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use tokio::sync::watch;

use crate::api::{ApiGateway, Operation};
use crate::backend::Waker;

/// How much decoded music waits for the radio to take it: half a second.
const FEED_CAPACITY: usize = SAMPLE_RATE as usize * NUM_CHANNELS as usize / 2;

/// How many of the station's latest songs lend the break music their radio.
const RECENT_RADIOS: usize = 20;

/// How many of the station's songs are remembered so a break never repeats
/// one: about a day of airplay.
const AIRED_MEMORY: usize = 300;

/// The song a break's music is chosen by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Seed {
    pub artist: String,
    pub title: String,
}

/// A song's album cover, as Spotify has it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cover {
    pub art_url: Option<String>,
    pub art_small: Option<String>,
}

/// The station's song as Spotify has it: the track and its cover.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Matched {
    pub uri: String,
    pub cover: Cover,
}

/// The song a break is playing, for the interface.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BreakSong {
    pub uri: String,
    pub title: String,
    pub artist: String,
    pub cover: Cover,
}

/// The break music shared by the radio's stream thread, the Spotify engine
/// that lends it a session, and the task that chooses its songs.
pub struct BreakMusic {
    feed: Arc<Feed>,
    inner: Mutex<Inner>,
    seeds: watch::Sender<Option<Seed>>,
    /// The latest seed's song on Spotify, once matched.
    matched: Mutex<Option<(Seed, Matched)>>,
    /// Wakes the interface when the song a break plays changes.
    waker: Mutex<Option<Waker>>,
}

#[derive(Default)]
struct Inner {
    /// The player on the engine's session, while there is one.
    player: Option<Attached>,
    /// The songs to play next, the first of them loaded already.
    songs: VecDeque<Song>,
    /// What has been played and what can be, across breaks.
    history: History,
}

/// A song a break can play.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Song {
    uri: SpotifyUri,
    title: String,
    artist: String,
    cover: Cover,
}

impl Song {
    /// The song by name, so another release of it counts as the same song.
    fn key(&self) -> String {
        name_key(&self.title, &self.artist)
    }
}

/// A song the station put on air, and its match on Spotify once found.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Aired {
    seed: Seed,
    uri: Option<String>,
}

impl Aired {
    fn is(&self, song: &Song) -> bool {
        if self.uri.as_deref() == Some(song.uri.to_uri().as_str()) {
            return true;
        }
        let artist = song.artist.to_lowercase();
        let aired_artist = self.seed.artist.to_lowercase();
        title_key(&self.seed.title) == title_key(&song.title)
            && !artist.is_empty()
            && (aired_artist.contains(&artist) || artist.contains(&aired_artist))
    }
}

#[derive(Default)]
struct History {
    /// The station's songs, the newest first.
    aired: VecDeque<Aired>,
    /// The radios of the station's latest songs, the newest first.
    radios: VecDeque<Vec<Song>>,
    /// The URIs and name keys of the songs breaks have played.
    played: HashSet<String>,
}

impl History {
    fn air(&mut self, seed: Seed) {
        if self.aired.front().is_some_and(|aired| aired.seed == seed) {
            return;
        }
        self.aired.push_front(Aired { seed, uri: None });
        self.aired.truncate(AIRED_MEMORY);
    }

    /// Spotify matched the aired `seed` to `uri`, and its radio is `radio`.
    fn add_radio(&mut self, seed: &Seed, uri: Option<String>, radio: Vec<Song>) {
        if let Some(aired) = self.aired.iter_mut().find(|aired| &aired.seed == seed) {
            aired.uri = uri;
        }
        self.radios.push_front(radio);
        self.radios.truncate(RECENT_RADIOS);
    }

    fn play(&mut self, song: &Song) {
        self.played.insert(song.uri.to_uri());
        self.played.insert(song.key());
    }

    fn excluded(&self, song: &Song) -> bool {
        self.played.contains(&song.uri.to_uri())
            || self.played.contains(&song.key())
            || self.aired.iter().any(|aired| aired.is(song))
    }

    /// The songs the next break plays: the recent radios taken in turn, the
    /// newest first, each song once, none aired or played already. Once
    /// breaks have played everything the radios offer, they start over,
    /// still without the station's own songs.
    fn songs(&mut self) -> Vec<Song> {
        let songs = self.unplayed();
        if songs.is_empty() && !self.played.is_empty() {
            self.played.clear();
            return self.unplayed();
        }
        songs
    }

    fn unplayed(&self) -> Vec<Song> {
        let longest = self.radios.iter().map(Vec::len).max().unwrap_or(0);
        let mut seen = HashSet::new();
        let mut songs = Vec::new();
        for rank in 0..longest {
            for song in self.radios.iter().filter_map(|radio| radio.get(rank)) {
                if !self.excluded(song) && seen.insert(song.key()) {
                    songs.push(song.clone());
                }
            }
        }
        songs
    }
}

/// A song's title without what releases add to it: "Song (Radio Edit)" and
/// "Song - Remastered 2011" are "song".
fn title_key(title: &str) -> String {
    let title = title.to_lowercase();
    let end = [" - ", " (", " ["]
        .iter()
        .filter_map(|cut| title.find(cut))
        .min()
        .unwrap_or(title.len());
    title[..end].trim().to_string()
}

fn name_key(title: &str, artist: &str) -> String {
    format!("{}\u{1f}{}", title_key(title), artist.to_lowercase())
}

struct Attached {
    player: Arc<Player>,
    session: Session,
    /// Which engine attached it, so a replaced engine's shutdown does not
    /// take its successor's player.
    owner: u64,
    /// Whether a song is loaded, paused or playing.
    loaded: bool,
}

impl std::fmt::Debug for BreakMusic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BreakMusic")
            .field("seed", &*self.seeds.borrow())
            .finish_non_exhaustive()
    }
}

impl Default for BreakMusic {
    fn default() -> Self {
        Self {
            feed: Arc::default(),
            inner: Mutex::default(),
            seeds: watch::Sender::new(None),
            matched: Mutex::default(),
            waker: Mutex::default(),
        }
    }
}

impl BreakMusic {
    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the music a player on `session`, for the engine `owner`. Must
    /// be called on the runtime: the player's events are read there.
    pub fn attach(self: &Arc<Self>, session: &Session, owner: u64) {
        let feed = Arc::clone(&self.feed);
        let player = Player::new(
            PlayerConfig::default(),
            session.clone(),
            Box::new(NoOpVolume),
            move || Box::new(FeedSink(feed)),
        );
        let mut events = player.get_player_event_channel();
        let music = Arc::downgrade(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                let Some(music) = music.upgrade() else { break };
                match event {
                    PlayerEvent::EndOfTrack { .. } => music.next_song(owner),
                    PlayerEvent::Unavailable { track_id, .. } => {
                        log::info!("break music: {track_id} is unavailable; skipping it");
                        music.next_song(owner);
                    }
                    _ => {}
                }
            }
        });
        let mut inner = self.inner();
        if let Some(old) = inner.player.take() {
            old.player.stop();
        }
        inner.player = Some(Attached {
            player,
            session: session.clone(),
            owner,
            loaded: false,
        });
        inner.load_first(self.feed.is_open());
        drop(inner);
        // The seed may have come before any session could resolve it.
        self.seeds.send_modify(|_| {});
    }

    /// Takes the player away when the engine `owner` shuts down.
    pub fn detach(&self, owner: u64) {
        let mut inner = self.inner();
        if inner
            .player
            .as_ref()
            .is_some_and(|player| player.owner == owner)
            && let Some(old) = inner.player.take()
        {
            old.player.stop();
        }
    }

    /// The radio put `seed` on air: choose the next break's music by it.
    pub fn seed(&self, seed: Seed) {
        log::info!(
            "break music: the station aired {} by {}",
            seed.title,
            seed.artist
        );
        self.inner().history.air(seed.clone());
        self.seeds.send_if_modified(|current| {
            let changed = current.as_ref() != Some(&seed);
            *current = Some(seed);
            changed
        });
    }

    /// `seed`'s song on Spotify, when Spotify has matched it.
    pub fn matched(&self, seed: &Seed) -> Option<Matched> {
        self.matched
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .filter(|(found, _)| found == seed)
            .map(|(_, matched)| matched.clone())
    }

    pub(crate) fn set_matched(&self, seed: &Seed, matched: Matched) {
        *self.matched.lock().unwrap_or_else(PoisonError::into_inner) =
            Some((seed.clone(), matched));
    }

    /// Chooses the next break's songs again, after the station aired a song
    /// and Spotify matched it to `uri` with `radio`, or found nothing for it
    /// (`None`). A song already playing through a break plays on, and the
    /// new songs follow it.
    fn prepare(&self, seed: &Seed, found: Option<(Option<String>, Vec<Song>)>) {
        let mut inner = self.inner();
        if let Some((uri, radio)) = found {
            inner.history.add_radio(seed, uri, radio);
        }
        let songs = inner.history.songs();
        let playing = self.feed.is_open() && inner.player.as_ref().is_some_and(|p| p.loaded);
        let current = playing.then(|| inner.songs.front().cloned()).flatten();
        inner.songs = current.into_iter().chain(songs).collect();
        log::info!(
            "break music: {} songs ready for the next break{}",
            inner.songs.len(),
            inner
                .songs
                .front()
                .map(|song| format!(", first {} by {}", song.title, song.artist))
                .unwrap_or_default()
        );
        if !playing {
            inner.load_first(self.feed.is_open());
        }
        drop(inner);
        self.wake();
    }

    /// The song playing through the break now, if any.
    pub fn playing(&self) -> Option<BreakSong> {
        if !self.feed.is_open() {
            return None;
        }
        let inner = self.inner();
        inner.player.as_ref().filter(|player| player.loaded)?;
        inner.songs.front().map(|song| BreakSong {
            uri: song.uri.to_uri(),
            title: song.title.clone(),
            artist: song.artist.clone(),
            cover: song.cover.clone(),
        })
    }

    fn wake(&self) {
        if let Some(waker) = &*self.waker.lock().unwrap_or_else(PoisonError::into_inner) {
            waker.wake();
        }
    }

    /// A song ended or could not play: the next one plays in its place.
    fn next_song(&self, owner: u64) {
        let mut inner = self.inner();
        if inner
            .player
            .as_ref()
            .is_none_or(|player| player.owner != owner)
        {
            return;
        }
        inner.songs.pop_front();
        inner.load_first(self.feed.is_open());
        drop(inner);
        self.wake();
    }

    /// A break started: the music plays into the feed.
    pub fn start(&self) {
        self.feed.open();
        // With no song loaded yet, the songs start as they are found.
        let mut inner = self.inner();
        match &inner.player {
            Some(attached) if attached.loaded => {
                attached.player.play();
                if let Some(song) = inner.songs.front().cloned() {
                    log::info!(
                        "break music: the break starts with {} by {}",
                        song.title,
                        song.artist
                    );
                    inner.history.play(&song);
                }
            }
            Some(_) => log::info!("break music: the break starts with no song chosen yet"),
            None => log::info!("break music: the break starts without a Spotify session; silent"),
        }
        drop(inner);
        self.wake();
    }

    /// The break is over: the music pauses, and what it had sent is
    /// dropped, so the next break does not start with this one's tail.
    pub fn stop(&self) {
        // Closed first, so a player waiting on a full feed is let go and
        // reads the pause.
        self.feed.close();
        if let Some(attached) = &self.inner().player {
            attached.player.pause();
        }
        self.wake();
    }

    /// Fills `out` with the music's next interleaved stereo samples, and
    /// with silence where it has none.
    pub fn take(&self, out: &mut [f64]) {
        self.feed.take(out);
    }

    fn session(&self) -> Option<Session> {
        self.inner()
            .player
            .as_ref()
            .map(|attached| attached.session.clone())
    }

    /// Chooses each seed's songs, the newest seed first, for as long as the
    /// music is shared, and wakes `waker` when a seed's song is matched.
    /// Runs on the runtime.
    pub async fn choose_songs(self: Arc<Self>, api: Arc<ApiGateway>, waker: Waker) {
        *self.waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker.clone());
        let mut seeds = self.seeds.subscribe();
        let music = Arc::downgrade(&self);
        drop(self);
        while seeds.changed().await.is_ok() {
            let Some(seed) = seeds.borrow_and_update().clone() else {
                continue;
            };
            let Some(session) = music.upgrade().and_then(|music| music.session()) else {
                log::info!(
                    "break music: no Spotify session yet to find songs like {} by {}",
                    seed.title,
                    seed.artist
                );
                continue;
            };
            let on_spotify = |matched: Matched| {
                if let Some(music) = music.upgrade() {
                    music.set_matched(&seed, matched);
                    waker.wake();
                }
            };
            let found = match similar_songs(&api, &session, &seed, on_spotify).await {
                Ok(found) => {
                    log::info!(
                        "break music: {} songs like {} by {}",
                        found.1.len(),
                        seed.title,
                        seed.artist
                    );
                    Some(found)
                }
                Err(error) => {
                    log::info!(
                        "break music: nothing like {} by {}: {error:#}",
                        seed.title,
                        seed.artist
                    );
                    None
                }
            };
            // Without a radio of its own, the song still leaves the others'
            // songs to choose from, without itself.
            if let Some(music) = music.upgrade() {
                music.prepare(&seed, found);
            }
        }
    }
}

impl Inner {
    /// Loads the first of the songs, playing at once when `play`.
    fn load_first(&mut self, play: bool) {
        let Some(attached) = self.player.as_mut() else {
            return;
        };
        match self.songs.front() {
            Some(song) => {
                attached.player.load(song.uri.clone(), play, 0);
                attached.loaded = true;
                if play {
                    log::info!("break music: playing {} by {}", song.title, song.artist);
                    self.history.play(song);
                }
            }
            None => {
                attached.player.stop();
                attached.loaded = false;
            }
        }
    }
}

/// The station's song on Spotify, when found, and the songs of Spotify's
/// radio for it, or for its artist when Spotify does not have the song. The
/// song goes to `on_spotify` as soon as it is found.
async fn similar_songs(
    api: &ApiGateway,
    session: &Session,
    seed: &Seed,
    on_spotify: impl FnOnce(Matched),
) -> anyhow::Result<(Option<String>, Vec<Song>)> {
    let client = api.client_for(Operation::CatalogSearch).await?;
    let query = format!("track:{} artist:{}", seed.title, seed.artist);
    let found = client.search(&query, &["track"]).await?;
    let track = found
        .tracks
        .and_then(|tracks| tracks.items.into_iter().next());
    if let Some(track) = &track {
        on_spotify(Matched {
            uri: track.uri.clone(),
            cover: Cover {
                art_url: track.image(640).map(str::to_string),
                art_small: track.image(64).map(str::to_string),
            },
        });
    }
    let found_uri = track.map(|track| track.uri);
    let mut radio_seed = found_uri.clone();
    if radio_seed.is_none() {
        let found = client.search(&seed.artist, &["artist"]).await?;
        radio_seed = found
            .artists
            .and_then(|artists| artists.items.into_iter().next())
            .map(|artist| artist.uri);
    }
    let station = radio_seed
        .as_deref()
        .and_then(crate::util::station_uri)
        .ok_or_else(|| anyhow::anyhow!("Spotify has neither the song nor the artist"))?;
    let songs: Vec<Song> = crate::session_reads::station(session, &station)
        .await?
        .into_iter()
        .filter_map(|track| {
            Some(Song {
                uri: SpotifyUri::from_uri(&track.uri).ok()?,
                cover: Cover {
                    art_url: track.image(640).map(str::to_string),
                    art_small: track.image(64).map(str::to_string),
                },
                artist: track
                    .artists
                    .into_iter()
                    .next()
                    .map(|artist| artist.name)
                    .unwrap_or_default(),
                title: track.name,
            })
        })
        .collect();
    anyhow::ensure!(!songs.is_empty(), "{station} has no playable songs");
    Ok((found_uri, songs))
}

/// Decoded music on its way from the player's thread to the radio's.
#[derive(Default)]
struct Feed {
    state: Mutex<FeedState>,
    /// Signalled when samples are taken or the feed closes.
    space: Condvar,
}

#[derive(Default)]
struct FeedState {
    /// Through a break; a closed feed drops what it is sent.
    open: bool,
    samples: VecDeque<f64>,
}

impl Feed {
    fn state(&self) -> std::sync::MutexGuard<'_, FeedState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn is_open(&self) -> bool {
        self.state().open
    }

    fn open(&self) {
        self.state().open = true;
    }

    fn close(&self) {
        let mut state = self.state();
        state.open = false;
        state.samples.clear();
        drop(state);
        self.space.notify_all();
    }

    /// Waits for room while the feed is open, so the player keeps pace
    /// with the radio.
    fn put(&self, samples: &[f64]) {
        let mut state = self.state();
        while state.open && state.samples.len() >= FEED_CAPACITY {
            state = self
                .space
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
        if state.open {
            state.samples.extend(samples);
        }
    }

    fn take(&self, out: &mut [f64]) {
        let mut state = self.state();
        let ready = out.len().min(state.samples.len());
        for (slot, sample) in out.iter_mut().zip(state.samples.drain(..ready)) {
            *slot = sample;
        }
        drop(state);
        out[ready..].fill(0.0);
        self.space.notify_all();
    }
}

/// The private player's output: the feed.
struct FeedSink(Arc<Feed>);

impl Sink for FeedSink {
    fn write(&mut self, packet: AudioPacket, _: &mut Converter) -> SinkResult<()> {
        if let AudioPacket::Samples(samples) = packet {
            self.0.put(&samples);
        }
        Ok(())
    }
}

#[cfg(test)]
impl BreakMusic {
    /// Opens the feed and sends it `samples`, as the player would.
    pub(crate) fn play_samples(&self, samples: &[f64]) {
        self.feed.open();
        self.feed.put(samples);
    }

    /// The seed the next break's music is chosen by.
    pub(crate) fn seeded(&self) -> Option<Seed> {
        self.seeds.borrow().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feed_hands_over_music_then_silence() {
        let music = BreakMusic::default();
        music.play_samples(&[0.5, -0.5]);
        let mut out = [1.0; 4];
        music.take(&mut out);
        assert_eq!(out, [0.5, -0.5, 0.0, 0.0]);
    }

    #[test]
    fn a_closed_feed_drops_what_it_is_sent() {
        let music = BreakMusic::default();
        music.play_samples(&[0.5, 0.5]);
        music.stop();
        music.feed.put(&[0.25, 0.25]);
        let mut out = [1.0; 2];
        music.take(&mut out);
        assert_eq!(out, [0.0, 0.0]);
    }

    #[test]
    fn a_player_waiting_on_a_full_feed_is_let_go_when_the_break_ends() {
        let music = Arc::new(BreakMusic::default());
        music.play_samples(&vec![0.0; FEED_CAPACITY]);
        let writer = {
            let music = Arc::clone(&music);
            std::thread::spawn(move || music.feed.put(&[0.0; 2]))
        };
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!writer.is_finished());
        music.stop();
        writer.join().unwrap();
    }

    fn song(id: char, title: &str, artist: &str) -> Song {
        Song {
            uri: SpotifyUri::from_uri(&format!("spotify:track:{:0>22}", id)).unwrap(),
            title: title.into(),
            artist: artist.into(),
            cover: Cover::default(),
        }
    }

    fn seed(title: &str, artist: &str) -> Seed {
        Seed {
            artist: artist.into(),
            title: title.into(),
        }
    }

    fn titles(songs: &[Song]) -> Vec<&str> {
        songs.iter().map(|song| song.title.as_str()).collect()
    }

    #[test]
    fn a_break_never_starts_with_the_song_the_station_just_played() {
        let mut history = History::default();
        let aired = seed("All I Want", "Astrid Suryanto");
        history.air(aired.clone());
        let own = song('a', "All I Want", "Astrid Suryanto");
        history.add_radio(
            &aired,
            Some(own.uri.to_uri()),
            vec![own, song('b', "Other", "Someone")],
        );
        assert_eq!(titles(&history.songs()), ["Other"]);
    }

    #[test]
    fn the_recent_songs_radios_take_turns_the_newest_first() {
        let mut history = History::default();
        for (aired, radio) in [
            (
                "Old",
                vec![song('a', "Old 1", "X"), song('b', "Old 2", "X")],
            ),
            (
                "New",
                vec![song('c', "New 1", "Y"), song('d', "New 2", "Y")],
            ),
        ] {
            let aired = seed(aired, "Z");
            history.air(aired.clone());
            history.add_radio(&aired, None, radio);
        }
        assert_eq!(
            titles(&history.songs()),
            ["New 1", "Old 1", "New 2", "Old 2"]
        );
    }

    #[test]
    fn only_the_latest_radios_choose_the_music() {
        let mut history = History::default();
        for n in 0..=RECENT_RADIOS {
            let aired = seed(&format!("Aired {n}"), "Z");
            history.air(aired.clone());
            let id = char::from_digit(n as u32 % 36, 36).unwrap();
            history.add_radio(&aired, None, vec![song(id, &format!("Like {n}"), "Y")]);
        }
        let songs = history.songs();
        assert_eq!(songs.len(), RECENT_RADIOS);
        assert!(!titles(&songs).contains(&"Like 0"));
    }

    #[test]
    fn neither_a_played_song_nor_one_the_station_aired_plays_again() {
        let mut history = History::default();
        let first = seed("First", "Z");
        history.air(first.clone());
        let played = song('a', "Played", "X");
        history.add_radio(
            &first,
            None,
            vec![played.clone(), song('b', "Later Hit (Radio Edit)", "Band")],
        );
        history.play(&played);
        // The station then airs a song the radio offered, as another release.
        history.air(seed("Later Hit", "Band & Friend"));
        let second = seed("Second", "Z");
        history.air(second.clone());
        history.add_radio(
            &second,
            None,
            vec![
                song('c', "Played - Remastered", "X"),
                song('d', "Fresh", "W"),
            ],
        );
        assert_eq!(titles(&history.songs()), ["Fresh"]);
    }

    #[test]
    fn breaks_start_over_once_everything_has_played_but_skip_aired_songs() {
        let mut history = History::default();
        let aired = seed("Aired", "Z");
        history.air(aired.clone());
        let own = song('a', "Aired", "Z");
        let other = song('b', "Other", "Y");
        history.add_radio(&aired, None, vec![own, other.clone()]);
        history.play(&other);
        assert_eq!(titles(&history.songs()), ["Other"]);
    }

    #[test]
    fn a_seed_is_sent_once_until_the_song_changes() {
        let music = BreakMusic::default();
        let mut seeds = music.seeds.subscribe();
        let seed = Seed {
            artist: "Astrid Suryanto".into(),
            title: "All I Want".into(),
        };
        music.seed(seed.clone());
        assert!(seeds.has_changed().unwrap());
        seeds.mark_unchanged();
        music.seed(seed);
        assert!(!seeds.has_changed().unwrap());
    }
}
