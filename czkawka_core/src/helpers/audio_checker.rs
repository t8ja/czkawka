use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::common::consts::AUDIO_FILES_FFMPEG_EXTRA_EXTENSIONS;
use crate::common::ffmpeg_utils::is_ffmpeg_available;
use crate::common::process_utils::{disable_windows_console_window, run_command_interruptible, run_command_interruptible_streaming};
use crate::common::progress_stop_handler::check_if_stop_received;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCheckError {
    UnsupportedCodec(String),
    Other(String),
}

impl AudioCheckError {
    fn other(err: &Error) -> Self {
        Self::Other(err.to_string())
    }
}

fn verify_audio_decoder_options() -> AudioDecoderOptions {
    let mut opts = AudioDecoderOptions::default();
    opts.verify = true;
    opts
}

fn extension_hint(path: Option<&Path>) -> Hint {
    let mut hint = Hint::new();
    if let Some(ext) = path.and_then(|p| p.extension()).and_then(std::ffi::OsStr::to_str) {
        hint.with_extension(ext);
    }
    hint
}

fn is_ffmpeg_extra_audio_extension(path: &Path) -> bool {
    path.extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|ext| AUDIO_FILES_FFMPEG_EXTRA_EXTENSIONS.contains(&ext.to_ascii_lowercase().as_str()))
}

fn decode_symphonia_stream(
    file_handler: File,
    path_hint: Option<&Path>,
    stop_flag: &Arc<AtomicBool>,
    mut pcm_hasher: Option<&mut blake3::Hasher>,
) -> Result<Option<()>, AudioCheckError> {
    let mss = MediaSourceStream::new(Box::new(file_handler), Default::default());
    let hint = extension_hint(path_hint);

    let mut format = match symphonia::default::get_probe().probe(&hint, mss, FormatOptions::default(), MetadataOptions::default()) {
        Ok(f) => f,
        Err(err) => {
            if let Some(p) = path_hint
                && is_ffmpeg_extra_audio_extension(p)
            {
                return Err(AudioCheckError::UnsupportedCodec(err.to_string()));
            }
            return Err(AudioCheckError::Other(format!("probe info not available/file not recognized: {err}")));
        }
    };

    let Some(track) = format.tracks().iter().find(|t| matches!(t.codec_params.as_ref(), Some(CodecParameters::Audio(_)))) else {
        return Err(AudioCheckError::Other("no supported audio track found".to_string()));
    };

    let mut track_id = track.id;
    let declared_frames = track.num_frames;
    let mut audio_params = match track.codec_params.as_ref() {
        Some(CodecParameters::Audio(p)) => p.clone(),
        _ => unreachable!(),
    };

    let dec_opts = verify_audio_decoder_options();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&audio_params, &dec_opts)
        .map_err(|e| AudioCheckError::UnsupportedCodec(e.to_string()))?;

    let mut decoded_packets: u64 = 0;
    let mut decoded_frames: u64 = 0;
    let mut header_hashed = false;
    let mut samples_i16: Vec<i16> = Vec::new();

    loop {
        if check_if_stop_received(stop_flag) {
            return Ok(None);
        }

        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => break,
            Err(Error::ResetRequired) => {
                // Chained Ogg streams emit ResetRequired between logical bitstreams.
                let Some(next_track) = format.tracks().iter().find(|t| matches!(t.codec_params.as_ref(), Some(CodecParameters::Audio(_)))) else {
                    return Err(AudioCheckError::Other("reset required but no audio track found".to_string()));
                };
                track_id = next_track.id;
                audio_params = match next_track.codec_params.as_ref() {
                    Some(CodecParameters::Audio(p)) => p.clone(),
                    _ => unreachable!(),
                };
                decoder = symphonia::default::get_codecs()
                    .make_audio_decoder(&audio_params, &dec_opts)
                    .map_err(|e| AudioCheckError::UnsupportedCodec(e.to_string()))?;
                continue;
            }
            Err(Error::IoError(ref er)) if er.kind() == io::ErrorKind::UnexpectedEof => {
                // Symphonia 0.6 returns Ok(None) on clean EOF; UnexpectedEof signals a truncated stream.
                return Err(AudioCheckError::Other(format!("unexpected end of file (truncated audio stream): {er}")));
            }
            Err(err) => return Err(AudioCheckError::other(&err)),
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(buf) => buf,
            Err(err) => return Err(AudioCheckError::other(&err)),
        };

        decoded_packets += 1;
        decoded_frames = decoded_frames.saturating_add(decoded.frames() as u64);

        if let Some(hasher) = pcm_hasher.as_deref_mut() {
            if !header_hashed {
                let spec = decoded.spec();
                hasher.update(&spec.rate().to_le_bytes());
                hasher.update(&(spec.channels().count() as u32).to_le_bytes());
                header_hashed = true;
            }
            samples_i16.clear();
            decoded.copy_to_vec_interleaved(&mut samples_i16);
            for sample in &samples_i16 {
                hasher.update(&sample.to_le_bytes());
            }
        }
    }

    if decoded_packets == 0 {
        return Err(AudioCheckError::Other("no decodable audio frames found".to_string()));
    }

    let finalize_res = decoder.finalize();
    if finalize_res.verify_ok == Some(false) {
        return Err(AudioCheckError::Other("audio checksum verification failed (MD5/CRC mismatch)".to_string()));
    }

    // Catch truncated streams where container headers (e.g. WAV/MP3 Xing) declare far more
    // frames than actually exist before EOF. Allow a generous 5% margin for encoder padding/delay.
    if let Some(expected) = declared_frames
        && let Some(rate) = audio_params.sample_rate
        && expected > u64::from(rate).saturating_mul(2)
        && decoded_frames.saturating_mul(100) < expected.saturating_mul(95)
    {
        return Err(AudioCheckError::Other(format!(
            "truncated audio stream (decoded {decoded_frames} of {expected} declared frames)"
        )));
    }

    Ok(Some(()))
}

