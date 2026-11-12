//! Host facts a scheduler and a disk guard read: free disk, load, and memory pressure.
//!
//! Memory pressure is the OS's own signal: on macOS the `kern.memorystatus_vm_pressure_level` sysctl (the level the
//! `memory_pressure` tool reports), on Linux the PSI line `some avg10` from `/proc/pressure/memory`, on Windows the
//! commit charge as a share of the commit limit.

use std::path::Path;

/// How hard the OS is pressed for memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryPressure {
    Normal,
    Warn,
    Critical,
    Unknown,
}

/// A snapshot of host facts.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SysFacts {
    /// Bytes free for an unprivileged user on the filesystem of the path asked about.
    pub disk_free_bytes: Option<u64>,
    /// The 1, 5 and 15 minute load averages (none on Windows).
    pub load: Option<[f64; 3]>,
    pub memory: MemoryPressure,
}

/// Reads the facts for the filesystem holding `path`.
pub fn read(path: &Path) -> SysFacts {
    SysFacts {
        disk_free_bytes: free_disk(path).ok(),
        load: load_average(),
        memory: memory_pressure(),
    }
}

/// Bytes free for an unprivileged user on the filesystem of a path.
pub fn free_disk(path: &Path) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        crate::posix::free_bytes(path)
    }
    #[cfg(windows)]
    {
        crate::windows::free_bytes(path)
    }
}

/// The 1, 5 and 15 minute load averages.
pub fn load_average() -> Option<[f64; 3]> {
    #[cfg(unix)]
    {
        crate::posix::load_average()
    }
    #[cfg(windows)]
    {
        None
    }
}

/// The OS memory-pressure level.
pub fn memory_pressure() -> MemoryPressure {
    #[cfg(target_vendor = "apple")]
    {
        crate::posix::sysctl_i32("kern.memorystatus_vm_pressure_level")
            .map(level_from_darwin)
            .unwrap_or(MemoryPressure::Unknown)
    }
    #[cfg(all(unix, not(target_vendor = "apple")))]
    {
        std::fs::read_to_string("/proc/pressure/memory")
            .ok()
            .and_then(|t| psi_some_avg10(&t))
            .map(level_from_psi)
            .unwrap_or(MemoryPressure::Unknown)
    }
    #[cfg(windows)]
    {
        crate::windows::commit_ratio()
            .map(level_from_commit)
            .unwrap_or(MemoryPressure::Unknown)
    }
}

/// macOS levels: 1 normal, 2 warn, 4 critical.
pub fn level_from_darwin(level: i32) -> MemoryPressure {
    match level {
        1 => MemoryPressure::Normal,
        2 => MemoryPressure::Warn,
        4 => MemoryPressure::Critical,
        _ => MemoryPressure::Unknown,
    }
}

/// Linux PSI `some avg10` (percent of time some task stalled on memory over 10 s): 10 % warns, 40 % is critical.
pub fn level_from_psi(avg10: f64) -> MemoryPressure {
    if avg10 >= 40.0 {
        MemoryPressure::Critical
    } else if avg10 >= 10.0 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Windows commit charge over commit limit: 85 % warns, 95 % is critical.
pub fn level_from_commit(ratio: f64) -> MemoryPressure {
    if ratio >= 0.95 {
        MemoryPressure::Critical
    } else if ratio >= 0.85 {
        MemoryPressure::Warn
    } else {
        MemoryPressure::Normal
    }
}

/// Parses `some avg10=<x>` from `/proc/pressure/memory`.
pub fn psi_some_avg10(text: &str) -> Option<f64> {
    let line = text.lines().find(|l| l.starts_with("some "))?;
    line.split_whitespace()
        .find_map(|f| f.strip_prefix("avg10="))
        .and_then(|v| v.parse().ok())
}

/// Parses `/proc/loadavg`.
pub fn parse_loadavg(text: &str) -> Option<[f64; 3]> {
    let mut it = text.split_whitespace().map(|f| f.parse::<f64>().ok());
    Some([it.next()??, it.next()??, it.next()??])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_sources_are_parsed() {
        let psi = "some avg10=12.50 avg60=3.00 avg300=1.00 total=123\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=0\n";
        assert_eq!(psi_some_avg10(psi), Some(12.5));
        assert_eq!(level_from_psi(12.5), MemoryPressure::Warn);
        assert_eq!(level_from_psi(0.1), MemoryPressure::Normal);
        assert_eq!(level_from_psi(55.0), MemoryPressure::Critical);
        assert_eq!(psi_some_avg10("garbage"), None);
        assert_eq!(level_from_darwin(4), MemoryPressure::Critical);
        assert_eq!(level_from_darwin(9), MemoryPressure::Unknown);
        assert_eq!(level_from_commit(0.9), MemoryPressure::Warn);
        assert_eq!(parse_loadavg("0.52 0.58 0.59 1/467 12345\n"), Some([0.52, 0.58, 0.59]));
        assert_eq!(parse_loadavg("x"), None);
    }

    #[test]
    fn real_facts_are_read() {
        let dir = tempfile::tempdir().unwrap();
        let facts = read(dir.path());
        assert!(facts.disk_free_bytes.is_some_and(|b| b > 0));
        #[cfg(unix)]
        assert!(facts.load.is_some());
        #[cfg(target_vendor = "apple")]
        assert_ne!(facts.memory, MemoryPressure::Unknown);
    }
}
