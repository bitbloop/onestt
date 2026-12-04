//! Silero V5 voice activity detection through ONNX Runtime, about 50 us per 32 ms frame
//! on a CPU (docs/history.md, section "A Silero frame costs about 50 us (2026-12-02)").
//!
//! [`RustVad`] is `Send` and `Sync`, because `ort` declares its ONNX Runtime session both.
//! The VAD thread in `vad_thread.rs` owns it all the same: scheduling jitter in a 32 ms
//! loop on a tokio task is audible.

use tracing::debug;

/// One Silero detector and the probability above which a frame is speech.
pub struct RustVad {
    detector: voice_activity_detector::VoiceActivityDetector,
    threshold: f32,
    /// What the detector was built for, so `reset` builds the same one.
    sample_rate: u32,
    chunk_size: usize,
}

/// The frames the Silero V5 graph runs, as (rate in Hz, samples per frame). The crate
/// builds at these two rates alone, and at each runs its own frame length whatever chunk
/// it was given, reading part of a longer frame and padding a shorter one with zeros; it
/// exports no such list.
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

fn build_detector(
    sample_rate: u32,
    chunk_size: usize,
) -> Result<voice_activity_detector::VoiceActivityDetector, String> {
    voice_activity_detector::VoiceActivityDetector::builder()
        .sample_rate(sample_rate as i64)
        .chunk_size(chunk_size)
        .build()
        .map_err(|e| format!("Failed to build Silero VAD: {}", e))
}

impl RustVad {
    /// Build a new VAD. 16000 and 512, `AudioConfig`'s defaults, are the calibrated pair.
    /// A frame [`check_framing`] refuses is refused here too: the crate would build at
    /// 16000 or 8000 Hz on any chunk and read part of each frame, or pad it.
    pub fn new(sample_rate: u32, chunk_size: usize, threshold: f32) -> Result<Self, String> {
        check_framing(sample_rate, chunk_size)?;
        let detector = build_detector(sample_rate, chunk_size)?;

        debug!("[VAD] Rust-native Silero V5 ready ({}Hz, {} samples/frame, threshold={:.2})",
            sample_rate, chunk_size, threshold);

        Ok(Self { detector, threshold, sample_rate, chunk_size })
    }

    /// Run inference on a chunk of i16 samples. Returns speech probability (0.0-1.0).
    pub fn predict(&mut self, samples: &[i16]) -> f32 {
        self.detector.predict(samples.iter().copied())
    }

    /// Check if a chunk contains speech (probability > threshold).
    pub fn is_speech(&mut self, samples: &[i16]) -> bool {
        self.predict(samples) > self.threshold
    }

    /// Reset internal RNN state. Must be called between utterances.
    pub fn reset(&mut self) {
        // The detector has its own `reset()`, which zeroes its hidden state: the state is
        // the detector's, not the ONNX session's, which the crate shares process-wide. A
        // new one is built here, which clones that session's `Arc` and starts from a
        // zeroed state, so it builds no session. This runs once per utterance.
        if let Ok(new) = build_detector(self.sample_rate, self.chunk_size) {
            self.detector = new;
        }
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
    fn reset_rebuilds_the_detector_it_was_given() {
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
    /// frame asked for and both it runs, where the crate would build one at 16000 or
    /// 8000 Hz and read part of each frame, or pad it.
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