#[expect(clippy::indexing_slicing)] // Loop bound `i < 256` matches `[u32; 256]` in const fn
const fn build_ogg_crc_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut r = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            if (r & 0x8000_0000) != 0 {
                r = (r << 1) ^ 0x04C1_1DB7;
            } else {
                r <<= 1;
            }
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

const OGG_CRC_TABLE: [u32; 256] = build_ogg_crc_table();

fn ogg_crc_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &b in bytes {
        let idx = (((crc >> 24) ^ u32::from(b)) & 0xFF) as usize;
        let entry = OGG_CRC_TABLE.get(idx).copied().unwrap_or(0);
        crc = (crc << 8) ^ entry;
    }
    crc
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        let Some(tail) = buf.get_mut(filled..) else {
            break;
        };
        match reader.read(tail) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// Pure-Rust streaming RFC 3533 Ogg page framing, CRC32 checksum, and EOS validator.
///
/// `ffmpeg`'s Ogg demuxer ignores page CRC32 mismatches, silently stops on truncated final pages,
/// and does not check for missing EOS flags. Running this lightweight pass on files beginning with
/// `OggS` (`.opus`, `.ogg`, `.oga`, Ogg-FLAC) catches single-bit bit-rot and silent truncation even
/// for codecs Symphonia delegates to `ffmpeg`.
fn verify_ogg_container_if_ogg(path: &Path, stop_flag: &Arc<AtomicBool>) -> Result<Option<()>, AudioCheckError> {
    let file = File::open(path).map_err(|e| AudioCheckError::Other(format!("failed to open \"{}\": {e}", path.to_string_lossy())))?;
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    let mut magic = [0u8; 4];
    let magic_read = read_up_to(&mut reader, &mut magic).map_err(|e| AudioCheckError::Other(format!("failed to read header: {e}")))?;
    if magic_read < 4 || &magic != b"OggS" {
        return Ok(Some(()));
    }

    let mut header = [0u8; 27];
    let mut seg_table = [0u8; 255];
    let mut body_buf = Vec::new();
    let mut open_streams: HashSet<u32> = HashSet::new();
    let mut page_count: u64 = 0;

    loop {
        if page_count.is_multiple_of(64) && check_if_stop_received(stop_flag) {
            return Ok(None);
        }

        if page_count == 0 {
            header[..4].copy_from_slice(&magic);
            if let Err(e) = reader.read_exact(&mut header[4..27]) {
                return Err(AudioCheckError::Other(format!("truncated Ogg page header at page 0: {e}")));
            }
        } else {
            let n = read_up_to(&mut reader, &mut header).map_err(|e| AudioCheckError::Other(format!("I/O error reading Ogg page {page_count}: {e}")))?;
            if n == 0 {
                break;
            }
            if n < 27 {
                return Err(AudioCheckError::Other(format!("truncated Ogg page header at page {page_count} ({n} trailing bytes)")));
            }
            if &header[..4] != b"OggS" {
                // Gracefully accept an optional trailing 128-byte ID3v1 tag only after all logical streams closed.
                if open_streams.is_empty() && &header[..3] == b"TAG" {
                    let mut rest = [0u8; 102];
                    let extra = read_up_to(&mut reader, &mut rest).map_err(|e| AudioCheckError::Other(format!("I/O error reading trailer: {e}")))?;
                    if n + extra == 128 {
                        break;
                    }
                }
                return Err(AudioCheckError::Other(format!("invalid Ogg page capture pattern at page {page_count}")));
            }
        }

        if header[4] != 0 {
            return Err(AudioCheckError::Other(format!("unsupported Ogg page version {} at page {page_count}", header[4])));
        }

        let flags = header[5];
        let serial = u32::from_le_bytes([header[14], header[15], header[16], header[17]]);
        let stored_crc = u32::from_le_bytes([header[22], header[23], header[24], header[25]]);
        let nsegs = usize::from(header[26]);

        let Some(segs) = seg_table.get_mut(..nsegs) else {
            return Err(AudioCheckError::Other(format!("invalid Ogg segment count {nsegs} at page {page_count}")));
        };
        if let Err(e) = reader.read_exact(segs) {
            return Err(AudioCheckError::Other(format!("truncated Ogg segment table at page {page_count}: {e}")));
        }

        let body_len: usize = segs.iter().map(|&b| usize::from(b)).sum();
        body_buf.resize(body_len, 0);
        if let Err(e) = reader.read_exact(&mut body_buf) {
            return Err(AudioCheckError::Other(format!("truncated Ogg page body at page {page_count}: {e}")));
        }

        let mut crc = ogg_crc_update(0, &header[..22]);
        crc = ogg_crc_update(crc, &[0u8; 4]);
        crc = ogg_crc_update(crc, &header[26..27]);
        crc = ogg_crc_update(crc, segs);
        crc = ogg_crc_update(crc, &body_buf);

        if crc != stored_crc {
            return Err(AudioCheckError::Other(format!(
                "Ogg page {page_count} CRC32 mismatch (expected 0x{stored_crc:08x}, got 0x{crc:08x})"
            )));
        }

        if (flags & 0x02) != 0 {
            open_streams.insert(serial);
        }
        if (flags & 0x04) != 0 {
            open_streams.remove(&serial);
        }
        page_count += 1;
    }

    if page_count == 0 {
        return Err(AudioCheckError::Other("empty Ogg stream".to_string()));
    }
    if !open_streams.is_empty() {
        return Err(AudioCheckError::Other("truncated Ogg stream (missing end-of-stream page)".to_string()));
    }

    Ok(Some(()))
}

