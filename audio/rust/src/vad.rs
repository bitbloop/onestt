//! Silero V5 voice activity detection through ONNX Runtime, about 50 us per 32 ms frame
//! on a CPU (docs/history.md, section "Silero on ort 2.0.0-rc.15, for Cargo 1.100's build
//! directory (2026-12-04)").
//!
//! [`RustVad`] is `Send` and `Sync`, because `ort` declares its ONNX Runtime session both.
//! The VAD thread in `vad_thread.rs` owns it all the same: scheduling jitter in a 32 ms
//! loop on a tokio task is audible.

use std::sync::{LazyLock, Mutex};

use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use tracing::debug;

/// Silero VAD v5.1.2, `silero_vad.onnx` of snakers4/silero-vad (MIT).
const MODEL: &[u8] = include_bytes!("silero_vad.onnx");

/// The graph's recurrent state: `stateN` out of one frame is `state` into the next.
const STATE_SHAPE: [usize; 3] = [2, 1, 128];

/// The one ONNX Runtime session in the process, built at the first detector. ONNX Runtime
/// allows one environment per process, so a failed build is not retried.
static SESSION: LazyLock<Result<Mutex<Session>, String>> = LazyLock::new(|| {
    build_session().map(Mutex::new).map_err(|e| format!("Failed to build Silero VAD: {e}"))
});

/// One Silero detector and the probability above which a frame is speech.
pub struct RustVad {
    session: &'static Mutex<Session>,
    /// This detector's own recurrent state, `STATE_SHAPE`; the session holds none.
    state: Vec<f32>,
    threshold: f32,
    /// The frame the graph runs: its `sr`, and the length `predict` pads or cuts to.
    sample_rate: u32,
    chunk_size: usize,
}

/// The frames Silero V5 runs whole, as (rate in Hz, samples per frame). The graph exports
/// no such list.
const FRAMINGS: [(u32, usize); 2] = [(16000, 512), (8000, 256)];

/// Why `chunk_size` samples at `sample_rate` is not a frame the detector runs whole, or
/// `Ok(())`.
pub fn check_framing(sample_rate: u32, chunk_size: usize) -> Result<(), String> {
    if FRAMINGS.contains(&(sample_rate, chunk_size)) {
        return Ok(());
    }
    let taken: Vec<String> =
        FRAMINGS.iter().map(|(rate, chunk)| format!("{chunk} samples at {rate} Hz")).collect();
    Err(format!("a frame of {chunk_size} samples at {sample_rate} Hz is not one Silero runs \
                 whole; it runs {}", taken.join(" or ")))
}

/// Graph optimisation `All` is `ORT_ENABLE_ALL`, and one thread for each pool: a frame is
/// one small graph run on the VAD thread.
fn build_session() -> ort::Result<Session> {
    let environment = ort::init().build()?;
    Session::builder(&environment)?
        .with_optimization_level(GraphOptimizationLevel::All)?
        .with_intra_threads(1)?
        .with_inter_threads(1)?
        .commit_from_memory(MODEL)
}

/// One frame through the graph: the probability of speech, and the state for the next.
fn run(
    session: &mut Session,
    frame: Vec<f32>,
    state: Vec<f32>,
    sample_rate: u32,
) -> ort::Result<(f32, Vec<f32>)> {
    let outputs = session.run(ort::inputs![
        "input" => Tensor::from_array(([1, frame.len()], frame))?,
        "state" => Tensor::from_array((STATE_SHAPE, state))?,
        "sr" => Tensor::from_array(((), vec![i64::from(sample_rate)]))?,
    ])?;
    let (_, probability) = outputs["output"].try_extract_tensor::<f32>()?;
    let (_, state) = outputs["stateN"].try_extract_tensor::<f32>()?;
    Ok((probability[0], state.to_vec()))
}

fn zeroed_state() -> Vec<f32> {
    vec![0.0; STATE_SHAPE.iter().product()]
}

impl RustVad {
    /// Build a new VAD. 16000 and 512, `AudioConfig`'s defaults, are the calibrated pair.
    /// A frame [`check_framing`] refuses is refused here, and so is a session ONNX Runtime
    /// could not build.
    pub fn new(sample_rate: u32, chunk_size: usize, threshold: f32) -> Result<Self, String> {
        check_framing(sample_rate, chunk_size)?;
        let session = SESSION.as_ref().map_err(Clone::clone)?;

        debug!("[VAD] Rust-native Silero V5 ready ({}Hz, {} samples/frame, threshold={:.2})",
            sample_rate, chunk_size, threshold);

        Ok(Self { session, state: zeroed_state(), threshold, sample_rate, chunk_size })
    }

