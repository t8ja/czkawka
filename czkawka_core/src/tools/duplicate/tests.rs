use std::fs;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use tempfile::TempDir;

use crate::common::model::{CheckingMethod, HashType};
use crate::common::tool_data::CommonData;
use crate::common::traits::Search;
use crate::tools::duplicate::{DuplicateFinder, DuplicateFinderParameters};

#[test]
fn test_find_duplicates_by_hash() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path();

    // Create duplicate files with same content
    fs::write(path.join("file1.txt"), b"duplicate content").unwrap();
    fs::write(path.join("file2.txt"), b"duplicate content").unwrap();
    fs::write(path.join("unique.txt"), b"unique content").unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::Hash, HashType::Blake3, false, 0, 0, true);

    let mut finder = DuplicateFinder::new(params);
    finder.set_included_paths(vec![path.to_path_buf()]);
    finder.set_minimal_file_size(0);
    finder.set_recursive_search(true);
    finder.set_use_cache(false);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.number_of_groups_by_hash, 1, "Should find 1 group of duplicates");
    assert_eq!(info.number_of_duplicated_files_by_hash, 1, "Should find 1 duplicate file");
}

#[test]
fn test_find_duplicates_by_size() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path();

    // Create files with same size
    fs::write(path.join("file1.txt"), b"12345").unwrap();
    fs::write(path.join("file2.txt"), b"abcde").unwrap();
    fs::write(path.join("unique.txt"), b"123").unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::Size, HashType::Blake3, false, 0, 0, true);

    let mut finder = DuplicateFinder::new(params);
    finder.set_included_paths(vec![path.to_path_buf()]);
    finder.set_recursive_search(true);
    finder.set_minimal_file_size(0);
    finder.set_use_cache(false);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.number_of_groups_by_size, 1, "Should find 1 group by size");
    assert_eq!(info.number_of_duplicated_files_by_size, 1, "Should find 1 duplicate by size");
}

#[test]
fn test_find_duplicates_by_name() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path();

    let dir1 = path.join("dir1");
    let dir2 = path.join("dir2");
    fs::create_dir(&dir1).unwrap();
    fs::create_dir(&dir2).unwrap();

    // Create files with same name in different directories
    fs::write(dir1.join("duplicate.txt"), b"content1").unwrap();
    fs::write(dir2.join("duplicate.txt"), b"content2").unwrap();
    fs::write(dir1.join("unique.txt"), b"unique").unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::Name, HashType::Blake3, false, 0, 0, true);

    let mut finder = DuplicateFinder::new(params);
    finder.set_recursive_search(true);
    finder.set_included_paths(vec![path.to_path_buf()]);
    finder.set_minimal_file_size(0);
    finder.set_use_cache(false);
    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.number_of_groups_by_name, 1, "Should find 1 group by name");
    assert_eq!(info.number_of_duplicated_files_by_name, 1, "Should find 1 duplicate by name");
}

#[test]
fn test_no_duplicates_found() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path();

    // Create unique files
    fs::write(path.join("file1.txt"), b"content1").unwrap();
    fs::write(path.join("file2.txt"), b"content2").unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::Hash, HashType::Blake3, false, 0, 0, true);

    let mut finder = DuplicateFinder::new(params);
    finder.set_included_paths(vec![path.to_path_buf()]);
    finder.set_recursive_search(true);
    finder.set_use_cache(false);
    finder.set_minimal_file_size(0);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.number_of_groups_by_hash, 0, "Should find no duplicate groups");
    assert_eq!(info.lost_space_by_hash, 0, "Should have no lost space");
}

#[test]
fn test_lost_space_calculation() {
    let temp_dir = TempDir::new().unwrap();
    let path = temp_dir.path();

    // Create 3 files with 100 bytes each, all duplicates
    let content = vec![b'A'; 100];
    fs::write(path.join("file1.txt"), &content).unwrap();
    fs::write(path.join("file2.txt"), &content).unwrap();
    fs::write(path.join("file3.txt"), &content).unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::Hash, HashType::Blake3, false, 0, 0, true);

    let mut finder = DuplicateFinder::new(params);
    finder.set_minimal_file_size(0);
    finder.set_use_cache(false);
    finder.set_included_paths(vec![path.to_path_buf()]);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.lost_space_by_hash, 200, "Should calculate 200 bytes lost space (2 duplicate files * 100 bytes)");
}

