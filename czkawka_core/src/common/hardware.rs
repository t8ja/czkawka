//! Pure-Rust path-aware storage detection and adaptive I/O concurrency planning.
//!
//! Prevents spinning HDD seek thrashing during parallel hashing and broken-file
//! scans while keeping NVMe/SSD/tmpfs workloads fully saturated.

use std::fs;
use std::path::{Path, PathBuf};

use log::debug;

use crate::common::consts::DEFAULT_WORKER_THREAD_SIZE;

/// Backing storage device classification for a scanned path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageClass {
    Nvme,
    SataSsd,
    Hdd,
    Tmpfs,
    Network,
    Unknown,
}

impl StorageClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Nvme => "NVMe SSD",
            Self::SataSsd => "SATA/Flash SSD",
            Self::Hdd => "Spinning HDD",
            Self::Tmpfs => "RAM/tmpfs",
            Self::Network => "Network FS",
            Self::Unknown => "Unknown Storage",
        }
    }

    pub fn is_rotational(self) -> bool {
        matches!(self, Self::Hdd)
    }
}

/// Adaptive I/O scheduling strategy computed from target storage paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IoSchedule {
    /// Bounded low concurrency (1-2 workers) to avoid head-seek thrashing on rotational disks.
    RotationalBounded(usize),
    /// Full Rayon thread pool concurrency suitable for NVMe/SSD/tmpfs.
    FullParallel,
}

/// Detect the backing storage class for `path` (falls back to nearest existing ancestor).
pub fn detect_storage_class(path: &Path) -> StorageClass {
    let resolved = resolve_existing_ancestor(path);
    #[cfg(target_os = "linux")]
    {
        if let Some(class) = detect_linux_storage_class(&resolved) {
            return class;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = resolved;

    StorageClass::Unknown
}

/// Compute an adaptive I/O concurrency schedule for the given scan root paths.
///
/// If any target path resides on a spinning HDD, concurrency is capped to 2 I/O
/// workers (or the user-configured thread count if lower) so simultaneous random
/// reads do not thrash disk heads. NVMe, SSD, tmpfs, and unknown storage use the
/// full configured Rayon pool.
pub fn plan_io_schedule(paths: &[PathBuf]) -> IoSchedule {
    let max_threads = rayon::current_num_threads();
    if max_threads <= 2 || paths.is_empty() {
        return IoSchedule::FullParallel;
    }

    let mut has_rotational = false;
    for path in paths {
        let class = detect_storage_class(path);
        debug!("Storage probe for \"{}\": {}", path.to_string_lossy(), class.as_str());
        if class.is_rotational() {
            has_rotational = true;
            break;
        }
    }

    if has_rotational {
        let bounded = max_threads.min(2);
        debug!("Detected spinning HDD - capping parallel disk I/O workers to {bounded} (configured threads: {max_threads})");
        IoSchedule::RotationalBounded(bounded)
    } else {
        IoSchedule::FullParallel
    }
}

/// Execute `op` in a bounded Rayon pool when scanning rotational storage, or directly
/// in the global Rayon pool on SSD/NVMe/tmpfs.
pub fn run_with_io_schedule<R: Send>(paths: &[PathBuf], op: impl FnOnce() -> R + Send) -> R {
    match plan_io_schedule(paths) {
        IoSchedule::RotationalBounded(threads) => {
            if let Ok(pool) = rayon::ThreadPoolBuilder::new().num_threads(threads).stack_size(DEFAULT_WORKER_THREAD_SIZE).build() {
                return pool.install(op);
            }
            op()
        }
        IoSchedule::FullParallel => op(),
    }
}

fn resolve_existing_ancestor(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")).join(path)
    };
    let mut cur = abs.as_path();
    loop {
        if cur.exists() {
            return cur.canonicalize().unwrap_or_else(|_| cur.to_path_buf());
        }
        match cur.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => cur = parent,
            _ => return PathBuf::from("/"),
        }
    }
}

#[cfg(target_os = "linux")]
fn dev_major_minor(dev: u64) -> (u32, u32) {
    let major = (((dev >> 8) & 0x0000_0fff) | ((dev >> 32) & 0xffff_f000)) as u32;
    let minor = ((dev & 0x0000_00ff) | ((dev >> 12) & 0xffff_ff00)) as u32;
    (major, minor)
}

