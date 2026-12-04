//! Microphone capture through cpal: opens an input device and pushes int16 mono PCM into
//! a lock-free SPSC ring, which the VAD thread reads without a lock.
//!
//! The callback runs on a real-time thread and must never block, so it takes the producer
//! with `try_lock` and drops the buffer on contention. That `Mutex` is the echo
//! suppression: removing it produced 100% echo, three times (docs/history.md, section
//! "The microphone Mutex is the echo suppression (three removals)").
//!
//! A device that cannot open at the configured rate is resampled in the callback through a
//! windowed-sinc low-pass whose stop band starts at the lower rate's Nyquist, and which
//! keeps its input history and its position from one callback to the next (docs/history.md,
//! section "The microphone resampler filters and keeps its phase (2026-12-02)").

use std::f64::consts::PI;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{SampleFormat, SizedSample, StreamConfig};
use ringbuf::{HeapProd, HeapRb, traits::{Producer, Split}};
use tracing::{info, warn, error};

/// Ring buffer capacity in seconds of mono PCM at the configured rate. Public for the
/// `vad_from_wav` example, which feeds the VAD through a ring of the same size.
pub const RING_SECONDS: usize = 6;

/// Consumer half of the lock-free SPSC ring buffer (i16 samples).
pub type RingConsumer = ringbuf::HeapCons<i16>;

/// cpal 0.17 builds its device enumerator once per process, in a COM apartment of the
/// first thread that asks for a device. Once that thread exits and no other apartment holds
/// COM, the next thread to ask calls into unloaded code, which crashed the audio tests on
/// GitHub's Windows runner (docs/history.md, section "cpal's device enumerator dies with
/// the first thread that asks (2026-12-04)"). One hold on the process's MTA, never
/// released, keeps COM loaded.
#[cfg(windows)]
fn hold_com() {
    static HELD: std::sync::Once = std::sync::Once::new();
    HELD.call_once(|| {
        let mut cookie: windows_sys::Win32::System::Com::CO_MTA_USAGE_COOKIE =
            std::ptr::null_mut();
        // SAFETY: `cookie` is a live local the call writes once. A failed hold leaves COM
        // as cpal alone holds it, as before.
        let held = unsafe { windows_sys::Win32::System::Com::CoIncrementMTAUsage(&mut cookie) };
        if held < 0 {
            warn!("[Mic] no hold on COM (HRESULT {held:#x}); a device asked for after the \
                   first asking thread exits may crash");
        }
    });
}

#[cfg(not(windows))]
fn hold_com() {}

/// List available input devices.
#[allow(deprecated)] // cpal 0.17 deprecates Device::name() for description()
pub fn list_input_devices() -> Vec<(String, bool)> {
    hold_com();
    let host = cpal::default_host();
    let default_name = host.default_input_device()
        .and_then(|d| d.name().ok())
        .unwrap_or_default();

    host.input_devices()
        .map(|devices| {
            devices.filter_map(|d| {
                d.name().ok().map(|name| {
                    let is_default = name == default_name;
                    (name, is_default)
                })
            }).collect()
        })
        .unwrap_or_default()
}

/// An open cpal input stream. Dropping it closes the device.
pub struct MicCapture {
    /// The stream; capture runs while it is held.
    _stream: Option<cpal::Stream>,
    /// Signal to stop the capture callback.
    running: Arc<AtomicBool>,
}

