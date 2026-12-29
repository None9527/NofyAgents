//! Optional, platform-owned process measurements for isolated diagnostics.
//! Unavailable metrics are reported explicitly, never estimated as zero.
//! These primitives are not a runtime allocation or reclamation policy.

use std::{collections::BTreeMap, io};

#[derive(Clone, Copy, Debug)]
pub struct AllocatorCounters {
    pub allocated: usize,
    pub arena: usize,
    pub free_blocks: usize,
    pub mapped: usize,
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn allocator_counters() -> io::Result<AllocatorCounters> {
    // SAFETY: mallinfo2 reads synchronized allocator statistics; no caller
    // memory or allocator policy is modified.
    let heap = unsafe { libc::mallinfo2() };
    Ok(AllocatorCounters {
        allocated: heap.uordblks,
        arena: heap.arena,
        free_blocks: heap.fordblks,
        mapped: heap.hblkhd,
    })
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn allocator_counters() -> io::Result<AllocatorCounters> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "glibc allocator accounting is not available",
    ))
}

/// Resident process measurements from the operating system, in bytes.
/// Missing or inaccessible observations are errors, not fabricated values.
#[cfg(target_os = "linux")]
pub fn resident_memory() -> io::Result<BTreeMap<String, u64>> {
    let status = std::fs::read_to_string("/proc/self/status")?;
    let mut result = BTreeMap::new();
    for line in status.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if !matches!(
            key,
            "VmRSS" | "VmHWM" | "VmSize" | "RssAnon" | "RssFile" | "RssShmem"
        ) {
            continue;
        }
        let mut fields = rest.split_whitespace();
        let bytes = fields
            .next()
            .and_then(|value| value.parse::<u64>().ok())
            .and_then(|value| value.checked_mul(1024))
            .filter(|_| fields.next() == Some("kB"))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid resident metric"))?;
        result.insert(key.to_owned(), bytes);
    }
    if !result.contains_key("VmRSS") {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "VmRSS absent"));
    }
    Ok(result)
}

#[cfg(not(target_os = "linux"))]
pub fn resident_memory() -> io::Result<BTreeMap<String, u64>> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "resident memory diagnostic is not available",
    ))
}

/// Explicit experiment only: ask glibc to return unused allocator pages.
/// This cannot reclaim live objects; a false return does not imply a failure.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn trim_unused_allocator_pages() -> io::Result<bool> {
    // SAFETY: malloc_trim is thread-safe and operates on unused pages only.
    Ok(unsafe { libc::malloc_trim(0) } != 0)
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn trim_unused_allocator_pages() -> io::Result<bool> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "allocator trim diagnostic is not available",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_diagnostic_capability_is_explicit() {
        match allocator_counters() {
            Ok(counters) => assert!(counters.arena >= counters.allocated),
            Err(error) => {
                assert_eq!(error.kind(), io::ErrorKind::Unsupported);
                assert_eq!(
                    trim_unused_allocator_pages().unwrap_err().kind(),
                    io::ErrorKind::Unsupported
                );
            }
        }
        match resident_memory() {
            Ok(metrics) => assert!(metrics.get("VmRSS").is_some_and(|rss| *rss > 0)),
            Err(error) => assert_eq!(error.kind(), io::ErrorKind::Unsupported),
        }
    }
}