fn verify_audio_with_ffmpeg(path: &Path, stop_flag: &Arc<AtomicBool>) -> Result<Option<()>, AudioCheckError> {
    let mut command = Command::new("ffmpeg");
    disable_windows_console_window(&mut command);
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-err_detect",
            "+crccheck+bitstream+buffer+explode",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:a", "-f", "null", "-"]);

    match run_command_interruptible(command, stop_flag) {
        None => Ok(None),
        Some(Err(e)) => Err(AudioCheckError::Other(format!("failed to run ffmpeg audio check: {e}"))),
        Some(Ok(output)) => {
            let combined = format!("{}{}", output.stdout.trim(), output.stderr.trim());
            if !output.status.success() || !combined.is_empty() {
                let reason = if combined.is_empty() {
                    format!("ffmpeg audio check exited with status {}", output.status)
                } else {
                    combined
                };
                Err(AudioCheckError::Other(reason))
            } else {
                Ok(Some(()))
            }
        }
    }
}

fn hash_audio_pcm_with_ffmpeg(path: &Path, stop_flag: &Arc<AtomicBool>) -> Result<Option<String>, AudioCheckError> {
    let mut command = Command::new("ffmpeg");
    disable_windows_console_window(&mut command);
    command
        .args([
            "-nostdin",
            "-v",
            "error",
            "-xerror",
            "-err_detect",
            "+crccheck+bitstream+buffer+explode",
            "-threads",
            "1",
            "-i",
        ])
        .arg(path)
        .args(["-map", "0:a:0", "-f", "s16le", "-acodec", "pcm_s16le", "-"]);

    let res = run_command_interruptible_streaming(command, stop_flag, |mut stdout| {
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; 64 * 1024].into_boxed_slice();
        let mut total_bytes: u64 = 0;
        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    total_bytes += n as u64;
                    if let Some(slice) = buf.get(..n) {
                        hasher.update(slice);
                    }
                }
            }
        }
        (total_bytes, hasher.finalize().to_hex().to_string())
    });

    match res {
        None => Ok(None),
        Some(Err(e)) => Err(AudioCheckError::Other(format!("failed to run ffmpeg pcm decode: {e}"))),
        Some(Ok((status, (total_bytes, hash_hex), stderr))) => {
            let err_text = stderr.trim();
            if !status.success() || !err_text.is_empty() {
                let reason = if err_text.is_empty() {
                    format!("ffmpeg pcm decode exited with status {status}")
                } else {
                    err_text.to_string()
                };
                return Err(AudioCheckError::Other(reason));
            }
            if total_bytes == 0 {
                return Err(AudioCheckError::Other("no decodable audio frames found".to_string()));
            }
            Ok(Some(hash_hex))
        }
    }
}