#[cfg(target_os = "linux")]
fn detect_linux_storage_class(resolved: &Path) -> Option<StorageClass> {
    use std::os::unix::fs::MetadataExt;

    let meta = fs::metadata(resolved).ok()?;
    let (major, minor) = dev_major_minor(meta.dev());

    if let Some((fs_type, mount_src)) = find_mount_for_path(resolved) {
        match fs_type.as_str() {
            "tmpfs" | "ramfs" | "shmem" => return Some(StorageClass::Tmpfs),
            "nfs" | "nfs4" | "cifs" | "smb3" | "sshfs" | "fuse.sshfs" => return Some(StorageClass::Network),
            _ => {}
        }

        let block_disk = resolve_sysfs_disk_name(major, minor).or_else(|| disk_name_from_mount_source(&mount_src));
        return classify_block_disk(block_disk.as_deref());
    }

    let block_disk = resolve_sysfs_disk_name(major, minor);
    classify_block_disk(block_disk.as_deref())
}

#[cfg(target_os = "linux")]
fn classify_block_disk(block_disk: Option<&str>) -> Option<StorageClass> {
    let disk = block_disk?;
    if disk.starts_with("nvme") {
        return Some(StorageClass::Nvme);
    }
    let rot_path = PathBuf::from("/sys/block").join(disk).join("queue/rotational");
    let rot = fs::read_to_string(rot_path).ok()?;
    match rot.trim() {
        "1" => Some(StorageClass::Hdd),
        "0" => Some(StorageClass::SataSsd),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn find_mount_for_path(path: &Path) -> Option<(String, String)> {
    let content = fs::read_to_string("/proc/mounts").ok()?;
    let path_str = path.to_string_lossy();
    let mut best: Option<(usize, String, String)> = None;

    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(src), Some(raw_mnt), Some(fstype)) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let mnt = raw_mnt.replace("\\040", " ");
        let matches = if mnt == "/" {
            path_str.starts_with('/')
        } else {
            path_str.as_ref() == mnt || path_str.starts_with(&format!("{mnt}/"))
        };
        if matches {
            let len = mnt.len();
            if best.as_ref().is_none_or(|b| len > b.0) {
                best = Some((len, fstype.to_string(), src.to_string()));
            }
        }
    }

    best.map(|(_, fs_type, src)| (fs_type, src))
}

#[cfg(target_os = "linux")]
fn resolve_sysfs_disk_name(major: u32, minor: u32) -> Option<String> {
    let dev_link = PathBuf::from(format!("/sys/dev/block/{major}:{minor}"));
    let target = fs::canonicalize(dev_link).ok()?;
    let disk_dir = if target.join("partition").exists() { target.parent()? } else { target.as_path() };
    let name = disk_dir.file_name()?.to_string_lossy().to_string();

    let slaves_dir = disk_dir.join("slaves");
    if let Ok(mut entries) = fs::read_dir(slaves_dir)
        && let Some(Ok(first_slave)) = entries.next()
    {
        let slave_name = first_slave.file_name().to_string_lossy().to_string();
        return Some(strip_partition_suffix(&slave_name));
    }

    Some(name)
}

#[cfg(target_os = "linux")]
fn disk_name_from_mount_source(src: &str) -> Option<String> {
    let dev_name = src.strip_prefix("/dev/")?;
    Some(strip_partition_suffix(dev_name))
}

#[cfg(any(target_os = "linux", test))]
fn strip_partition_suffix(name: &str) -> String {
    if (name.starts_with("nvme") || name.starts_with("mmcblk"))
        && let Some((base, part)) = name.rsplit_once('p')
        && !part.is_empty()
        && part.chars().all(|c| c.is_ascii_digit())
    {
        return base.to_string();
    }
    name.trim_end_matches(|c: char| c.is_ascii_digit()).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_strip_partition_suffix() {
        assert_eq!(strip_partition_suffix("nvme0n1p3"), "nvme0n1");
        assert_eq!(strip_partition_suffix("nvme0n1p12"), "nvme0n1");
        assert_eq!(strip_partition_suffix("sda1"), "sda");
        assert_eq!(strip_partition_suffix("sdb15"), "sdb");
        assert_eq!(strip_partition_suffix("mmcblk0p2"), "mmcblk0");
    }

    #[test]
    fn test_detect_storage_class_does_not_panic() {
        let class = detect_storage_class(Path::new("."));
        assert!(!class.as_str().is_empty());
    }
}