fn make_test_wav_bytes(sample_rate: u32, num_samples: usize) -> Vec<u8> {
    let data_size = (num_samples * 2) as u32;
    let riff_size = 36 + data_size;
    let mut out = Vec::with_capacity(44 + data_size as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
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
fn test_find_modified_by_name_timestamp_diff_hash() {
    let temp_dir = TempDir::new().unwrap();
    let dir_a = temp_dir.path().join("a");
    let dir_b = temp_dir.path().join("b");
    fs::create_dir(&dir_a).unwrap();
    fs::create_dir(&dir_b).unwrap();

    let fixed_time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);

    // Same name + same timestamp, different content -> MUST be detected
    let bitrot_a = dir_a.join("photo.bin");
    let bitrot_b = dir_b.join("photo.bin");
    fs::write(&bitrot_a, b"healthy-bytes-123456").unwrap();
    fs::write(&bitrot_b, b"corrupt-bytes-123456").unwrap();
    fs::File::options().write(true).open(&bitrot_a).unwrap().set_modified(fixed_time).unwrap();
    fs::File::options().write(true).open(&bitrot_b).unwrap().set_modified(fixed_time).unwrap();

    // Same name + same timestamp, IDENTICAL content -> MUST NOT be detected
    let same_a = dir_a.join("same.bin");
    let same_b = dir_b.join("same.bin");
    fs::write(&same_a, b"identical-payload").unwrap();
    fs::write(&same_b, b"identical-payload").unwrap();
    fs::File::options().write(true).open(&same_a).unwrap().set_modified(fixed_time).unwrap();
    fs::File::options().write(true).open(&same_b).unwrap().set_modified(fixed_time).unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::NameTimestampDiffHash, HashType::Blake3, false, 0, 0, true);
    let mut finder = DuplicateFinder::new(params);
    finder.set_included_paths(vec![dir_a, dir_b]);
    finder.set_minimal_file_size(0);
    finder.set_use_cache(false);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    let info = finder.get_information();
    assert_eq!(info.number_of_groups_modified, 1);
    assert_eq!(info.number_of_files_modified, 2);
    assert!(finder.found_any_items());
}

#[test]
fn test_mirrored_audio_dirs_diagnose_and_repair() {
    use crate::tools::duplicate::{FileHealthStatus, MismatchVerdict};

    let temp_dir = TempDir::new().unwrap();
    let dir_a = temp_dir.path().join("music_a");
    let dir_b = temp_dir.path().join("music_b");
    fs::create_dir_all(dir_a.join("album")).unwrap();
    fs::create_dir_all(dir_b.join("album")).unwrap();

    // 1. Healthy WAV in dir_a vs truncated/corrupted WAV in dir_b
    let valid_wav = make_test_wav_bytes(8000, 24_000);
    let corrupt_wav = valid_wav[..valid_wav.len() / 2].to_vec();
    let wav_a = dir_a.join("album/01_bitrot.wav");
    let wav_b = dir_b.join("album/01_bitrot.wav");
    fs::write(&wav_a, &valid_wav).unwrap();
    fs::write(&wav_b, &corrupt_wav).unwrap();

    // 2. Identical MP3 audio with different trailing ID3v1 tag (raw hash differs, decoded PCM matches)
    let base_mp3_bytes = fs::read("test_resources/audio/base.mp3").unwrap();
    let mut tagged_mp3_bytes = base_mp3_bytes.clone();
    let mut id3v1 = [0u8; 128];
    id3v1[..3].copy_from_slice(b"TAG");
    id3v1[3..15].copy_from_slice(b"DifferentTag");
    tagged_mp3_bytes.extend_from_slice(&id3v1);
    let mp3_a = dir_a.join("album/02_tags_only.mp3");
    let mp3_b = dir_b.join("album/02_tags_only.mp3");
    fs::write(&mp3_a, &base_mp3_bytes).unwrap();
    fs::write(&mp3_b, &tagged_mp3_bytes).unwrap();

    // 3. Identical WAV in both dirs (must not be reported)
    fs::write(dir_a.join("album/03_identical.wav"), &valid_wav).unwrap();
    fs::write(dir_b.join("album/03_identical.wav"), &valid_wav).unwrap();

    let params = DuplicateFinderParameters::new(CheckingMethod::RelativePathDiffHash, HashType::Blake3, false, 0, 0, true);
    let mut finder = DuplicateFinder::new(params);
    finder.set_included_paths(vec![dir_a, dir_b]);
    finder.set_minimal_file_size(0);
    finder.set_use_cache(false);

    let stop_flag = Arc::new(AtomicBool::new(false));
    finder.search(&stop_flag, None);

    assert_eq!(finder.get_information().number_of_groups_modified, 2);
    finder.diagnose_modified_files(&stop_flag, None);

    let diagnoses = finder.get_mismatch_diagnoses();
    assert_eq!(diagnoses.len(), 2);

    let wav_report = diagnoses.iter().find(|r| r.key == "album/01_bitrot.wav").expect("missing wav report");
    assert!(matches!(wav_report.verdict, MismatchVerdict::OneSideCorrupted { .. }), "got {:?}", wav_report.verdict);
    assert!(wav_report.files.iter().any(|f| f.path == wav_a && f.health == FileHealthStatus::Healthy));
    assert!(wav_report.files.iter().any(|f| f.path == wav_b && matches!(f.health, FileHealthStatus::Corrupted(_))));

    let mp3_report = diagnoses.iter().find(|r| r.key == "album/02_tags_only.mp3").expect("missing mp3 report");
    assert_eq!(mp3_report.verdict, MismatchVerdict::MetadataOnlyDifference);

    // Repair corrupted copy with backup enabled
    let repair_report = finder.repair_modified_corrupted_files(true, &stop_flag, None);
    assert_eq!(repair_report.repaired.len(), 1);
    assert!(repair_report.failed.is_empty());
    assert_eq!(fs::read(&wav_b).unwrap(), valid_wav, "corrupted wav must be restored byte-for-byte");
    assert!(wav_b.with_extension("wav.bak").exists(), "backup file should be created");
    assert_eq!(fs::read(&mp3_b).unwrap(), tagged_mp3_bytes, "metadata-only diff mp3 must not be overwritten");
}