/// Deeply verify an open audio file handle using pure-Rust Symphonia with CRC/MD5 verification.
pub fn parse_audio_file(file_handler: File, stop_flag: &Arc<AtomicBool>) -> Result<Option<()>, AudioCheckError> {
    decode_symphonia_stream(file_handler, None, stop_flag, None)
}

/// Deeply verify an audio file at `path` using Symphonia (`verify = true` + `finalize()`),
/// plus pure-Rust Ogg page CRC32/EOS validation and `ffmpeg` fallback for codecs/containers
/// not natively supported by Symphonia (e.g. Opus, WMA, WavPack, HE-AACv2).
pub fn parse_audio_file_at_path(path: &Path, stop_flag: &Arc<AtomicBool>) -> Result<Option<()>, AudioCheckError> {
    if verify_ogg_container_if_ogg(path, stop_flag)?.is_none() {
        return Ok(None);
    }
    let file = File::open(path).map_err(|e| AudioCheckError::Other(format!("failed to open \"{}\": {e}", path.to_string_lossy())))?;
    match decode_symphonia_stream(file, Some(path), stop_flag, None) {
        Err(AudioCheckError::UnsupportedCodec(reason)) => {
            if is_ffmpeg_available() {
                verify_audio_with_ffmpeg(path, stop_flag)
            } else {
                Err(AudioCheckError::UnsupportedCodec(reason))
            }
        }
        other => other,
    }
}

