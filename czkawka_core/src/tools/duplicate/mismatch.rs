//! Detection, integrity diagnosis, and verified twin repair for files that share a name/timestamp
//! or relative path across directories yet have differing content hashes.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::{mem, thread};

use crossbeam_channel::Sender;
use fun_time::fun_time;
use log::debug;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::common::cache::{load_and_split_cache_generalized_by_size, save_cache_to_file_generalized};
use crate::common::dir_traversal::{DirTraversalBuilder, DirTraversalResult};
use crate::common::ffmpeg_utils::is_ffmpeg_available;
use crate::common::fs_ops::atomic_copy_replace_verified;
use crate::common::hardware::run_with_io_schedule;
use crate::common::model::{CheckingMethod, FileEntry, WorkContinueStatus};
use crate::common::progress_data::{CacheLoadPhase, DuplicateStage, ProgressData, ToolStage};
use crate::common::progress_stop_handler::{check_if_stop_received, prepare_thread_handler_common};
use crate::common::tool_data::CommonData;
use crate::common::traits::ResultEntry;
use crate::helpers::audio_checker::{AudioCheckError, hash_decoded_audio_pcm};
use crate::tools::broken_files::core::{SingleFileIntegrity, check_extension_availability, check_single_file_integrity};
use crate::tools::broken_files::{CheckedTypes, TypeOfFile};
use crate::tools::duplicate::core::get_duplicate_cache_file;
use crate::tools::duplicate::{DuplicateEntry, DuplicateFinder, THREAD_BUFFER, filter_hard_links, hash_calculation};

/// Integrity verification status for an individual file in a hash-mismatched group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FileHealthStatus {
    Healthy,
    Corrupted(String),
    Unchecked,
}

/// Detailed diagnosis for one file within a hash-mismatched group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileDiagnosis {
    pub path: PathBuf,
    pub hash: String,
    pub size: u64,
    pub modified_date: u64,
    pub health: FileHealthStatus,
    pub audio_pcm_hash: Option<String>,
}

/// Group-level verdict explaining why matched files have different hashes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MismatchVerdict {
    /// At least one copy verified healthy and at least one copy verified corrupted.
    OneSideCorrupted { healthy_paths: Vec<PathBuf>, corrupted_paths: Vec<PathBuf> },
    /// Audio files whose raw bytes differ only in tags/cover art/padding; decoded PCM streams are identical.
    MetadataOnlyDifference,
    /// Checked copies are healthy (or unchecked non-media formats) and their decoded content genuinely differs.
    ContentDiffers,
    /// Every copy in the group failed integrity verification.
    AllCorrupted,
}

/// Full diagnostic report for one mismatched group.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MismatchGroupReport {
    pub key: String,
    pub verdict: MismatchVerdict,
    pub files: Vec<FileDiagnosis>,
}

/// Summary of automatic twin repairs performed on `OneSideCorrupted` groups.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MismatchRepairReport {
    /// `(repaired_target_path, healthy_source_path)`
    pub repaired: Vec<(PathBuf, PathBuf)>,
    /// `(target_path, error_reason)`
    pub failed: Vec<(PathBuf, String)>,
}

/// Compute a normalized grouping key for `RelativePathDiffHash`.
///
/// When at least two included root directories exist, strips the longest matching included root so
/// mirrored trees (`dir_a/Artist/01.flac` and `dir_b/Artist/01.flac`) share the key `Artist/01.flac`.
/// Falls back to filename when only a single root directory is scanned.
pub(crate) fn compute_relative_path_key(path: &Path, included_roots: &[PathBuf], case_sensitive: bool) -> String {
    let raw_key = if included_roots.len() >= 2 {
        let matched_rel = included_roots
            .iter()
            .filter_map(|root| {
                #[cfg(target_family = "windows")]
                let rel = {
                    let norm_path = crate::common::normalize_windows_path(path);
                    let norm_root = crate::common::normalize_windows_path(root);
                    norm_path.strip_prefix(&norm_root).ok().map(Path::to_path_buf)
                };
                #[cfg(not(target_family = "windows"))]
                let rel = path.strip_prefix(root).ok().map(Path::to_path_buf);

                rel.map(|r| (root.components().count(), r))
            })
            .max_by_key(|(depth, _)| *depth)
            .map(|(_, rel)| rel.to_string_lossy().replace('\\', "/"));

        matched_rel.unwrap_or_else(|| path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned()))
    } else {
        path.file_name().map_or_else(|| path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned())
    };

    if case_sensitive { raw_key } else { raw_key.to_lowercase() }
}

