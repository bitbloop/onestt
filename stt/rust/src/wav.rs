//! A WAV file as the PCM this module transcribes.
//!
//! Strict: 16-bit mono, at the rate the header states. Another format read as 16-bit
//! mono would transcribe noise, which looks like a bad model, so it is an error naming
//! what was found. Chunks are walked, not assumed to start at byte 44, because an edited
//! file carries `LIST` or `fact` between `fmt ` and `data`.

use std::io::Read;
use std::path::{Component, Path, Prefix};

use crate::pipeline::decode_i16_le;
use crate::protocol::MAX_PCM_BYTES;

/// A 16-bit mono WAV file -> (samples, rate in Hz).
///
/// Errors name the file, because the path is what the caller can correct.
pub fn read_pcm16_mono(path: &Path) -> Result<(Vec<i16>, u32), String> {
    let bytes = read_within_one_request(path).map_err(|e| format!("{}: {e}", path.display()))?;
    parse_pcm16_mono(&bytes).map_err(|e| format!("{}: {e}", path.display()))
}

/// The bytes of a regular file of at most [`MAX_PCM_BYTES`], so its PCM fits the one frame
/// a request to `stt_server` carries.
///
/// The metadata is asked before the open, because opening a FIFO blocks until a writer
/// comes and a device such as `/dev/zero` never ends. The read is bounded too, because a
/// procfs file such as `/proc/self/pagemap` is regular, states a length of 0 and streams
/// until memory runs out. On Windows a network share or the device namespace is refused
/// before the filesystem is asked anything, since asking is what reaches the share.
fn read_within_one_request(path: &Path) -> Result<Vec<u8>, String> {
    if let Some(Component::Prefix(p)) = path.components().next() {
        if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
            return Err("a network or device path; only a path on a drive letter is read".into());
        }
    }
    let too_large = || {
        format!("larger than the {} MiB one request to the STT server carries", MAX_PCM_BYTES >> 20)
    };
    let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
    if !meta.is_file() {
        return Err("not a regular file".into());
    }
    if meta.len() > MAX_PCM_BYTES as u64 {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_PCM_BYTES as u64 + 1).read_to_end(&mut bytes))
        .map_err(|e| e.to_string())?;
    if bytes.len() > MAX_PCM_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

