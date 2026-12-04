//! `AudioCapture`: one open input device and the VAD thread reading it, and the device
//! swap. `mic_server` holds one and hands its events to subscribers that do not link
//! `cpal`.

use tokio::sync::{mpsc, oneshot};
use tracing::info;

use crate::config::AudioConfig;
use crate::event::VadEvent;
use crate::mic::{MicCapture, MicError};
use crate::vad_thread::VadThread;

/// Owns mic capture + the VAD thread. One of these is one open input device.
pub struct AudioCapture {
    config: AudioConfig,
    mic: Option<MicCapture>,
    vad_thread: Option<VadThread>,
    current_device: Option<String>,
}

impl AudioCapture {
    /// Build an idle capture. No device is opened until [`AudioCapture::start`].
    pub fn new(config: AudioConfig) -> Self {
        Self {
            config,
            mic: None,
            vad_thread: None,
            current_device: None,
        }
    }

    /// The framing constants this capture runs at.
    pub fn config(&self) -> &AudioConfig {
        &self.config
    }

    /// Open a device, `None` meaning the system default, and start detecting speech on
    /// it.
    ///
    /// A device already open is closed and its VAD thread joined first, so this is also
    /// the device swap and two VAD threads never run at once. Returns the receiver of
    /// [`VadEvent`]s, which replaces the one an earlier call returned.
    pub fn start(&mut self, device: Option<&str>) -> Result<mpsc::Receiver<VadEvent>, MicError> {
        self.stop();

        let (capture, ring_consumer) = MicCapture::start(self.config.sample_rate, device)?;

        self.current_device = device.map(|s| s.to_string());

        info!("[Audio] Mic capture started (device: {})", device.unwrap_or("default"));

        let (vad_thread, events) = VadThread::start(ring_consumer, self.config);
        self.vad_thread = Some(vad_thread);
        self.mic = Some(capture);

        Ok(events)
    }

    /// Close the device and stop the VAD thread. Idempotent.
    pub fn stop(&mut self) {
        if let Some(vt) = self.vad_thread.take() {
            vt.stop();
        }
        if let Some(mut m) = self.mic.take() {
            m.stop();
            info!("[Audio] Mic capture stopped");
        }
    }

    /// Ask the running VAD thread for the utterance it is recording
    /// ([`VadThread::ask_so_far`]). `None` when no device is open: nothing is recorded.
    pub fn ask_so_far(&self) -> Option<oneshot::Receiver<Vec<i16>>> {
        self.vad_thread.as_ref().map(VadThread::ask_so_far)
    }

    /// Name of the open device, or `None` for the system default (or nothing open).
    pub fn current_device(&self) -> Option<&str> {
        self.current_device.as_deref()
    }

    /// Whether a device is currently open.
    pub fn is_active(&self) -> bool {
        self.mic.is_some()
    }
}

impl Drop for AudioCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_config() -> AudioConfig {
        AudioConfig { vad_silence_ms: 500, vad_min_speech_ms: 100, ..AudioConfig::default() }
    }

    #[test]
    fn new_capture_is_idle() {
        let cap = AudioCapture::new(test_config());
        assert!(!cap.is_active(), "constructing must not open a device");
        assert!(cap.current_device().is_none());
    }

    #[test]
    fn config_is_readable_back() {
        let cap = AudioCapture::new(test_config());
        assert_eq!(*cap.config(), test_config());
    }

    /// An idle capture has no VAD thread to ask, and asks nothing.
    #[test]
    fn an_idle_capture_has_no_utterance_to_ask_for() {
        let cap = AudioCapture::new(test_config());
        assert!(cap.ask_so_far().is_none());
    }

    #[test]
    fn stop_on_idle_is_a_no_op() {
        let mut cap = AudioCapture::new(test_config());
        cap.stop();
        cap.stop();
        assert!(!cap.is_active());
    }

    #[test]
    fn drop_while_idle_does_not_hang() {
        let cap = AudioCapture::new(test_config());
        drop(cap);
    }

    #[test]
    fn start_on_a_missing_device_reports_no_input_device() {
        // A named device that cannot exist: the error must be MicError, and the capture
        // must stay idle rather than half-open. Runs the same on a machine with no mic.
        let mut cap = AudioCapture::new(test_config());
        match cap.start(Some("::no such input device::")) {
            Err(MicError::NoInputDevice) => {}
            Err(other) => panic!("expected NoInputDevice, got {:?}", other),
            Ok(_) => panic!("a device that cannot exist must not open"),
        }
        assert!(!cap.is_active(), "a failed open must leave nothing running");
        assert!(cap.current_device().is_none());
    }
}