impl MicCapture {
    /// Open an input device, `None` meaning the system default, and start capturing.
    ///
    /// Returns the capture and the consumer half of a ring holding `RING_SECONDS` of int16
    /// mono PCM at `sample_rate`. When the ring is full, `push_slice` drops the newest
    /// samples rather than overwriting old ones.
    #[allow(deprecated)] // cpal 0.17 deprecates Device::name() for description()
    pub fn start(
        sample_rate: u32,
        device_name: Option<&str>,
    ) -> Result<(Self, RingConsumer), MicError> {
        hold_com();
        let host = cpal::default_host();

        let device = if let Some(target) = device_name {
            host.input_devices()
                .ok()
                .and_then(|mut devs| devs.find(|d| {
                    d.name().ok().as_deref() == Some(target)
                }))
                .ok_or(MicError::NoInputDevice)?
        } else {
            host.default_input_device().ok_or(MicError::NoInputDevice)?
        };

        let device_name = device.name().unwrap_or_else(|_| "unknown".into());
        info!("[Mic] Using input device: {}", device_name);

        // int16 at the target rate, else any format at it, else the device default.
        // `min_by_key` returns the first of equal keys, so the device's order breaks ties.
        let at_rate = device.supported_input_configs()
            .map_err(|e| MicError::ConfigQuery(e.to_string()))?
            .filter(|range| {
                range.min_sample_rate() <= sample_rate && sample_rate <= range.max_sample_rate()
            })
            .min_by_key(|range| range.sample_format() != SampleFormat::I16)
            .map(|range| range.with_sample_rate(sample_rate));

        let supported_config = match at_rate {
            Some(config) => config,
            None => {
                let default = device.default_input_config()
                    .map_err(|e| MicError::ConfigQuery(e.to_string()))?;
                warn!("[Mic] No config at {}Hz found, using default: {}Hz {} ch",
                    sample_rate, default.sample_rate(), default.channels());
                default
            }
        };
        let format = supported_config.sample_format();

        info!("[Mic] Stream config: {}Hz, {} ch, {:?}",
            supported_config.sample_rate(), supported_config.channels(), format);

        let stream_config: StreamConfig = supported_config.config();

        // The `Mutex` around the producer is the echo suppression (module doc).
        let rb = HeapRb::<i16>::new(RING_SECONDS * sample_rate as usize);
        let (prod, cons) = rb.split();
        let prod = Arc::new(Mutex::new(prod));

        let running = Arc::new(AtomicBool::new(true));

        let stream = match format {
            SampleFormat::I16 => build_stream::<i16>(
                &device, &stream_config, sample_rate, |data, _| data,
                prod, running.clone(),
            )?,
            SampleFormat::F32 => build_stream::<f32>(
                &device, &stream_config, sample_rate, f32_to_i16,
                prod, running.clone(),
            )?,
            _ => {
                return Err(MicError::UnsupportedFormat(format!("{:?}", format)));
            }
        };

        stream.play().map_err(|e| MicError::PlayStream(e.to_string()))?;
        info!("[Mic] Capture started (ring buffer: {}s)", RING_SECONDS);

        Ok((
            Self {
                _stream: Some(stream),
                running,
            },
            cons,
        ))
    }

    /// Stop capturing. The stream is dropped, closing the device.
    pub fn stop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
        if let Some(stream) = self._stream.take() {
            let _ = stream.pause();
            drop(stream);
        }
        info!("[Mic] Capture stopped");
    }
}

impl Drop for MicCapture {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Build the input stream for samples of type `T`, which `to_i16` turns into int16 before
/// the downmix and resample to `sample_rate`. `to_i16` returns either the device's buffer
/// or the buffer it is handed, filled.
///
/// The stream's resampler and the buffers the callback converts, downmixes and resamples
/// into are built here and owned by the callback, so their state needs no lock. The
/// buffers grow with the largest buffer the device has delivered and are reused from one
/// callback to the next. The callback takes the producer with `try_lock` and drops the
/// buffer on contention: the echo suppression in the module doc. A dropped buffer has
/// already passed through the resampler, so the stream's time stays continuous.
fn build_stream<T: SizedSample + 'static>(
    device: &cpal::Device,
    config: &StreamConfig,
    sample_rate: u32,
    to_i16: for<'a> fn(&'a [T], &'a mut Vec<i16>) -> &'a [i16],
    prod: Arc<Mutex<HeapProd<i16>>>,
    running: Arc<AtomicBool>,
) -> Result<cpal::Stream, MicError> {
    let channels = config.channels as usize;
    let need_downmix = channels > 1;
    let mut resampler = (config.sample_rate != sample_rate)
        .then(|| Resampler::new(config.sample_rate, sample_rate));
    let mut converted = Vec::new();
    let mut mono = Vec::new();
    let mut resampled = Vec::new();

    device.build_input_stream(
        config,
        move |data: &[T], _info: &cpal::InputCallbackInfo| {
            if !running.load(Ordering::Relaxed) {
                return;
            }
            let mut pcm = to_i16(data, &mut converted);
            if need_downmix {
                downmix(pcm, channels, &mut mono);
                pcm = &mono;
            }
            if let Some(resampler) = resampler.as_mut() {
                resampled.clear();
                resampler.push(pcm, &mut resampled);
                pcm = &resampled;
            }
            if let Ok(mut p) = prod.try_lock() {
                p.push_slice(pcm);
            }
        },
        move |err| {
            error!("[Mic] Stream error: {}", err);
        },
        None,
    ).map_err(|e| MicError::BuildStream(e.to_string()))
}

