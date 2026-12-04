//! The VAD thread: reads `mic_chunk_samples` frames from the ring, runs Silero on each,
//! and sends an onset event and then the utterance, the pre-roll (the audio from before the
//! onset) in front, in segments of at most [`MAX_SEGMENT_SAMPLES`].
//!
//! A `std::thread`, not a tokio task: scheduling jitter in a 32 ms loop is audible
//! (docs/history.md, section "The VAD loop is an OS thread, not a tokio task"). `RustVad`
//! is `Send`, so that is the whole reason.

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use ringbuf::traits::{Consumer, Observer};
use tokio::sync::{mpsc, oneshot};
use tracing::{info, debug, warn};

use crate::config::AudioConfig;
use crate::event::VadEvent;
use crate::mic::RingConsumer;
use crate::protocol::MAX_SEGMENT_SAMPLES;

/// Channel capacity for VAD events (onset + completed segments).
const VAD_CHANNEL_CAP: usize = 8;

/// Sleep duration when ring buffer has insufficient samples (ms).
const RING_POLL_MS: u64 = 5;

/// Handle to the running VAD thread.
pub struct VadThread {
    running: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    /// Asks for the utterance in progress. A `std` channel, so the loop takes them with a
    /// `try_recv` and never waits on one.
    asks: std::sync::mpsc::Sender<oneshot::Sender<Vec<i16>>>,
}

impl VadThread {
    /// Spawn the VAD thread. Returns (VadThread handle, speech segment receiver).
    pub fn start(
        consumer: RingConsumer,
        config: AudioConfig,
    ) -> (Self, mpsc::Receiver<VadEvent>) {
        let running = Arc::new(AtomicBool::new(true));
        let running_thread = running.clone();

        let (tx, rx) = mpsc::channel::<VadEvent>(VAD_CHANNEL_CAP);
        let (asks, asked) = std::sync::mpsc::channel();

        let handle = std::thread::Builder::new()
            .name("vad-thread".into())
            .spawn(move || {
                vad_loop(consumer, config, tx, asked, running_thread);
            })
            .expect("failed to spawn VAD thread");

        info!("[VAD] Dedicated thread started");

        (
            Self {
                running,
                handle: Some(handle),
                asks,
            },
            rx,
        )
    }

    /// The utterance being recorded, pre-roll included, as it stands at the loop's next
    /// iteration; empty when none is. Every event the loop sent before the answer was sent
    /// before it. The receiver errs when the thread has ended.
    pub fn ask_so_far(&self) -> oneshot::Receiver<Vec<i16>> {
        let (reply, answer) = oneshot::channel();
        // A send that fails drops `reply`, which is the receiver's error.
        let _ = self.asks.send(reply);
        answer
    }

    /// Stop the thread and wait for it to exit.
    pub fn stop(mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        info!("[VAD] Thread stopped");
    }
}

impl Drop for VadThread {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        // Don't join in Drop — thread will exit on its own when it sees running=false
    }
}