/// Decode and integrity-verify an audio file at `path`, returning a BLAKE3 hash of its canonical
/// decoded PCM stream (independent of ID3/Vorbis/MP4 metadata tags and embedded cover art).
pub fn hash_decoded_audio_pcm(path: &Path, stop_flag: &Arc<AtomicBool>) -> Result<Option<String>, AudioCheckError> {
    if verify_ogg_container_if_ogg(path, stop_flag)?.is_none() {
        return Ok(None);
    }
    let file = File::open(path).map_err(|e| AudioCheckError::Other(format!("failed to open \"{}\": {e}", path.to_string_lossy())))?;
    let mut hasher = blake3::Hasher::new();
    match decode_symphonia_stream(file, Some(path), stop_flag, Some(&mut hasher)) {
        Ok(Some(())) => Ok(Some(hasher.finalize().to_hex().to_string())),
        Ok(None) => Ok(None),
        Err(AudioCheckError::UnsupportedCodec(reason)) => {
            if is_ffmpeg_available() {
                hash_audio_pcm_with_ffmpeg(path, stop_flag)
            } else {
                Err(AudioCheckError::UnsupportedCodec(reason))
            }
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;

    use super::*;

    fn make_valid_wav_bytes(sample_rate: u32, num_samples: usize) -> Vec<u8> {
        let data_size = (num_samples * 2) as u32;
        let riff_size = 36 + data_size;
        let mut out = Vec::with_capacity(44 + data_size as usize);
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&riff_size.to_le_bytes());
        out.extend_from_slice(b"WAVE");
        out.extend_from_slice(b"fmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // Mono
        out.extend_from_slice(&sample_rate.to_le_bytes());
        out.extend_from_slice(&(sample_rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_size.to_le_bytes());
        for i in 0..num_samples {
            let s = ((i % 64) as i16).wrapping_mul(300);
            out.extend_from_slice(&s.to_le_bytes());
        }
        out
    }

    #[test]
    fn test_valid_and_truncated_wav_detection() {
        let dir = tempfile::tempdir().unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        let valid_path = dir.path().join("valid.wav");
        let valid_bytes = make_valid_wav_bytes(8000, 24_000);
        fs::write(&valid_path, &valid_bytes).unwrap();
        assert_eq!(parse_audio_file_at_path(&valid_path, &stop), Ok(Some(())));

        // Truncate WAV to half its declared PCM payload - must be flagged as broken!
        let trunc_path = dir.path().join("truncated.wav");
        fs::write(&trunc_path, &valid_bytes[..valid_bytes.len() / 2]).unwrap();
        let err = parse_audio_file_at_path(&trunc_path, &stop).unwrap_err();
        assert!(matches!(err, AudioCheckError::Other(_)), "expected error on truncated wav, got {err:?}");
    }

    #[test]
    fn test_pcm_hash_ignores_mp3_id3_tag_differences() {
        let dir = tempfile::tempdir().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let base_mp3 = Path::new("test_resources/audio/base.mp3");
        assert!(base_mp3.exists());

        let orig_bytes = fs::read(base_mp3).unwrap();
        let copy_a = dir.path().join("a.mp3");
        let copy_b = dir.path().join("b.mp3");
        fs::write(&copy_a, &orig_bytes).unwrap();

        // Append a trailing ID3v1 tag to copy_b so raw file hashes differ, while audio frames stay identical.
        let mut tagged = orig_bytes;
        let mut id3v1 = [0u8; 128];
        id3v1[..3].copy_from_slice(b"TAG");
        id3v1[3..13].copy_from_slice(b"Test Title");
        tagged.extend_from_slice(&id3v1);
        let mut f = File::create(&copy_b).unwrap();
        f.write_all(&tagged).unwrap();

        assert_ne!(fs::read(&copy_a).unwrap(), fs::read(&copy_b).unwrap());
        let hash_a = hash_decoded_audio_pcm(&copy_a, &stop).unwrap().unwrap();
        let hash_b = hash_decoded_audio_pcm(&copy_b, &stop).unwrap().unwrap();
        assert_eq!(hash_a, hash_b, "PCM hash must match when only metadata tags differ");
    }

    fn make_ogg_page(flags: u8, serial: u32, seq: u32, payload: &[u8]) -> Vec<u8> {
        let mut page = Vec::with_capacity(28 + payload.len());
        page.extend_from_slice(b"OggS");
        page.push(0); // version
        page.push(flags);
        page.extend_from_slice(&0u64.to_le_bytes()); // granule pos
        page.extend_from_slice(&serial.to_le_bytes());
        page.extend_from_slice(&seq.to_le_bytes());
        page.extend_from_slice(&0u32.to_le_bytes()); // placeholder CRC
        page.push(1); // 1 segment
        page.push(payload.len() as u8);
        page.extend_from_slice(payload);
        let crc = ogg_crc_update(0, &page);
        page[22..26].copy_from_slice(&crc.to_le_bytes());
        page
    }

    #[test]
    fn test_ogg_container_crc_and_truncation_detection() {
        let dir = tempfile::tempdir().unwrap();
        let stop = Arc::new(AtomicBool::new(false));

        let mut valid_ogg = make_ogg_page(0x02, 42, 0, b"OpusHead\x01\x02");
        valid_ogg.extend_from_slice(&make_ogg_page(0x04, 42, 1, b"audio-frame-bytes"));

        let valid_path = dir.path().join("valid.opus");
        fs::write(&valid_path, &valid_ogg).unwrap();
        assert_eq!(verify_ogg_container_if_ogg(&valid_path, &stop), Ok(Some(())));

        // Single-bit flip in page 1 payload -> CRC32 mismatch.
        let mut bitrot = valid_ogg.clone();
        let last = bitrot.len() - 1;
        bitrot[last] ^= 0x01;
        let bitrot_path = dir.path().join("bitrot.opus");
        fs::write(&bitrot_path, &bitrot).unwrap();
        let err = verify_ogg_container_if_ogg(&bitrot_path, &stop).unwrap_err();
        assert!(format!("{err:?}").contains("CRC32 mismatch"), "expected CRC32 error, got {err:?}");

        // Truncate mid-page -> truncated Ogg page body.
        let trunc_path = dir.path().join("trunc.opus");
        fs::write(&trunc_path, &valid_ogg[..valid_ogg.len() - 4]).unwrap();
        let err = verify_ogg_container_if_ogg(&trunc_path, &stop).unwrap_err();
        assert!(format!("{err:?}").contains("truncated Ogg"), "expected truncation error, got {err:?}");

        // Missing EOS page -> truncated Ogg stream.
        let no_eos = make_ogg_page(0x02, 42, 0, b"OpusHead\x01\x02");
        let no_eos_path = dir.path().join("no_eos.opus");
        fs::write(&no_eos_path, &no_eos).unwrap();
        let err = verify_ogg_container_if_ogg(&no_eos_path, &stop).unwrap_err();
        assert!(format!("{err:?}").contains("missing end-of-stream"), "expected missing EOS error, got {err:?}");
    }
}
