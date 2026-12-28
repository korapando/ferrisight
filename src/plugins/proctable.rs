//! Minimal `/proc` process reader — the Linux fast path.
//!
//! `sysinfo`'s process refresh is the single most expensive thing ferrisight
//! does: measured at 4.6ms on a 32-thread workstation and 18.8ms on a slower
//! 36-core VM, both with ~560 processes, which is 73% of a collection tick.
//! It reads roughly four files per process (`stat`, `statm`, `status` for the
//! thread-group check, `io`), allocates owned strings for paths we discard,
//! and maintains its own map with dead-process reaping.
//!
//! This module reads what ferrisight actually displays, and no more:
//!
//! | file | when | gives |
//! |------|------|-------|
//! | `/proc/<pid>/stat` | every tick | name, ppid, state, cpu times, threads, nice, last core, start time |
//! | `/proc/<pid>/statm` | every tick | RSS |
//! | `/proc/<pid>/io` | every tick, for the rows on screen | cumulative read/write bytes |
//! | `/proc/<pid>/cmdline` | once per program | command line |
//! | `/proc/<pid>/status` | once per program | owning uid |
//!
//! Two short files per process and tick, and no path/string churn for the
//! fields nobody renders.
//!
//! **On RSS.** `stat`'s `rss` field and `statm`'s `resident` read the same
//! kernel counters, but those counters are folded lazily, so the two
//! disagree slightly even when read microseconds apart — measured across
//! 1239 processes the aggregate matched within 2.2%, while the median
//! process read ~4% lower via `stat`. htop, ps and sysinfo all report
//! `statm`, so this does too. `readdir("/proc")` lists **thread-group leaders
//! only** — threads live under `/proc/<pid>/task/` — so the `status` read
//! sysinfo performs to filter threads out isn't needed at all.
//!
//! CPU percentage is computed the way `top` reports it: the delta of
//! `utime + stime` over wall time since this table's previous refresh,
//! expressed as a percentage of **one** core (so a busy 4-thread process
//! reads ~400%). A process seen for the first time reports 0.0 until it has
//! a baseline, exactly as sysinfo does.
//!
//! macOS keeps using `sysinfo` — there is no `/proc` to read.

use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::time::Instant;

/// Reusable buffers for the hot scan loop.
///
/// A 1200-process refresh reads two `/proc` files per process; done naively
/// that is ~2400 short-lived `String`/`PathBuf` allocations per tick. One
/// scratch path and one scratch read buffer, reused across the whole scan,
/// make it two allocations total.
struct Scratch {
    path: String,
    buf: Vec<u8>,
}

impl Scratch {
    fn new() -> Self {
        Self {
            path: String::with_capacity(32),
            buf: Vec::with_capacity(2048),
        }
    }

    /// Read `/proc/<pid>/<file>` into the scratch buffer and return it as
    /// UTF-8. `None` if the process exited or the file is unreadable.
    fn read(&mut self, pid: u32, file: &str) -> Option<&str> {
        use std::fmt::Write as _;
        use std::io::Read as _;
        self.path.clear();
        self.path.push_str("/proc/");
        let _ = write!(self.path, "{pid}");
        self.path.push('/');
        self.path.push_str(file);
        let mut f = fs::File::open(&self.path).ok()?;
        self.buf.clear();
        f.read_to_end(&mut self.buf).ok()?;
        std::str::from_utf8(&self.buf).ok()
    }
}