fn default_diagnostic_checked_types() -> CheckedTypes {
    let mut types = CheckedTypes::AUDIO | CheckedTypes::IMAGE | CheckedTypes::ARCHIVE | CheckedTypes::PDF | CheckedTypes::FONT | CheckedTypes::MARKUP;
    if is_ffmpeg_available() {
        types |= CheckedTypes::VIDEO_FFPROBE;
    }
    types
}

fn diagnose_single_entry(entry: &DuplicateEntry, checked_types: CheckedTypes, stop_flag: &Arc<AtomicBool>) -> Option<FileDiagnosis> {
    if check_if_stop_received(stop_flag) {
        return None;
    }
    let (health, audio_pcm_hash) = match check_extension_availability(&entry.path) {
        None => (FileHealthStatus::Unchecked, None),
        Some(TypeOfFile::Audio) => match hash_decoded_audio_pcm(&entry.path, stop_flag) {
            Ok(None) => return None,
            Ok(Some(pcm_hash)) => (FileHealthStatus::Healthy, Some(pcm_hash)),
            Err(AudioCheckError::UnsupportedCodec(_)) => (FileHealthStatus::Unchecked, None),
            Err(AudioCheckError::Other(err)) => (FileHealthStatus::Corrupted(err), None),
        },
        Some(_) => match check_single_file_integrity(&entry.path, checked_types, stop_flag) {
            SingleFileIntegrity::Cancelled => return None,
            SingleFileIntegrity::Healthy => (FileHealthStatus::Healthy, None),
            SingleFileIntegrity::Corrupted(err) => (FileHealthStatus::Corrupted(err), None),
        },
    };

    Some(FileDiagnosis {
        path: entry.path.clone(),
        hash: entry.hash.clone(),
        size: entry.size,
        modified_date: entry.modified_date,
        health,
        audio_pcm_hash,
    })
}

fn classify_group_verdict(files: &[FileDiagnosis]) -> MismatchVerdict {
    let mut healthy_paths = Vec::new();
    let mut corrupted_paths = Vec::new();
    let mut unchecked_count = 0usize;

    for diag in files {
        match &diag.health {
            FileHealthStatus::Healthy => healthy_paths.push(diag.path.clone()),
            FileHealthStatus::Corrupted(_) => corrupted_paths.push(diag.path.clone()),
            FileHealthStatus::Unchecked => unchecked_count += 1,
        }
    }

    if !corrupted_paths.is_empty() && !healthy_paths.is_empty() {
        return MismatchVerdict::OneSideCorrupted { healthy_paths, corrupted_paths };
    }
    if !corrupted_paths.is_empty() && healthy_paths.is_empty() && unchecked_count == 0 {
        return MismatchVerdict::AllCorrupted;
    }

    // If every file in the group is a verified-healthy audio file with identical decoded PCM hash,
    // the file hashes differ solely because of tags, embedded artwork, or container padding.
    if corrupted_paths.is_empty() && unchecked_count == 0 && files.len() >= 2 {
        let mut pcm_hashes = files.iter().map(|f| f.audio_pcm_hash.as_deref());
        if let Some(Some(first_pcm)) = pcm_hashes.next()
            && pcm_hashes.all(|h| h == Some(first_pcm))
        {
            return MismatchVerdict::MetadataOnlyDifference;
        }
    }

    MismatchVerdict::ContentDiffers
}

