//! The machine's memory, so the scheduler starts agents only when there is
//! room for them, and a process's own memory, for per-agent limits.

use std::process::Command;

/// Available memory below which no new agent starts, unless
/// `[resources] min_free_mb` says otherwise.
pub const DEFAULT_MIN_FREE_MB: u64 = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Memory {
    pub total_mb: u64,
    /// What can be had without swapping: free, plus cache the system drops
    /// on demand.
    pub available_mb: u64,
    /// The system itself reports memory as critically short.
    pub critical: bool,
}

impl Memory {
    /// Why a new agent should wait, or None if there is room for one.
    pub fn too_low(&self, min_free_mb: u64) -> Option<String> {
        if self.critical {
            Some(format!(
                "the system reports critical memory pressure ({} MB available)",
                self.available_mb
            ))
        } else if self.available_mb < min_free_mb {
            Some(format!(
                "{} MB of memory available, under the {min_free_mb} MB floor",
                self.available_mb
            ))
        } else {
            None
        }
    }
}

/// The machine's memory now, or None where it cannot be read.
pub fn memory() -> Option<Memory> {
    if cfg!(target_os = "macos") {
        macos()
    } else {
        let text = std::fs::read_to_string("/proc/meminfo").ok()?;
        linux(&text)
    }
}

fn linux(meminfo: &str) -> Option<Memory> {
    let kb = |key: &str| -> Option<u64> {
        meminfo
            .lines()
            .find_map(|l| l.strip_prefix(key))?
            .trim_start_matches(':')
            .split_whitespace()
            .next()?
            .parse()
            .ok()
    };
    let (total, available) = (kb("MemTotal")? / 1024, kb("MemAvailable")? / 1024);
    Some(Memory {
        total_mb: total,
        available_mb: available,
        // Linux has no single pressure level; under 5% available, the
        // kernel is already reclaiming hard.
        critical: available * 20 < total,
    })
}

fn macos() -> Option<Memory> {
    let total = sysctl_u64("hw.memsize")? >> 20;
    let level = sysctl_u64("kern.memorystatus_vm_pressure_level").unwrap_or(1);
    let out = Command::new("vm_stat").output().ok()?;
    let available = vm_stat_available_mb(&String::from_utf8_lossy(&out.stdout))?;
    Some(Memory {
        total_mb: total,
        available_mb: available,
        // 1 normal, 2 warn, 4 critical. Warn is common on a busy laptop
        // that is coping fine, so only critical holds agents back.
        critical: level >= 4,
    })
}

/// Free, inactive, speculative and purgeable pages from `vm_stat`, in MB.
fn vm_stat_available_mb(text: &str) -> Option<u64> {
    let page: u64 = text
        .split("page size of ")
        .nth(1)?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    let pages = |key: &str| -> u64 {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .and_then(|v| v.trim().trim_end_matches('.').parse().ok())
            .unwrap_or(0)
    };
    let n = pages("Pages free:")
        + pages("Pages inactive:")
        + pages("Pages speculative:")
        + pages("Pages purgeable:");
    Some((n * page) >> 20)
}

#[cfg(target_os = "macos")]
fn sysctl_u64(name: &str) -> Option<u64> {
    unsafe extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut std::ffi::c_void,
            newlen: usize,
        ) -> i32;
    }
    let cname = std::ffi::CString::new(name).ok()?;
    let mut buf = [0u8; 8];
    let mut len = buf.len();
    // SAFETY: buf and len describe a valid 8-byte buffer; no new value.
    let r = unsafe {
        sysctlbyname(
            cname.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    match (r, len) {
        (0, 8) => Some(u64::from_ne_bytes(buf)),
        (0, 4) => Some(u64::from(u32::from_ne_bytes(buf[..4].try_into().ok()?))),
        _ => None,
    }
}

#[cfg(not(target_os = "macos"))]
fn sysctl_u64(_: &str) -> Option<u64> {
    None
}

/// A process's own memory in KB: on macOS its footprint, as Activity
/// Monitor shows it, which leaves out shared libraries that `rss` counts
/// in every process; elsewhere `rss_kb` as `ps` gave it.
pub fn process_kb(pid: i32, rss_kb: u64) -> u64 {
    footprint_kb(pid).unwrap_or(rss_kb)
}

#[cfg(target_os = "macos")]
fn footprint_kb(pid: i32) -> Option<u64> {
    unsafe extern "C" {
        fn proc_pid_rusage(pid: i32, flavor: i32, buffer: *mut u64) -> i32;
    }
    // rusage_info_v0: a 16-byte uuid, then u64 fields of which
    // ri_phys_footprint is the eighth.
    let mut info = [0u64; 12];
    // SAFETY: flavor 0 writes a rusage_info_v0 (96 bytes) into info (96).
    let r = unsafe { proc_pid_rusage(pid, 0, info.as_mut_ptr()) };
    (r == 0).then(|| info[9] >> 10)
}

#[cfg(not(target_os = "macos"))]
fn footprint_kb(_: i32) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_linux_meminfo() {
        let m =
            linux("MemTotal:       16384000 kB\nMemFree: 100 kB\nMemAvailable:    4096000 kB\n")
                .unwrap();
        assert_eq!(
            (m.total_mb, m.available_mb, m.critical),
            (16000, 4000, false)
        );
        let low = linux("MemTotal: 16384000 kB\nMemAvailable: 512000 kB\n").unwrap();
        assert!(low.critical);
    }

    #[test]
    fn reads_vm_stat() {
        let text = "Mach Virtual Memory Statistics: (page size of 16384 bytes)\n\
                    Pages free:                                1000.\n\
                    Pages active:                            217566.\n\
                    Pages inactive:                          63000.\n\
                    Pages speculative:                           0.\n\
                    Pages purgeable:                            24.\n";
        assert_eq!(vm_stat_available_mb(text), Some(1000));
    }

    #[test]
    fn explains_why_agents_wait() {
        let m = Memory {
            total_mb: 16000,
            available_mb: 900,
            critical: false,
        };
        assert!(m.too_low(1024).unwrap().contains("900 MB"));
        assert_eq!(m.too_low(512), None);
        let c = Memory {
            critical: true,
            ..m
        };
        assert!(c.too_low(0).unwrap().contains("critical"));
    }

    #[test]
    fn reads_this_machine() {
        let m = memory().expect("memory readable");
        assert!(m.total_mb > 0 && m.available_mb <= m.total_mb, "{m:?}");
        assert!(process_kb(std::process::id() as i32, 1) > 0);
    }
}