/// Everything the process plugin needs about one process.
#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub pid: u32,
    pub ppid: u32,
    /// The kernel created this task for itself (`PF_KTHREAD`).
    ///
    /// Worth having as a real field rather than guessing from the name: the
    /// name-prefix heuristic this replaces let 59 of 406 kernel threads
    /// through on a 32-thread box, because `kdevtmpfs`, `khugepaged`,
    /// `oom_reaper` and `irq/9-acpi` are not called `kworker`.
    pub kernel_thread: bool,
    /// `comm` from `stat` — the kernel's 15-char name, matching `sysinfo`.
    pub name: String,
    /// Full command line with NULs turned into spaces; empty for kernel
    /// threads (which have no argv).
    pub cmdline: String,
    pub uid: u32,
    /// Single-character state code (`R`, `S`, `D`, `Z`, `T`, …).
    pub state: char,
    /// Resident set size in bytes.
    pub memory: u64,
    /// Virtual size in bytes.
    pub virtual_memory: u64,
    pub threads: usize,
    pub nice: i32,
    /// Last CPU the process ran on.
    pub processor: u32,
    /// Percentage of one core since the previous refresh.
    pub cpu_percent: f32,
    /// Accumulated CPU time in seconds (`utime + stime`).
    pub cpu_time: u64,
    /// Seconds since the process started.
    pub run_time: u64,
    /// Cumulative bytes read/written, from `/proc/<pid>/io` (0 when the file
    /// is unreadable — it requires ownership or privileges).
    pub io_read: u64,
    pub io_write: u64,
}

/// Per-process state carried between refreshes. PID reuse is detected via
/// the cache entry's start time, which invalidates this alongside it.
struct Prev {
    cpu_ticks: u64,
}

/// Facts that rarely change, keyed by pid; read again when the pid is reused
/// or the process becomes another program.
struct Cached {
    name: String,
    cmdline: String,
    uid: u32,
    starttime: u64,
}

/// The reader. One instance per collector; call [`refresh`](ProcTable::refresh)
/// each tick.
pub struct ProcTable {
    /// Read `/proc/<pid>/io` for **every** process during [`refresh`].
    ///
    /// It is the second of only two per-tick file reads, so it costs roughly
    /// half of this reader's time. Per-process IO rates are only rendered for
    /// the processes on screen, and the alert culprit search runs over the
    /// same top-N list, so the default is `false`: callers fill it in for the
    /// rows they display via [`ProcTable::io_for`]. Set it to `true` only
    /// when sorting the whole table by IO.
    pub io_for_all: bool,
    prev: HashMap<u32, Prev>,
    cache: HashMap<u32, Cached>,
    last_refresh: Option<Instant>,
    clk_tck: u64,
    page_size: u64,
    /// Kernel boot time (epoch seconds), for `run_time`.
    boot_time: u64,
}

impl Default for ProcTable {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcTable {
    pub fn new() -> Self {
        Self {
            io_for_all: false,
            prev: HashMap::new(),
            cache: HashMap::new(),
            last_refresh: None,
            clk_tck: clock_ticks(),
            page_size: page_size(),
            boot_time: read_boot_time(),
        }
    }

    /// Read every process. Entries that vanish between `readdir` and the
    /// read are skipped rather than reported as zeroes.
    pub fn refresh(&mut self) -> Vec<ProcInfo> {
        let now = Instant::now();
        let elapsed = self
            .last_refresh
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        self.last_refresh = Some(now);

        let Ok(entries) = fs::read_dir("/proc") else {
            return Vec::new();
        };

        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);

        let mut scratch = Scratch::new();
        let mut out = Vec::with_capacity(self.prev.len().max(64));
        let mut seen: Vec<u32> = Vec::with_capacity(out.capacity());

        for entry in entries.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue; // not a process directory
            };
            let Some(stat) = scratch.read(pid, "stat").and_then(parse_stat) else {
                continue; // exited between readdir and read, or malformed
            };

            // PID reuse invalidates everything known about the old process. An
            // `exec` keeps the pid, the start time and the CPU time, but not
            // the name and the arguments; `comm`, read every tick, shows it.
            if let Some(c) = self.cache.get(&pid) {
                let reused = c.starttime != stat.starttime;
                if reused {
                    self.prev.remove(&pid);
                }
                if reused || c.name != stat.comm {
                    self.cache.remove(&pid);
                }
            }

            let cached = match self.cache.get(&pid) {
                Some(c) => c,
                None => {
                    let cmdline = read_cmdline(pid);
                    let uid = read_uid(pid);
                    self.cache.insert(
                        pid,
                        Cached {
                            name: stat.comm.clone(),
                            cmdline,
                            uid,
                            starttime: stat.starttime,
                        },
                    );
                    self.cache.get(&pid).expect("just inserted")
                }
            };

