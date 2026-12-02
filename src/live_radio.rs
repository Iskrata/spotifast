//! Live internet radio: one station's stream, played through Spotifast's own
//! output so the equalizer and every visualiser follow it as they follow
//! Spotify. It never plays at the same time as Spotify: starting the radio
//! pauses Spotify, and playing anything from Spotify leaves the radio.
//!
//! The station broadcasts through Triton Digital, whose stream comes with a
//! sideband of cue points: each song as it starts and as it ends, and each
//! advert. The cues name the song on air, and an advert cue starts a break
//! that lasts until the next song's cue. A break already on when the radio
//! connects sent its advert cue before, so it is read from the station's
//! now-playing answer instead: a song that has ended with no other started
//! (see `on_air`). Through a break the station is crossfaded out for
//! Spotify's song radio for the song it played last (see
//! [`crate::break_music`]), or for silence when there is none. News and
//! talk carry no cues and stay
//! audible. Every cue is stamped with its place in this connection's
//! stream, and is applied to the decoded sound at that place, so a break
//! starts and ends with the station's own.

use std::collections::VecDeque;
use std::io::BufRead;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use librespot_playback::audio_backend::Sink;
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::mixer::VolumeGetter;
use librespot_playback::mixer::mappings::MappedCtrl;
use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use serde::Deserialize;
use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::{MediaSourceStream, ReadOnlySource};
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

use crate::backend::Waker;
use crate::resample::Resampler;
use crate::settings::ProxyConfig;

/// A station Spotifast can play: a Triton Digital mount with cue points.
#[derive(Debug, PartialEq, Eq)]
pub struct Station {
    pub name: &'static str,
    /// The Triton mount; its stream with cues is `{mount}_SC` and the cues
    /// themselves are `{mount}_SBM`, on the server the stream lands on.
    pub mount: &'static str,
    /// Where the stream's address is asked for; tests point it elsewhere.
    pub directory: &'static str,
    pub logo: &'static str,
}

impl Station {
    /// The break music's seed for a song the station puts on air. The
    /// station's own jingles are credited to the station and are no song:
    /// music chosen by one has nothing to do with what the station plays.
    fn seed(&self, artist: &str, title: &str) -> Option<crate::break_music::Seed> {
        (!title.is_empty() && !artist.eq_ignore_ascii_case(self.name)).then(|| {
            crate::break_music::Seed {
                artist: artist.to_string(),
                title: title.to_string(),
            }
        })
    }
}

/// Radio Nova, Sofia: its website's 128 kbps AAC-LC stream.
pub const RADIO_NOVA: Station = Station {
    name: "Radio Nova",
    mount: "RADIO_NOVAAAC_H",
    directory: "https://playerservices.streamtheworld.com/api/livestream-redirect/",
    logo: "https://media.metacast.eu/pictures/05_2021/Ws5JjPdSiBDnfyVE70Hq-67892.png",
};

/// The song on air when a stream connects, before its first cue.
const NOW_PLAYING: &str = "https://np.tritondigital.com/public/nowplaying";
/// How long the stream may send nothing before it is reopened.
const STREAM_TIMEOUT: Duration = Duration::from_secs(15);
/// How long the cues may be quiet before their connection is reopened. News
/// carries none, and a long song only two, so this is generous.
const CUE_TIMEOUT: Duration = Duration::from_secs(600);
/// Longer than the pause between one song's end and the next one's start
/// (up to ten seconds on air): a song over for longer has given way to a
/// break.
const SEGUE: Duration = Duration::from_secs(20);
/// Longer than most songs: how long a song cue that gives no length names
/// the song on air.
const MAX_SONG: Duration = Duration::from_secs(8 * 60);
/// Longer than any advert break: a break whose closing cue went missing
/// hands back to the station.
const MAX_AD_BREAK: Duration = Duration::from_secs(8 * 60);
/// How long the station and the break cross over, each way.
const CROSSFADE: Duration = Duration::from_millis(400);
/// How long to wait before reconnecting a stream that failed or ended.
const RETRY_AFTER: Duration = Duration::from_secs(3);
/// How often a sleeping thread looks whether it should stop.
const STOP_POLL: Duration = Duration::from_millis(200);

/// What the radio is doing, for the interface.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RadioState {
    /// The radio is the playback surface, playing or paused.
    pub on: bool,
    pub playing: bool,
    /// Connecting, or waiting for the first sound.
    pub loading: bool,
    pub artist: String,
    pub song: String,
    /// An advert break is on: the station is replaced until it ends.
    pub ad_break: bool,
}

impl RadioState {
    /// The bar's title and byline: the song and its artist, the song the
    /// break music plays through a break, the break as `ad_break` while it
    /// plays none, or the station alone.
    pub fn title_and_byline(
        &self,
        station: &Station,
        ad_break: &str,
        break_song: Option<&crate::break_music::BreakSong>,
    ) -> (String, String) {
        if self.ad_break {
            return match break_song.cloned() {
                Some(song) if !song.artist.is_empty() => (
                    song.title,
                    format!("{} \u{b7} {}", song.artist, station.name),
                ),
                Some(song) => (song.title, station.name.to_string()),
                None => (ad_break.to_string(), station.name.to_string()),
            };
        }
        match (self.song.is_empty(), self.artist.is_empty()) {
            (false, false) => (
                self.song.clone(),
                format!("{} \u{b7} {}", self.artist, station.name),
            ),
            (false, true) => (self.song.clone(), station.name.to_string()),
            (true, false) => (self.artist.clone(), station.name.to_string()),
            (true, true) => (station.name.to_string(), String::new()),
        }
    }
}

/// The pictures the interface shows for the radio.
#[derive(Debug, PartialEq, Eq)]
pub struct RadioArt {
    pub art_url: Option<String>,
    pub art_small: Option<String>,
    /// The station's logo on the cover's corner, while the cover is the
    /// song's own.
    pub badge: Option<String>,
}

impl RadioState {
    /// The song on show as Spotify has it: through a break the song the
    /// break music plays, otherwise the station's song once Spotify has
    /// matched it.
    fn matched(
        &self,
        music: &crate::break_music::BreakMusic,
        break_song: Option<&crate::break_music::BreakSong>,
    ) -> Option<crate::break_music::Matched> {
        if self.ad_break {
            return break_song.map(|song| crate::break_music::Matched {
                uri: song.uri.clone(),
                cover: song.cover.clone(),
            });
        }
        if self.song.is_empty() {
            return None;
        }
        music.matched(&crate::break_music::Seed {
            artist: self.artist.clone(),
            title: self.song.clone(),
        })
    }

    /// The Spotify track of the song on show, to like or add to a playlist.
    pub fn track(
        &self,
        music: &crate::break_music::BreakMusic,
        break_song: Option<&crate::break_music::BreakSong>,
    ) -> Option<String> {
        self.matched(music, break_song)
            .map(|matched| matched.uri)
            .filter(|uri| uri.starts_with("spotify:track:"))
    }

    /// The song's album cover with the station's logo as its badge, once
    /// Spotify has matched the song, and through a break the cover of the
    /// song the break music plays; the logo alone otherwise.
    pub fn art(
        &self,
        station: &Station,
        music: &crate::break_music::BreakMusic,
        break_song: Option<&crate::break_music::BreakSong>,
    ) -> RadioArt {
        let cover = self
            .matched(music, break_song)
            .map(|matched| matched.cover)
            .filter(|cover| cover.art_url.is_some() || cover.art_small.is_some());
        let logo = station.logo.to_string();
        match cover {
            Some(cover) => RadioArt {
                art_url: cover.art_url,
                art_small: cover.art_small,
                badge: Some(logo),
            },
            None => RadioArt {
                art_url: Some(logo.clone()),
                art_small: Some(logo),
                badge: None,
            },
        }
    }
}

