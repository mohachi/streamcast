//! Per-event CPU/memory usage summaries in the log.
//!
//! A background sampler records this process's cumulative CPU time
//! and resident memory once per second. Events (app run, publishing
//! a stream, watching a stream) hold a [`ResourceEvent`] guard;
//! when the guard drops it logs one line with:
//!
//! - CPU % (100% = one fully busy core) min/max/avg over the event,
//!   with the wall-clock time each extreme was observed;
//! - memory (MB) min/max/avg likewise;
//! - duration and sample count.
//!
//! CPU avg is computed from the exact boundary counters
//! (Δcpu/Δwall); min/max come from the 1s interval samples inside
//! the window (plus the partial first/last intervals). Readers are
//! best-effort: platforms without a source report `n/a`.
//!
//! Retention is the trailing ~25h of samples (90k × 1s), far beyond
//! any realistic event; older samples age out silently.

use std::collections::VecDeque;
use std::sync::{Mutex, Once, OnceLock};
use std::time::{Duration, Instant, SystemTime};

/// One usage observation. `mono` is relative to a process-wide
/// base instant; `wall` is for display/occurrence timestamps.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Sample {
    mono: Duration,
    wall: SystemTime,
    /// Cumulative process CPU time (user+kernel), seconds.
    cpu_secs: Option<f64>,
    /// Resident memory (RSS / working set), bytes.
    mem_bytes: Option<u64>,
}

static BASE: OnceLock<Instant> = OnceLock::new();
static SAMPLES: Mutex<VecDeque<Sample>> = Mutex::new(VecDeque::new());
static SAMPLER_STARTED: Once = Once::new();

const MAX_SAMPLES: usize = 90_000;
const SAMPLE_INTERVAL: Duration = Duration::from_secs(1);

fn base() -> Instant {
    *BASE.get_or_init(Instant::now)
}

/// Instantaneous process counters: (cumulative CPU seconds,
/// resident bytes). For periodic snapshots between event summaries.
pub fn current_counters() -> (Option<f64>, Option<u64>) {
    read_counters()
}

fn raw_sample() -> Sample {
    let (cpu_secs, mem_bytes) = read_counters();
    Sample {
        mono: base().elapsed(),
        wall: SystemTime::now(),
        cpu_secs,
        mem_bytes,
    }
}

fn push_sample(sample: Sample) {
    let mut samples = SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
    samples.push_back(sample);
    while samples.len() > MAX_SAMPLES {
        samples.pop_front();
    }
}

/// Start the 1 Hz sampler thread (idempotent; also called lazily
/// by [`ResourceEvent::new`]).
pub fn ensure_sampler() {
    SAMPLER_STARTED.call_once(|| {
        push_sample(raw_sample());
        let _ = std::thread::Builder::new()
            .name("resource-sampler".into())
            .spawn(|| loop {
                std::thread::sleep(SAMPLE_INTERVAL);
                push_sample(raw_sample());
            });
    });
}

fn samples_between(start: Duration, end: Duration) -> Vec<Sample> {
    let samples = SAMPLES.lock().unwrap_or_else(|e| e.into_inner());
    samples
        .iter()
        .filter(|s| s.mono > start && s.mono < end)
        .copied()
        .collect()
}

/// RAII event guard: emits the usage summary on drop, including
/// on early returns and unwinding. Overlapping events (e.g.
/// streaming while watching) each summarize their own window over
/// the shared sample stream.
pub struct ResourceEvent {
    name: String,
    start: Sample,
}

impl ResourceEvent {
    pub fn new(name: impl Into<String>) -> Self {
        ensure_sampler();
        Self {
            name: name.into(),
            start: raw_sample(),
        }
    }
}

impl Drop for ResourceEvent {
    fn drop(&mut self) {
        let end = raw_sample();
        let mut points = Vec::with_capacity(2);
        points.push(self.start);
        points.extend(samples_between(self.start.mono, end.mono));
        points.push(end);
        let cores = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0);
        tracing::info!(
            target: "streamcast::resource_log",
            "usage [{}] cores={} {}",
            self.name,
            cores,
            summarize(&points)
        );
    }
}