            // CPU% against this table's own previous sample, so it is
            // independent of any other refresh cadence in the process.
            let cpu_ticks = stat.utime + stat.stime;
            let cpu_percent = match self.prev.get(&pid) {
                Some(p) if elapsed > 0.0 && cpu_ticks >= p.cpu_ticks => {
                    let delta = (cpu_ticks - p.cpu_ticks) as f64;
                    ((delta / self.clk_tck as f64) / elapsed * 100.0) as f32
                }
                _ => 0.0,
            };

            let (io_read, io_write) = if self.io_for_all {
                read_io(pid)
            } else {
                (0, 0)
            };

            out.push(ProcInfo {
                pid,
                kernel_thread: stat.kernel_thread,
                ppid: stat.ppid,
                name: cached.name.clone(),
                cmdline: cached.cmdline.clone(),
                uid: cached.uid,
                state: stat.state,
                // RSS from `statm`, not `stat`'s rss field: the two disagree
                // for roughly two-thirds of live processes (the man page calls
                // the `stat` value inaccurate), and htop, psutil/glances and
                // sysinfo all report the `statm` number. One extra one-line
                // read per process buys numbers that match every other tool.
                memory: if stat.vsize == 0 {
                    // No address space at all: a kernel thread. Its RSS is 0
                    // by definition, and skipping the read here is ~28% of the
                    // scan on a box with 340 of them.
                    0
                } else {
                    scratch
                        .read(pid, "statm")
                        .and_then(parse_statm_resident)
                        .map(|pages| pages.saturating_mul(self.page_size))
                        .unwrap_or_else(|| stat.rss_pages.saturating_mul(self.page_size))
                },
                virtual_memory: stat.vsize,
                threads: stat.threads,
                nice: stat.nice,
                processor: stat.processor,
                cpu_percent,
                cpu_time: cpu_ticks / self.clk_tck,
                run_time: now_epoch.saturating_sub(self.boot_time + stat.starttime / self.clk_tck),
                io_read,
                io_write,
            });

            seen.push(pid);
            self.prev.insert(pid, Prev { cpu_ticks });
        }

        // Drop state for processes that are gone, so the maps can't grow
        // without bound on a host churning short-lived processes.
        let live: std::collections::HashSet<u32> = seen.iter().copied().collect();
        self.prev.retain(|pid, _| live.contains(pid));
        self.cache.retain(|pid, _| live.contains(pid));

        out
    }
}

/// The subset of `/proc/<pid>/stat` fields we use.
struct Stat {
    comm: String,
    state: char,
    kernel_thread: bool,
    ppid: u32,
    utime: u64,
    stime: u64,
    nice: i32,
    threads: usize,
    starttime: u64,
    vsize: u64,
    rss_pages: u64,
    processor: u32,
}

/// Parse `/proc/<pid>/stat`.
///
/// `comm` is parenthesized and may itself contain spaces and parentheses
/// (`(Web Content)`, `((sd-pam))`), so the split is anchored on the **last**
/// `)`, not the first. Field indices below are zero-based *after* that point,
/// i.e. `state` is index 0 (field 3 in proc(5) numbering).
/// `PF_KTHREAD` from the kernel's `include/linux/sched.h` — set on every task
/// the kernel created for itself, and on nothing else.
const PF_KTHREAD: u64 = 0x0020_0000;

fn parse_stat(raw: &str) -> Option<Stat> {
    let open = raw.find('(')?;
    let close = raw.rfind(')')?;
    let comm = raw.get(open + 1..close)?.to_string();
    let rest: Vec<&str> = raw.get(close + 2..)?.split_whitespace().collect();
    let num = |i: usize| -> u64 { rest.get(i).and_then(|v| v.parse().ok()).unwrap_or(0) };
    Some(Stat {
        comm,
        state: rest.first().and_then(|s| s.chars().next()).unwrap_or('?'),
        // Field 9 of `stat`. `PF_KTHREAD` is how the kernel itself marks a
        // kernel thread, so this is an answer rather than a guess.
        kernel_thread: num(6) & PF_KTHREAD != 0,
        ppid: num(1) as u32,
        utime: num(11),
        stime: num(12),
        nice: rest.get(16).and_then(|v| v.parse().ok()).unwrap_or(0),
        threads: num(17) as usize,
        starttime: num(19),
        vsize: num(20),
        rss_pages: num(21),
        processor: num(36) as u32,
    })
}