/// Downmix interleaved int16 to mono by averaging the channels, then resample the whole
/// buffer from `src_rate` to `dst_rate` through the resampler a capture stream owns, its
/// end followed by silence: `len * dst_rate / src_rate` samples, rounded up.
///
/// Public so the `vad_from_wav` example converts a file through the filter a device that
/// cannot deliver the configured rate or channel count goes through. The caller computes
/// the `need_*` flags once.
pub fn convert_to_mono_i16(
    data: &[i16],
    channels: usize,
    need_downmix: bool,
    need_resample: bool,
    src_rate: f64,
    dst_rate: f64,
) -> Vec<i16> {
    let mut downmixed = Vec::new();
    let mono: &[i16] = if need_downmix && channels > 1 {
        downmix(data, channels, &mut downmixed);
        &downmixed
    } else {
        data
    };
    if !need_resample {
        return mono.to_vec();
    }
    let mut resampler = Resampler::new(src_rate.round() as u32, dst_rate.round() as u32);
    let mut out = Vec::new();
    resampler.push(mono, &mut out);
    resampler.finish(&mut out);
    out
}

/// f32 samples into `buf` as int16, each clamped to [-1, 1] and scaled by 32767.
fn f32_to_i16<'a>(data: &[f32], buf: &'a mut Vec<i16>) -> &'a [i16] {
    buf.clear();
    buf.extend(data.iter().map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16));
    buf
}

/// Interleaved int16 into `mono`, each frame (one sample from every channel) the mean of
/// its channels.
fn downmix(data: &[i16], channels: usize, mono: &mut Vec<i16>) {
    mono.clear();
    mono.extend(data.chunks_exact(channels).map(|frame| {
        let sum: i32 = frame.iter().map(|&s| s as i32).sum();
        (sum / channels as i32) as i16
    }));
}

/// How far down the stop band is, in dB. It starts at the lower rate's Nyquist, so a sound
/// above the Nyquist folds back at least this far below its level.
const STOP_BAND_DB: f64 = 80.0;

/// The transition band, as a fraction of the lower rate: from 7.5 to 8 kHz at 16 kHz. Its
/// middle, 7.75 kHz, is the -6 dB point; libswresample's lies between 7.7 and 7.8 kHz.
const TRANSITION: f64 = 1.0 / 32.0;

/// The most kernel rows the resampler tabulates. A rate pair whose step has a denominator
/// up to this is exact, which every common device rate to 16 kHz is (640 for 11025 Hz);
/// another interpolates between neighbouring rows.
const MAX_PHASES: u64 = 1024;

/// A windowed-sinc resampler for one stream: a Kaiser-windowed low-pass tabulated at
/// `phases` fractions of an input sample, the input the next output still reads, and the
/// next output's position, exact as an integer and a fraction over `den`.
struct Resampler {
    /// `phases + 1` rows of `2 * half` taps; row `p` is the kernel at fraction `p / phases`,
    /// its taps summing to 1.
    kernel: Vec<f32>,
    half: usize,
    phases: u64,
    /// The step per output: `whole + rem / den` input samples.
    whole: usize,
    rem: u64,
    den: u64,
    /// The input from the first sample the next output reads; the stream starts after
    /// `half - 1` samples of silence.
    history: Vec<f32>,
    /// The next output sits at `history[base]` plus `frac / den` of a sample.
    base: usize,
    frac: u64,
}

