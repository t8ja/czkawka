use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use log::error;
use rusty_chromaprint::{Configuration, Fingerprinter};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::common::create_crash_message;
use crate::common::ffmpeg_utils::is_ffmpeg_available;
use crate::common::process_utils::{disable_windows_console_window, run_command_interruptible_streaming};
use crate::common::progress_stop_handler::check_if_stop_received;

const FFMPEG_FINGERPRINT_SAMPLE_RATE: u32 = 44_100;
const FFMPEG_FINGERPRINT_CHANNELS: u32 = 2;

enum SymphoniaFingerprintFailure {
    FallbackCandidate(String),
    Fatal(String),
}

fn finalize_fingerprint_stats(
    mut printer: Fingerprinter,
    total_interleaved_samples: u64,
    audio_channels: u32,
    audio_sample_rate: u32,
    sum_sq: f64,
    max_amp: f64,
) -> (Vec<u32>, u32) {
    printer.finish();
    let fingerprint = printer.fingerprint().to_vec();

    let duration_seconds = if audio_channels > 0 && audio_sample_rate > 0 {
        (total_interleaved_samples / u64::from(audio_channels) / u64::from(audio_sample_rate)) as u32
    } else {
        0
    };

    let rms = if total_interleaved_samples > 0 {
        (sum_sq / total_interleaved_samples as f64).sqrt()
    } else {
        0.0
    };
    if rms < 0.001 && max_amp < 0.01 {
        // Cache with an empty fingerprint so silent files are not re-decoded on the next run
        // and are skipped by `!fingerprint.is_empty()` during comparison.
        return (Vec::new(), duration_seconds);
    }

    (fingerprint, duration_seconds)
}