/// The process's **real** UID, from the `Uid:` line of `/proc/<pid>/status`.
///
/// Not the owner of the `/proc/<pid>` directory: the kernel hands that
/// directory to `root:root` for any process it considers non-dumpable (a
/// setuid binary, or one that called `prctl(PR_SET_DUMPABLE, 0)`), so reading
/// ownership reports `root` for processes that belong to somebody else. CI
/// caught this — a `runner`-owned process on the GitHub runner came back as
/// `root`. `ps`, `htop` and `sysinfo` all read `status`.
fn read_uid(pid: u32) -> u32 {
    if let Ok(text) = fs::read_to_string(format!("/proc/{pid}/status"))
        && let Some(line) = text.lines().find(|l| l.starts_with("Uid:"))
        && let Some(real) = line.split_whitespace().nth(1)
        && let Ok(uid) = real.parse()
    {
        return uid;
    }
    // Unreadable status (the process exited): directory ownership is right
    // for every dumpable process, which is nearly all of them.
    fs::metadata(format!("/proc/{pid}"))
        .map(|m| m.uid())
        .unwrap_or(0)
}

/// `/proc/<pid>/cmdline` is NUL-separated; kernel threads have none.
/// Resident pages — the second field of `/proc/<pid>/statm`.
fn parse_statm_resident(text: &str) -> Option<u64> {
    text.split_whitespace().nth(1)?.parse().ok()
}

fn read_cmdline(pid: u32) -> String {
    match fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(bytes) if !bytes.is_empty() => {
            let args: Vec<String> = String::from_utf8_lossy(&bytes)
                .trim_end_matches('\0')
                .split('\0')
                .map(String::from)
                .collect();
            crate::redact::join_args(&args)
        }
        _ => String::new(),
    }
}

impl ProcTable {
    /// Exact resident set size for one process, from `/proc/<pid>/statm` —
    /// the field htop, ps and sysinfo report. Used for displayed rows so
    /// on-screen numbers match the rest of the ecosystem; see the module
    /// docs for why the bulk path uses `stat` instead.
    pub fn rss_for(pid: u32) -> Option<u64> {
        let text = fs::read_to_string(format!("/proc/{pid}/statm")).ok()?;
        Some(parse_statm_resident(&text)?.saturating_mul(page_size()))
    }

    /// Cumulative `(read_bytes, write_bytes)` for one process — used to fill
    /// in IO for the displayed rows when [`io_for_all`](ProcTable::io_for_all)
    /// is off.
    pub fn io_for(pid: u32) -> (u64, u64) {
        read_io(pid)
    }
}

/// Cumulative `read_bytes` / `write_bytes` (actual block-layer IO, matching
/// what sysinfo reports). Unreadable for other users' processes without
/// privileges, which yields zeroes rather than an error.
fn read_io(pid: u32) -> (u64, u64) {
    let Ok(text) = fs::read_to_string(format!("/proc/{pid}/io")) else {
        return (0, 0);
    };
    let mut read = 0;
    let mut write = 0;
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("read_bytes:") {
            read = v.trim().parse().unwrap_or(0);
        } else if let Some(v) = line.strip_prefix("write_bytes:") {
            write = v.trim().parse().unwrap_or(0);
        }
    }
    (read, write)
}

/// Boot time in epoch seconds, from `/proc/stat`'s `btime` line.
fn read_boot_time() -> u64 {
    fs::read_to_string("/proc/stat")
        .ok()
        .and_then(|s| {
            s.lines()
                .find_map(|l| l.strip_prefix("btime ")?.trim().parse::<u64>().ok())
        })
        .unwrap_or(0)
}

#[allow(unsafe_code)]
fn clock_ticks() -> u64 {
    // SAFETY: sysconf with a valid name; returns -1 on failure, handled below.
    let v = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    if v > 0 { v as u64 } else { 100 }
}