/// Deeply inspect each hash-mismatched group to distinguish corruption from metadata-only or genuine edits.
pub(crate) fn diagnose_mismatch_groups(
    groups: &[(String, Vec<DuplicateEntry>)],
    scan_roots: &[PathBuf],
    stop_flag: &Arc<AtomicBool>,
    progress_sender: Option<&Sender<ProgressData>>,
) -> Option<Vec<MismatchGroupReport>> {
    if groups.is_empty() {
        return Some(Vec::new());
    }

    let total_files: usize = groups.iter().map(|(_, files)| files.len()).sum();
    let total_bytes: u64 = groups.iter().flat_map(|(_, files)| files.iter()).map(|e| e.size).sum();
    let progress_handler = prepare_thread_handler_common(progress_sender, ToolStage::Duplicate(DuplicateStage::DiagnosingModified), total_files, total_bytes);
    let checked_types = default_diagnostic_checked_types();

    let reports: Vec<MismatchGroupReport> = run_with_io_schedule(scan_roots, || {
        groups
            .par_iter()
            .with_max_len(1)
            .map(|(key, entries)| {
                let mut diagnosed = Vec::with_capacity(entries.len());
                for entry in entries {
                    let diag = diagnose_single_entry(entry, checked_types, stop_flag)?;
                    progress_handler.increase_items(1);
                    progress_handler.increase_size(entry.size);
                    diagnosed.push(diag);
                }
                let verdict = classify_group_verdict(&diagnosed);
                Some(MismatchGroupReport {
                    key: key.clone(),
                    verdict,
                    files: diagnosed,
                })
            })
            .while_some()
            .collect()
    });

    progress_handler.join_thread();
    if check_if_stop_received(stop_flag) {
        return None;
    }

    Some(reports)
}

/// Atomically repair corrupted files in `OneSideCorrupted` groups from verified-healthy siblings.
pub(crate) fn repair_mismatch_groups(
    reports: &[MismatchGroupReport],
    reference_dirs: &[PathBuf],
    create_backup: bool,
    dry_run: bool,
    stop_flag: &Arc<AtomicBool>,
    progress_sender: Option<&Sender<ProgressData>>,
) -> MismatchRepairReport {
    let mut plan: Vec<(PathBuf, PathBuf, u64)> = Vec::new();
    for report in reports {
        if let MismatchVerdict::OneSideCorrupted { healthy_paths, corrupted_paths } = &report.verdict {
            let chosen_source = healthy_paths
                .iter()
                .find(|p| reference_dirs.iter().any(|r| p.starts_with(r)))
                .or_else(|| healthy_paths.first());

            if let Some(source) = chosen_source {
                let source_size = std::fs::metadata(source).map_or(0, |m| m.len());
                for corrupted in corrupted_paths {
                    if corrupted != source {
                        plan.push((corrupted.clone(), source.clone(), source_size));
                    }
                }
            }
        }
    }

    if plan.is_empty() {
        return MismatchRepairReport::default();
    }

    let total_bytes: u64 = plan.iter().map(|(_, _, size)| *size).sum();
    let progress_handler = prepare_thread_handler_common(progress_sender, ToolStage::RepairingFiles, plan.len(), total_bytes);
    let mut repair_report = MismatchRepairReport::default();

    for (target, source, size) in plan {
        if check_if_stop_received(stop_flag) {
            break;
        }
        if dry_run {
            repair_report.repaired.push((target, source));
        } else {
            match atomic_copy_replace_verified(&source, &target, create_backup) {
                Ok(_backup_path) => repair_report.repaired.push((target, source)),
                Err(e) => repair_report.failed.push((target, e)),
            }
        }
        progress_handler.increase_items(1);
        progress_handler.increase_size(size);
    }

    progress_handler.join_thread();
    repair_report
}