fn calc_fingerprint_symphonia(path: &Path, config: &Configuration, stop_flag: &Arc<AtomicBool>) -> Result<Option<(Vec<u32>, u32)>, SymphoniaFingerprintFailure> {
    let src = File::open(path).map_err(|e| SymphoniaFingerprintFailure::Fatal(format!("failed to open file: {e}")))?;
    let mss = MediaSourceStream::new(Box::new(src), Default::default());

    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(std::ffi::OsStr::to_str) {
        hint.with_extension(ext);
    }

    let mut format = symphonia::default::get_probe()
        .probe(&hint, mss, FormatOptions::default(), MetadataOptions::default())
        .map_err(|e| SymphoniaFingerprintFailure::FallbackCandidate(format!("unsupported format: {e}")))?;

    let dec_opts = AudioDecoderOptions::default();
    let mut selected: Option<(u32, Box<dyn symphonia::core::codecs::audio::AudioDecoder>)> = None;
    let mut last_codec_err: Option<String> = None;

    for track in format.tracks() {
        if let Some(CodecParameters::Audio(p)) = track.codec_params.as_ref()
            && p.sample_rate.is_some()
        {
            match symphonia::default::get_codecs().make_audio_decoder(p, &dec_opts) {
                Ok(dec) => {
                    selected = Some((track.id, dec));
                    break;
                }
                Err(e) => {
                    last_codec_err = Some(format!("unsupported audio codec ({:?}): {e}", p.codec));
                }
            }
        }
    }

    let Some((track_id, mut decoder)) = selected else {
        return Err(match last_codec_err {
            Some(reason) => SymphoniaFingerprintFailure::FallbackCandidate(reason),
            None => SymphoniaFingerprintFailure::FallbackCandidate("no supported audio track found".to_string()),
        });
    };

    let mut printer = Fingerprinter::new(config);
    let mut printer_started = false;

    let mut samples_i16: Vec<i16> = Vec::new();
    let mut total_interleaved_samples: u64 = 0;
    let mut audio_channels: u32 = 0;
    let mut audio_sample_rate: u32 = 0;
    let mut sum_sq: f64 = 0.0;
    let mut max_amp: f64 = 0.0;

    loop {
        if check_if_stop_received(stop_flag) {
            return Ok(None);
        }

        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(symphonia::core::errors::Error::IoError(ref e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(SymphoniaFingerprintFailure::Fatal(format!("error while reading audio packet: {e}"))),
        };

        if packet.track_id != track_id {
            continue;
        }

        match decoder.decode(&packet) {
            Ok(audio_buf) => {
                let spec = audio_buf.spec();

                if !printer_started {
                    audio_sample_rate = spec.rate();
                    audio_channels = spec.channels().count() as u32;
                    printer
                        .start(audio_sample_rate, audio_channels)
                        .map_err(|_| SymphoniaFingerprintFailure::Fatal("initializing fingerprinter".to_string()))?;
                    printer_started = true;
                }

                samples_i16.clear();
                audio_buf.copy_to_vec_interleaved(&mut samples_i16);

                total_interleaved_samples += samples_i16.len() as u64;
                for &s in &samples_i16 {
                    let v = f64::from(s) / f64::from(i16::MAX);
                    sum_sq += v * v;
                    let a = v.abs();
                    if a > max_amp {
                        max_amp = a;
                    }
                }
                printer.consume(&samples_i16);
            }
            Err(symphonia::core::errors::Error::DecodeError(_)) => (),
            Err(e) => return Err(SymphoniaFingerprintFailure::Fatal(format!("fatal error while decoding audio: {e}"))),
        }
    }

    if !printer_started {
        return Err(SymphoniaFingerprintFailure::FallbackCandidate("no audio frames decoded".to_string()));
    }

    Ok(Some(finalize_fingerprint_stats(
        printer,
        total_interleaved_samples,
        audio_channels,
        audio_sample_rate,
        sum_sq,
        max_amp,
    )))
}

fn calc_fingerprint_ffmpeg(path: &Path, config: &Configuration, stop_flag: &Arc<AtomicBool>) -> Result<Option<(Vec<u32>, u32)>, String> {
    let mut command = Command::new("ffmpeg");
    disable_windows_console_window(&mut command);
    command
        .args(["-nostdin", "-v", "error", "-threads", "1", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-f", "s16le", "-acodec", "pcm_s16le", "-ar", "44100", "-ac", "2", "-"]);

    let cfg = config.clone();
    let res = run_command_interruptible_streaming(command, stop_flag, move |mut stdout| {
        let mut printer = Fingerprinter::new(&cfg);
        if printer.start(FFMPEG_FINGERPRINT_SAMPLE_RATE, FFMPEG_FINGERPRINT_CHANNELS).is_err() {
            return Err("initializing fingerprinter".to_string());
        }

        let mut buf = vec![0u8; 64 * 1024].into_boxed_slice();
        let mut carry: Option<u8> = None;
        let mut samples_i16: Vec<i16> = Vec::with_capacity(32 * 1024);
        let mut total_interleaved_samples: u64 = 0;
        let mut sum_sq: f64 = 0.0;
        let mut max_amp: f64 = 0.0;

        loop {
            match stdout.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let Some(chunk) = buf.get(..n) else {
                        break;
                    };
                    samples_i16.clear();
                    let idx = if let Some(prev) = carry.take()
                        && let Some(&first) = chunk.first()
                    {
                        samples_i16.push(i16::from_le_bytes([prev, first]));
                        1
                    } else {
                        0
                    };
                    if let Some(rest) = chunk.get(idx..) {
                        let (pairs, rem) = rest.as_chunks::<2>();
                        for &[lo, hi] in pairs {
                            samples_i16.push(i16::from_le_bytes([lo, hi]));
                        }
                        if let Some(&odd) = rem.first() {
                            carry = Some(odd);
                        }
                    }

                    total_interleaved_samples += samples_i16.len() as u64;
                    for &s in &samples_i16 {
                        let v = f64::from(s) / f64::from(i16::MAX);
                        sum_sq += v * v;
                        let a = v.abs();
                        if a > max_amp {
                            max_amp = a;
                        }
                    }
                    printer.consume(&samples_i16);
                }
            }
        }

        if total_interleaved_samples == 0 {
            return Err("no audio frames decoded via ffmpeg".to_string());
        }

        Ok(finalize_fingerprint_stats(
            printer,
            total_interleaved_samples,
            FFMPEG_FINGERPRINT_CHANNELS,
            FFMPEG_FINGERPRINT_SAMPLE_RATE,
            sum_sq,
            max_amp,
        ))
    });

    match res {
        None => Ok(None),
        Some(Err(e)) => Err(format!("ffmpeg audio fingerprint failed: {e}")),
        Some(Ok((status, inner_res, stderr))) => match inner_res {
            Ok(fp) => Ok(Some(fp)),
            Err(reason) => {
                let err_detail = stderr.trim();
                if err_detail.is_empty() {
                    Err(format!("{reason} (ffmpeg status: {status})"))
                } else {
                    Err(format!("{reason}: {err_detail}"))
                }
            }
        },
    }
}

/// Compute a Chromaprint fingerprint for the first decodable audio track found in `path`.
///
/// Uses pure-Rust Symphonia first and falls back to streaming `ffmpeg` PCM decode when
/// Symphonia does not support the container/codec (e.g. Opus, HE-AACv2, AC-3, DTS, WMA, AVI/WMV)
/// and `ffmpeg` is available on `PATH`.
///
/// Returns:
/// - `Ok(Some((fingerprint, duration_seconds)))` on success
/// - `Ok(None)` if the stop flag was raised during processing
/// - `Err(message)` on processing failure or if no decodable audio track is found
pub(crate) fn calc_fingerprint_and_duration<P: AsRef<Path>>(path: P, config: &Configuration, stop_flag: &Arc<AtomicBool>) -> Result<Option<(Vec<u32>, u32)>, String> {
    let path = path.as_ref().to_path_buf();
    std::panic::catch_unwind(|| match calc_fingerprint_symphonia(&path, config, stop_flag) {
        Ok(res) => Ok(res),
        Err(SymphoniaFingerprintFailure::Fatal(msg)) => Err(msg),
        Err(SymphoniaFingerprintFailure::FallbackCandidate(symphonia_err)) => {
            if is_ffmpeg_available() {
                calc_fingerprint_ffmpeg(&path, config, stop_flag).map_err(|ff_err| format!("{symphonia_err}; ffmpeg fallback failed: {ff_err}"))
            } else {
                Err(format!("{symphonia_err} (install ffmpeg for extended codec support)"))
            }
        }
    })
    .unwrap_or_else(|_| {
        let message = create_crash_message("Symphonia", &path.to_string_lossy(), "https://github.com/pdeljanov/Symphonia");
        error!("{message}");
        Err(message)
    })
}