impl Resampler {
    fn new(src_rate: u32, dst_rate: u32) -> Self {
        let (src, dst) = (u64::from(src_rate), u64::from(dst_rate));
        let common = gcd(src, dst);
        let (num, den) = (src / common, dst / common);

        // Kaiser's window over the transition, in cycles per input sample. His formulas for
        // its shape and length are estimates: fed STOP_BAND_DB they came out 0.2 dB short
        // of it at the stop band's edge, and fed one dB more they meet it.
        let lower = src.min(dst) as f64;
        let transition = lower * TRANSITION / src as f64;
        let cutoff = (lower / 2.0) / src as f64 - transition / 2.0;
        let design_db = STOP_BAND_DB + 1.0;
        let half_width = (design_db - 7.95) / (14.36 * transition) / 2.0;
        let beta = 0.1102 * (design_db - 8.7);
        let half = half_width.ceil() as usize;
        let phases = den.min(MAX_PHASES);

        let window_norm = bessel_i0(beta);
        let mut kernel = Vec::with_capacity((phases as usize + 1) * 2 * half);
        for p in 0..=phases {
            let frac = p as f64 / phases as f64;
            let row: Vec<f64> = (0..2 * half)
                .map(|i| {
                    let t = frac + half as f64 - 1.0 - i as f64;
                    let x = t / half_width;
                    if x.abs() >= 1.0 {
                        return 0.0;
                    }
                    let arg = 2.0 * PI * cutoff * t;
                    let sinc = if arg == 0.0 { 1.0 } else { arg.sin() / arg };
                    sinc * bessel_i0(beta * (1.0 - x * x).sqrt()) / window_norm
                })
                .collect();
            let sum: f64 = row.iter().sum();
            kernel.extend(row.iter().map(|&h| (h / sum) as f32));
        }

        Self {
            kernel,
            half,
            phases,
            whole: (num / den) as usize,
            rem: num % den,
            den,
            history: vec![0.0; half - 1],
            base: half - 1,
            frac: 0,
        }
    }

    /// Resample `input`, the stream's next samples, appending to `out` every output whose
    /// taps the input now covers. The rest wait for the next call.
    fn push(&mut self, input: &[i16], out: &mut Vec<i16>) {
        self.history.extend(input.iter().map(|&s| f32::from(s)));
        while self.base + self.half < self.history.len() {
            out.push(self.next_sample());
        }
        let spent = self.base + 1 - self.half;
        self.history.drain(..spent);
        self.base -= spent;
    }

    /// End the stream: the outputs up to its last sample, read against silence after it.
    fn finish(mut self, out: &mut Vec<i16>) {
        let end = self.history.len();
        self.history.resize(end + self.half, 0.0);
        while self.base < end {
            out.push(self.next_sample());
        }
    }

    /// The output at the current position, then a step to the next.
    fn next_sample(&mut self) -> i16 {
        let taps = 2 * self.half;
        let input = &self.history[self.base + 1 - self.half..self.base + 1 + self.half];
        let row = |p: usize| -> f32 {
            self.kernel[p * taps..(p + 1) * taps].iter().zip(input).map(|(h, x)| h * x).sum()
        };
        let at = self.frac * self.phases;
        let p = (at / self.den) as usize;
        let weight = (at % self.den) as f32 / self.den as f32;
        let mut y = row(p);
        if weight > 0.0 {
            y += weight * (row(p + 1) - y);
        }

        self.base += self.whole;
        self.frac += self.rem;
        if self.frac >= self.den {
            self.frac -= self.den;
            self.base += 1;
        }
        y.round() as i16
    }
}

fn gcd(a: u64, b: u64) -> u64 {
    if b == 0 { a } else { gcd(b, a % b) }
}

/// The modified Bessel function of the first kind, order 0, by its power series: the
/// Kaiser window's shape.
fn bessel_i0(x: f64) -> f64 {
    let quarter_x2 = x * x / 4.0;
    let (mut sum, mut term, mut k) = (1.0, 1.0, 1.0);
    while term > sum * 1e-17 {
        term *= quarter_x2 / (k * k);
        sum += term;
        k += 1.0;
    }
    sum
}