/// How the radio reaches the output, taken from the Spotify engine's config.
pub struct OutputConfig {
    pub device: Option<String>,
    pub buffer_ms: u32,
    pub tap: Arc<crate::vis::AudioTap>,
    pub eq: crate::eq::SharedEq,
    /// What plays through advert breaks.
    pub break_music: Arc<crate::break_music::BreakMusic>,
}

/// The radio's volume, on Spotify's 0 to 65535 scale and curve.
#[derive(Clone)]
struct Volume(Arc<AtomicU16>);

impl VolumeGetter for Volume {
    fn attenuation_factor(&self) -> f64 {
        crate::player::VOLUME_CTRL.to_mapped(self.0.load(Ordering::Relaxed))
    }
}

pub struct LiveRadio {
    station: &'static Station,
    state: Arc<Mutex<RadioState>>,
    volume: Volume,
    output: OutputConfig,
    waker: Waker,
    /// Set to end the threads of the stream playing now.
    stop: Option<Arc<AtomicBool>>,
}

impl LiveRadio {
    pub fn new(station: &'static Station, output: OutputConfig, volume: u16, waker: Waker) -> Self {
        Self {
            station,
            state: Arc::default(),
            volume: Volume(Arc::new(AtomicU16::new(volume))),
            output,
            waker,
            stop: None,
        }
    }

    pub fn station(&self) -> &'static Station {
        self.station
    }

    pub fn break_music(&self) -> Arc<crate::break_music::BreakMusic> {
        Arc::clone(&self.output.break_music)
    }

    pub fn state(&self) -> RadioState {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub fn is_on(&self) -> bool {
        self.state().on
    }

    /// Puts `song` by `artist` on air, as the station's cues would.
    #[cfg(test)]
    pub(crate) fn set_on_air(&self, artist: &str, song: &str) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.artist = artist.to_string();
        state.song = song.to_string();
    }

    pub fn volume(&self) -> u16 {
        self.volume.0.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, volume: u16) {
        self.volume.0.store(volume, Ordering::Relaxed);
    }

    /// Starts the stream through `proxy`.
    pub fn play(&mut self, proxy: &ProxyConfig) -> Result<(), String> {
        let stream_http = crate::http::build_blocking(proxy, STREAM_TIMEOUT)?;
        let cue_http = crate::http::build_blocking(proxy, CUE_TIMEOUT)?;
        self.end_stream();
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            state.on = true;
            state.playing = true;
            state.loading = true;
        }
        let stop = Arc::new(AtomicBool::new(false));
        self.stop = Some(Arc::clone(&stop));
        let radio = Radio {
            station: self.station,
            stream_http,
            cue_http,
            stop,
            state: Arc::clone(&self.state),
            break_music: Arc::clone(&self.output.break_music),
            waker: self.waker.clone(),
            ear: None,
            last_song: Arc::default(),
        };
        let radio = match crate::song_id::recognizer() {
            Some(recognizer) => {
                let ear = Arc::new(crate::song_id::Ear::new(SAMPLE_RATE));
                let radio = Radio {
                    ear: Some(Arc::clone(&ear)),
                    ..radio
                };
                let shower = radio.clone();
                crate::song_id::listen(recognizer, ear, Arc::clone(&radio.stop), move |shown| {
                    shower.show_recognised(shown);
                });
                radio
            }
            None => radio,
        };
        let output = self.output();
        thread::Builder::new()
            .name("live-radio".into())
            .spawn(move || {
                // librespot's sinks stay on the thread that made them.
                let sink = crate::player::own_output(output);
                radio.run(sink);
            })
            .map(|_| ())
            .map_err(|error| format!("could not start the radio: {error}"))
    }

    /// Pauses: a live stream cannot hold its place, so the stream closes
    /// and Play opens it again at the live edge.
    pub fn pause(&mut self) {
        self.end_stream();
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.playing = false;
        state.loading = false;
    }

    /// Leaves the radio for Spotify.
    pub fn leave(&mut self) {
        self.end_stream();
        *self.state.lock().unwrap_or_else(PoisonError::into_inner) = RadioState::default();
    }

    fn end_stream(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ad_break = false;
    }

    fn output(&self) -> crate::player::OwnOutput {
        let report: crate::sink::ErrorHook = Arc::new(|message: String| {
            log::warn!("live radio output: {message}");
        });
        crate::player::OwnOutput {
            device: self.output.device.clone(),
            buffer_ms: self.output.buffer_ms,
            report,
            // The engine saves the device's id when a name opens it; the
            // radio opens whatever the setting holds.
            on_device: None,
            volume: Box::new(self.volume.clone()),
            ceiling: Box::new(self.volume.clone()),
            audio: crate::sink::AudioControl::new(self.output.buffer_ms),
            tap: Arc::clone(&self.output.tap),
            eq: Arc::clone(&self.output.eq),
            // Radio carries no loudness factor; the tap sees it as it is.
            normalisation: Arc::new(AtomicU64::new(1.0f64.to_bits())),
        }
    }
}

impl Drop for LiveRadio {
    fn drop(&mut self) {
        self.end_stream();
    }
}

/// Sleeps for `length`, or less once `stop` is set. Returns whether to stop.
fn wait(stop: &AtomicBool, length: Duration) -> bool {
    let mut left = length;
    while !left.is_zero() {
        if stop.load(Ordering::Relaxed) {
            return true;
        }
        let step = left.min(STOP_POLL);
        thread::sleep(step);
        left -= step;
    }
    stop.load(Ordering::Relaxed)
}

/// A cue point: what the station puts on air.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Cue {
    Song { artist: String, title: String },
    Advert,
}

/// Cues waiting for the audio they mark to be heard, by their place in the
/// stream in milliseconds, each with when it went on air and for how long
/// (`Aired`).
type Pending = Arc<Mutex<VecDeque<(u64, Cue, Aired)>>>;

/// When a cue went on air, in Unix milliseconds, and how long it lasts in
/// milliseconds, if the cue says.
type Aired = Option<(u64, u64)>;

/// One play of the radio, owned by its stream thread.
#[derive(Clone)]
struct Radio {
    station: &'static Station,
    stream_http: reqwest::blocking::Client,
    cue_http: reqwest::blocking::Client,
    stop: Arc<AtomicBool>,
    state: Arc<Mutex<RadioState>>,
    break_music: Arc<crate::break_music::BreakMusic>,
    waker: Waker,
    /// Listens for the song when the station names none, where the
    /// platform can recognise songs (`crate::song_id`).
    ear: Option<Arc<crate::song_id::Ear>>,
    /// The last song cue and when it went on air: the station announces a
    /// song again as it ends, with a later start.
    last_song: Arc<Mutex<Option<(Cue, u64)>>>,
}

impl Radio {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn update(&self, change: impl FnOnce(&mut RadioState)) {
        // A stream told to stop no longer speaks for the radio: a newer one may.
        if self.stopped() {
            return;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let before = state.clone();
        change(&mut state);
        if *state != before {
            let changed = state.song != before.song || state.artist != before.artist;
            let seed = changed
                .then(|| self.station.seed(&state.artist, &state.song))
                .flatten();
            drop(state);
            if let Some(seed) = seed {
                self.break_music.seed(seed);
            }
            self.waker.wake();
        }
    }

    /// Shows what `cue` puts on air, and until when it names the song.
    fn apply(&self, cue: Cue, aired: Aired) {
        self.announce(&cue, aired);
        self.update(|state| {
            state.ad_break = cue == Cue::Advert;
            if let Cue::Song { artist, title } = cue {
                state.artist = artist;
                state.song = title;
            }
        });
    }