impl DuplicateFinder {
    #[fun_time(message = "check_files_modified", level = "debug")]
    pub(crate) fn check_files_modified(&mut self, stop_flag: &Arc<AtomicBool>, progress_sender: Option<&Sender<ProgressData>>) -> WorkContinueStatus {
        let check_method = self.get_params().check_method;
        let case_sensitive = self.get_params().case_sensitive_name_comparison;
        let included_roots = self.common_data.directories.included_directories.clone();

        let candidate_groups: Vec<(String, Vec<FileEntry>)> = match check_method {
            CheckingMethod::NameTimestampDiffHash => {
                let result = DirTraversalBuilder::new()
                    .common_data(&self.common_data)
                    .group_by(|fe: &FileEntry| {
                        let raw_name = fe
                            .path
                            .file_name()
                            .map_or_else(|| fe.path.to_string_lossy().into_owned(), |n| n.to_string_lossy().into_owned());
                        let name = if case_sensitive { raw_name } else { raw_name.to_lowercase() };
                        (name, fe.modified_date)
                    })
                    .checking_method(check_method)
                    .stop_flag(stop_flag)
                    .progress_sender(progress_sender)
                    .build()
                    .run();

                match result {
                    DirTraversalResult::Stopped => return WorkContinueStatus::Stop,
                    DirTraversalResult::SuccessFiles { grouped_file_entries, warnings } => {
                        self.common_data.text_messages.warnings.extend(warnings);
                        grouped_file_entries
                            .into_iter()
                            .filter(|(_, entries)| entries.len() > 1)
                            .map(|((name, mtime), entries)| (format!("{name} [mtime={mtime}]"), entries))
                            .collect()
                    }
                }
            }
            CheckingMethod::RelativePathDiffHash => {
                let roots_for_group = included_roots.clone();
                let result = DirTraversalBuilder::new()
                    .common_data(&self.common_data)
                    .group_by(move |fe: &FileEntry| compute_relative_path_key(&fe.path, &roots_for_group, case_sensitive))
                    .checking_method(check_method)
                    .stop_flag(stop_flag)
                    .progress_sender(progress_sender)
                    .build()
                    .run();

                match result {
                    DirTraversalResult::Stopped => return WorkContinueStatus::Stop,
                    DirTraversalResult::SuccessFiles { grouped_file_entries, warnings } => {
                        self.common_data.text_messages.warnings.extend(warnings);
                        grouped_file_entries.into_iter().filter(|(_, entries)| entries.len() > 1).collect()
                    }
                }
            }
            _ => return WorkContinueStatus::Continue,
        };

        // Filter hard links (same inode cannot have different content) and keep multi-file groups.
        let hide_hard_links = self.get_hide_hard_links();
        let mut group_paths_by_key: Vec<(String, Vec<PathBuf>)> = Vec::with_capacity(candidate_groups.len());
        let mut entries_by_size: BTreeMap<u64, Vec<DuplicateEntry>> = BTreeMap::new();
        for (key, entries) in candidate_groups {
            let filtered = if hide_hard_links { filter_hard_links(entries) } else { entries };
            if filtered.len() <= 1 {
                continue;
            }
            let mut paths = Vec::with_capacity(filtered.len());
            for fe in filtered {
                paths.push(fe.path.clone());
                entries_by_size.entry(fe.size).or_default().push(fe.into_duplicate_entry());
            }
            group_paths_by_key.push((key, paths));
        }

        if entries_by_size.is_empty() {
            return WorkContinueStatus::Continue;
        }

        // Reuse full-hash cache so repeated scans are fast.
        let hash_type = self.get_params().hash_type;
        let cache_file = get_duplicate_cache_file(hash_type, false);
        let progress_handler = prepare_thread_handler_common(progress_sender, ToolStage::Duplicate(DuplicateStage::LoadingHashCache(CacheLoadPhase::Loading)), 0, 0);
        let (loaded_hash_map, records_already_cached, non_cached_files_to_check) =
            load_and_split_cache_generalized_by_size(&cache_file, self.common_data.use_cache, entries_by_size, self);
        progress_handler.join_thread();
        if check_if_stop_received(stop_flag) {
            return WorkContinueStatus::Stop;
        }

        let flat_to_hash: Vec<DuplicateEntry> = non_cached_files_to_check.into_values().flatten().collect();
        let total_bytes: u64 = flat_to_hash.iter().map(|e| e.size).sum();
        let progress_handler = prepare_thread_handler_common(progress_sender, ToolStage::Duplicate(DuplicateStage::FullHashing), flat_to_hash.len(), total_bytes);

        debug!("check_files_modified - full hashing {} candidate files", flat_to_hash.len());
        let hashed_results: Vec<Result<DuplicateEntry, String>> = run_with_io_schedule(&included_roots, || {
            flat_to_hash
                .into_par_iter()
                .with_max_len(4)
                .map(|mut file_entry| {
                    if check_if_stop_received(stop_flag) {
                        return None;
                    }
                    let res = THREAD_BUFFER.with_borrow_mut(|buffer| hash_calculation(buffer, &file_entry, hash_type, progress_handler.size_counter(), stop_flag));
                    progress_handler.increase_items(1);
                    match res {
                        Ok(Some(hash_string)) => {
                            file_entry.hash = hash_string;
                            Some(Ok(file_entry))
                        }
                        Ok(None) => None,
                        Err(e) => Some(Err(e)),
                    }
                })
                .while_some()
                .collect()
        });
        progress_handler.join_thread();

        let mut hashed_by_path: BTreeMap<PathBuf, DuplicateEntry> = BTreeMap::new();
        for entries in records_already_cached.into_values() {
            for entry in entries {
                hashed_by_path.insert(entry.path.clone(), entry);
            }
        }
        for res in hashed_results {
            match res {
                Ok(entry) => {
                    hashed_by_path.insert(entry.path.clone(), entry);
                }
                Err(e) => self.common_data.text_messages.warnings.push(e),
            }
        }

        if self.common_data.use_cache {
            let progress_handler = prepare_thread_handler_common(progress_sender, ToolStage::Duplicate(DuplicateStage::SavingHashCache), 0, 0);
            let mut all_results: BTreeMap<String, DuplicateEntry> = BTreeMap::new();
            for entries in loaded_hash_map.into_values() {
                for entry in entries {
                    all_results.insert(crate::common::cache::cache_path_key(&entry.path), entry);
                }
            }
            for entry in hashed_by_path.values() {
                all_results.insert(crate::common::cache::cache_path_key(&entry.path), entry.clone());
            }
            let messages = save_cache_to_file_generalized(&cache_file, &all_results, self.common_data.save_also_as_json, self.get_params().minimal_cache_file_size);
            self.get_text_messages_mut().extend_with_another_messages(messages);
            progress_handler.join_thread();
        } else {
            thread::spawn(move || drop(loaded_hash_map));
        }

        if check_if_stop_received(stop_flag) {
            return WorkContinueStatus::Stop;
        }

        // Keep only groups whose files have at least two distinct hashes.
        for (key, paths) in group_paths_by_key {
            let mut group: Vec<DuplicateEntry> = paths.into_iter().filter_map(|p| hashed_by_path.get(&p).cloned()).collect();
            if group.len() <= 1 {
                continue;
            }
            let Some(first_hash) = group.first().map(|e| e.hash.as_str()) else {
                continue;
            };
            if group.iter().all(|e| e.hash == first_hash) {
                continue;
            }
            group.sort_unstable_by(|a, b| a.path.cmp(&b.path));
            self.files_modified_by_key.insert(key, group);
        }

        if self.common_data.use_reference_folders {
            let raw_groups = mem::take(&mut self.files_modified_by_key);
            for (key, group) in raw_groups {
                let (mut ref_files, mut normal_files): (Vec<_>, Vec<_>) = group.into_iter().partition(|e| self.common_data.directories.is_in_referenced_directory(e.get_path()));

                let Some(ref_entry) = ref_files.pop() else {
                    continue;
                };
                normal_files.retain(|e| e.hash != ref_entry.hash);
                if normal_files.is_empty() {
                    continue;
                }
                self.files_modified_by_key_referenced.insert(key, (ref_entry, normal_files));
            }
        }

        self.calculate_modified_stats();
        WorkContinueStatus::Continue
    }