/// Min/max/avg over a sorted sample window. CPU extremes are
/// attributed to the timestamp of the interval's end sample (when
/// the value was observed); memory extremes to the sample itself.
fn summarize(samples: &[Sample]) -> String {
    let duration = match (samples.first(), samples.last()) {
        (Some(a), Some(b)) => b.mono.saturating_sub(a.mono),
        _ => Duration::ZERO,
    };

    // CPU: per-interval percentages between consecutive samples.
    let mut cpu_min: Option<(f64, SystemTime)> = None;
    let mut cpu_max: Option<(f64, SystemTime)> = None;
    let (mut cpu_total, mut cpu_span) = (0.0f64, 0.0f64);
    for w in samples.windows(2) {
        let (a, b) = (&w[0], &w[1]);
        let (Some(ca), Some(cb)) = (a.cpu_secs, b.cpu_secs) else {
            continue;
        };
        let dt = b.mono.saturating_sub(a.mono).as_secs_f64();
        let dc = cb - ca;
        if dt <= 0.0 || dc < 0.0 {
            continue;
        }
        let pct = dc / dt * 100.0;
        cpu_total += dc;
        cpu_span += dt;
        if cpu_min.is_none_or(|(v, _)| pct < v) {
            cpu_min = Some((pct, b.wall));
        }
        if cpu_max.is_none_or(|(v, _)| pct > v) {
            cpu_max = Some((pct, b.wall));
        }
    }
    let cpu_avg = (cpu_span > 0.0).then_some(cpu_total / cpu_span * 100.0);

    // Memory: per-sample values.
    let mut mem_min: Option<(u64, SystemTime)> = None;
    let mut mem_max: Option<(u64, SystemTime)> = None;
    let (mut mem_sum, mut mem_count) = (0u128, 0u64);
    for s in samples {
        let Some(m) = s.mem_bytes else { continue };
        mem_sum += u128::from(m);
        mem_count += 1;
        if mem_min.is_none_or(|(v, _)| m < v) {
            mem_min = Some((m, s.wall));
        }
        if mem_max.is_none_or(|(v, _)| m > v) {
            mem_max = Some((m, s.wall));
        }
    }
    // Not `then_some`: eager evaluation would divide by zero.
    let mem_avg = (mem_count > 0).then(|| (mem_sum / u128::from(mem_count)) as u64);

    let cpu = match (cpu_min, cpu_max, cpu_avg) {
        (Some((mn, mnt)), Some((mx, mxt)), Some(avg)) => format!(
            "cpu% min={mn:.1}@{} max={mx:.1}@{} avg={avg:.1}",
            format_utc(mnt),
            format_utc(mxt)
        ),
        _ => "cpu% n/a".to_string(),
    };
    let mem = match (mem_min, mem_max, mem_avg) {
        (Some((mn, mnt)), Some((mx, mxt)), Some(avg)) => format!(
            "memMB min={:.1}@{} max={:.1}@{} avg={:.1}",
            mb(mn),
            format_utc(mnt),
            mb(mx),
            format_utc(mxt),
            mb(avg)
        ),
        _ => "memMB n/a".to_string(),
    };

    format!(
        "dur={} samples={} {} | {}",
        format_duration(duration),
        samples.len(),
        cpu,
        mem
    )
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_000_000.0
}

fn format_duration(d: Duration) -> String {
    let secs = d.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.2}s")
    } else {
        format!("{}s", secs.round() as u64)
    }
}

