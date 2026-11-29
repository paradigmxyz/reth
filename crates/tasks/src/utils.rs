//! Task utility functions.

use reth_concurrency::sync::thread;

#[doc(hidden)]
pub use reth_concurrency::sync::Once;
pub use thread_priority::{self, *};

/// Runs the given closure exactly once per call site.
///
/// Each invocation expands to its own `static Once`, so two `once!` calls in the same function
/// are independent. Useful for one-time thread setup (priority, affinity) on threads that may
/// be re-entered (e.g. tokio blocking pool).
#[macro_export]
macro_rules! once {
    ($e:expr) => {{
        static ONCE: $crate::utils::Once = $crate::utils::Once::new();
        ONCE.call_once($e);
    }};
}

/// Logical CPUs of the core reserved for latency-critical sections, and the CPUs every other
/// thread runs on. Set once by [`reserve_critical_core`].
#[derive(Debug)]
struct CriticalCpus {
    reserved: Vec<usize>,
    rest: Vec<usize>,
}

static CRITICAL_CPUS: std::sync::OnceLock<CriticalCpus> = std::sync::OnceLock::new();

/// Reserves one physical core of the process's affinity mask, with all its hyperthreads, for
/// latency-critical sections (see [`critical_section`]), such as block execution in the engine and
/// the payload builder's transaction loop.
///
/// The calling thread, and every thread it spawns afterwards, is restricted to the remaining
/// CPUs, so nothing else shares the reserved core: a critical section then runs without a busy
/// hyperthread sibling slowing it down. Thread pools built by this crate also restrict their
/// threads when they start, so a pool thread spawned from inside a critical section does not
/// inherit the reserved core.
///
/// Call it at startup, before any other thread is spawned. Returns the reserved and remaining
/// CPUs, or `None` if nothing was reserved: not Linux, already called, or fewer than 4 CPUs would
/// remain.
pub fn reserve_critical_core() -> Option<(Vec<usize>, Vec<usize>)> {
    #[cfg(target_os = "linux")]
    {
        let allowed = current_affinity()?;
        let last = *allowed.iter().max()?;
        let siblings = thread_siblings(last);
        let reserved: Vec<usize> =
            allowed.iter().copied().filter(|cpu| *cpu == last || siblings.contains(cpu)).collect();
        let rest: Vec<usize> =
            allowed.iter().copied().filter(|cpu| !reserved.contains(cpu)).collect();
        if rest.len() < 4 || CRITICAL_CPUS.get().is_some() || !set_current_affinity(&rest) {
            return None
        }
        CRITICAL_CPUS.set(CriticalCpus { reserved: reserved.clone(), rest: rest.clone() }).ok()?;
        Some((reserved, rest))
    }
    #[cfg(not(target_os = "linux"))]
    None
}

/// Restricts the calling thread to the CPUs outside the reserved critical core, if
/// [`reserve_critical_core`] reserved one. Thread pools call it when their threads start.
pub fn restrict_to_non_critical_cpus() {
    #[cfg(target_os = "linux")]
    if let Some(cpus) = CRITICAL_CPUS.get() {
        set_current_affinity(&cpus.rest);
    }
}

/// Moves the calling thread onto the reserved critical core until the returned guard is dropped,
/// which restores the thread's previous CPUs. A no-op if no core was reserved.
///
/// Keep the section to a hot loop that spawns no threads: a thread spawned from inside it starts
/// on the reserved core, unless it comes from a pool that restricts its threads on start.
#[must_use = "the section ends when the guard is dropped"]
pub fn critical_section() -> CriticalSectionGuard {
    #[cfg(target_os = "linux")]
    if let Some(cpus) = CRITICAL_CPUS.get() {
        let previous = current_affinity();
        if previous.is_some() && set_current_affinity(&cpus.reserved) {
            return CriticalSectionGuard { previous }
        }
    }
    CriticalSectionGuard { previous: None }
}

/// Restores the thread's CPUs when a [`critical_section`] ends.
#[derive(Debug)]
pub struct CriticalSectionGuard {
    previous: Option<Vec<usize>>,
}

impl CriticalSectionGuard {
    /// Whether the thread runs on the reserved critical core.
    pub const fn is_active(&self) -> bool {
        self.previous.is_some()
    }
}

impl Drop for CriticalSectionGuard {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if let Some(previous) = self.previous.take() {
            set_current_affinity(&previous);
        }
    }
}

#[cfg(target_os = "linux")]
fn current_affinity() -> Option<Vec<usize>> {
    // SAFETY: sched_getaffinity on the calling thread with a zeroed, correctly sized cpu_set_t.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &mut set) != 0 {
            return None
        }
        Some((0..libc::CPU_SETSIZE as usize).filter(|&cpu| libc::CPU_ISSET(cpu, &set)).collect())
    }
}

#[cfg(target_os = "linux")]
fn set_current_affinity(cpus: &[usize]) -> bool {
    if cpus.is_empty() {
        return false
    }
    // SAFETY: sched_setaffinity on the calling thread with a correctly sized cpu_set_t.
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        for &cpu in cpus {
            libc::CPU_SET(cpu, &mut set);
        }
        libc::sched_setaffinity(0, std::mem::size_of::<libc::cpu_set_t>(), &set) == 0
    }
}

/// Returns the hyperthread siblings of `cpu`, including itself, from sysfs.
#[cfg(target_os = "linux")]
fn thread_siblings(cpu: usize) -> Vec<usize> {
    let path = format!("/sys/devices/system/cpu/cpu{cpu}/topology/thread_siblings_list");
    std::fs::read_to_string(path).map_or_else(|_| vec![cpu], |list| parse_cpu_list(&list))
}