/// int16 samples as little-endian bytes, the PCM of a segment's binary frame.
pub fn samples_to_bytes(samples: &[i16]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(samples.len() * 2);
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// Errors from microphone capture.
#[derive(Debug, thiserror::Error)]
pub enum MicError {
    #[error("no input device available")]
    NoInputDevice,
    #[error("failed to query input configs: {0}")]
    ConfigQuery(String),
    #[error("failed to build input stream: {0}")]
    BuildStream(String),
    #[error("failed to start stream: {0}")]
    PlayStream(String),
    #[error("unsupported sample format: {0}")]
    UnsupportedFormat(String),
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- samples_to_bytes --

    #[test]
    fn samples_to_bytes_known_values() {
        // i16 0x0100 = 256 → LE bytes [0x00, 0x01]
        let samples = vec![256i16, -1i16];
        let bytes = samples_to_bytes(&samples);
        assert_eq!(bytes, vec![0x00, 0x01, 0xFF, 0xFF]);
    }

    #[test]
    fn samples_to_bytes_empty() {
        assert!(samples_to_bytes(&[]).is_empty());
    }

    #[test]
    fn samples_to_bytes_length() {
        let samples = vec![0i16; 100];
        assert_eq!(samples_to_bytes(&samples).len(), 200);
    }

    #[test]
    fn samples_to_bytes_roundtrip() {
        let original = vec![1000i16, -2000, 0, i16::MAX, i16::MIN];
        let bytes = samples_to_bytes(&original);
        let recovered: Vec<i16> = bytes.chunks_exact(2)
            .map(|c| i16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(original, recovered);
    }

    // -- convert_to_mono_i16 --

    #[test]
    fn mono_passthrough_no_resample() {
        let data = vec![100i16, 200, 300];
        let out = convert_to_mono_i16(&data, 1, false, false, 16000.0, 16000.0);
        assert_eq!(out, data);
    }

    #[test]
    fn stereo_to_mono_averages_channels() {
        // L=100, R=200 → mono = (100+200)/2 = 150
        let data = vec![100i16, 200, 400, 600];
        let out = convert_to_mono_i16(&data, 2, true, false, 16000.0, 16000.0);
        assert_eq!(out, vec![150, 500]);
    }

    #[test]
    fn stereo_to_mono_halves_length() {
        let data = vec![0i16; 100]; // 50 stereo frames
        let out = convert_to_mono_i16(&data, 2, true, false, 16000.0, 16000.0);
        assert_eq!(out.len(), 50);
    }

    #[test]
    fn stereo_to_mono_handles_negative() {
        // L=-100, R=100 → mono = 0
        let data = vec![-100i16, 100];
        let out = convert_to_mono_i16(&data, 2, true, false, 16000.0, 16000.0);
        assert_eq!(out, vec![0]);
    }

    #[test]
    fn resample_2x_downsample() {
        let data = vec![0i16, 500, 1000, 1500];
        let out = convert_to_mono_i16(&data, 1, false, true, 32000.0, 16000.0);
        // 2:1 downsample: 4 → 2 samples
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn stereo_plus_resample() {
        // 4 stereo frames at 32kHz → mono at 16kHz = 2 samples
        let data = vec![100i16, 200, 300, 400, 500, 600, 700, 800];
        let out = convert_to_mono_i16(&data, 2, true, true, 32000.0, 16000.0);
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn mono_no_downmix_flag_ignores_channels() {
        let data = vec![100i16, 200, 300];
        // need_downmix=false even though channels=2 → passthrough (broken input, but no crash)
        let out = convert_to_mono_i16(&data, 2, false, false, 16000.0, 16000.0);
        assert_eq!(out, data);
    }

    #[test]
    fn empty_input_returns_empty() {
        let out = convert_to_mono_i16(&[], 1, false, false, 16000.0, 16000.0);
        assert!(out.is_empty());
    }

    // -- f32_to_i16 --

    /// An f32 callback converts into the buffer the stream hands it: clamped to full
    /// scale, truncated toward zero, and in the memory the first callback grew it to when
    /// the next is as large or shorter.
    #[test]
    fn f32_samples_convert_clamped_into_the_buffer_a_callback_reuses() {
        let expected = [32767i16, -32767, 16383, 0].repeat(128);
        let full = [2.0f32, -2.0, 0.5, 0.0].repeat(128);
        let mut buf = Vec::new();
        assert_eq!(f32_to_i16(&full, &mut buf), expected);
        let (ptr, capacity) = (buf.as_ptr(), buf.capacity());

        for len in [full.len(), 100] {
            assert_eq!(f32_to_i16(&full[..len], &mut buf), &expected[..len]);
            assert_eq!((buf.as_ptr(), buf.capacity()), (ptr, capacity), "a {len}-sample callback");
        }
    }

    // -- Resampler: docs/history.md, section "The microphone resampler filters and keeps
    // its phase (2026-12-02)" --

    /// Device rates a capture may have to resample to 16 kHz: the common one, one whose
    /// step is a fraction (160 kernel rows), and one below the target.
    const DEVICE_RATES: [u32; 3] = [48000, 44100, 8000];

    /// Deterministic broadband int16 noise, so every band and every kernel row is used.
    fn noise(len: usize) -> Vec<i16> {
        let mut state = 0x2545_f491_u32;
        (0..len)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 16) as i16 / 2
            })
            .collect()
    }

    fn tone(freq: f64, rate: u32, seconds: f64, amplitude: f64) -> Vec<i16> {
        (0..(rate as f64 * seconds) as usize)
            .map(|n| (amplitude * (2.0 * PI * freq * n as f64 / rate as f64).sin()).round() as i16)
            .collect()
    }

    /// The magnitude of one DFT bin of `x`, at `freq` for a rate of `rate`.
    fn bin(x: impl Iterator<Item = f64>, freq: f64, rate: u32) -> f64 {
        let w = 2.0 * PI * freq / rate as f64;
        let (re, im) = x.enumerate().fold((0.0, 0.0), |(re, im), (n, s)| {
            (re + s * (w * n as f64).cos(), im + s * (w * n as f64).sin())
        });
        re.hypot(im)
    }

    /// The amplitude of the `freq` component of one second of `y` at `rate`: one bin, so
    /// the rounding noise spread over the band barely reaches it.
    fn amplitude(y: &[i16], freq: f64, rate: u32) -> f64 {
        2.0 * bin(y[..rate as usize].iter().map(|&s| f64::from(s)), freq, rate) / rate as f64
    }

    /// The gain, in dB, from a tone at `freq` into a device at `src` to what 16 kHz holds
    /// of it, at `freq` or where it folds back. One second is read from 0.25 s in, past
    /// the filter's start.
    fn gain_db(freq: f64, src: u32) -> f64 {
        let dst = 16000;
        let input = tone(freq, src, 1.5, 30000.0);
        let out = convert_to_mono_i16(&input, 1, false, true, src as f64, dst as f64);
        let heard = (freq - dst as f64 * (freq / dst as f64).round()).abs();
        let a_in = amplitude(&input[src as usize / 4..], freq, src);
        let a_out = amplitude(&out[dst as usize / 4..], heard, dst);
        20.0 * (a_out / a_in).log10()
    }

    /// The resampler's state is the stream's: callbacks of any size give the samples the
    /// whole signal gives, where a resample that restarts at each callback does not.
    #[test]
    fn a_stream_resampled_callback_by_callback_equals_the_signal_resampled_whole() {
        let signal = noise(48000);
        for src in DEVICE_RATES {
            let whole = convert_to_mono_i16(&signal, 1, false, true, src as f64, 16000.0);

            let mut resampler = Resampler::new(src, 16000);
            let mut streamed = Vec::new();
            let mut rest: &[i16] = &signal;
            for size in [512, 480, 441, 1, 0, 1024, 7].iter().cycle() {
                if rest.is_empty() {
                    break;
                }
                let (piece, after) = rest.split_at((*size).min(rest.len()));
                resampler.push(piece, &mut streamed);
                rest = after;
            }
            resampler.finish(&mut streamed);
            assert!(streamed == whole, "{src} Hz: callback by callback differs from whole");
        }
    }

    /// Per-callback interpolation dropped the fraction of a sample each buffer ended on,
    /// 0.39% at 512-sample buffers from 48 kHz. Here the samples still owed after any
    /// number of callbacks are the filter's lookahead, and the end of the stream pays them.
    #[test]
    fn a_stream_loses_no_samples_however_many_callbacks_it_takes() {
        let callback = noise(512);
        for src in DEVICE_RATES {
            let mut resampler = Resampler::new(src, 16000);
            let lookahead = (resampler.half as u64 * 16000).div_ceil(src as u64) + 1;
            let mut out = Vec::new();
            let mut fed = 0u64;
            for _ in 0..1000 {
                resampler.push(&callback, &mut out);
                fed += callback.len() as u64;
                let owed = fed * 16000 / src as u64 - out.len() as u64;
                assert!(owed <= lookahead, "{src} Hz: {owed} samples owed after {fed} in");
            }
            resampler.finish(&mut out);
            assert_eq!(out.len() as u64, (fed * 16000).div_ceil(src as u64), "{src} Hz");
        }
    }

    /// A sound above 8 kHz has nowhere to go at 16 kHz but back into the band Whisper
    /// hears. Unfiltered, a tone at 48 kHz decimated to 16 kHz folds back whole.
    #[test]
    fn a_tone_above_the_destination_nyquist_folds_back_below_the_stop_band() {
        for (src, freq) in [(48000, 8050.0), (48000, 9000.0), (48000, 12000.0),
                            (48000, 20000.0), (44100, 8050.0), (44100, 15000.0)] {
            let gain = gain_db(freq, src);
            assert!(gain < -STOP_BAND_DB, "{freq} Hz from {src} Hz came out at {gain:.1} dB");
        }
    }

    /// The stop band starts at the Nyquist itself. Within a few dozen Hz of it a folded
    /// tone is a few int16 steps, too few to measure against 80 dB, so the kernel's own
    /// response is read there: every 40th row, to stay fast in a debug build, from the
    /// Nyquist up, and the pass band below.
    #[test]
    fn the_kernel_holds_the_stop_band_from_the_nyquist_and_the_ripple_below_the_pass_edge() {
        let ripple_db = 20.0 * (1.0 + 10f64.powf(-STOP_BAND_DB / 20.0)).log10();
        for src in [48000u32, 44100] {
            let r = Resampler::new(src, 16000);
            let taps = 2 * r.half;
            for p in (0..r.phases as usize).step_by(40) {
                let row = &r.kernel[p * taps..(p + 1) * taps];
                let db = |freq: f64| 20.0 * bin(row.iter().map(|&h| f64::from(h)), freq, src).log10();
                let stop = (0..400).map(|k| 8000.0 + k as f64)
                    .chain((0..).map(|k| 8400.0 + 25.0 * k as f64).take_while(|&f| f <= src as f64 / 2.0));
                for freq in stop {
                    assert!(db(freq) < -STOP_BAND_DB, "{src} Hz row {p}: {freq} Hz at {:.2} dB", db(freq));
                }
                for freq in (1..=300).map(|k| 25.0 * k as f64) {
                    assert!(db(freq).abs() <= ripple_db, "{src} Hz row {p}: {freq} Hz at {:.5} dB", db(freq));
                }
            }
        }
    }

    /// Speech passes as it was said: the window's ripple in the pass band is the stop
    /// band's, 10^(-80/20) of the level.
    #[test]
    fn a_speech_band_tone_passes_within_the_pass_band_ripple() {
        let ripple_db = 20.0 * (1.0 + 10f64.powf(-STOP_BAND_DB / 20.0)).log10();
        for src in [48000, 44100] {
            for freq in [300.0, 1000.0, 3400.0, 6000.0, 7000.0] {
                let gain = gain_db(freq, src);
                assert!(gain.abs() <= ripple_db,
                    "{freq} Hz from {src} Hz came out at {gain:.5} dB, ripple {ripple_db:.5}");
            }
        }
    }

    // -- list_input_devices --

    #[test]
    fn list_devices_does_not_panic() {
        // Runs with no sound card. The default is marked once where it opens for capture
        // and not at all where it does not: ALSA with no card still lists its `null`
        // plugin as an input, while its `default` needs a card (measured in an
        // ubuntu:24.04 container, 2026-11-07).
        let devices = list_input_devices();
        let default_opens = cpal::default_host()
            .default_input_device()
            .is_some_and(|d| d.supports_input());
        let default_count = devices.iter().filter(|(_, d)| *d).count();
        assert_eq!(default_count, usize::from(default_opens),
            "the default is marked once exactly when it opens: {devices:?}");
    }

    #[test]
    fn list_devices_names_are_nonempty() {
        let devices = list_input_devices();
        for (name, _) in &devices {
            assert!(!name.is_empty(), "device name should not be empty");
        }
    }

    /// The callback's `try_lock` and `push_slice` work on a producer behind a `Mutex`,
    /// the echo suppression in the module doc. The test builds its own producer and does
    /// not reach `MicCapture::start`, so it still passes if the `Mutex` is removed there.
    #[test]
    fn a_mutex_guarded_producer_takes_try_lock_and_push() {
        let rb = ringbuf::HeapRb::<i16>::new(1024);
        let (prod, _cons) = rb.split();
        let guarded = Arc::new(std::sync::Mutex::new(prod));

        {
            let mut p = guarded.try_lock().expect("uncontended lock must succeed");
            use ringbuf::traits::Producer;
            p.push_slice(&[0i16; 10]);
        }
    }
}