#[allow(unsafe_code)]
fn page_size() -> u64 {
    // SAFETY: as above.
    let v = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if v > 0 { v as u64 } else { 4096 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `exec` keeps the pid and the start time; the name and the arguments
    /// used to stay those of the program before it.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_that_becomes_another_program_is_read_again() {
        use std::io::{Read, Write};
        // `sh` says hello, waits for a line, then turns into `sleep`.
        let mut child = std::process::Command::new("sh")
            .args(["-c", "echo; read x; exec sleep 30"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("sh");
        let mut byte = [0u8];
        child
            .stdout
            .as_mut()
            .unwrap()
            .read_exact(&mut byte)
            .unwrap();

        let pid = child.id();
        let mut table = ProcTable::new();
        let mut name = || {
            let rows = table.refresh();
            let row = rows.into_iter().find(|p| p.pid == pid);
            row.map(|p| (p.name, p.cmdline)).unwrap_or_default()
        };
        let before = name();
        child.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
        let start = std::time::Instant::now();
        let mut after = name();
        while after == before && start.elapsed().as_secs() < 5 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            after = name();
        }
        let _ = child.kill();
        let _ = child.wait();
        assert!(before.0 != "sleep", "still the shell at first: {before:?}");
        assert_eq!(after, ("sleep".to_string(), "sleep 30".to_string()));
    }

    #[test]
    fn parse_stat_handles_spaces_and_parens_in_comm() {
        // `comm` can contain spaces and parentheses — anchoring on the first
        // ')' (or splitting on whitespace) misreads every field after it.
        // proc(5) field numbers are 1-based and include pid+comm, so field N
        // lands at index N-3 here: state=3→0, utime=14→11, processor=39→36.
        let raw = "1234 ((sd-pam) with space) S 1 1234 1234 0 -1 4194560 100 0 0 0 \
                   111 222 0 0 20 5 12 0 98765 4096000 1500 18446744073709551615 \
                   1 1 1 1 1 1 1 1 1 1 1 1 1 7 0 0 0 0 0 0";
        let s = parse_stat(raw).expect("parse");
        assert_eq!(s.comm, "(sd-pam) with space");
        assert_eq!(s.state, 'S');
        assert_eq!(s.ppid, 1);
        assert_eq!(s.utime, 111);
        assert_eq!(s.stime, 222);
        assert_eq!(s.nice, 5);
        assert_eq!(s.threads, 12);
        assert_eq!(s.starttime, 98765);
        assert_eq!(s.vsize, 4_096_000);
        assert_eq!(s.rss_pages, 1500);
        assert_eq!(s.processor, 7);
    }

    #[test]
    fn parse_stat_rejects_garbage() {
        assert!(parse_stat("").is_none());
        assert!(parse_stat("no parens here").is_none());
    }

    #[test]
    fn refresh_finds_this_process_with_sane_values() {
        let mut table = ProcTable::new();
        let all = table.refresh();
        assert!(!all.is_empty(), "must see some processes");

        let me = std::process::id();
        let mine = all.iter().find(|p| p.pid == me).expect("must see self");
        assert_eq!(mine.ppid, std::os::unix::process::parent_id());
        assert!(mine.memory > 0, "RSS should be non-zero");
        assert!(mine.virtual_memory >= mine.memory);
        assert!(mine.threads >= 1);
        assert!(
            mine.run_time < 60 * 60 * 24 * 365,
            "run_time {} looks wrong",
            mine.run_time
        );
        // First sight has no baseline, exactly like sysinfo.
        assert_eq!(mine.cpu_percent, 0.0);
    }

    #[test]
    fn cpu_percent_appears_after_a_baseline_and_tracks_work() {
        let mut table = ProcTable::new();
        table.refresh();
        let spin = Instant::now();
        while spin.elapsed() < std::time::Duration::from_millis(250) {
            std::hint::black_box((0..10_000).map(|x| x ^ 7).sum::<u64>());
        }
        let all = table.refresh();
        let me = std::process::id();
        let mine = all.iter().find(|p| p.pid == me).expect("self");
        assert!(
            mine.cpu_percent > 10.0,
            "a busy process should report real CPU, got {}",
            mine.cpu_percent
        );
        assert!(
            mine.cpu_percent < 100.0 * 64.0,
            "percentage should be per-core-relative, got {}",
            mine.cpu_percent
        );
    }

    /// The reader must agree with `sysinfo` — that equivalence is the whole
    /// justification for replacing it on this platform.
    #[test]
    fn agrees_with_sysinfo_for_this_process() {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate};

        let mut table = ProcTable::new();
        let ours = table.refresh();

        let mut sys = sysinfo::System::new();
        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cpu()
                .with_memory(),
        );

        let me = sysinfo::Pid::from_u32(std::process::id());
        let theirs = sys.processes().get(&me).expect("sysinfo sees self");
        let mine = ours
            .iter()
            .find(|p| p.pid == std::process::id())
            .expect("we see self");

        assert_eq!(mine.ppid, theirs.parent().map(|p| p.as_u32()).unwrap_or(0));
        assert_eq!(mine.name, theirs.name().to_string_lossy());

        // RSS is compared across MANY processes rather than this one: the
        // test binary runs the whole suite in parallel, so its own footprint
        // moves by tens of megabytes between the two enumerations. A
        // systematic error (wrong page size, wrong field) shows up as most
        // processes disagreeing; sampling churn shows up as a handful.
        let mut compared = 0;
        let mut agreed = 0;
        for p in &ours {
            if p.pid == std::process::id() {
                continue; // the churning test binary itself
            }
            let Some(t) = sys.processes().get(&sysinfo::Pid::from_u32(p.pid)) else {
                continue;
            };
            assert_eq!(
                p.ppid,
                t.parent().map(|x| x.as_u32()).unwrap_or(0),
                "ppid disagreement for pid {}",
                p.pid
            );
            let (a, b) = (p.memory as f64, t.memory() as f64);
            if b > 0.0 {
                compared += 1;
                if (a - b).abs() / b < 0.20 {
                    agreed += 1;
                }
            }
        }
        assert!(
            compared > 20,
            "expected a meaningful sample, got {compared}"
        );
        // Tolerant per-process (the kernel folds RSS counters lazily) …
        assert!(
            agreed * 100 / compared >= 85,
            "RSS agreed for only {agreed}/{compared} processes within 20%"
        );
        // … but the AGGREGATE must be tight: a wrong field or page size shows
        // up here as a large multiple, which per-process tolerance can hide.
        let (ours_total, theirs_total) = ours
            .iter()
            .filter(|p| p.pid != std::process::id())
            .filter_map(|p| {
                sys.processes()
                    .get(&sysinfo::Pid::from_u32(p.pid))
                    .map(|t| (p.memory as f64, t.memory() as f64))
            })
            .fold((0.0, 0.0), |acc, (a, b)| (acc.0 + a, acc.1 + b));
        let ratio = ours_total / theirs_total.max(1.0);
        assert!(
            (0.9..=1.1).contains(&ratio),
            "aggregate RSS ratio {ratio:.3}: ours {ours_total}, sysinfo {theirs_total}"
        );

        // And the exact per-process value must match what htop/ps report.
        let stable = ours
            .iter()
            .find(|p| p.pid != std::process::id())
            .expect("some other process");
        if let (Some(exact), Some(t)) = (
            ProcTable::rss_for(stable.pid),
            sys.processes().get(&sysinfo::Pid::from_u32(stable.pid)),
        ) {
            let (a, b) = (exact as f64, t.memory() as f64);
            assert!(
                (a - b).abs() / b.max(1.0) < 0.05,
                "rss_for disagreed with sysinfo for pid {}: {a} vs {b}",
                stable.pid
            );
        }

        // And the process SET should broadly agree (a few processes always
        // start or exit between the two enumerations).
        let ours_pids: std::collections::HashSet<u32> = ours.iter().map(|p| p.pid).collect();
        let theirs_pids: std::collections::HashSet<u32> =
            sys.processes().keys().map(|p| p.as_u32()).collect();
        let overlap = ours_pids.intersection(&theirs_pids).count();
        let smaller = ours_pids.len().min(theirs_pids.len()).max(1);
        assert!(
            overlap * 100 / smaller >= 90,
            "process sets should agree: ours {}, sysinfo {}, overlap {overlap}",
            ours_pids.len(),
            theirs_pids.len()
        );
    }
}