/// Parses a sysfs CPU list such as `3,19` or `0-3,8`.
#[cfg(target_os = "linux")]
fn parse_cpu_list(list: &str) -> Vec<usize> {
    list.trim()
        .split(',')
        .filter(|part| !part.is_empty())
        .flat_map(|part| {
            let (start, end) = part.split_once('-').unwrap_or((part, part));
            match (start.trim().parse::<usize>(), end.trim().parse::<usize>()) {
                (Ok(start), Ok(end)) if start <= end => (start..=end).collect(),
                _ => Vec::new(),
            }
        })
        .collect()
}

#[cfg(all(test, target_os = "linux"))]
mod critical_core_tests {
    use super::*;

    #[test]
    fn parses_sysfs_cpu_lists() {
        assert_eq!(parse_cpu_list("3,19\n"), vec![3, 19]);
        assert_eq!(parse_cpu_list("0-3,8"), vec![0, 1, 2, 3, 8]);
        assert_eq!(parse_cpu_list("7"), vec![7]);
        assert!(parse_cpu_list("").is_empty());
    }

    #[test]
    fn critical_section_round_trips_affinity() {
        // Run on a fresh thread so the reservation does not leak into other tests' threads.
        std::thread::spawn(|| {
            if let Some((reserved, rest)) = reserve_critical_core() {
                assert_eq!(current_affinity().unwrap(), rest);
                {
                    let guard = critical_section();
                    assert!(guard.is_active());
                    assert_eq!(current_affinity().unwrap(), reserved);
                    let child = std::thread::spawn(|| {
                        restrict_to_non_critical_cpus();
                        current_affinity().unwrap()
                    });
                    assert_eq!(child.join().unwrap(), rest);
                }
                assert_eq!(current_affinity().unwrap(), rest);
            } else {
                // Too few CPUs to reserve a core: the section is inert.
                assert!(!critical_section().is_active());
            }
        })
        .join()
        .unwrap();
    }
}

/// Increases the current thread's priority.
///
/// Tries [`ThreadPriority::Max`] first. If that fails (e.g. missing `CAP_SYS_NICE`),
/// falls back to a moderate bump via [`ThreadPriority::Crossplatform`] (~5 nice points
/// on unix). Failures are logged at `debug` level.
pub fn increase_thread_priority() {
    let thread_name = thread::current().name().unwrap_or("unnamed").to_string();
    if let Err(err) = ThreadPriority::Max.set_for_current() {
        tracing::debug!(%thread_name, ?err, "failed to set max thread priority, trying moderate bump; grant CAP_SYS_NICE to the process to enable this");
        // Crossplatform value 62/99 ≈ nice -5 on unix.
        let fallback = ThreadPriority::Crossplatform(
            ThreadPriorityValue::try_from(62u8).expect("62 is within the valid 0..100 range"),
        );
        if let Err(err) = fallback.set_for_current() {
            tracing::debug!(%thread_name, ?err, "failed to set moderate thread priority");
        }
    }
}

/// Deprioritizes known background threads spawned by third-party libraries (`tracing-appender`,
/// `reqwest`) by scanning `/proc/<pid>/task/` for matching thread names and setting `SCHED_IDLE`
/// scheduling policy on them.
///
/// This is a hack: these threads are spawned by libraries that do not expose a way to hook into
/// thread initialization or expose the TIDs, so we have to discover them after the fact by
/// reading `/proc`.
///
/// Should be called once after tracing is initialized.
///
/// No-op on non-Linux platforms.
#[allow(clippy::missing_const_for_fn)]
pub fn deprioritize_background_threads() {
    #[cfg(target_os = "linux")]
    _deprioritize_background_threads();
}

/// Thread name prefixes to deprioritize.
///
/// Do not re-add the OTLP span exporter (`OpenTelemetry.T`) to avoid CPU spinning.
/// See <https://github.com/paradigmxyz/reth/pull/27370>.
#[cfg(target_os = "linux")]
const DEPRIORITIZE_THREAD_PREFIXES: &[&str] = &["tracing-appende", "reqwest-interna"];

#[cfg(target_os = "linux")]
fn _deprioritize_background_threads() {
    let pid = std::process::id();
    let task_dir = format!("/proc/{pid}/task");

    let entries = match std::fs::read_dir(&task_dir) {
        Ok(entries) => entries,
        Err(err) => {
            tracing::debug!(%err, "failed to read /proc task directory");
            return;
        }
    };

    for entry in entries.filter_map(Result::ok) {
        let tid_str = entry.file_name();
        let Some(tid_str) = tid_str.to_str() else { continue };
        let Ok(tid) = tid_str.parse::<i32>() else { continue };

        let comm_path = format!("{task_dir}/{tid_str}/comm");
        let comm = match std::fs::read_to_string(&comm_path) {
            Ok(c) => c,
            Err(_) => continue,
        };
        let comm = comm.trim();

        if !DEPRIORITIZE_THREAD_PREFIXES.iter().any(|prefix| comm.starts_with(prefix)) {
            continue;
        }

        // SCHED_IDLE is the lowest-priority scheduling class. The kernel will only schedule these
        // threads when no other (SCHED_OTHER/SCHED_BATCH/RT) threads need the CPU.
        // SAFETY: sched_setscheduler is safe to call with a valid TID.
        unsafe {
            let param = libc::sched_param { sched_priority: 0 };
            if libc::sched_setscheduler(tid, libc::SCHED_IDLE, std::ptr::from_ref(&param)) != 0 {
                tracing::debug!(
                    tid,
                    comm,
                    err = std::io::Error::last_os_error().to_string(),
                    "failed to set SCHED_IDLE"
                );
            }
        }

        tracing::debug!(tid, comm, "deprioritized background thread (SCHED_IDLE)");
    }
}