/// Main VAD processing loop running on the dedicated thread.
fn vad_loop(
    mut consumer: RingConsumer,
    config: AudioConfig,
    tx: mpsc::Sender<VadEvent>,
    asked: std::sync::mpsc::Receiver<oneshot::Sender<Vec<i16>>>,
    running: Arc<AtomicBool>,
) {
    let chunk = config.mic_chunk_samples as usize;
    let sample_rate = config.sample_rate;
    let ms_per_frame = config.ms_per_frame();

    let mut vad = match crate::vad::RustVad::new(sample_rate, chunk, config.vad_speech_threshold) {
        Ok(v) => v,
        Err(e) => {
            warn!("[VAD] Failed to initialize: {} — thread exiting", e);
            return;
        }
    };

    // The last frames before onset, which hold the start of the first word.
    let pre_roll_frames = config.preroll_frames;
    let mut pre_roll: VecDeque<Vec<i16>> = VecDeque::with_capacity(pre_roll_frames + 1);

    let mut recording = false;
    let mut speech_buffer: Vec<i16> = Vec::new();
    let mut silence_frames: u32 = 0;
    let mut speech_frames: u32 = 0;

    let silence_frames_needed = config.silence_frames_needed();
    let min_speech_frames = config.min_speech_frames();

    let mut frame_buf = vec![0i16; chunk];

    info!("[VAD] Loop started: {}ms/frame, silence={}ms ({}f), min_speech={}ms ({}f), pre-roll={}f ({:.0}ms)",
        ms_per_frame, config.vad_silence_ms, silence_frames_needed,
        config.vad_min_speech_ms, min_speech_frames,
        pre_roll_frames, config.preroll_ms());

    while running.load(Ordering::Relaxed) {
        // Before the ring is read, so an idle loop answers too. A oneshot send never
        // blocks, and an asker that gave up has dropped its receiver.
        while let Ok(reply) = asked.try_recv() {
            let _ = reply.send(if recording { speech_buffer.clone() } else { Vec::new() });
        }

        let available = consumer.occupied_len();
        if available < chunk {
            std::thread::sleep(Duration::from_millis(RING_POLL_MS));
            continue;
        }

        let read = consumer.pop_slice(&mut frame_buf);
        if read < chunk {
            continue;
        }

        let is_speech = vad.is_speech(&frame_buf);

        if !recording {
            if is_speech {
                recording = true;
                speech_buffer.clear();
                silence_frames = 0;
                speech_frames = 1;

                // `try_send`: the onset only drives a UI indicator and may be dropped.
                let _ = tx.try_send(VadEvent::SpeechStart);

                let pre_roll_count = pre_roll.len();
                for pre_frame in pre_roll.drain(..) {
                    speech_buffer.extend_from_slice(&pre_frame);
                }
                speech_buffer.extend_from_slice(&frame_buf);
                debug!("[VAD] Speech onset (pre-roll: {} frames)", pre_roll_count);
            } else {
                pre_roll.push_back(frame_buf.clone());
                if pre_roll.len() > pre_roll_frames {
                    pre_roll.pop_front();
                }
            }
        } else {
            speech_buffer.extend_from_slice(&frame_buf);

            if is_speech {
                silence_frames = 0;
                speech_frames += 1;
            } else {
                silence_frames += 1;
            }

            // A segment that the next frame would take past the wire's frame ends here, as
            // at a silence, and the sound goes on in the next one.
            let full = speech_buffer.len() + chunk > MAX_SEGMENT_SAMPLES;

            if silence_frames >= silence_frames_needed || full {
                recording = false;

                if speech_frames >= min_speech_frames {
                    debug!("[VAD] Speech end: {} frames ({:.1}s), sending segment",
                        speech_buffer.len() / chunk,
                        speech_buffer.len() as f64 / sample_rate as f64);

                    let event = VadEvent::SpeechEnd {
                        samples: std::mem::take(&mut speech_buffer),
                    };

                    // Never block the VAD thread: a full channel drops the segment, and a
                    // closed one ends the loop.
                    match tx.try_send(event) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            debug!("[VAD] Pipeline channel closed, stopping");
                            break;
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            warn!("[VAD] Pipeline overloaded, dropping speech segment");
                        }
                    }
                } else {
                    debug!("[VAD] Speech too short ({} frames < {}), discarding",
                        speech_frames, min_speech_frames);
                }

                speech_buffer.clear();
                silence_frames = 0;
                speech_frames = 0;
                vad.reset();
            }
        }
    }

    info!("[VAD] Loop exited");
}

#[cfg(test)]
mod tests {
    use super::*;
    use ringbuf::{HeapRb, traits::{Split, Producer}};

    /// The shipped framing with a shorter silence and minimum speech, so a test ends sooner.
    fn default_config() -> AudioConfig {
        AudioConfig { vad_silence_ms: 500, vad_min_speech_ms: 100, ..AudioConfig::default() }
    }

    fn make_ring() -> (ringbuf::HeapProd<i16>, RingConsumer) {
        let rb = HeapRb::<i16>::new(16000 * 3);
        rb.split()
    }

    fn push_silence(prod: &mut ringbuf::HeapProd<i16>, frames: usize) {
        let silence = vec![0i16; 512 * frames];
        prod.push_slice(&silence);
    }

    // -- VadThread lifecycle tests --

    #[test]
    fn thread_starts_and_stops() {
        let (mut prod, cons) = make_ring();
        push_silence(&mut prod, 5); // some data so thread doesn't just spin
        let (thread, _rx) = VadThread::start(cons, default_config());
        std::thread::sleep(std::time::Duration::from_millis(100));
        thread.stop();
    }

    #[test]
    fn silence_produces_no_segments() {
        let (mut prod, cons) = make_ring();
        let config = default_config();

        let (thread, mut rx) = VadThread::start(cons, config);

        push_silence(&mut prod, 62); // 62 * 512 = ~2s at 16kHz

        std::thread::sleep(std::time::Duration::from_millis(500));

        assert!(rx.try_recv().is_err(), "silence should produce no segments");

        thread.stop();
    }

    #[test]
    fn thread_drop_sets_running_false() {
        let (_prod, cons) = make_ring();
        let (thread, _rx) = VadThread::start(cons, default_config());
        // Drop without explicit stop — should not hang
        drop(thread);
    }

    #[test]
    #[allow(clippy::assertions_on_constants)] // intentional drift guard on a tuning constant
    fn channel_capacity_fits_onset_plus_segments() {
        // Must hold at least a few SpeechStart + SpeechEnd pairs without blocking
        assert!(VAD_CHANNEL_CAP >= 4);
        assert!(VAD_CHANNEL_CAP <= 16);
    }