    /// Tells the ear until when a station cue names the song on air: a song
    /// until shortly after its end, a cue without a length until any
    /// song's end, and the station's own jingle or a break never. The cue
    /// that repeats a song as it ends names it only until shortly after.
    fn announce(&self, cue: &Cue, aired: Aired) {
        let Some(ear) = &self.ear else {
            return;
        };
        let names_song = matches!(cue, Cue::Song { artist, title } if self.station.seed(artist, title).is_some());
        let mut last_song = self
            .last_song
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let ended = aired.is_some_and(|(start_ms, _)| {
            last_song
                .as_ref()
                .is_some_and(|(last, last_start)| last == cue && *last_start != start_ms)
        });
        *last_song = match (cue, aired) {
            (Cue::Song { .. }, Some((start_ms, _))) => Some((cue.clone(), start_ms)),
            _ => None,
        };
        let until = match aired {
            _ if !names_song => 0,
            Some((start_ms, _)) if ended => start_ms,
            Some((start_ms, length_ms)) => start_ms.saturating_add(length_ms),
            None => unix_ms() + MAX_SONG.as_millis() as u64,
        };
        ear.announce(until.saturating_add(SEGUE.as_millis() as u64));
    }

    /// Shows the song the ear recognised, unless a station cue named one
    /// or a break began since it listened.
    fn show_recognised(&self, shown: crate::song_id::Shown) {
        let announced = self
            .ear
            .as_ref()
            .is_some_and(|ear| !ear.unannounced(unix_ms()));
        if announced {
            return;
        }
        self.update(|state| {
            if state.ad_break {
                return;
            }
            match shown {
                crate::song_id::Shown::Song(song) => {
                    state.artist = song.artist;
                    state.song = song.title;
                }
                crate::song_id::Shown::Nothing => {
                    state.artist.clear();
                    state.song.clear();
                }
            }
        });
    }

    /// Plays the station until stopped, reconnecting when the stream drops.
    fn run(self, mut sink: Box<dyn Sink>) {
        let mut started = false;
        while !self.stopped() {
            let result = self.play_once(sink.as_mut(), &mut started);
            if self.stopped() {
                break;
            }
            match result {
                Ok(()) => log::info!("live radio: the stream ended; reconnecting"),
                Err(error) => log::warn!("live radio: {error}; reconnecting"),
            }
            self.update(|state| state.loading = true);
            if wait(&self.stop, RETRY_AFTER) {
                break;
            }
        }
        if started && let Err(error) = sink.stop() {
            log::warn!("live radio: could not stop the output: {error}");
        }
    }

    fn play_once(&self, sink: &mut dyn Sink, started: &mut bool) -> Result<(), String> {
        let id = sideband_id();
        let response = self
            .stream_http
            .get(format!(
                "{}{}_SC",
                self.station.directory, self.station.mount
            ))
            .query(&[("sbmid", id.as_str())])
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| format!("could not open the stream: {}", error.without_url()))?;
        // The cues come from the server the stream landed on, for this id.
        let mut cues_url = response.url().clone();
        cues_url.set_path(&format!("/{}_SBM", self.station.mount));
        if let Some(ear) = &self.ear {
            ear.forget();
            ear.announce(0);
        }
        let pending = Pending::default();
        let connection = Arc::new(AtomicBool::new(false));
        let _closing = SetOnDrop(Arc::clone(&connection));
        self.spawn_cues(cues_url, Arc::clone(&pending), Arc::clone(&connection));

        let source =
            MediaSourceStream::new(Box::new(ReadOnlySource::new(response)), Default::default());
        let mut hint = Hint::new();
        hint.with_extension("aac");
        let mut format = symphonia::default::get_probe()
            .format(
                &hint,
                source,
                &FormatOptions::default(),
                &MetadataOptions::default(),
            )
            .map_err(|error| format!("unreadable stream: {error}"))?
            .format;
        let track = format
            .default_track()
            .ok_or_else(|| "the stream has no audio".to_string())?;
        let track_id = track.id;
        let mut decoder = symphonia::default::get_codecs()
            .make(&track.codec_params, &DecoderOptions::default())
            .map_err(|error| format!("unsupported stream: {error}"))?;
        let mut stereo = Stereo::default();
        let mut converter = Converter::new(None);
        let mut mix = BreakMix::new(Arc::clone(&self.break_music));
        // Milliseconds of this connection's stream decoded, which is how
        // its cues are stamped.
        let mut decoded_ms = 0.0f64;
        let mut break_since: Option<Instant> = None;
        while !self.stopped() {
            let packet = match format.next_packet() {
                Ok(packet) => packet,
                Err(DecodeError::IoError(error))
                    if error.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    return Ok(());
                }
                Err(error) => return Err(format!("stream read failed: {error}")),
            };
            if packet.track_id() != track_id {
                continue;
            }
            let decoded = match decoder.decode(&packet) {
                Ok(decoded) => decoded,
                // A damaged frame is skipped, as every player does.
                Err(DecodeError::DecodeError(error)) => {
                    log::debug!("live radio: skipped a frame: {error}");
                    continue;
                }
                Err(error) => return Err(format!("decoding failed: {error}")),
            };
            let spec = *decoded.spec();
            let mut buffer = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
            buffer.copy_interleaved_ref(decoded);
            let mut samples = stereo.convert(buffer.samples(), spec.channels.count(), spec.rate);
            // A cue applies to the sound at its place: this packet's start.
            for (cue, aired) in due(&pending, decoded_ms as u64) {
                let advert = cue == Cue::Advert;
                if advert != break_since.is_some() {
                    log::info!(
                        "live radio: advert break {}",
                        if advert { "started" } else { "over" }
                    );
                    break_since = advert.then(Instant::now);
                }
                if advert && let Some(ear) = &self.ear {
                    ear.forget();
                }
                self.apply(cue, aired);
            }
            if break_since.is_some_and(|since| since.elapsed() > MAX_AD_BREAK) {
                log::warn!("live radio: no cue ended the advert break; back to the station");
                break_since = None;
                self.update(|state| state.ad_break = false);
            }
            decoded_ms += buffer.samples().len() as f64 * 1000.0
                / (f64::from(spec.rate.max(1)) * spec.channels.count().max(1) as f64);
            // The ear hears the station alone: never the adverts, nor the
            // music that plays over them.
            if break_since.is_none()
                && let Some(ear) = &self.ear
            {
                ear.hear(&samples);
            }
            mix.mix(&mut samples, break_since.is_some());
            if samples.is_empty() {
                continue;
            }
            if !*started {
                sink.start()
                    .map_err(|error| format!("could not start the output: {error}"))?;
                *started = true;
            }
            sink.write(AudioPacket::Samples(samples), &mut converter)
                .map_err(|error| format!("the output failed: {error}"))?;
            self.update(|state| state.loading = false);
        }
        Ok(())
    }

    /// Reads this connection's cues until it closes, and first the song
    /// already on air.
    fn spawn_cues(&self, url: reqwest::Url, pending: Pending, connection: Arc<AtomicBool>) {
        let http = self.cue_http.clone();
        let station = self.station;
        let (stop, state, music, waker) = (
            Arc::clone(&self.stop),
            Arc::clone(&self.state),
            Arc::clone(&self.break_music),
            self.waker.clone(),
        );
        let announcer = self.clone();
        let spawned = thread::Builder::new()
            .name("live-radio-cues".into())
            .spawn(move || {
                let closed = || stop.load(Ordering::Relaxed) || connection.load(Ordering::Relaxed);
                // The sideband first repeats the last song cue, which during
                // a break joined late is the song's end: not the next song.
                let mut repeated = None;
                if let Some(on_air) = now_playing(&http, station.mount)
                    && !closed()
                {
                    if on_air.between_songs {
                        log::info!("live radio: joined between songs, in an advert break");
                        pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .push_back((0, Cue::Advert, None));
                        repeated = Some(on_air.song.clone());
                    }
                    announcer.announce(&on_air.song, on_air.aired);
                    if show_on_air(&state, station, &music, on_air.song) {
                        waker.wake();
                    }
                }
                while !closed() {
                    if let Err(error) = read_cues(&http, &url, &pending, &closed, &mut repeated) {
                        log::debug!("live radio: cues interrupted: {error}");
                    }
                    if closed() || wait(&connection, RETRY_AFTER) {
                        return;
                    }
                }
            });
        if let Err(error) = spawned {
            log::warn!("live radio: could not read its cues: {error}");
        }
    }
}

