//! Safe, atomic broken-file repair engine:
//! 1. Healthy-twin replacement from reference/mirror directories (verified via deep integrity check + BLAKE3).
//! 2. Standalone native Paint.NET (`.pdn`) structural/chunk repair.
//! 3. Standalone lossless `ffmpeg -c copy` container remux repair (verified post-remux before atomic replace).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use log::debug;

use crate::common::ffmpeg_utils::is_ffmpeg_available;
use crate::common::fs_ops::{TempFileGuard, atomic_copy_replace_verified, atomic_replace_from_temp, make_sibling_temp_path};
use crate::common::process_utils::{disable_windows_console_window, run_command_interruptible};
use crate::tools::broken_files::core::{SingleFileIntegrity, check_extension_availability, check_single_file_integrity};
use crate::tools::broken_files::pdn::repair_pdn_file;
use crate::tools::broken_files::{CheckedTypes, TypeOfFile};

/// Configuration for [`crate::tools::broken_files::BrokenFiles`] repair via [`crate::common::traits::FixingItems`].
#[derive(Debug, Clone)]
pub struct BrokenFilesFixParams {
    /// Healthy mirror/backup directories to search for intact twin copies of broken files.
    pub reference_dirs: Vec<PathBuf>,
    /// Attempt standalone format repair (native `.pdn` repair or lossless `ffmpeg -c copy` remux) when no healthy twin exists.
    pub allow_standalone_repair: bool,
    /// Save a `.bak` copy of each original file before replacing it.
    pub create_backup: bool,
    /// Verify candidates and report planned repairs without modifying files on disk.
    pub dry_run: bool,
}

impl Default for BrokenFilesFixParams {
    fn default() -> Self {
        Self {
            reference_dirs: Vec::new(),
            allow_standalone_repair: true,
            create_backup: false,
            dry_run: false,
        }
    }
}

/// Outcome for a single broken-file repair attempt.
#[derive(Debug, Clone)]
pub struct SingleRepairSummary {
    pub target: PathBuf,
    pub details: String,
    pub backup_path: Option<PathBuf>,
}

/// Index of candidate files inside reference directories for fast O(1) twin lookup.
pub struct ReferenceTwinIndex {
    roots: Vec<PathBuf>,
    by_filename: HashMap<String, Vec<PathBuf>>,
}

impl ReferenceTwinIndex {
    /// Walk `reference_dirs` once and index all files by lowercase filename.
    pub fn build(reference_dirs: &[PathBuf]) -> Self {
        let mut by_filename: HashMap<String, Vec<PathBuf>> = HashMap::new();
        let mut roots = Vec::with_capacity(reference_dirs.len());
        let mut stack: Vec<PathBuf> = Vec::new();
        for dir in reference_dirs {
            let canonical = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            roots.push(canonical.clone());
            stack.push(canonical);
        }
        while let Some(current_dir) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&current_dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let Ok(file_type) = entry.file_type() else {
                    continue;
                };
                if file_type.is_dir() {
                    stack.push(entry.path());
                } else if file_type.is_file()
                    && let Some(name) = entry.file_name().to_str()
                {
                    by_filename.entry(name.to_ascii_lowercase()).or_default().push(entry.path());
                }
            }
        }
        Self { roots, by_filename }
    }

    /// Return candidate twin paths for `broken_path`, preferring exact relative-path matches first,
    /// then same-filename matches (excluding `broken_path` itself).
    pub fn candidates_for(&self, broken_path: &Path, scan_roots: &[PathBuf]) -> Vec<PathBuf> {
        let broken_canon = broken_path.canonicalize().unwrap_or_else(|_| broken_path.to_path_buf());
        let mut out: Vec<PathBuf> = Vec::new();

        // 1. Exact relative-path match against any configured scan root
        for scan_root in scan_roots {
            let root_canon = scan_root.canonicalize().unwrap_or_else(|_| scan_root.clone());
            if let Ok(rel) = broken_canon.strip_prefix(&root_canon) {
                for ref_root in &self.roots {
                    let cand = ref_root.join(rel);
                    if cand.is_file() && cand != broken_canon && !out.contains(&cand) {
                        out.push(cand);
                    }
                }
            }
        }

        // 2. Fallback: filename match inside reference dirs
        if let Some(name) = broken_path.file_name().and_then(|n| n.to_str())
            && let Some(matches) = self.by_filename.get(&name.to_ascii_lowercase())
        {
            for cand in matches {
                if *cand != broken_canon && !out.contains(cand) {
                    out.push(cand.clone());
                }
            }
        }

        out
    }
}

fn try_ffmpeg_lossless_remux(src: &Path, dst: &Path, stop_flag: &Arc<AtomicBool>) -> Result<(), String> {
    let mut command = Command::new("ffmpeg");
    disable_windows_console_window(&mut command);
    command
        .args(["-nostdin", "-y", "-v", "error", "-err_detect", "ignore_err", "-i"])
        .arg(src)
        .args(["-map", "0", "-c", "copy"])
        .arg(dst);

    match run_command_interruptible(command, stop_flag) {
        None => Err("repair cancelled by user".to_string()),
        Some(Err(e)) => Err(format!("failed to execute ffmpeg remux: {e}")),
        Some(Ok(output)) => {
            if !output.status.success() {
                let err = output.stderr.trim();
                let reason = if err.is_empty() {
                    format!("ffmpeg exited with status {}", output.status)
                } else {
                    err.to_string()
                };
                return Err(reason);
            }
            if !dst.is_file() {
                return Err("ffmpeg remux did not produce an output file".to_string());
            }
            Ok(())
        }
    }
}