/// RFC 3339 UTC (`YYYY-MM-DDTHH:MM:SSZ`) from a SystemTime, without
/// a date library. Handles the realistic post-1970 range.
fn format_utc(t: SystemTime) -> String {
    let secs = t
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let (hh, mm, ss) = (day_secs / 3600, (day_secs % 3600) / 60, day_secs % 60);
    // Civil-from-days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let dd = doy - (153 * mp + 2) / 5 + 1;
    let mo = if mp < 10 { mp + 3 } else { mp - 9 };
    let yr = if mo <= 2 { y + 1 } else { y };
    format!("{yr:04}-{mo:02}-{dd:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

/// Cumulative CPU time (user+kernel, seconds) of the *calling
/// thread*. Used by the pipeline thread to attribute its own CPU
/// separately from x264 worker threads and other subsystems.
#[cfg(target_os = "linux")]
pub fn thread_cpu_secs() -> Option<f64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime with a valid id and out-pointer.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    (rc == 0).then_some(ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9)
}

#[cfg(target_os = "windows")]
pub fn thread_cpu_secs() -> Option<f64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::{GetCurrentThread, GetThreadTimes};
    // SAFETY: pseudo-handle from GetCurrentThread; out-params point
    // at initialized locals.
    unsafe {
        let (mut c, mut e, mut k, mut u) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        (GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) != 0).then_some(
            (((k.dwHighDateTime as u64) << 32) | k.dwLowDateTime as u64) as f64 / 1e7
                + (((u.dwHighDateTime as u64) << 32) | u.dwLowDateTime as u64) as f64 / 1e7,
        )
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub fn thread_cpu_secs() -> Option<f64> {
    None
}

// ---------------------------------------------------------------------------
// Platform counters (best-effort; None = report n/a)
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
fn read_counters() -> (Option<f64>, Option<u64>) {
    (linux_cpu_secs(), linux_mem_bytes())
}

#[cfg(target_os = "linux")]
fn linux_cpu_secs() -> Option<f64> {
    // SAFETY: sysconf with a valid constant; no preconditions.
    let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    let hz = if hz > 0 { hz as f64 } else { 100.0 };
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    // Fields after the parenthesised comm: field3 (state) is index
    // 0, so utime (field14) is 11 and stime (field15) is 12.
    let after_comm = stat.rsplit_once(')')?.1;
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let utime: f64 = fields.get(11)?.parse().ok()?;
    let stime: f64 = fields.get(12)?.parse().ok()?;
    Some((utime + stime) / hz)
}

#[cfg(target_os = "linux")]
fn linux_mem_bytes() -> Option<u64> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            let kb: u64 = rest.split_whitespace().next()?.parse().ok()?;
            return Some(kb * 1024);
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn read_counters() -> (Option<f64>, Option<u64>) {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let filetime_secs = |ft: FILETIME| -> f64 {
        (((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64) as f64 / 10_000_000.0
    };

    // SAFETY: pseudo-handle from GetCurrentProcess; all out-params
    // point at initialized locals; cb matches the struct size.
    unsafe {
        let proc = GetCurrentProcess();
        let (mut boot, mut exit, mut kernel, mut user) = (
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
            FILETIME::default(),
        );
        let cpu = (GetProcessTimes(proc, &mut boot, &mut exit, &mut kernel, &mut user) != 0)
            .then_some(filetime_secs(kernel) + filetime_secs(user));

        let mut counters = PROCESS_MEMORY_COUNTERS {
            cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
            ..Default::default()
        };
        let mem = (GetProcessMemoryInfo(proc, &mut counters, counters.cb) != 0)
            .then_some(counters.WorkingSetSize as u64);
        (cpu, mem)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn read_counters() -> (Option<f64>, Option<u64>) {
    (None, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(secs: u64, cpu: Option<f64>, mem_mb: Option<u64>) -> Sample {
        Sample {
            mono: Duration::from_secs(secs),
            wall: SystemTime::UNIX_EPOCH + Duration::from_secs(secs),
            cpu_secs: cpu,
            mem_bytes: mem_mb.map(|m| m * 1_000_000),
        }
    }

    #[test]
    fn summarize_min_max_avg_cpu_and_mem() {
        // CPU intervals: 0.5s/1s = 50%, then 2.0s/1s = 200%.
        // Memory: 100, 300, 200 MB.
        let out = summarize(&[
            sample(0, Some(0.0), Some(100)),
            sample(1, Some(0.5), Some(300)),
            sample(2, Some(2.5), Some(200)),
        ]);
        assert!(out.contains("dur=2.00s"), "{out}");
        assert!(out.contains("samples=3"), "{out}");
        assert!(
            out.contains(
                "cpu% min=50.0@1970-01-01T00:00:01Z max=200.0@1970-01-01T00:00:02Z avg=125.0"
            ),
            "{out}"
        );
        assert!(
            out.contains(
                "memMB min=100.0@1970-01-01T00:00:00Z max=300.0@1970-01-01T00:00:01Z avg=200.0"
            ),
            "{out}"
        );
    }

    #[test]
    fn summarize_missing_counters_is_na() {
        let out = summarize(&[sample(0, None, None), sample(5, None, None)]);
        assert!(out.contains("cpu% n/a"), "{out}");
        assert!(out.contains("memMB n/a"), "{out}");
        assert!(summarize(&[]).contains("cpu% n/a"));
    }

    #[test]
    fn utc_formatter_known_instants() {
        assert_eq!(format_utc(SystemTime::UNIX_EPOCH), "1970-01-01T00:00:00Z");
        assert_eq!(
            format_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20Z"
        );
        // Leap day.
        assert_eq!(
            format_utc(SystemTime::UNIX_EPOCH + Duration::from_secs(1_709_164_800)),
            "2024-02-29T00:00:00Z"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_counters_are_live() {
        let (cpu, mem) = read_counters();
        assert!(cpu.is_some_and(|c| c >= 0.0), "cpu={cpu:?}");
        assert!(mem.is_some_and(|m| m > 0), "mem={mem:?}");
    }
}