/// Shows the song Triton says is on air until the first cue names one, and
/// chooses the break music by it: a break joined late hears no song cue
/// until it ends. Says whether anything changed.
fn show_on_air(
    state: &Mutex<RadioState>,
    station: &Station,
    music: &crate::break_music::BreakMusic,
    song: Cue,
) -> bool {
    let Cue::Song { artist, title } = song else {
        return false;
    };
    let mut state = state.lock().unwrap_or_else(PoisonError::into_inner);
    if !state.song.is_empty() {
        return false;
    }
    let seed = station.seed(&artist, &title);
    state.artist = artist;
    state.song = title;
    drop(state);
    if let Some(seed) = seed {
        music.seed(seed);
    }
    true
}

/// Sets its flag when dropped: the stream connection has closed.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Takes the cues whose place in the stream has been reached, in order.
fn due(pending: &Mutex<VecDeque<(u64, Cue, Aired)>>, heard_ms: u64) -> Vec<(Cue, Aired)> {
    let mut pending = pending.lock().unwrap_or_else(PoisonError::into_inner);
    let mut due = Vec::new();
    while pending.front().is_some_and(|(at, _, _)| *at <= heard_ms) {
        if let Some((_, cue, aired)) = pending.pop_front() {
            due.push((cue, aired));
        }
    }
    due
}

/// A fresh sideband id in UUID form, as Triton's own players send.
fn sideband_id() -> String {
    let bytes: [u8; 16] = rand::random();
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-4{}-a{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[13..16],
        &hex[17..20],
        &hex[20..32]
    )
}

/// One server-sent event of the sideband.
#[derive(Debug, Deserialize)]
struct CueEvent {
    #[serde(rename = "type")]
    kind: String,
    name: String,
    /// The cue's place in this connection's stream, in milliseconds.
    timestamp: u64,
    #[serde(default)]
    parameters: CueParameters,
}

#[derive(Debug, Default, Deserialize)]
struct CueParameters {
    #[serde(default)]
    cue_title: String,
    #[serde(default)]
    track_artist_name: String,
    /// When the cue went on air, in Unix milliseconds.
    #[serde(default)]
    cue_time_start: String,
    /// How long it lasts, in seconds.
    #[serde(default)]
    cue_time_duration: String,
}

/// The cue an event announces, with its place in the stream and when it
/// went on air for how long. A cue over
/// for longer than any break says nothing of what is on air: the sideband
/// opens by replaying the station's last cue, however old (1 December
/// 2026: a 40 second jingle from three hours before, through a show the
/// station does not announce).
fn parse_cue(data: &str, now_ms: u64) -> Option<(u64, Cue, Aired)> {
    let event: CueEvent = serde_json::from_str(data).ok()?;
    if event.kind != "onCuePoint" {
        return None;
    }
    let start_ms = event.parameters.cue_time_start.trim().parse::<u64>();
    let length_ms = event
        .parameters
        .cue_time_duration
        .trim()
        .parse::<f64>()
        .map(|seconds| (seconds * 1000.0) as u64);
    let aired = match (start_ms, length_ms) {
        (Ok(start_ms), Ok(length_ms)) => Some((start_ms, length_ms)),
        _ => None,
    };
    if aired
        .is_some_and(|(start_ms, length_ms)| long_over(start_ms.saturating_add(length_ms), now_ms))
    {
        log::debug!(
            "live radio: skipped a cue long over: {:?}",
            event.parameters.cue_title
        );
        return None;
    }
    let cue = match event.name.as_str() {
        "ad" => Cue::Advert,
        "track" => Cue::Song {
            artist: unescape(&event.parameters.track_artist_name),
            title: unescape(&event.parameters.cue_title),
        },
        _ => return None,
    };
    Some((event.timestamp, cue, aired))
}

/// Reads server-sent events from `url` until the connection ends. The
/// first cue is dropped if it is `repeated`.
fn read_cues(
    http: &reqwest::blocking::Client,
    url: &reqwest::Url,
    pending: &Mutex<VecDeque<(u64, Cue, Aired)>>,
    closed: &dyn Fn() -> bool,
    repeated: &mut Option<Cue>,
) -> Result<(), String> {
    let response = http
        .get(url.clone())
        .header(reqwest::header::ACCEPT, "text/event-stream")
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .map_err(|error| error.without_url().to_string())?;
    let mut data = String::new();
    for line in std::io::BufReader::new(response).lines() {
        let line = line.map_err(|error| error.to_string())?;
        if closed() {
            return Ok(());
        }
        if let Some(part) = line.strip_prefix("data:") {
            data.push_str(part);
            data.push('\n');
        } else if line.trim().is_empty() && !data.is_empty() {
            if let Some(cue) = parse_cue(&data, unix_ms())
                && repeated.take().is_none_or(|song| song != cue.1)
            {
                log::debug!("live radio: cue {cue:?}");
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push_back(cue);
            }
            data.clear();
        }
    }
    Ok(())
}

/// What Triton's now-playing answer says is on air.
#[derive(Debug, PartialEq)]
struct OnAir {
    /// The song it last announced.
    song: Cue,
    /// That song is over and no other has started: the radio joined an
    /// advert break, whose own cue went out before it connected.
    between_songs: bool,
    /// When that announcement went on air and how long the song lasts: no
    /// longer than that if it announced the song's end, or no length known.
    aired: Aired,
}

/// One announcement of Triton's now-playing answer.
struct Announcement {
    song: Cue,
    start_ms: u64,
    length_ms: u64,
}

/// What Triton last announced on `mount`.
fn now_playing(http: &reqwest::blocking::Client, mount: &str) -> Option<OnAir> {
    let body = http
        .get(NOW_PLAYING)
        .query(&[
            ("mountName", mount),
            ("numberToFetch", "2"),
            ("eventType", "track"),
        ])
        .send()
        .and_then(reqwest::blocking::Response::error_for_status)
        .and_then(reqwest::blocking::Response::text)
        .ok()?;
    on_air(&body, unix_ms())
}

/// The time now, in Unix milliseconds, as Triton stamps its cues.
pub(crate) fn unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64)
}

/// Something that ended at `end_ms` has been over for longer than any
/// advert break: it says nothing of what is on air at `now_ms`.
fn long_over(end_ms: u64, now_ms: u64) -> bool {
    now_ms.saturating_sub(end_ms) > MAX_AD_BREAK.as_millis() as u64
}

/// Reads the answer's latest two announcements, newest first. The station
/// announces every song twice: as it starts and as it ends. An advert break
/// comes after a song's end, or cuts a song short without one, and its own
/// cue is only sent as it starts. An announcement over for longer than any
/// break says nothing of what is on air now: a presenter's show, say, which
/// the station does not announce.
fn on_air(body: &str, now_ms: u64) -> Option<OnAir> {
    let mut announcements = body.split("<nowplaying-info ").skip(1).filter_map(|entry| {
        let ms = |name| {
            xml_property(entry, name)
                .and_then(|value| value.parse::<f64>().ok())
                .map(|value| value as u64)
        };
        Some(Announcement {
            song: Cue::Song {
                artist: xml_property(entry, "track_artist_name").unwrap_or_default(),
                title: xml_property(entry, "cue_title")?,
            },
            start_ms: ms("cue_time_start").unwrap_or(now_ms),
            length_ms: ms("cue_time_duration").map_or(u64::MAX, |seconds| seconds * 1000),
        })
    });
    let latest = announcements.next()?;
    let since = now_ms.saturating_sub(latest.start_ms);
    let ended = announcements
        .next()
        .is_some_and(|before| before.song == latest.song);
    let overran = since > latest.length_ms.saturating_add(SEGUE.as_millis() as u64);
    let end_ms = if ended {
        latest.start_ms
    } else {
        latest.start_ms.saturating_add(latest.length_ms)
    };
    if long_over(end_ms, now_ms) {
        return None;
    }
    Some(OnAir {
        between_songs: since > SEGUE.as_millis() as u64 && (ended || overran),
        song: latest.song,
        aired: match (ended, latest.length_ms) {
            (true, _) => Some((latest.start_ms, 0)),
            (false, u64::MAX) => None,
            (false, length_ms) => Some((latest.start_ms, length_ms)),
        },
    })
}