/// Attempt to repair a single broken file safely using:
/// 1. A verified-healthy twin from `twin_index` (if available), OR
/// 2. Standalone native `.pdn` repair / lossless `ffmpeg -c copy` container remux (if `allow_standalone_repair` is true).
///
/// Never overwrites `broken_path` unless the replacement passes full integrity verification.
pub fn repair_single_broken_file(
    broken_path: &Path,
    scan_roots: &[PathBuf],
    twin_index: Option<&ReferenceTwinIndex>,
    checked_types: CheckedTypes,
    allow_standalone_repair: bool,
    create_backup: bool,
    dry_run: bool,
    stop_flag: &Arc<AtomicBool>,
) -> Result<SingleRepairSummary, String> {
    // 1. Try healthy twin replacement from reference directories first (exact lossless recovery)
    if let Some(index) = twin_index {
        for cand in index.candidates_for(broken_path, scan_roots) {
            match check_single_file_integrity(&cand, checked_types, stop_flag) {
                SingleFileIntegrity::Healthy => {
                    // Candidate twin verified 100% healthy!
                    if dry_run {
                        return Ok(SingleRepairSummary {
                            target: broken_path.to_path_buf(),
                            details: format!("[dry-run] would repair from healthy twin \"{}\"", cand.to_string_lossy()),
                            backup_path: None,
                        });
                    }
                    let backup = atomic_copy_replace_verified(&cand, broken_path, create_backup)?;
                    debug!("Repaired \"{}\" from healthy twin \"{}\"", broken_path.to_string_lossy(), cand.to_string_lossy());
                    return Ok(SingleRepairSummary {
                        target: broken_path.to_path_buf(),
                        details: format!("repaired from healthy twin \"{}\"", cand.to_string_lossy()),
                        backup_path: backup,
                    });
                }
                SingleFileIntegrity::Corrupted(err) => {
                    debug!("Skipping twin \"{}\" because it is also broken: {err}", cand.to_string_lossy());
                }
                SingleFileIntegrity::Cancelled => return Err("repair cancelled by user".to_string()),
            }
        }
    }

    if !allow_standalone_repair {
        return Err(format!("No healthy twin found for \"{}\"", broken_path.to_string_lossy()));
    }

    // 2. Standalone format-specific repair
    let file_type = check_extension_availability(broken_path);
    match file_type {
        Some(TypeOfFile::Pdn) => {
            if dry_run {
                return Ok(SingleRepairSummary {
                    target: broken_path.to_path_buf(),
                    details: "[dry-run] would repair Paint.NET (.pdn) file natively".to_string(),
                    backup_path: None,
                });
            }
            let tmp = make_sibling_temp_path(broken_path, Some("pdn"));
            let mut guard = TempFileGuard::new(tmp.clone());
            let details = repair_pdn_file(broken_path, &tmp)?;
            let backup = atomic_replace_from_temp(&tmp, broken_path, create_backup)?;
            guard.disarm();
            Ok(SingleRepairSummary {
                target: broken_path.to_path_buf(),
                details,
                backup_path: backup,
            })
        }
        Some(TypeOfFile::Audio | TypeOfFile::Video) => {
            if !is_ffmpeg_available() {
                return Err(format!(
                    "Cannot repair \"{}\" standalone: ffmpeg is not installed and no healthy twin was found",
                    broken_path.to_string_lossy()
                ));
            }
            if dry_run {
                return Ok(SingleRepairSummary {
                    target: broken_path.to_path_buf(),
                    details: "[dry-run] would attempt lossless ffmpeg container remux and verify".to_string(),
                    backup_path: None,
                });
            }
            let ext = broken_path.extension().and_then(|e| e.to_str()).unwrap_or("tmp");
            let tmp = make_sibling_temp_path(broken_path, Some(ext));
            let mut guard = TempFileGuard::new(tmp.clone());
            try_ffmpeg_lossless_remux(broken_path, &tmp, stop_flag)?;
            // Only replace if the remuxed file passes full deep integrity verification!
            let verify_types = CheckedTypes::AUDIO | CheckedTypes::VIDEO_FFPROBE | CheckedTypes::VIDEO_FFMPEG;
            match check_single_file_integrity(&tmp, checked_types.intersection(verify_types).union(CheckedTypes::AUDIO), stop_flag) {
                SingleFileIntegrity::Healthy => {
                    let backup = atomic_replace_from_temp(&tmp, broken_path, create_backup)?;
                    guard.disarm();
                    Ok(SingleRepairSummary {
                        target: broken_path.to_path_buf(),
                        details: "repaired via lossless ffmpeg container remux (post-repair verified)".to_string(),
                        backup_path: backup,
                    })
                }
                SingleFileIntegrity::Corrupted(err) => Err(format!(
                    "Lossless remux of \"{}\" still failed post-repair verification ({err}) - original file left untouched",
                    broken_path.to_string_lossy()
                )),
                SingleFileIntegrity::Cancelled => Err("repair cancelled by user".to_string()),
            }
        }
        _ => Err(format!(
            "No automatic standalone repair available for \"{}\" (provide healthy mirror folders with --repair-from)",
            broken_path.to_string_lossy()
        )),
    }
}