    // -- Frame timing tests --

    #[test]
    #[allow(clippy::assertions_on_constants)] // intentional drift guard on a tuning constant
    fn ring_poll_ms_is_responsive() {
        // Poll interval must be shorter than one frame (32ms) to avoid missing data
        assert!(RING_POLL_MS < 32, "poll must be faster than frame duration");
        assert!(RING_POLL_MS >= 1, "poll can't be zero");
    }

    /// Sound with no silence in it ends a segment where the next frame would pass what one
    /// wire frame carries, and goes on in the next segment. A negative threshold makes
    /// every frame speech, so no silence end can cut it first.
    #[test]
    fn a_segment_never_passes_the_wire_cap() {
        let config = AudioConfig { vad_speech_threshold: -1.0, ..default_config() };
        let chunk = config.mic_chunk_samples as usize;
        let rb = HeapRb::<i16>::new(MAX_SEGMENT_SAMPLES + 4 * chunk);
        let (mut prod, cons) = rb.split();
        prod.push_slice(&vec![0i16; MAX_SEGMENT_SAMPLES + 2 * chunk]);

        let (thread, mut rx) = VadThread::start(cons, config);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let mut events = Vec::new();
        while events.len() < 3 && std::time::Instant::now() < deadline {
            match rx.try_recv() {
                Ok(e) => events.push(e),
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        thread.stop();

        let [VadEvent::SpeechStart, VadEvent::SpeechEnd { samples }, VadEvent::SpeechStart] =
            &events[..]
        else {
            panic!("expected an onset, a segment and the next onset, got {} events", events.len())
        };
        assert!(samples.len() <= MAX_SEGMENT_SAMPLES, "{} samples", samples.len());
        assert!(samples.len() + chunk > MAX_SEGMENT_SAMPLES, "cut before the cap: {}", samples.len());
    }

    /// The answer to an ask, waited for under a deadline so a loop that never answers
    /// fails the test instead of hanging it.
    fn answer_to(mut answer: oneshot::Receiver<Vec<i16>>) -> Vec<i16> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            match answer.try_recv() {
                Ok(samples) => return samples,
                Err(oneshot::error::TryRecvError::Empty) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("the VAD loop did not answer: {e:?}"),
            }
        }
    }

    /// An utterance no silence has ended yet is answered as it stands: every frame read
    /// since the onset. A negative threshold makes every frame speech, as in
    /// `a_segment_never_passes_the_wire_cap`, so the utterance never ends here.
    #[test]
    fn an_ask_during_an_utterance_answers_the_samples_so_far() {
        let config = AudioConfig { vad_speech_threshold: -1.0, ..default_config() };
        let chunk = config.mic_chunk_samples as usize;
        let (mut prod, cons) = make_ring();
        prod.push_slice(&vec![7i16; 10 * chunk]);

        let (thread, mut rx) = VadThread::start(cons, config);
        // Asked again until the loop has read all ten frames, which it does in a few ms.
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let so_far = loop {
            let so_far = answer_to(thread.ask_so_far());
            if so_far.len() == 10 * chunk || std::time::Instant::now() > deadline {
                break so_far;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        thread.stop();

        assert_eq!(so_far.len(), 10 * chunk, "the ten frames since the onset");
        assert!(so_far.iter().all(|&s| s == 7), "the samples the ring was fed");
        assert_eq!(rx.try_recv().ok(), Some(VadEvent::SpeechStart), "the onset came first");
        assert!(rx.try_recv().is_err(), "no segment: nothing ended the utterance");
    }

    /// Over silence nothing is being recorded, and the answer is empty.
    #[test]
    fn an_ask_over_silence_answers_empty() {
        let (mut prod, cons) = make_ring();
        push_silence(&mut prod, 5);
        let (thread, _rx) = VadThread::start(cons, default_config());
        let so_far = answer_to(thread.ask_so_far());
        thread.stop();
        assert!(so_far.is_empty(), "{} samples", so_far.len());
    }

    /// `VadThread::start` takes no `speaker_active` flag: gating the VAD on playback
    /// breaks barge-in, a person talking while the machine's speaker plays and being heard
    /// (docs/history.md, section "The microphone Mutex is the echo
    /// suppression (three removals)"). Adding the parameter makes this fail to compile.
    #[test]
    fn vad_thread_start_takes_no_speaker_flag() {
        let (mut prod, cons) = make_ring();
        push_silence(&mut prod, 1);
        let (thread, _rx): (VadThread, mpsc::Receiver<VadEvent>) =
            VadThread::start(cons, default_config());
        thread.stop();
    }
}