/// The parser on bytes, so the format rules are tested without a file for each.
fn parse_pcm16_mono(b: &[u8]) -> Result<(Vec<i16>, u32), String> {
    if b.len() < 44 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err("not a RIFF/WAVE file".into());
    }
    let (mut rate, mut channels, mut bits) = (0u32, 0u16, 0u16);
    let mut pos = 12;
    while pos + 8 <= b.len() {
        let id = &b[pos..pos + 4];
        let size = u32::from_le_bytes([b[pos + 4], b[pos + 5], b[pos + 6], b[pos + 7]]) as usize;
        let body = pos + 8;
        if id == b"fmt " && body + 16 <= b.len() {
            channels = u16::from_le_bytes([b[body + 2], b[body + 3]]);
            rate = u32::from_le_bytes([b[body + 4], b[body + 5], b[body + 6], b[body + 7]]);
            bits = u16::from_le_bytes([b[body + 14], b[body + 15]]);
        } else if id == b"data" {
            if channels != 1 || bits != 16 {
                return Err(format!("need 16-bit mono, got {bits}-bit x{channels}"));
            }
            // A truncated file claims more than it holds; read what is there.
            let end = (body + size).min(b.len());
            return Ok((decode_i16_le(&b[body..end]), rate));
        }
        // Chunks are word-aligned: an odd size is followed by one pad byte.
        pos = body + size + (size & 1);
    }
    Err("no data chunk".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A WAV with a `fmt ` chunk, an optional filler chunk before the data, and PCM.
    fn wav(channels: u16, bits: u16, rate: u32, pcm: &[u8], filler: Option<&[u8; 4]>) -> Vec<u8> {
        let block_align = channels * bits / 8;
        let mut fmt = Vec::new();
        fmt.extend(1u16.to_le_bytes()); // PCM
        fmt.extend(channels.to_le_bytes());
        fmt.extend(rate.to_le_bytes());
        fmt.extend((rate * block_align as u32).to_le_bytes());
        fmt.extend(block_align.to_le_bytes());
        fmt.extend(bits.to_le_bytes());

        let mut body = Vec::new();
        body.extend(b"WAVE");
        body.extend(b"fmt ");
        body.extend((fmt.len() as u32).to_le_bytes());
        body.extend(&fmt);
        if let Some(id) = filler {
            body.extend(id);
            body.extend(4u32.to_le_bytes());
            body.extend([0u8; 4]);
        }
        body.extend(b"data");
        body.extend((pcm.len() as u32).to_le_bytes());
        body.extend(pcm);

        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend((4 + body.len() as u32).to_le_bytes());
        out.extend(&body);
        out
    }

    /// The samples, and the rate that travels with them.
    #[test]
    fn a_mono_16_bit_file_reads_as_samples_and_its_own_rate() {
        let pcm: Vec<u8> = [1i16, -2, 3, -4].iter().flat_map(|s| s.to_le_bytes()).collect();
        let (samples, rate) = parse_pcm16_mono(&wav(1, 16, 16000, &pcm, None)).unwrap();
        assert_eq!(samples, vec![1, -2, 3, -4]);
        assert_eq!(rate, 16000);
    }

    /// A 48 kHz file reports 48000, not the module's 16000.
    #[test]
    fn the_rate_reported_is_the_headers_not_a_default() {
        let (_, rate) = parse_pcm16_mono(&wav(1, 16, 48000, &[0; 8], None)).unwrap();
        assert_eq!(rate, 48000);
    }

    /// An edited file carries `LIST` metadata between `fmt ` and `data`.
    #[test]
    fn a_chunk_between_fmt_and_data_is_skipped_not_transcribed() {
        let pcm: Vec<u8> = [7i16, 9].iter().flat_map(|s| s.to_le_bytes()).collect();
        let (samples, _) = parse_pcm16_mono(&wav(1, 16, 16000, &pcm, Some(b"LIST"))).unwrap();
        assert_eq!(samples, vec![7, 9], "the filler chunk's bytes must not become audio");
    }

    /// Refused, not reinterpreted, naming the format the caller has to convert from.
    #[test]
    fn stereo_and_24_bit_are_refused_by_name() {
        let stereo = parse_pcm16_mono(&wav(2, 16, 16000, &[0; 16], None)).unwrap_err();
        assert!(stereo.contains("16-bit x2"), "{stereo}");
        let wide = parse_pcm16_mono(&wav(1, 24, 16000, &[0; 12], None)).unwrap_err();
        assert!(wide.contains("24-bit x1"), "{wide}");
    }

    /// A file that is not a WAV, and a WAV with headers and no data.
    #[test]
    fn a_non_wav_and_a_headerless_file_are_errors_not_empty_audio() {
        assert!(parse_pcm16_mono(b"not audio at all, and shorter than a header").is_err());
        let mp3 = {
            let mut b = vec![0u8; 64];
            b[0..4].copy_from_slice(b"ID3\x04");
            b
        };
        assert_eq!(parse_pcm16_mono(&mp3).unwrap_err(), "not a RIFF/WAVE file");

        // No data chunk is an error, not zero samples sent to a model. The filler chunk
        // keeps the file past the length check, so the missing data chunk is what fails.
        let mut headers = wav(1, 16, 16000, &[0; 8], Some(b"LIST"));
        let cut = headers.len() - 16; // drop the whole data chunk
        headers.truncate(cut);
        assert_eq!(parse_pcm16_mono(&headers).unwrap_err(), "no data chunk");
    }

    /// A `data` size larger than the file (a truncated download, a killed recorder) reads
    /// what is there and does not panic on the slice.
    #[test]
    fn a_truncated_file_reads_the_bytes_it_has() {
        let pcm: Vec<u8> = [1i16, 2, 3, 4].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut b = wav(1, 16, 16000, &pcm, None);
        b.truncate(b.len() - 4); // two samples gone, the header still claims four
        let (samples, _) = parse_pcm16_mono(&b).unwrap();
        assert_eq!(samples, vec![1, 2]);
    }

    /// The message names the path the caller passed.
    #[test]
    fn a_missing_file_names_itself() {
        let p = std::env::temp_dir().join("stt_core_no_such_file.wav");
        let e = read_pcm16_mono(&p).unwrap_err();
        assert!(e.contains("stt_core_no_such_file.wav"), "{e}");
    }

    /// Refused on the metadata. Read, `/dev/null` is an empty file and the error would be
    /// the parser's; a FIFO, refused by the same test, would block the open.
    #[test]
    fn a_path_that_is_not_a_regular_file_is_refused_before_it_is_read() {
        let dir = std::env::temp_dir();
        let e = read_pcm16_mono(&dir).unwrap_err();
        assert_eq!(e, format!("{}: not a regular file", dir.display()));
        if cfg!(unix) {
            let e = read_pcm16_mono(Path::new("/dev/null")).unwrap_err();
            assert_eq!(e, "/dev/null: not a regular file");
        }
    }

    /// A valid header whose data runs to the end of a sparse file: one byte over the cap is
    /// refused on its length, and the cap itself reads whole.
    #[test]
    fn a_file_larger_than_the_server_takes_is_refused_before_it_is_read() {
        let p = std::env::temp_dir().join(format!("stt_core_over_the_cap_{}.wav", std::process::id()));
        let mut header = wav(1, 16, 16000, &[], None);
        let data = (MAX_PCM_BYTES - header.len()) as u32;
        let at = header.len() - 4;
        header[at..].copy_from_slice(&data.to_le_bytes());
        std::fs::write(&p, &header).unwrap();
        let f = std::fs::OpenOptions::new().write(true).open(&p).unwrap();

        f.set_len(MAX_PCM_BYTES as u64 + 1).unwrap();
        let over = read_pcm16_mono(&p);
        f.set_len(MAX_PCM_BYTES as u64).unwrap();
        let whole = read_pcm16_mono(&p);
        drop(f);
        std::fs::remove_file(&p).unwrap();

        let over = over.unwrap_err();
        assert!(over.starts_with(&p.display().to_string()), "{over}");
        assert!(over.ends_with("larger than the 16 MiB one request to the STT server carries"),
                "{over}");
        assert_eq!(whole.unwrap().0.len(), data as usize / 2);
    }

    /// `/proc/self/pagemap` is a regular file stating a length of 0 that streams far past
    /// the cap: read unbounded it ends in "out of memory", bounded it fails by the cap.
    #[test]
    fn a_file_that_understates_its_length_is_read_no_further_than_the_cap() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let e = read_pcm16_mono(Path::new("/proc/self/pagemap")).unwrap_err();
        assert!(e.starts_with("/proc/self/pagemap: ") && !e.contains("out of memory"), "{e}");
    }

    /// Lexical, so no share is reached and no device opened: the refusal is the rule's,
    /// not a network timeout's. A drive letter, plain or verbatim, reaches the filesystem.
    #[cfg(windows)]
    #[test]
    fn a_network_or_device_path_is_refused() {
        for p in [
            r"\\server\share\x.wav",
            r"\\?\UNC\server\share\x.wav",
            r"\\.\pipe\x.wav",
            r"\\.\COM1",
            r"\\?\GLOBALROOT\Device\x.wav",
        ] {
            let e = read_pcm16_mono(Path::new(p)).unwrap_err();
            assert_eq!(e, format!("{p}: a network or device path; only a path on a drive \
                                   letter is read"));
        }
        for p in [r"C:\stt_core_no_such_dir\x.wav", r"\\?\C:\stt_core_no_such_dir\x.wav"] {
            let e = read_pcm16_mono(Path::new(p)).unwrap_err();
            assert!(!e.contains("network or device"), "{e}");
        }
    }
}