    fn calculate_modified_stats(&mut self) {
        self.information.number_of_groups_modified = 0;
        self.information.number_of_files_modified = 0;
        if self.common_data.use_reference_folders {
            for (_ref_entry, differing) in self.files_modified_by_key_referenced.values() {
                self.information.number_of_groups_modified += 1;
                self.information.number_of_files_modified += differing.len();
            }
        } else {
            for group in self.files_modified_by_key.values() {
                self.information.number_of_groups_modified += 1;
                self.information.number_of_files_modified += group.len();
            }
        }
    }

    /// Deeply verify every file in the detected hash-mismatched groups to classify corruption vs tag-only diffs.
    #[fun_time(message = "diagnose_modified_files", level = "info")]
    pub fn diagnose_modified_files(&mut self, stop_flag: &Arc<AtomicBool>, progress_sender: Option<&Sender<ProgressData>>) -> WorkContinueStatus {
        let groups: Vec<(String, Vec<DuplicateEntry>)> = if self.common_data.use_reference_folders {
            self.files_modified_by_key_referenced
                .iter()
                .map(|(key, (ref_entry, others))| {
                    let mut all = Vec::with_capacity(others.len() + 1);
                    all.push(ref_entry.clone());
                    all.extend(others.iter().cloned());
                    (key.clone(), all)
                })
                .collect()
        } else {
            self.files_modified_by_key.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
        };

        let scan_roots = self.common_data.directories.included_directories.clone();
        match diagnose_mismatch_groups(&groups, &scan_roots, stop_flag, progress_sender) {
            Some(reports) => {
                self.mismatch_diagnoses = reports;
                WorkContinueStatus::Continue
            }
            None => {
                self.common_data.stopped_search = true;
                WorkContinueStatus::Stop
            }
        }
    }

