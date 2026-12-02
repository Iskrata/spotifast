//! Names the song in a stretch of audio with Apple's ShazamKit.
//!
//! Only a signature computed on this Mac leaves it, never the audio. Apple
//! answers only an app signed by a team whose App ID has the ShazamKit
//! service and whose bundle carries a Developer ID provisioning profile
//! granting that App ID (`packaging/macos/bundle.sh`). Any other build,
//! `cargo run` and the tests included, is refused with "Missing
//! entitlements", which `Recognition::Unavailable` reports.

use std::sync::Mutex;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use objc2::rc::Retained;
use objc2::runtime::{NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AllocAnyThread, DefinedClass, define_class, msg_send};
use objc2_avf_audio::{AVAudioFormat, AVAudioPCMBuffer};
use objc2_foundation::NSError;
use objc2_shazam_kit::{SHMatch, SHSession, SHSessionDelegate, SHSignature, SHSignatureGenerator};

use crate::song_id::{Recognition, Recognizer, Song};

/// How long Apple may take to answer one signature.
const ANSWER_TIMEOUT: Duration = Duration::from_secs(20);
/// ShazamKit's error domain and its "Missing entitlements" code: this
/// build is not allowed to ask.
const SHAZAMKIT_ERRORS: &str = "com.apple.ShazamKit";
const MISSING_ENTITLEMENTS: isize = 202;

/// Asks ShazamKit's Shazam catalogue.
pub struct ShazamKit {
    session: Retained<SHSession>,
}

// SAFETY: an SHSession may be used from any thread, and this one is only
// ever used by the thread that owns its `ShazamKit`.
unsafe impl Send for ShazamKit {}

impl Default for ShazamKit {
    fn default() -> Self {
        Self {
            session: unsafe { SHSession::new() },
        }
    }
}

impl Recognizer for ShazamKit {
    fn recognize(&mut self, mono: &[f32], rate: u32) -> Recognition {
        let signature = match signature(mono, rate) {
            Ok(signature) => signature,
            Err(error) => return Recognition::Failed(error),
        };
        let (answer, answered) = channel();
        // The session holds its delegate weakly: this binding keeps it
        // alive until the answer is in.
        let delegate = Delegate::new(answer);
        unsafe {
            self.session
                .setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
            self.session.matchSignature(&signature);
        }
        let recognition = answered
            .recv_timeout(ANSWER_TIMEOUT)
            .unwrap_or_else(|_| Recognition::Failed("ShazamKit did not answer".into()));
        unsafe { self.session.setDelegate(None) };
        recognition
    }
}

/// The signature of `mono`, sampled at `rate`.
fn signature(mono: &[f32], rate: u32) -> Result<Retained<SHSignature>, String> {
    let frames = u32::try_from(mono.len()).map_err(|_| "too much audio".to_string())?;
    unsafe {
        let format = AVAudioFormat::initStandardFormatWithSampleRate_channels(
            AVAudioFormat::alloc(),
            f64::from(rate),
            1,
        )
        .ok_or("no audio format for the sample rate")?;
        let buffer = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
            AVAudioPCMBuffer::alloc(),
            &format,
            frames,
        )
        .ok_or("no audio buffer")?;
        buffer.setFrameLength(frames);
        let channels = buffer.floatChannelData();
        if channels.is_null() {
            return Err("the audio buffer has no float channel".into());
        }
        std::ptr::copy_nonoverlapping(mono.as_ptr(), (*channels).as_ptr(), mono.len());
        let generator = SHSignatureGenerator::new();
        generator
            .appendBuffer_atTime_error(&buffer, None)
            .map_err(|error| error.localizedDescription().to_string())?;
        Ok(generator.signature())
    }
}

/// Reads an answer into a `Recognition`.
fn found(found: &SHMatch) -> Recognition {
    let items = unsafe { found.mediaItems() };
    let Some(item) = items.firstObject() else {
        return Recognition::NoMatch;
    };
    let text = |value: Option<Retained<objc2_foundation::NSString>>| {
        value.map(|value| value.to_string()).unwrap_or_default()
    };
    let song = Song {
        artist: text(unsafe { item.artist() }),
        title: text(unsafe { item.title() }),
    };
    if song.title.is_empty() {
        Recognition::NoMatch
    } else {
        Recognition::Match(song)
    }
}

/// Reads a refusal into a `Recognition`.
fn not_found(error: Option<&NSError>) -> Recognition {
    match error {
        None => Recognition::NoMatch,
        Some(error)
            if error.domain().to_string() == SHAZAMKIT_ERRORS
                && error.code() == MISSING_ENTITLEMENTS =>
        {
            Recognition::Unavailable(
                "this build has no ShazamKit entitlement (see packaging/macos/bundle.sh)".into(),
            )
        }
        Some(error) => Recognition::Failed(error.localizedDescription().to_string()),
    }
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and the delegate
    // implements no Drop.
    #[unsafe(super(NSObject))]
    #[name = "SpotifastShazamDelegate"]
    #[ivars = Mutex<Option<Sender<Recognition>>>]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl SHSessionDelegate for Delegate {
        #[unsafe(method(session:didFindMatch:))]
        fn session_did_find_match(&self, _session: &SHSession, matched: &SHMatch) {
            self.answer(found(matched));
        }

        #[unsafe(method(session:didNotFindMatchForSignature:error:))]
        fn session_did_not_find_match(
            &self,
            _session: &SHSession,
            _signature: &SHSignature,
            error: Option<&NSError>,
        ) {
            self.answer(not_found(error));
        }
    }
);

impl Delegate {
    fn new(answer: Sender<Recognition>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(Mutex::new(Some(answer)));
        unsafe { msg_send![super(this), init] }
    }

    /// Sends the first answer; a session answers once per signature.
    fn answer(&self, recognition: Recognition) {
        if let Some(answer) = self
            .ivars()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let _ = answer.send(recognition);
        }
    }
}