/// A `<property name="…"><![CDATA[…]]></property>` of Triton's now-playing
/// answer: the only shape it uses, so no XML parser is needed.
fn xml_property(body: &str, name: &str) -> Option<String> {
    let start = body.find(&format!("<property name=\"{name}\"><![CDATA["))?;
    let rest = &body[start..];
    let rest = &rest[rest.find("<![CDATA[")? + "<![CDATA[".len()..];
    let value = unescape(rest[..rest.find("]]>")?].trim());
    (!value.is_empty()).then_some(value)
}

/// Undoes the HTML escapes Triton leaves in names, as in `Chus &amp; Ceballos`.
fn unescape(text: &str) -> String {
    text.trim()
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// What reaches the output: the station, or through a break the break
/// music, crossing over in [`CROSSFADE`] each way.
struct BreakMix {
    music: Arc<crate::break_music::BreakMusic>,
    /// How far over to the break the output is, from 0 (the station) to 1.
    blend: f64,
}

impl BreakMix {
    fn new(music: Arc<crate::break_music::BreakMusic>) -> Self {
        Self { music, blend: 0.0 }
    }

    /// Mixes interleaved stereo `samples` of the station toward the break
    /// while `in_break`, and back once it is over.
    fn mix(&mut self, samples: &mut [f64], in_break: bool) {
        let target = if in_break { 1.0 } else { 0.0 };
        if self.blend == 0.0 && target == 0.0 {
            return;
        }
        if self.blend == 0.0 {
            self.music.start();
        }
        let mut music = vec![0.0; samples.len()];
        self.music.take(&mut music);
        let step = 1.0 / (CROSSFADE.as_secs_f64() * f64::from(SAMPLE_RATE));
        let frames = samples.as_chunks_mut::<{ NUM_CHANNELS as usize }>().0;
        let fills = music.as_chunks::<{ NUM_CHANNELS as usize }>().0;
        for (frame, fill) in frames.iter_mut().zip(fills) {
            self.blend = if target > self.blend {
                (self.blend + step).min(target)
            } else {
                (self.blend - step).max(target)
            };
            if self.blend == 0.0 {
                continue;
            }
            // Equal-power, so the crossing does not dip in loudness; fully
            // over, the station is gone exactly, not to a rounding error.
            let (station, break_music) = if self.blend >= 1.0 {
                (0.0, 1.0)
            } else {
                let angle = self.blend * std::f64::consts::FRAC_PI_2;
                (angle.cos(), angle.sin())
            };
            frame[0] = frame[0] * station + fill[0] * break_music;
            frame[1] = frame[1] * station + fill[1] * break_music;
        }
        if self.blend == 0.0 {
            self.music.stop();
        }
    }
}

impl Drop for BreakMix {
    /// A stream that closes through a break leaves no music playing.
    fn drop(&mut self) {
        if self.blend > 0.0 {
            self.music.stop();
        }
    }
}

/// Brings decoded audio to the output's format: stereo at Spotify's rate.
#[derive(Default)]
struct Stereo {
    resampler: Option<(u32, Option<Resampler>)>,
}

impl Stereo {
    fn convert(&mut self, interleaved: &[f32], channels: usize, rate: u32) -> Vec<f64> {
        let channels = channels.max(1);
        let stereo: Vec<f32> = interleaved
            .chunks_exact(channels)
            .flat_map(|frame| {
                let left = frame[0];
                let right = frame.get(1).copied().unwrap_or(left);
                [left, right]
            })
            .collect();
        if self
            .resampler
            .as_ref()
            .is_none_or(|(from, _)| *from != rate)
        {
            self.resampler = Some((
                rate,
                Resampler::new(rate, SAMPLE_RATE, NUM_CHANNELS as usize),
            ));
        }
        let samples = match self
            .resampler
            .as_mut()
            .and_then(|(_, resampler)| resampler.as_mut())
        {
            Some(resampler) => resampler.process(&stereo),
            None => stereo,
        };
        samples.into_iter().map(f64::from).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two events as Triton's sideband sent them, each `data:` line of the
    /// JSON joined as `read_cues` joins them.
    const ADVERT: &str = "{\n\t\"type\" : \"onCuePoint\",\n\t\"name\" : \"ad\",\n\t\"timestamp\" : 2043658,\n\t\"parameters\" : {\n\t\t\"ad_count\" : \"1\",\n\t\t\"ad_type\" : \"insert\",\n\t\t\"cue_id\" : \"27a53978-ddff-4c0d-ad69-5a3abe77e2a8\",\n\t\t\"cue_time_duration\" : \"4.9633\",\n\t\t\"cue_time_start\" : \"1792145907857\",\n\t\t\"cue_title\" : \"AD_INSERTION\"\n\t}\n}\n";
    const SONG: &str = "{\n\t\"type\" : \"onCuePoint\",\n\t\"name\" : \"track\",\n\t\"timestamp\" : 1620451,\n\t\"parameters\" : {\n\t\t\"cue_id\" : \"e2bfaa06-4915-47e9-857d-832a76dbedb0\",\n\t\t\"cue_time_duration\" : \"227.3176\",\n\t\t\"cue_time_start\" : \"1792145484562\",\n\t\t\"cue_title\" : \"All I Want\",\n\t\t\"program_id\" : \"F3139\",\n\t\t\"track_artist_name\" : \"Chus &amp; Ceballos, Astrid Suryanto\"\n\t}\n}\n";

    /// A moment while `ADVERT` and `SONG` were on air, in Unix milliseconds.
    const AIRED: u64 = 1_792_145_910_000;
    /// The event the sideband opened with on 1 December 2026 at 23:03: the
    /// station's last cue, a jingle from 20:04.
    const REPLAYED_JINGLE: &str = "{\n\t\"type\" : \"onCuePoint\",\n\t\"name\" : \"track\",\n\t\"timestamp\" : 0,\n\t\"parameters\" : {\n\t\t\"cue_id\" : \"196aa3f4-2747-4524-a756-30b9b6f05402\",\n\t\t\"cue_time_duration\" : \"40.7288\",\n\t\t\"cue_time_start\" : \"1796148296352\",\n\t\t\"cue_title\" : \"Just listen!\",\n\t\t\"program_id\" : \"\",\n\t\t\"track_artist_name\" : \"Radio NOVA\"\n\t}\n}\n";

    #[test]
    fn sideband_cues_name_songs_and_adverts_at_their_place_in_the_stream() {
        assert_eq!(
            parse_cue(ADVERT, AIRED),
            Some((2_043_658, Cue::Advert, Some((1_792_145_907_857, 4_963))))
        );
        assert_eq!(
            parse_cue(SONG, AIRED),
            Some((
                1_620_451,
                Cue::Song {
                    artist: "Chus & Ceballos, Astrid Suryanto".into(),
                    title: "All I Want".into(),
                },
                Some((1_792_145_484_562, 227_317)),
            ))
        );
        assert_eq!(
            parse_cue(
                "{\"type\":\"onMetaData\",\"name\":\"x\",\"timestamp\":1}",
                AIRED
            ),
            None
        );
    }

    #[test]
    fn a_cue_replayed_hours_after_it_aired_says_nothing_of_what_is_on_air() {
        let start = 1_796_148_296_352;
        let jingle = Cue::Song {
            artist: "Radio NOVA".into(),
            title: "Just listen!".into(),
        };
        assert_eq!(parse_cue(REPLAYED_JINGLE, 1_796_158_999_000), None);
        // Inside a break's length after its end, it is still news.
        assert_eq!(
            parse_cue(REPLAYED_JINGLE, start + 40_729 + 7 * 60_000),
            Some((0, jingle, Some((1_796_148_296_352, 40_728))))
        );
        // A cue without its times is taken as it comes.
        assert!(parse_cue(
            "{\"type\":\"onCuePoint\",\"name\":\"track\",\"timestamp\":0,\"parameters\":{\"cue_title\":\"Song\"}}",
            u64::MAX
        )
        .is_some());
    }

    #[test]
    fn a_cue_waits_until_its_sound_is_heard() {
        let pending = Pending::default();
        pending.lock().unwrap().extend([
            (1_000, Cue::Advert, None),
            (
                5_000,
                Cue::Song {
                    artist: String::new(),
                    title: "Next".into(),
                },
                Some((5_000, 4_000)),
            ),
        ]);
        assert!(due(&pending, 999).is_empty());
        assert_eq!(due(&pending, 1_000), vec![(Cue::Advert, None)]);
        assert!(due(&pending, 4_999).is_empty());
        assert_eq!(due(&pending, 9_000).len(), 1);
        assert!(pending.lock().unwrap().is_empty());
    }

    #[test]
    fn a_cue_shows_the_song_or_the_break() {
        let state = Arc::new(Mutex::new(RadioState::default()));
        let radio = Radio {
            station: &RADIO_NOVA,
            stream_http: reqwest::blocking::Client::new(),
            cue_http: reqwest::blocking::Client::new(),
            stop: Arc::default(),
            state: Arc::clone(&state),
            break_music: Arc::default(),
            waker: Waker::default(),
            ear: None,
            last_song: Arc::default(),
        };
        radio.apply(Cue::Advert, None);
        assert!(state.lock().unwrap().ad_break);
        assert_eq!(radio.break_music.seeded(), None);
        radio.apply(parse_cue(SONG, AIRED).unwrap().1, None);
        let state = state.lock().unwrap();
        assert!(!state.ad_break);
        assert_eq!(state.song, "All I Want");
        assert_eq!(
            radio.break_music.seeded(),
            Some(crate::break_music::Seed {
                artist: "Chus & Ceballos, Astrid Suryanto".into(),
                title: "All I Want".into(),
            }),
            "the next break's music follows the song on air"
        );
        drop(state);
        radio.apply(
            Cue::Song {
                artist: "Radio NOVA".into(),
                title: "Just listen!".into(),
            },
            None,
        );
        assert_eq!(
            radio.break_music.seeded().map(|seed| seed.title),
            Some("All I Want".into()),
            "a jingle leaves the music chosen by the last song"
        );
    }

    #[test]
    fn a_recognised_song_shows_only_while_the_station_names_none() {
        use crate::song_id::{Ear, Shown, Song};
        let state = Arc::new(Mutex::new(RadioState::default()));
        let ear = Arc::new(Ear::new(SAMPLE_RATE));
        let radio = Radio {
            station: &RADIO_NOVA,
            stream_http: reqwest::blocking::Client::new(),
            cue_http: reqwest::blocking::Client::new(),
            stop: Arc::default(),
            state: Arc::clone(&state),
            break_music: Arc::default(),
            waker: Waker::default(),
            ear: Some(Arc::clone(&ear)),
            last_song: Arc::default(),
        };
        let recognised = || {
            Shown::Song(Song {
                artist: "Joe Goddard".into(),
                title: "Music Is the Answer".into(),
            })
        };
        let now = unix_ms();
        let song = |title: &str| Cue::Song {
            artist: "Phonique".into(),
            title: title.into(),
        };
        // The station names a song still on air: it wins.
        radio.apply(song("Feel What You Want"), Some((now - 60_000, 120_000)));
        assert!(!ear.unannounced(now));
        radio.show_recognised(recognised());
        assert_eq!(state.lock().unwrap().song, "Feel What You Want");
        // Its own jingle names no song: the ear's song shows.
        radio.apply(
            Cue::Song {
                artist: "Radio NOVA".into(),
                title: "Just listen!".into(),
            },
            Some((now, 40_000)),
        );
        assert!(ear.unannounced(now));
        radio.show_recognised(recognised());
        assert_eq!(state.lock().unwrap().song, "Music Is the Answer");
        assert_eq!(
            radio.break_music.seeded().map(|seed| seed.title),
            Some("Music Is the Answer".into()),
            "a recognised song chooses the break music too"
        );
        // A song over for longer than the pause between songs is no news.
        let start = now - 2 * SEGUE.as_millis() as u64;
        radio.apply(song("Time"), Some((start, SEGUE.as_millis() as u64 - 1)));
        assert!(ear.unannounced(now));
        // Nor is a song the station announces again as it ends, though its
        // length would hold for minutes yet.
        radio.apply(song("Paradise"), Some((now - 120_000, 350_368)));
        assert!(!ear.unannounced(now));
        radio.apply(song("Paradise"), Some((now - 120_000, 350_368)));
        assert!(!ear.unannounced(now), "a repeat of the same cue is no end");
        let ended = now - SEGUE.as_millis() as u64 - 1;
        radio.apply(song("Paradise"), Some((ended, 350_368)));
        assert!(ear.unannounced(now));
        // Through a break the ear's word is not shown.
        radio.apply(Cue::Advert, None);
        radio.show_recognised(Shown::Nothing);
        assert_eq!(state.lock().unwrap().song, "Paradise");
        radio.update(|state| state.ad_break = false);
        radio.show_recognised(Shown::Nothing);
        assert_eq!(state.lock().unwrap().song, "");
    }

    /// One second of the station, as a constant level on both channels.
    /// The song's own cover shows once Spotify has matched it, with the
    /// station's logo on its corner; before then, and through a break, the
    /// logo alone.
    /// The song on show is the Spotify track it was matched to, so it can
    /// be liked: the station's song once matched, never another song's
    /// match, and through a break the song the break music plays.
    #[test]
    fn the_song_on_air_is_its_spotify_track_once_matched() {
        let music = crate::break_music::BreakMusic::default();
        let mut state = RadioState {
            artist: "V:RGO".into(),
            song: "OKAY".into(),
            ..RadioState::default()
        };
        assert_eq!(state.track(&music, None), None);

        let matched = |uri: &str| crate::break_music::Matched {
            uri: uri.into(),
            cover: crate::break_music::Cover::default(),
        };
        music.set_matched(
            &crate::break_music::Seed {
                artist: "Someone Else".into(),
                title: "OKAY".into(),
            },
            matched("spotify:track:other"),
        );
        assert_eq!(state.track(&music, None), None, "another song's match");

        let seed = crate::break_music::Seed {
            artist: state.artist.clone(),
            title: state.song.clone(),
        };
        music.set_matched(&seed, matched("spotify:track:okay"));
        assert_eq!(
            state.track(&music, None).as_deref(),
            Some("spotify:track:okay")
        );

        state.ad_break = true;
        assert_eq!(state.track(&music, None), None, "a break with no music");
        let break_song = crate::break_music::BreakSong {
            uri: "spotify:track:dance".into(),
            title: "Lose Yourself to Dance".into(),
            artist: "Daft Punk".into(),
            cover: crate::break_music::Cover::default(),
        };
        assert_eq!(
            state.track(&music, Some(&break_song)).as_deref(),
            Some("spotify:track:dance")
        );
    }

    #[test]
    fn the_song_on_air_shows_its_spotify_cover_badged_with_the_station() {
        let music = crate::break_music::BreakMusic::default();
        let mut state = RadioState {
            artist: "Kerri Chandler, Troy Denari".into(),
            song: "You Are In My System (Original Deluxe)".into(),
            ..RadioState::default()
        };
        let logo_only = RadioArt {
            art_url: Some(RADIO_NOVA.logo.into()),
            art_small: Some(RADIO_NOVA.logo.into()),
            badge: None,
        };
        assert_eq!(state.art(&RADIO_NOVA, &music, None), logo_only);

        music.set_matched(
            &crate::break_music::Seed {
                artist: state.artist.clone(),
                title: state.song.clone(),
            },
            crate::break_music::Matched {
                uri: "spotify:track:system".into(),
                cover: crate::break_music::Cover {
                    art_url: Some("cover-640".into()),
                    art_small: Some("cover-64".into()),
                },
            },
        );
        assert_eq!(
            state.art(&RADIO_NOVA, &music, None),
            RadioArt {
                art_url: Some("cover-640".into()),
                art_small: Some("cover-64".into()),
                badge: Some(RADIO_NOVA.logo.into()),
            }
        );

        state.ad_break = true;
        assert_eq!(state.art(&RADIO_NOVA, &music, None), logo_only);
        let break_song = crate::break_music::BreakSong {
            uri: "spotify:track:dance".into(),
            title: "Lose Yourself to Dance".into(),
            artist: "Daft Punk".into(),
            cover: crate::break_music::Cover {
                art_url: Some("break-640".into()),
                art_small: Some("break-64".into()),
            },
        };
        assert_eq!(
            state.art(&RADIO_NOVA, &music, Some(&break_song)),
            RadioArt {
                art_url: Some("break-640".into()),
                art_small: Some("break-64".into()),
                badge: Some(RADIO_NOVA.logo.into()),
            }
        );
        state.ad_break = false;
        state.song = "The Next Song".into();
        assert_eq!(state.art(&RADIO_NOVA, &music, None), logo_only);
    }

    fn station_second() -> Vec<f64> {
        vec![0.5; SAMPLE_RATE as usize * NUM_CHANNELS as usize]
    }

    fn crossfade_frames() -> usize {
        (CROSSFADE.as_secs_f64() * f64::from(SAMPLE_RATE)) as usize
    }

    #[test]
    fn without_music_a_break_fades_the_station_to_silence_and_back() {
        let mut mix = BreakMix::new(Arc::default());
        let mut station = station_second();
        mix.mix(&mut station, false);
        assert!(
            station.iter().all(|sample| *sample == 0.5),
            "untouched outside a break"
        );

        let mut first = station_second();
        mix.mix(&mut first, true);
        let fade = crossfade_frames() * 2;
        assert!(
            first[0] > 0.49 && first[0] < 0.5,
            "the fade starts at the station"
        );
        assert!(first[fade / 2] > 0.0 && first[fade / 2] < 0.5);
        assert!(
            first[fade..].iter().all(|sample| *sample == 0.0),
            "then silence"
        );

        let mut back = station_second();
        mix.mix(&mut back, false);
        assert!(back[0] < 0.01, "the station comes back from silence");
        assert!(
            back[fade..].iter().all(|sample| *sample == 0.5),
            "then is whole again"
        );
    }

    #[test]
    fn a_break_plays_the_music_and_the_station_takes_over_after() {
        let music = Arc::new(crate::break_music::BreakMusic::default());
        // A second of a tone that swings both ways, which the constant
        // station never does.
        let tone: Vec<f64> = (0..SAMPLE_RATE as usize)
            .flat_map(|frame| {
                let level = if frame % 100 < 50 { 0.3 } else { -0.3 };
                [level, level]
            })
            .collect();
        music.play_samples(&tone);
        let mut mix = BreakMix::new(Arc::clone(&music));
        let mut during = station_second();
        mix.mix(&mut during, true);
        let after_fade = &during[crossfade_frames() * 2..tone.len()];
        assert!(after_fade.iter().all(|sample| sample.abs() == 0.3));

        let mut back = station_second();
        mix.mix(&mut back, false);
        assert!(
            back[crossfade_frames() * 2..]
                .iter()
                .all(|sample| *sample == 0.5)
        );
        let mut left = [1.0; 2];
        music.take(&mut left);
        assert_eq!(left, [0.0; 2], "the music stops with the break");
    }

    #[test]
    fn the_song_on_air_reads_from_tritons_now_playing_answer() {
        let body = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><nowplaying-info-list><nowplaying-info mountName=\"RADIO_NOVAAAC_H\" timestamp=\"1792143710\" type=\"track\"><property name=\"cue_time_duration\"><![CDATA[378.6188]]></property><property name=\"cue_title\"><![CDATA[Can't Feel My Face (TYLA Remix)]]></property><property name=\"track_artist_name\"><![CDATA[THE WEEKND]]></property></nowplaying-info></nowplaying-info-list>";
        assert_eq!(
            xml_property(body, "cue_title").as_deref(),
            Some("Can't Feel My Face (TYLA Remix)")
        );
        assert_eq!(
            xml_property(body, "track_artist_name").as_deref(),
            Some("THE WEEKND")
        );
        assert_eq!(xml_property(body, "program_id"), None);
    }

    /// Triton's now-playing answer, newest first, as `(title, start, length)`
    /// with the start in seconds since the epoch.
    fn announcements(entries: &[(&str, u64, &str)]) -> String {
        let entries: String = entries
            .iter()
            .map(|(title, start, length)| {
                format!(
                    "<nowplaying-info mountName=\"RADIO_NOVAAAC_H\" timestamp=\"{start}\" type=\"track\"><property name=\"cue_time_duration\"><![CDATA[{length}]]></property><property name=\"cue_time_start\"><![CDATA[{start}000]]></property><property name=\"cue_title\"><![CDATA[{title}]]></property><property name=\"track_artist_name\"><![CDATA[Artist]]></property></nowplaying-info>"
                )
            })
            .collect();
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?><nowplaying-info-list>{entries}</nowplaying-info-list>"
        )
    }

    fn between_songs(body: &str, now: u64) -> bool {
        on_air(body, now * 1000).unwrap().between_songs
    }

    #[test]
    fn a_song_announced_again_has_ended_and_a_break_is_on_after_it() {
        // 23 October 2026: "Feel What You Want" ended at 07:44:32, adverts
        // ran until "Hypnotized" at 07:47:43.
        let (start, end) = (1_792_741_273, 1_792_741_472);
        let body = announcements(&[
            ("Feel What You Want", end, "385.8808"),
            ("Feel What You Want", start, "385.8808"),
        ]);
        assert!(between_songs(&body, end + 60));
        // The next song's cue is a few seconds behind an end, not a break.
        assert!(!between_songs(&body, end + 5));
        assert_eq!(
            on_air(&body, (end + 60) * 1000).unwrap().song,
            Cue::Song {
                artist: "Artist".into(),
                title: "Feel What You Want".into(),
            }
        );
    }

    #[test]
    fn a_break_joined_late_chooses_its_music_by_the_song_it_followed() {
        let state = Mutex::new(RadioState::default());
        let music = crate::break_music::BreakMusic::default();
        let song = || Cue::Song {
            artist: "Astrid Suryanto".into(),
            title: "All I Want".into(),
        };
        assert!(show_on_air(&state, &RADIO_NOVA, &music, song()));
        assert_eq!(state.lock().unwrap().song, "All I Want");
        assert_eq!(
            music.seeded(),
            Some(crate::break_music::Seed {
                artist: "Astrid Suryanto".into(),
                title: "All I Want".into(),
            })
        );
        // A cue that already named a song is not overwritten.
        assert!(!show_on_air(&state, &RADIO_NOVA, &music, song()));
    }

    #[test]
    fn the_stations_own_jingle_never_chooses_the_break_music() {
        // 25 October 2026: "Just listen!" by "Radio NOVA" chose Spotify's
        // radio of an unrelated song, and the break played chalga.
        let state = Mutex::new(RadioState::default());
        let music = crate::break_music::BreakMusic::default();
        let jingle = Cue::Song {
            artist: "Radio NOVA".into(),
            title: "Just listen!".into(),
        };
        assert!(show_on_air(&state, &RADIO_NOVA, &music, jingle));
        assert_eq!(state.lock().unwrap().song, "Just listen!");
        assert_eq!(music.seeded(), None);
    }

    #[test]
    fn an_announcement_hours_old_says_nothing_of_what_is_on_air() {
        // 25 October 2026: the last announcement was a 25 second jingle
        // 4.6 hours before, and the evening show was muted as a break.
        let start = 1_792_941_000;
        let body = announcements(&[("Just listen!", start, "25.0417")]);
        assert_eq!(on_air(&body, (start + 16_738) * 1000), None);
        // Inside a break's length after it, it still marks one.
        assert!(between_songs(&body, start + 120));
        let (start, end) = (1_792_741_273, 1_792_741_472);
        let body = announcements(&[
            ("Feel What You Want", end, "385.8808"),
            ("Feel What You Want", start, "385.8808"),
        ]);
        assert_eq!(on_air(&body, (end + 9 * 60) * 1000), None);
    }

    #[test]
    fn a_song_on_air_is_not_a_break() {
        let start = 1_792_741_663;
        let body = announcements(&[
            ("Hypnotized (Radio Edit)", start, "214.0996"),
            ("Feel What You Want", start - 191, "385.8808"),
        ]);
        assert!(!between_songs(&body, start + 100));
        assert!(!between_songs(&body, start + 220));
    }

    #[test]
    fn a_song_long_past_its_length_was_cut_by_a_break() {
        // "Marea" started at 07:12:43 for 285 s; a break cut it at 07:15:41
        // with no end announced.
        let start = 1_792_739_563;
        let body = announcements(&[
            ("Marea (We've Lost Dancing)", start, "285.428"),
            ("Your Move (Kaiserdisco Radio Edit)", start - 4, "238.9682"),
        ]);
        assert!(!between_songs(&body, start + 200));
        assert!(between_songs(&body, start + 330));
    }

    #[test]
    fn a_now_playing_answer_without_songs_says_nothing() {
        assert_eq!(on_air(&announcements(&[]), 0), None);
    }

    #[test]
    fn the_bar_names_the_song_the_break_or_the_station() {
        let mut state = RadioState {
            artist: "Seeb, Neev".into(),
            song: "Breathe".into(),
            ..RadioState::default()
        };
        assert_eq!(
            state.title_and_byline(&RADIO_NOVA, "Ad break", None),
            ("Breathe".into(), "Seeb, Neev \u{b7} Radio Nova".into())
        );
        state.ad_break = true;
        assert_eq!(
            state.title_and_byline(&RADIO_NOVA, "Ad break", None),
            ("Ad break".into(), "Radio Nova".into())
        );
        let break_song = crate::break_music::BreakSong {
            uri: "spotify:track:dance".into(),
            title: "Lose Yourself to Dance".into(),
            artist: "Daft Punk".into(),
            cover: crate::break_music::Cover::default(),
        };
        assert_eq!(
            state.title_and_byline(&RADIO_NOVA, "Ad break", Some(&break_song)),
            (
                "Lose Yourself to Dance".into(),
                "Daft Punk \u{b7} Radio Nova".into()
            )
        );
        let state = RadioState::default();
        assert_eq!(
            state.title_and_byline(&RADIO_NOVA, "Ad break", None),
            ("Radio Nova".into(), String::new())
        );
    }

    #[test]
    fn a_sideband_id_has_the_uuid_form() {
        let id = sideband_id();
        let parts: Vec<_> = id.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
        assert_ne!(id, sideband_id());
    }

    /// Plays two seconds of the real station into a counting sink.
    /// Needs the network: `cargo test --lib live_radio -- --ignored`.
    #[test]
    #[ignore = "reaches the station over the network"]
    fn the_station_stream_decodes_to_spotify_stereo() {
        struct Counting {
            samples: usize,
            stop: Arc<AtomicBool>,
        }
        impl Sink for Counting {
            fn write(
                &mut self,
                packet: AudioPacket,
                _: &mut Converter,
            ) -> librespot_playback::audio_backend::SinkResult<()> {
                self.samples += packet.samples().unwrap().len();
                if self.samples >= 2 * SAMPLE_RATE as usize * NUM_CHANNELS as usize {
                    self.stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            }
        }
        let http = |timeout| crate::http::build_blocking(&ProxyConfig::System, timeout).unwrap();
        let state = Arc::new(Mutex::new(RadioState::default()));
        let radio = Radio {
            station: &RADIO_NOVA,
            stream_http: http(STREAM_TIMEOUT),
            cue_http: http(CUE_TIMEOUT),
            stop: Arc::default(),
            state: Arc::clone(&state),
            break_music: Arc::default(),
            waker: Waker::default(),
            ear: None,
            last_song: Arc::default(),
        };
        let mut sink = Counting {
            samples: 0,
            stop: Arc::clone(&radio.stop),
        };
        let mut started = false;
        radio.play_once(&mut sink, &mut started).unwrap();
        assert!(started && radio.stopped());
        assert!(now_playing(&radio.cue_http, RADIO_NOVA.mount).is_some());
    }

    #[test]
    #[ignore = "reaches the station over the network"]
    fn the_ear_hears_ten_seconds_of_the_station_at_spotifys_rate() {
        struct Timed {
            samples: usize,
            stop: Arc<AtomicBool>,
        }
        impl Sink for Timed {
            fn write(
                &mut self,
                packet: AudioPacket,
                _: &mut Converter,
            ) -> librespot_playback::audio_backend::SinkResult<()> {
                self.samples += packet.samples().unwrap().len();
                if self.samples >= 11 * SAMPLE_RATE as usize * NUM_CHANNELS as usize {
                    self.stop.store(true, Ordering::Relaxed);
                }
                Ok(())
            }
        }
        let http = |timeout| crate::http::build_blocking(&ProxyConfig::System, timeout).unwrap();
        let ear = Arc::new(crate::song_id::Ear::new(SAMPLE_RATE));
        let radio = Radio {
            station: &RADIO_NOVA,
            stream_http: http(STREAM_TIMEOUT),
            cue_http: http(CUE_TIMEOUT),
            stop: Arc::default(),
            state: Arc::default(),
            break_music: Arc::default(),
            waker: Waker::default(),
            ear: Some(Arc::clone(&ear)),
            last_song: Arc::default(),
        };
        let mut sink = Timed {
            samples: 0,
            stop: Arc::clone(&radio.stop),
        };
        radio.play_once(&mut sink, &mut false).unwrap();
        let heard = ear.take_for_test().expect("ten seconds heard");
        assert_eq!(heard.len(), 10 * SAMPLE_RATE as usize);
        assert!(
            heard.iter().any(|sample| sample.abs() > 0.01),
            "not silence"
        );
    }

    #[test]
    fn mono_and_other_rates_reach_the_output_as_spotify_stereo() {
        let mut stereo = Stereo::default();
        assert_eq!(
            stereo.convert(&[0.5, -0.5], 1, SAMPLE_RATE),
            vec![0.5, 0.5, -0.5, -0.5]
        );
        let frames = 4_800;
        let resampled = stereo.convert(&vec![0.0; frames * 2], 2, 48_000);
        let expected = frames * SAMPLE_RATE as usize / 48_000 * 2;
        assert!(
            resampled.len().abs_diff(expected) <= 64,
            "{} vs {expected}",
            resampled.len()
        );
    }
}