    /// Automatically repair verified-corrupted files using verified-healthy siblings from diagnosed groups.
    ///
    /// Runs [`Self::diagnose_modified_files`] first if diagnoses have not yet been computed.
    #[fun_time(message = "repair_modified_corrupted_files", level = "info")]
    pub fn repair_modified_corrupted_files(&mut self, create_backup: bool, stop_flag: &Arc<AtomicBool>, progress_sender: Option<&Sender<ProgressData>>) -> MismatchRepairReport {
        if self.mismatch_diagnoses.is_empty()
            && (!self.files_modified_by_key.is_empty() || !self.files_modified_by_key_referenced.is_empty())
            && self.diagnose_modified_files(stop_flag, progress_sender) == WorkContinueStatus::Stop
        {
            return MismatchRepairReport::default();
        }

        let reference_dirs = self.common_data.directories.reference_directories.clone();
        let report = repair_mismatch_groups(
            &self.mismatch_diagnoses,
            &reference_dirs,
            create_backup,
            self.common_data.dry_run,
            stop_flag,
            progress_sender,
        );

        for (target, source) in &report.repaired {
            let verb = if self.common_data.dry_run { "Would repair" } else { "Repaired" };
            self.common_data.text_messages.messages.push(format!(
                "{verb} corrupted file \"{}\" from verified healthy copy \"{}\"",
                target.to_string_lossy(),
                source.to_string_lossy()
            ));
        }
        for (target, reason) in &report.failed {
            self.common_data
                .text_messages
                .warnings
                .push(format!("Failed to repair \"{}\": {reason}", target.to_string_lossy()));
        }
        if !self.common_data.dry_run {
            self.information.number_of_repaired_files += report.repaired.len();
        }

        report
    }
}