    /// Run inference on a chunk of i16 samples. Returns speech probability (0.0-1.0).
    /// Each sample is scaled by 1/32768, and a chunk shorter than the frame is padded with
    /// zeros, a longer one cut to it.
    pub fn predict(&mut self, samples: &[i16]) -> f32 {
        let mut frame = vec![0.0; self.chunk_size];
        for (scaled, sample) in frame.iter_mut().zip(samples) {
            *scaled = f32::from(*sample) / 32768.0;
        }
        let state = std::mem::take(&mut self.state);
        let mut session =
            self.session.lock().expect("a Silero run panicked holding the session");
        let (probability, state) = run(&mut session, frame, state, self.sample_rate)
            .unwrap_or_else(|e| panic!("Silero VAD inference failed: {e}"));
        self.state = state;
        probability
    }

    /// Check if a chunk contains speech (probability > threshold).
    pub fn is_speech(&mut self, samples: &[i16]) -> bool {
        self.predict(samples) > self.threshold
    }

    /// Reset internal RNN state. Must be called between utterances.
    pub fn reset(&mut self) {
        self.state = zeroed_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_vad() -> RustVad {
        RustVad::new(16000, 512, 0.5).expect("VAD build failed")
    }

    fn silence_512() -> Vec<i16> {
        vec![0i16; 512]
    }

    fn tone_512(freq_hz: f32, amplitude: f32) -> Vec<i16> {
        (0..512).map(|i| {
            let t = i as f32 / 16000.0;
            (amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin()) as i16
        }).collect()
    }

    #[test]
    fn build_succeeds() {
        let vad = RustVad::new(16000, 512, 0.5);
        assert!(vad.is_ok());
    }

    #[test]
    fn silence_is_low_probability() {
        let mut vad = make_vad();
        let prob = vad.predict(&silence_512());
        assert!(prob < 0.3, "silence should have low speech probability, got {}", prob);
    }

    #[test]
    fn silence_is_not_speech() {
        let mut vad = make_vad();
        assert!(!vad.is_speech(&silence_512()));
    }

    #[test]
    fn predict_returns_valid_range() {
        let mut vad = make_vad();
        for _ in 0..5 {
            let prob = vad.predict(&silence_512());
            assert!((0.0..=1.0).contains(&prob), "probability out of range: {}", prob);
        }
    }

    #[test]
    fn consecutive_silence_stays_low() {
        let mut vad = make_vad();
        for _ in 0..10 {
            let prob = vad.predict(&silence_512());
            assert!(prob < 0.3, "consecutive silence should stay low, got {}", prob);
        }
    }

    #[test]
    fn threshold_determines_is_speech() {
        let mut high_threshold = RustVad::new(16000, 512, 0.99).unwrap();
        let tone = tone_512(440.0, 20000.0);
        assert!(!high_threshold.is_speech(&tone), "threshold 0.99 should reject almost everything");
    }

    #[test]
    fn reset_allows_continued_inference() {
        let mut vad = make_vad();
        vad.predict(&silence_512());
        vad.predict(&silence_512());
        vad.reset();
        let prob = vad.predict(&silence_512());
        assert!((0.0..=1.0).contains(&prob));
    }

    /// A reset detector answers like a fresh one built with the same arguments, at a rate
    /// other than the default too, since `AudioConfig` can override both.
    #[test]
    fn a_reset_detector_answers_like_a_fresh_one() {
        let tone: Vec<i16> = (0..256)
            .map(|i| {
                let t = i as f32 / 8000.0;
                (12000.0 * (2.0 * std::f32::consts::PI * 300.0 * t).sin()) as i16
            })
            .collect();
        let mut fresh = RustVad::new(8000, 256, 0.5).unwrap();
        let mut reset = RustVad::new(8000, 256, 0.5).unwrap();
        reset.predict(&tone);
        reset.reset();
        assert_eq!(reset.predict(&tone), fresh.predict(&tone));
    }

    /// The two frames Silero runs whole are built, and any other is refused naming the
    /// frame asked for and both it runs.
    #[test]
    fn only_the_two_frames_silero_runs_whole_are_built() {
        for (rate, chunk) in [(16000, 1024), (16000, 256), (8000, 512), (48000, 512)] {
            let e = check_framing(rate, chunk).expect_err("a frame Silero does not run whole");
            for named in [&format!("{chunk} samples at {rate} Hz")[..],
                          "512 samples at 16000 Hz", "256 samples at 8000 Hz"] {
                assert!(e.contains(named), "{rate} Hz, {chunk}: {e:?} does not name {named:?}");
            }
            assert!(RustVad::new(rate, chunk, 0.5).is_err(), "{rate} Hz, {chunk} was built");
        }
        for (rate, chunk) in [(16000, 512), (8000, 256)] {
            assert_eq!(check_framing(rate, chunk), Ok(()));
            assert!(RustVad::new(rate, chunk, 0.5).is_ok(), "{rate} Hz, {chunk} was refused");
        }
    }

    #[test]
    fn multiple_resets_are_safe() {
        let mut vad = make_vad();
        for _ in 0..5 {
            vad.predict(&silence_512());
            vad.reset();
        }
        let prob = vad.predict(&silence_512());
        assert!((0.0..=1.0).contains(&prob));
    }
}
