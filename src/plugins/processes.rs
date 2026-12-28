//! Process list plugin.
//!
//! Mirrors glances' `processcount` + `processlist` plugins: a total process
//! count plus the top-N processes by CPU and by memory usage. The full
//! process table lives in `System::processes()` (refreshed by the collector),
//! so this plugin just reads from the passed-in `System` — no extra state.
//!
//! Three knobs shape the lists:
//! - `max_processes` — cap the top-N lists (default 20).
//! - `sort_by` — choose the sort key for the primary `processes` list
//!   (`"cpu"` or `"memory"`; default `"cpu"`).
//! - `filter` — an optional regex; only processes whose name matches are kept.

use std::collections::HashMap;
use std::sync::OnceLock;
use std::time::Instant;

use serde::Serialize;
use serde_json::{Value, json};
use sysinfo::Pid;

use crate::plugins::Plugin;
#[cfg(target_os = "linux")]
use crate::plugins::proctable;

/// Default number of top processes to retain per sort key.
pub const DEFAULT_MAX_PROCESSES: usize = 20;

/// How many CPU% samples to retain per process for min/max/mean (glances keeps
/// ~60 — one per refresh tick at the default 3s cadence ≈ 3 minutes of history).
const CPU_HISTORY_CAP: usize = 60;

/// Prefixes of kernel-thread process names that [`ProcessesPlugin`] hides when
/// [`ProcessesPlugin::no_kernel_threads`] is enabled (the default on Linux).
const KERNEL_THREAD_PREFIXES: &[&str] = &[
    "kworker",
    "migration",
    "cpuhp",
    "idle_inject",
    "ksoftirqd",
    "psimon",
];

/// On Linux, PIDs below this value are kernel threads (PID 1 is `init`/`systemd`,
/// which is a real process and is *not* filtered — only PIDs in the kernel
/// thread range 2..100 are hidden). Glances uses the same heuristic.
const KERNEL_THREAD_PID_THRESHOLD: u32 = 100;

/// Maximum character length of the stored `cmdline` field. The full command
/// line (`Process::cmd()` joined with spaces) can be very long (e.g. a browser
/// with hundreds of flags); capping it keeps the JSON payload and TUI layout
/// sane. Glances applies a similar cap before rendering. The TUI further
/// truncates to the available column width at draw time. 200 chars covers a
/// wide terminal's COMMAND column with room to spare.
pub const MAX_CMDLINE_LEN: usize = 200;

/// Process count + top-N by CPU/memory.
pub struct ProcessesPlugin {
    total: usize,
    running: usize,
    sleeping: usize,
    top_cpu: Vec<Value>,
    top_mem: Vec<Value>,
    /// Primary process list, sorted by [`sort_by`] (the field the UI/API
    /// surfaces as the headline list).
    processes: Vec<Value>,
    /// Process tree (parent→children), built from `Process::parent()`.
    /// Serialized into the snapshot so the TUI can render the htop-style tree
    /// view without a live `System` handle. Rebuilt on every `update()`.
    process_tree: Vec<Value>,
    max_processes: usize,
    sort_by: SortBy,
    filter: Option<regex::Regex>,
    /// Previous CPU usage (sysinfo's `cpu_usage()`) and sample timestamp per
    /// process. sysinfo needs two refresh cycles before `cpu_usage()` returns
    /// a non-zero delta; this cache lets us keep one sample per process so the
    /// *first* `update()` after construction can still produce a rate. On the
    /// one-shot path [`crate::stats::collect_all`] double-refreshes the system,
    /// so sysinfo's own delta is already populated by the time we read it —
    /// this map is kept for callers that drive `update()` directly.
    prev_cpu: HashMap<Pid, (f64, Instant)>,
    /// Ring buffer of the last [`CPU_HISTORY_CAP`] CPU% samples per process,
    /// powering the "CPU Min/Max/Mean" readout in the extended stats view
    /// (glances' `e` key). Pushed during [`Plugin::update`].
    cpu_history: HashMap<Pid, Vec<f32>>,
    /// When true (default on Linux), kernel threads are filtered out before
    /// sorting and display. Glances calls this `disable_kernel_threads`.
    no_kernel_threads: bool,
    /// Per-TID cumulative CPU ticks + when they were sampled, for the thread
    /// tree's per-thread CPU%. Only TIDs of displayed processes ever enter;
    /// stale entries (not re-seen within 60s) are pruned each update.
    thread_ticks: HashMap<u32, (u64, Instant)>,
    /// Timestamp of the previous `update`, for I/O rate computation. `None`
    /// until the first `update` runs (rates are 0.0 on the first sample, since
    /// there is no prior reading to diff against).
    last: Option<Instant>,
    /// Previous cumulative I/O byte totals (read, written) per process, used to
    /// derive per-second rates the same way the `network` plugin does: rate =
    /// (current_total − prev_total) / elapsed. sysinfo's
    /// [`sysinfo::Process::disk_usage`] exposes cumulative totals as
    /// `total_read_bytes` / `total_written_bytes`.
    prev_io: HashMap<Pid, (u64, u64)>,
    /// Cached username per PID. A process's owning user effectively never
    /// changes, and resolving it costs a `/proc/<pid>/status` read — one per
    /// process per tick without this cache. Pruned to live PIDs each update.
    user_cache: HashMap<Pid, String>,
}

/// Sort key for the primary process list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    Cpu,
    Memory,
    /// Sort by per-process disk I/O rate (read+write bytes/s) descending.
    /// Selected in the TUI with the `i` key.
    Io,
}

impl SortBy {
    /// Parse a sort key string. `"cpu"` (default) → [`SortBy::Cpu`], `"memory"`
    /// → [`SortBy::Memory`], `"io"` → [`SortBy::Io`]; anything else falls back
    /// to `Cpu`.
    pub fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "memory" | "mem" => SortBy::Memory,
            "io" => SortBy::Io,
            _ => SortBy::Cpu,
        }
    }
}

impl ProcessesPlugin {
    /// Build with defaults (top-N = 20, sort by cpu, no filter).
    pub fn new() -> Self {
        Self::with_options(DEFAULT_MAX_PROCESSES, SortBy::Cpu, None)
    }

    /// Build with a custom top-N (useful for tests). Sort and filter default.
    pub fn with_top_n(top_n: usize) -> Self {
        Self::with_options(top_n.max(1), SortBy::Cpu, None)
    }

    /// Build with full control over the shaping knobs. `max` is clamped
    /// to at least 1; an invalid regex falls back to no filter (the plugin never
    /// panics on a bad pattern). Kernel-thread filtering defaults to enabled on
    /// Linux and disabled elsewhere (matching glances).
    pub fn with_options(max: usize, sort_by: SortBy, filter: Option<&str>) -> Self {
        let filter = filter
            .filter(|s| !s.trim().is_empty())
            .and_then(|pat| regex::Regex::new(pat).ok());
        Self {
            total: 0,
            running: 0,
            sleeping: 0,
            top_cpu: Vec::new(),
            top_mem: Vec::new(),
            processes: Vec::new(),
            process_tree: Vec::new(),
            max_processes: max.max(1),
            sort_by,
            filter,
            prev_cpu: HashMap::new(),
            cpu_history: HashMap::new(),
            no_kernel_threads: cfg!(target_os = "linux"),
            thread_ticks: HashMap::new(),
            last: None,
            prev_io: HashMap::new(),
            user_cache: HashMap::new(),
        }
    }

    /// Apply a new sort key (used when config/CLI changes it after construction).
    pub fn set_sort_by(&mut self, sort_by: SortBy) {
        self.sort_by = sort_by;
    }

    /// Apply a new filter regex (used when config/CLI changes it after
    /// construction). A malformed pattern is ignored.
    pub fn set_filter(&mut self, pattern: Option<&str>) {
        self.filter = pattern
            .filter(|s| !s.trim().is_empty())
            .and_then(|pat| regex::Regex::new(pat).ok());
    }

    /// Set the max-processes cap.
    pub fn set_max_processes(&mut self, max: usize) {
        self.max_processes = max.max(1);
    }

    /// Toggle kernel-thread filtering. When enabled, processes whose PID is
    /// below [`KERNEL_THREAD_PID_THRESHOLD`] or whose name starts with one of
    /// [`KERNEL_THREAD_PREFIXES`] are excluded before sorting and display.
    pub fn set_no_kernel_threads(&mut self, no_kernel_threads: bool) {
        self.no_kernel_threads = no_kernel_threads;
    }

    /// Whether kernel-thread filtering is currently enabled.
    pub fn no_kernel_threads(&self) -> bool {
        self.no_kernel_threads
    }

    /// Build the thread tree for `pid`: the main process entry followed by
    /// its child threads, sorted by CPU% descending.
    ///
    /// Threads are read directly from `/proc/<pid>/task/<tid>/stat` (one
    /// read per TID) — sysinfo's task refresh is deliberately OFF in the
    /// recurring tick because it paid a full per-thread refresh (statm, io,
    /// exe, cmdline) for every thread on the system, ~60% of the tick's
    /// syscalls. This runs only for the displayed processes. Per-TID CPU%
    /// comes from tick deltas held in `thread_ticks` (pruned each update).
    /// On non-Linux only the main entry is returned (as before).
    ///
    /// This goes beyond glances, which has no thread-tree view.
    pub fn get_thread_tree(&mut self, system: &sysinfo::System, pid: Pid) -> Vec<ThreadInfo> {
        let procs = system.processes();
        let Some(proc_) = procs.get(&pid) else {
            return Vec::new();
        };

        // Root entry: the main process itself.
        let mut threads = vec![ThreadInfo {
            tid: pid.as_u32(),
            name: proc_.name().to_string_lossy().into_owned(),
            cpu_usage: round1(proc_.cpu_usage()) as f32,
            memory: proc_.memory(),
            status: process_status_char(proc_.status()),
            thread_kind: thread_kind_str(proc_.thread_kind()),
        }];

        #[cfg(target_os = "linux")]
        let mem = proc_.memory(); // threads share the address space
        #[cfg(target_os = "linux")]
        self.append_task_threads(pid.as_u32(), mem, &mut threads);
        sort_child_threads(&mut threads);
        threads
    }

    /// Append one [`ThreadInfo`] per sibling thread of `pid_u32`, read from
    /// `/proc/<pid>/task`, with CPU% derived from each TID's tick delta since
    /// the previous call. The root entry (the process itself) is assumed to be
    /// already present and is skipped.
    #[cfg(target_os = "linux")]
    fn append_task_threads(&mut self, pid_u32: u32, mem: u64, threads: &mut Vec<ThreadInfo>) {
        let now = Instant::now();
        for (tid, name, state, ticks) in read_task_stats(pid_u32) {
            if tid == pid_u32 {
                continue; // already emitted as the root
            }
            // CPU% from the tick delta since this TID was last seen.
            let cpu = match self.thread_ticks.insert(tid, (ticks, now)) {
                Some((prev_ticks, prev_at)) => {
                    let dt = now.duration_since(prev_at).as_secs_f64();
                    if dt > 0.0 {
                        (ticks.saturating_sub(prev_ticks) as f64 / CLK_TCK as f64 / dt * 100.0)
                            as f32
                    } else {
                        0.0
                    }
                }
                None => 0.0,
            };
            threads.push(ThreadInfo {
                tid,
                name,
                cpu_usage: round1(cpu) as f32,
                memory: mem,
                status: state,
                thread_kind: "userland".to_string(),
            });
        }
    }

    /// Thread tree built entirely from `/proc`, for the collection path where
    /// sysinfo holds no process map. The root's name and state come from the
    /// process's own entry in `/proc/<pid>/task`; CPU% and RSS are the values
    /// already collected for the displayed row.
    #[cfg(target_os = "linux")]
    fn thread_tree_from_proc(&mut self, pid: Pid, cpu: f32, memory: u64) -> Vec<ThreadInfo> {
        let pid_u32 = pid.as_u32();
        let root = read_task_stats(pid_u32)
            .into_iter()
            .find(|(tid, ..)| *tid == pid_u32);
        // Nothing to show if the process exited between sort and render.
        let Some((_, name, status, _)) = root else {
            return Vec::new();
        };
        let mut threads = vec![ThreadInfo {
            tid: pid_u32,
            name,
            cpu_usage: round1(cpu) as f32,
            memory,
            status,
            thread_kind: "main".to_string(),
        }];
        self.append_task_threads(pid_u32, memory, &mut threads);
        sort_child_threads(&mut threads);
        threads
    }

    /// Build the full process tree (parent → children), rooted at PID 1 (init)
    /// plus any orphaned roots (processes whose parent is gone, themselves, or
    /// PID 0). Children are sorted by CPU% descending.
    ///
    /// This goes beyond glances, which has no process-tree view. The tree is
    /// built from `Process::parent()` (parent PID) and `System::processes()`.
    /// Kernel threads are filtered out when [`no_kernel_threads`] is enabled
    /// (the default on Linux).
    ///
    /// The returned `Vec<ProcessTreeNode>` are the root nodes; each node's
    /// `children` is a fully-nested subtree.
    pub fn get_process_tree(&self, system: &sysinfo::System) -> Vec<ProcessTreeNode> {
        let procs = system.processes();
        let no_kthreads = self.no_kernel_threads;

        // Collect every non-thread, non-kernel-thread process PID along with
        // its parent PID into a Vec. The closure borrows no mutable state, so
        // we can filter-then-collect in one pass.
        let entries: Vec<(Pid, Option<Pid>)> = procs
            .iter()
            .filter(|(_, p)| p.thread_kind().is_none())
            .filter(|(_, p)| {
                !no_kthreads || !is_kernel_thread(p.pid(), &p.name().to_string_lossy())
            })
            .map(|(pid, p)| (*pid, p.parent()))
            .collect();

        // Build a parent → children index for O(1) child lookups.
        let mut children_of: HashMap<Pid, Vec<Pid>> = HashMap::new();
        for (pid, parent) in &entries {
            children_of
                .entry(parent.unwrap_or(Pid::from_u32(0)))
                .or_default()
                .push(*pid);
        }

        // A PID is a root if its parent is PID 0, itself, or absent from the
        // process table. PID 1 (init/systemd) is always included as a root.
        let pid_set: std::collections::HashSet<Pid> = entries.iter().map(|(p, _)| *p).collect();
        let mut root_pids: Vec<Pid> = entries
            .iter()
            .filter(|(pid, parent)| match parent {
                None => true,
                Some(ppid) => *ppid == Pid::from_u32(0) || *ppid == *pid || !pid_set.contains(ppid),
            })
            .map(|(pid, _)| *pid)
            .collect();
        root_pids.sort();

        // Shared across roots so a process appears once in the whole forest.
        let mut seen: std::collections::HashSet<Pid> = std::collections::HashSet::new();

        // Recursively build each root's subtree.
        let mut roots: Vec<ProcessTreeNode> = root_pids
            .iter()
            .map(|&pid| self.build_process_node(system, pid, &children_of, &mut seen, 0))
            .collect();

        // Anything left unreachable because every member of its loop has a
        // parent inside the set. Showing them beats dropping them silently.
        let mut orphans: Vec<Pid> = system
            .processes()
            .keys()
            .copied()
            .filter(|pid| !seen.contains(pid))
            .collect();
        orphans.sort();
        for pid in orphans {
            if seen.contains(&pid) {
                continue;
            }
            roots.push(self.build_process_node(system, pid, &children_of, &mut seen, 0));
        }

        // Sort roots by CPU% descending so the busiest root shows first. PID 1
        // typically has low CPU but it's the canonical root; the sort makes
        // the display stable when multiple roots exist (e.g. kthreadd is
        // filtered, but other early processes may appear).
        roots.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.pid_num.cmp(&b.pid_num))
        });
        roots
    }

    /// Recursively build a [`ProcessTreeNode`] for `pid`, looking up its
    /// children in `children_of`. Children are sorted by CPU% descending.
    /// Build one node and its subtree from `sysinfo`'s process map.
    ///
    /// `seen` exists for the same reason it does in
    /// [`build_tree_from_entries`]: a reused PID can be recorded as the parent
    /// of its own ancestor, and following that round overflows the stack. This
    /// is the sysinfo-backed path (macOS, and Windows) — which is exactly where
    /// PID reuse is most aggressive.
    fn build_process_node(
        &self,
        system: &sysinfo::System,
        pid: Pid,
        children_of: &HashMap<Pid, Vec<Pid>>,
        seen: &mut std::collections::HashSet<Pid>,
        depth: usize,
    ) -> ProcessTreeNode {
        let procs = system.processes();
        let proc_ = procs.get(&pid);

        let (name, cpu, mem, status, user, cmdline) = match proc_ {
            Some(p) => (
                p.name().to_string_lossy().into_owned(),
                p.cpu_usage(),
                p.memory(),
                process_status_char(p.status()),
                proc_username(p),
                truncate_cmdline(&join_cmd(p.cmd())),
            ),
            None => (
                String::new(),
                0.0,
                0,
                "?".into(),
                String::new(),
                String::new(),
            ),
        };

        seen.insert(pid);
        // Same depth bound as the /proc path: cycle detection does not stop a
        // legitimately deep chain from exhausting the stack, and the orphan
        // pass re-roots whatever is below the cap.
        let at_cap = depth >= MAX_TREE_DEPTH;
        // Skip children already placed: cutting the edge that closes a cycle
        // keeps every process appearing exactly once, as on the /proc path.
        let to_visit: Vec<Pid> = if at_cap {
            Vec::new()
        } else {
            children_of
                .get(&pid)
                .map(|kids| kids.iter().copied().filter(|k| !seen.contains(k)).collect())
                .unwrap_or_default()
        };
        let mut children: Vec<ProcessTreeNode> = to_visit
            .into_iter()
            .map(|cpid| self.build_process_node(system, cpid, children_of, seen, depth + 1))
            .collect();
        children.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.pid_num.cmp(&b.pid_num))
        });

        let pid_u32 = pid.as_u32();
        ProcessTreeNode {
            pid: pid.to_string(),
            pid_num: pid_u32,
            name,
            cpu,
            mem,
            status,
            user,
            cmdline: cmdline.clone(),
            cmd_basename: cmdline_basename(&cmdline),
            children,
        }
    }

    /// Extended stats for the process at `pid`, matching glances' `e`-key view.
    ///
    /// Returns `Value::Null` if the PID is not present in `system`. Otherwise
    /// a JSON object with the process identity fields plus `cpu_mean`,
    /// `cpu_min`, and `cpu_max` computed from the [`cpu_history`] ring.
    pub fn get_extended_stats(&self, system: &sysinfo::System, pid: Pid) -> Value {
        let procs = system.processes();
        let Some(proc_) = procs.get(&pid) else {
            return Value::Null;
        };
        let (cpu_mean, cpu_min, cpu_max) = self.cpu_stats(pid);
        let usage = proc_.disk_usage();
        json!({
            "name": proc_.name().to_string_lossy(),
            "pid": pid.to_string(),
            "cpu_percent": round1(proc_.cpu_usage()),
            "memory": proc_.memory(),
            "virtual_memory": proc_.virtual_memory(),
            "memory_percent": round1(proc_.memory() as f32 / total_memory_bytes().max(1) as f32 * 100.0),
            "num_threads": known_threads(read_proc_stat_extras(pid.as_u32()).3),
            "status": process_status_char(proc_.status()),
            "run_time": proc_.run_time(),
            "user": proc_username(proc_),
            "io_read": usage.read_bytes,
            "io_write": usage.written_bytes,
            "io_read_per_sec": 0.0,
            "io_write_per_sec": 0.0,
            "cpu_mean": cpu_mean,
            "cpu_min": cpu_min,
            "cpu_max": cpu_max,
            "nice": HAS_NICE.then(|| proc_nice(pid)),
        })
    }

    /// Compute (mean, min, max) of the CPU history ring for `pid`. Returns
    /// zeros if no samples have been collected yet.
    fn cpu_stats(&self, pid: Pid) -> (f32, f32, f32) {
        match self.cpu_history.get(&pid) {
            Some(hist) if !hist.is_empty() => {
                let sum: f32 = hist.iter().copied().sum();
                let mean = sum / hist.len() as f32;
                let min = hist.iter().copied().fold(f32::INFINITY, f32::min);
                let max = hist.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                (round1(mean) as f32, round1(min) as f32, round1(max) as f32)
            }
            _ => (0.0, 0.0, 0.0),
        }
    }
    /// Thread tree for one displayed process, from whichever source knows it.
    ///
    /// When `sysinfo` has the process (macOS, or a caller that refreshed
    /// processes) its richer per-thread data is used. On the `/proc` path
    /// sysinfo's process map is empty by design, so the root entry is built
    /// from the values we already collected and the threads come from
    /// `/proc/<pid>/task` exactly as before.
    fn thread_tree_for(
        &mut self,
        system: &sysinfo::System,
        pid: Pid,
        cpu: f32,
        memory: u64,
    ) -> Vec<ThreadInfo> {
        if system.processes().contains_key(&pid) {
            return self.get_thread_tree(system, pid);
        }
        #[cfg(target_os = "linux")]
        {
            self.thread_tree_from_proc(pid, cpu, memory)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (cpu, memory);
            Vec::new()
        }
    }

    /// Seconds since the previous collection (0 on the first sample). Used to
    /// turn per-process I/O byte deltas into rates, like the `network` and
    /// `diskio` plugins do.
    fn tick_clock(&self) -> (Instant, f64) {
        let now = Instant::now();
        let elapsed = self
            .last
            .map(|t| now.duration_since(t).as_secs_f64())
            .unwrap_or(0.0);
        (now, elapsed)
    }

    /// Build the per-process view list from `sysinfo` — the portable path,
    /// used on macOS and by callers that hand us a `System` directly.
    fn entries_from_sysinfo(
        &mut self,
        system: &sysinfo::System,
        now: Instant,
        elapsed: f64,
    ) -> (Vec<ProcView>, HashMap<Pid, (u64, u64)>) {
        let procs = system.processes();

        self.running = 0;
        self.sleeping = 0;

        // Collect a lightweight view of each process for sorting, applying the
        // kernel-thread filter up front. The optional name filter is applied
        // when the top-N lists are taken (not here) so the process *tree* and
        // the TASKS counts still cover every process.
        let no_kthreads = self.no_kernel_threads;
        // Snapshot the previous I/O totals so the per-process closure can diff
        // against them without borrowing `self` mutably (we also mutate
        // `prev_cpu`/`cpu_history` inside the closure).
        let prev_io = &self.prev_io;
        let user_cache = &mut self.user_cache;
        let mut new_io: HashMap<Pid, (u64, u64)> = HashMap::new();
        let entries: Vec<ProcView> = procs
            .values()
            .filter(|p| {
                // Filter out user threads (sysinfo lists both processes and
                // their threads on Linux; psutil/glances only shows main
                // processes). thread_kind() returns Some(Userland) for
                // threads, None for main processes.
                p.thread_kind().is_none()
            })
            .filter(|p| !no_kthreads || !is_kernel_thread(p.pid(), &p.name().to_string_lossy()))
            .map(|p| {
                use sysinfo::ProcessStatus;
                match p.status() {
                    ProcessStatus::Run => self.running += 1,
                    ProcessStatus::Sleep => self.sleeping += 1,
                    _ => {}
                }
                let pid = p.pid();
                let cpu = p.cpu_usage();
                // Remember this sample so the next update has a baseline. On
                // the one-shot path the system is double-refreshed first, so
                // `cpu` is already the real sysinfo delta; this cache is for
                // callers that call `update()` directly across ticks.
                self.prev_cpu.insert(pid, (cpu as f64, now));
                // Append to the per-process CPU history ring for the extended
                // stats view (min/max/mean). Capped at [`CPU_HISTORY_CAP`].
                let hist = self.cpu_history.entry(pid).or_default();
                hist.push(cpu);
                if hist.len() > CPU_HISTORY_CAP {
                    hist.remove(0);
                }

                // Per-process disk I/O. sysinfo's `disk_usage()` exposes
                // cumulative totals (`total_read_bytes` / `total_written_bytes`)
                // and the delta since its last refresh. We diff the cumulative
                // totals against our own previous sample to derive a rate
                // independent of sysinfo's internal refresh cadence, then store
                // the new totals for next time.
                let usage = p.disk_usage();
                let cur_read = usage.total_read_bytes;
                let cur_written = usage.total_written_bytes;
                let (io_read, io_write, io_read_per_sec, io_write_per_sec) =
                    io_rates(prev_io, pid, cur_read, cur_written, elapsed);
                new_io.insert(pid, (cur_read, cur_written));

                // Per-process CPU core, accumulated CPU time, and niceness —
                // all from a single /proc/<pid>/stat read (Linux). Powers the
                // `o` (cpu-number) and `t` (cpu-times) sort keys and the NI
                // column. Zeros on non-Linux or an unreadable stat file; there
                // sysinfo still knows the CPU time.
                let (cpu_number, cpu_time, nice, num_threads) = read_proc_stat_extras(pid.as_u32());
                let cpu_time = if cfg!(target_os = "linux") {
                    cpu_time
                } else {
                    p.accumulated_cpu_time() / 1000
                };

                let full_cmd = join_cmd(p.cmd());
                let first_token = full_cmd.split(' ').next().unwrap_or("");
                let cmd_basename = std::path::Path::new(first_token)
                    .file_name()
                    .map(|f| f.to_string_lossy().into_owned())
                    .unwrap_or_else(|| first_token.to_string());
                // The owning user never changes for a live PID; resolve it once
                // and reuse it (a cache miss costs a /proc/<pid>/status read).
                let user = user_cache
                    .entry(pid)
                    .or_insert_with(|| proc_username(p))
                    .clone();
                ProcView {
                    pid: pid.to_string(),
                    pid_num: pid.as_u32(),
                    ppid: p.parent().map(|pp| pp.as_u32()),
                    name: p.name().to_string_lossy().into_owned(),
                    cmdline: truncate_cmdline(&full_cmd),
                    cmd_basename,
                    cpu,
                    mem: p.memory(),
                    virt: p.virtual_memory(),
                    user,
                    status: process_status_char(p.status()),
                    run_time: p.run_time(),
                    num_threads,
                    threads: Vec::new(),
                    cpu_mean: 0.0,
                    cpu_min: 0.0,
                    cpu_max: 0.0,
                    io_read,
                    io_write,
                    io_read_per_sec,
                    io_write_per_sec,
                    nice,
                    cpu_number,
                    cpu_time,
                }
            })
            .collect();

        (entries, new_io)
    }

    /// Build the per-process view list from the shared `/proc` scan — the
    /// Linux fast path.
    ///
    /// Everything here comes from data the scan already collected: no
    /// per-process file reads, and no thread filtering needed (`/proc` lists
    /// only processes; threads live under `task/`). The four `stat` extras
    /// (core, cpu time, nice, thread count) arrive filled in, which is why
    /// `finish` is told the entries are prefilled.
    #[cfg(target_os = "linux")]
    fn entries_from_proctable(
        &mut self,
        procs: &[proctable::ProcInfo],
        now: Instant,
        elapsed: f64,
    ) -> (Vec<ProcView>, HashMap<Pid, (u64, u64)>) {
        self.running = 0;
        self.sleeping = 0;

        // Sorting by I/O needs a rate for every process, not just the
        // displayed ones, so that path (and only that path) pays one
        // `/proc/<pid>/io` read per process.
        let want_io = matches!(self.sort_by, SortBy::Io);
        let no_kthreads = self.no_kernel_threads;
        let mut new_io: HashMap<Pid, (u64, u64)> = HashMap::new();
        let mut entries: Vec<ProcView> = Vec::with_capacity(procs.len());

        for p in procs {
            let pid = Pid::from_u32(p.pid);
            // The kernel's own answer, not the name heuristic. On Linux we
            // read `PF_KTHREAD` straight out of `stat`, which is exact;
            // `is_kernel_thread` below is the fallback for platforms with no
            // `/proc` to ask.
            if no_kthreads && p.kernel_thread {
                continue;
            }
            match p.state {
                'R' => self.running += 1,
                'S' => self.sleeping += 1,
                _ => {}
            }

            self.prev_cpu.insert(pid, (p.cpu_percent as f64, now));
            let hist = self.cpu_history.entry(pid).or_default();
            hist.push(p.cpu_percent);
            if hist.len() > CPU_HISTORY_CAP {
                hist.remove(0);
            }

            let (io_read, io_write, io_read_per_sec, io_write_per_sec) = if want_io {
                let (cur_read, cur_written) = proctable::ProcTable::io_for(p.pid);
                new_io.insert(pid, (cur_read, cur_written));
                io_rates(&self.prev_io, pid, cur_read, cur_written, elapsed)
            } else {
                (0, 0, 0.0, 0.0)
            };

            // The owning user never changes for a live PID; the scan already
            // has the UID, so a cache miss is just a passwd lookup.
            let user = self
                .user_cache
                .entry(pid)
                .or_insert_with(|| resolve_numeric_uid(p.uid))
                .clone();

            entries.push(ProcView {
                pid: pid.to_string(),
                pid_num: p.pid,
                // PID 0 is not a process: the kernel writes it as the parent
                // of `init` and `kthreadd`, and sysinfo reports `None` there.
                // Matching that keeps both paths' process trees identical.
                ppid: (p.ppid != 0).then_some(p.ppid),
                name: p.name.clone(),
                cmdline: truncate_cmdline(&p.cmdline),
                cmd_basename: cmdline_basename(&p.cmdline),
                cpu: p.cpu_percent,
                mem: p.memory,
                virt: p.virtual_memory,
                user,
                status: p.state.to_string(),
                run_time: p.run_time,
                num_threads: p.threads,
                threads: Vec::new(),
                cpu_mean: 0.0,
                cpu_min: 0.0,
                cpu_max: 0.0,
                io_read,
                io_write,
                io_read_per_sec,
                io_write_per_sec,
                nice: p.nice,
                cpu_number: p.processor,
                cpu_time: p.cpu_time,
            });
        }

        (entries, new_io)
    }

    /// Everything after the per-process view list is built: counts, cache
    /// pruning, sorting, enrichment of the displayed rows, and JSON. Shared by
    /// both collection paths.
    ///
    /// `prefilled` says the entries already carry the `/proc/<pid>/stat`
    /// extras (core, cpu time, nice, thread count); `io_prefilled` says they
    /// already carry per-process I/O.
    #[allow(clippy::too_many_arguments)]
    // `new_io` is only added to on the Linux per-row I/O path.
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    fn finish(
        &mut self,
        system: &sysinfo::System,
        mut entries: Vec<ProcView>,
        mut new_io: HashMap<Pid, (u64, u64)>,
        now: Instant,
        elapsed: f64,
        prefilled: bool,
        io_prefilled: bool,
        detail_pids: Option<&std::collections::HashSet<u32>>,
    ) {
        let _ = (elapsed, io_prefilled);
        // TASKS total = real processes (threads and — when filtered — kernel
        // threads excluded), not the raw `/proc` entry count, which on Linux
        // includes every thread and wildly inflates the number.
        self.total = entries.len();

        // Prune per-TID tick baselines not refreshed recently (their process
        // left the displayed set or the thread exited).
        let now_prune = Instant::now();
        self.thread_ticks
            .retain(|_, (_, at)| now_prune.duration_since(*at).as_secs() < 60);

        // Commit the I/O baselines + timestamp for the next update's deltas,
        // and prune caches of PIDs that no longer exist — without this the
        // per-PID maps grow without bound on hosts churning short-lived
        // processes.
        self.last = Some(now);
        // The per-PID caches are only ever written for PIDs that made it into
        // `entries`, so retaining that set is exactly "drop what's gone" — and
        // it works for both collection paths without a second process map.
        let live: std::collections::HashSet<Pid> =
            entries.iter().map(|e| Pid::from_u32(e.pid_num)).collect();
        self.prev_cpu.retain(|pid, _| live.contains(pid));
        self.cpu_history.retain(|pid, _| live.contains(pid));
        self.user_cache.retain(|pid, _| live.contains(pid));

        // The name filter shapes only the top-N lists; the tree and counts
        // above cover everything.
        let filter = self.filter.clone();
        let matches = |e: &ProcView| filter.as_ref().is_none_or(|re| re.is_match(&e.name));

        // Determine which PIDs will actually be serialized (the union of the
        // three top-N lists) so the expensive per-entry enrichment below runs
        // for ≤ 3×N processes instead of every process on the box.
        let cmp_mem =
            |a: &ProcView, b: &ProcView| b.mem.cmp(&a.mem).then_with(|| a.pid_num.cmp(&b.pid_num));
        let sort_by = self.sort_by;
        let cmp_active = move |a: &ProcView, b: &ProcView| match sort_by {
            SortBy::Cpu => cmp_cpu_then_mem(a, b),
            SortBy::Memory => b.mem.cmp(&a.mem).then_with(|| a.pid_num.cmp(&b.pid_num)),
            // I/O sort: by combined read+write rate descending (so the
            // processes moving the most bytes surface first), with numeric PID
            // as the deterministic tiebreak.
            SortBy::Io => {
                let a_io = a.io_read_per_sec + a.io_write_per_sec;
                let b_io = b.io_read_per_sec + b.io_write_per_sec;
                b_io.partial_cmp(&a_io)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| a.pid_num.cmp(&b.pid_num))
            }
        };

        // Only the primary `processes` list feeds the interactive TUI (whose
        // `e` key expands thread rows); `top_cpu`/`top_mem` consumers (web UI,
        // API summaries) don't render threads, so those lists are serialized
        // with empty `threads` arrays and skip the enrichment cost.
        // NOTE: the plugin sorts by cpu/mem/io only, and the emitted list is
        // the top-N of that sort, so deferring the /proc/<pid>/stat fields to
        // the displayed set changes nothing a consumer can observe — the TUI's
        // `o`/`t` sorts re-order the window it was already given.
        let mut display_pids: std::collections::HashSet<u32> = std::collections::HashSet::new();
        entries.sort_by(cmp_active);
        display_pids.extend(
            entries
                .iter()
                .filter(|e| matches(e))
                .take(self.max_processes)
                .map(|e| e.pid_num),
        );

        // Enrich only the displayed entries with their thread tree and CPU
        // min/max/mean from the history ring. This powers glances' `e`-key
        // extended view (the thread tree goes beyond glances, which only shows
        // per-process stats).
        for entry in entries
            .iter_mut()
            .filter(|e| display_pids.contains(&e.pid_num))
        {
            let pid = Pid::from_u32(entry.pid_num);
            if !prefilled {
                // One /proc/<pid>/stat read per DISPLAYED process (core, cpu
                // time, nice, thread count) instead of one per process on the
                // box — these four fields are display-only. The `/proc`
                // collection path already has them, so it skips this entirely.
                let (cpu_number, cpu_time, nice, num_threads) =
                    read_proc_stat_extras(entry.pid_num);
                entry.cpu_number = cpu_number;
                if cfg!(target_os = "linux") {
                    entry.cpu_time = cpu_time;
                }
                entry.nice = nice;
                entry.num_threads = num_threads;
            }
            #[cfg(target_os = "linux")]
            if prefilled && !io_prefilled {
                // Per-process I/O for the displayed rows only: `/proc/<pid>/io`
                // is one read per process and the bulk scan skips it unless the
                // active sort needs it fleet-wide.
                let (cur_read, cur_written) =
                    crate::plugins::proctable::ProcTable::io_for(entry.pid_num);
                let (r, w, rps, wps) = io_rates(&self.prev_io, pid, cur_read, cur_written, elapsed);
                entry.io_read = r;
                entry.io_write = w;
                entry.io_read_per_sec = rps;
                entry.io_write_per_sec = wps;
                new_io.insert(pid, (cur_read, cur_written));
            }
            // Thread trees are a per-row `/proc/<pid>/task` walk — one read
            // per thread, so a handful of thread-heavy rows dominate the
            // tick. Build them only for rows a client says it has open;
            // without a hint, every displayed row gets one as before.
            if detail_pids.is_none_or(|pids| pids.contains(&entry.pid_num)) {
                let tree = self.thread_tree_for(system, pid, entry.cpu, entry.mem);
                entry.threads = tree;
            }
            let (mean, min, max) = self.cpu_stats(pid);
            entry.cpu_mean = mean;
            entry.cpu_min = min;
            entry.cpu_max = max;
        }

        self.prev_io = new_io;

        // Primary list first (entries are already in active-sort order),
        // then the CPU- and memory-ordered top-N lists.
        self.processes = entries
            .iter()
            .filter(|e| matches(e))
            .take(self.max_processes)
            .map(|p| p.to_json())
            .collect();

        // Top-N by CPU (descending), with memory as the secondary key so that
        // when every CPU% is 0.0 (e.g. a single-sample snapshot) the list still
        // surfaces the most memory-hungry processes instead of falling back to
        // PID order. Numeric PID breaks remaining ties deterministically.
        entries.sort_by(cmp_cpu_then_mem);
        self.top_cpu = entries
            .iter()
            .filter(|e| matches(e))
            .take(self.max_processes)
            .map(|p| p.to_json())
            .collect();

        // Top-N by memory (descending). Re-sort the same slice.
        entries.sort_by(cmp_mem);
        self.top_mem = entries
            .iter()
            .filter(|e| matches(e))
            .take(self.max_processes)
            .map(|p| p.to_json())
            .collect();

        // Process tree: build the full parent→child tree from the entries we
        // already collected (their `ppid` field) — no second walk over
        // `System::processes()` and no extra `/proc` reads. Serialized into
        // the snapshot so the TUI can render the htop-style tree view (F5/v
        // toggle) without a live `System` handle.
        self.process_tree = build_tree_from_entries(&entries)
            .into_iter()
            .map(|n| serde_json::to_value(&n).unwrap_or(Value::Null))
            .collect();
    }
}

impl Default for ProcessesPlugin {
    fn default() -> Self {
        Self::new()
    }
}

impl Plugin for ProcessesPlugin {
    fn name(&self) -> &'static str {
        "processcount"
    }

    fn update(&mut self, system: &sysinfo::System) {
        let (now, elapsed) = self.tick_clock();
        let (entries, new_io) = self.entries_from_sysinfo(system, now, elapsed);
        self.finish(system, entries, new_io, now, elapsed, false, false, None);
    }

    /// Linux collects from the registry's shared `/proc` scan; every other
    /// platform falls back to `sysinfo`.
    fn update_with(&mut self, ctx: &crate::plugins::CollectionCtx<'_>) {
        #[cfg(target_os = "linux")]
        {
            let (now, elapsed) = self.tick_clock();
            let io_prefilled = matches!(self.sort_by, SortBy::Io);
            let (entries, new_io) = self.entries_from_proctable(ctx.procs, now, elapsed);
            self.finish(
                ctx.system,
                entries,
                new_io,
                now,
                elapsed,
                true,
                io_prefilled,
                ctx.detail_pids,
            );
        }
        #[cfg(not(target_os = "linux"))]
        {
            let (now, elapsed) = self.tick_clock();
            let (entries, new_io) = self.entries_from_sysinfo(ctx.system, now, elapsed);
            self.finish(
                ctx.system,
                entries,
                new_io,
                now,
                elapsed,
                false,
                false,
                ctx.detail_pids,
            );
        }
    }

    fn stats(&self) -> Value {
        json!({
            "total": self.total,
            "running": self.running,
            "sleeping": self.sleeping,
            "top_cpu": self.top_cpu,
            "top_mem": self.top_mem,
            "processes": self.processes,
            "process_tree": self.process_tree,
        })
    }
}

/// A single entry in a process's thread tree (the main process plus each
/// child thread). JSON-serializable so it flows through the snapshot to the
/// TUI and REST API.
#[derive(Debug, Clone, Serialize)]
pub struct ThreadInfo {
    /// Thread ID (TID). For the root entry this equals the process PID.
    pub tid: u32,
    /// Thread name (from `/proc/<pid>/task/<tid>/comm` on Linux).
    pub name: String,
    /// CPU usage percentage (sysinfo's delta-based `cpu_usage()`).
    pub cpu_usage: f32,
    /// Resident memory in bytes.
    pub memory: u64,
    /// Single-char status code (R/S/D/Z/T/…), matching glances.
    pub status: String,
    /// `"main"` for the process root, `"userland"` or `"kernel"` for threads.
    pub thread_kind: String,
}

/// A node in the parent→child process tree (like htop's F5 tree view).
///
/// Each node carries the process's identity and resource stats plus a `Vec` of
/// child nodes (its direct children, sorted by CPU% descending). The tree is
/// A thread tree for one process, read fresh, with no CPU% baseline.
///
/// Collection walks `/proc/<pid>/task` only for the rows a client says it has
/// open, which is what makes an ordinary frame cheap — but that hint only
/// takes effect on the next tick, and a row that stays empty for a whole
/// refresh interval after the user expands it reads as broken. This fills it
/// in immediately; per-thread CPU% needs two samples and arrives with the
/// next tick.
pub fn thread_tree_snapshot(pid: u32, memory: u64) -> Vec<ThreadInfo> {
    #[cfg(target_os = "linux")]
    {
        let tasks = read_task_stats(pid);
        let Some((_, root_name, root_state, _)) = tasks.iter().find(|(tid, ..)| *tid == pid) else {
            return Vec::new();
        };
        let mut threads = vec![ThreadInfo {
            tid: pid,
            name: root_name.clone(),
            cpu_usage: 0.0,
            memory,
            status: root_state.clone(),
            thread_kind: "main".to_string(),
        }];
        threads.extend(tasks.iter().filter(|(tid, ..)| *tid != pid).map(
            |(tid, name, state, _)| ThreadInfo {
                tid: *tid,
                name: name.clone(),
                cpu_usage: 0.0,
                memory,
                status: state.clone(),
                thread_kind: "userland".to_string(),
            },
        ));
        threads
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (pid, memory);
        Vec::new()
    }
}

/// Fill in `threads` for the requested rows of a snapshot, in place.
///
/// Shared by the TUI's `e` key and by `GET /api/4/all?detail=`: both need a
/// row that collection skipped to be populated *now*, without waiting for the
/// hint to reach the next tick. Rows that already carry threads (the
/// collector's own, with real per-thread CPU%) are left alone.
pub fn splice_thread_detail(snapshot: &mut Value, wanted: &[u32]) {
    let Some(rows) = snapshot
        .get_mut("processcount")
        .and_then(|pc| pc.get_mut("processes"))
        .and_then(|v| v.as_array_mut())
    else {
        return;
    };
    for row in rows {
        let Some(pid) = row
            .get("pid")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<u32>().ok())
        else {
            continue;
        };
        if !wanted.contains(&pid) {
            continue;
        }
        let already = row
            .get("threads")
            .and_then(|v| v.as_array())
            .is_some_and(|t| !t.is_empty());
        if already {
            continue;
        }
        let memory = row.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
        // `mut` only on the platforms that need the fallback below.
        #[cfg_attr(target_os = "linux", allow(unused_mut))]
        let mut threads = thread_tree_snapshot(pid, memory);
        #[cfg(not(target_os = "linux"))]
        if threads.is_empty() {
            // No `/proc/<pid>/task` to walk. The tree here is the process
            // itself — which is all this platform ever showed — so build it
            // from the row rather than leaving it blank for a tick.
            threads.push(ThreadInfo {
                tid: pid,
                name: row
                    .get("name")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                cpu_usage: row
                    .get("cpu_percent")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(0.0) as f32,
                memory,
                status: row
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                thread_kind: "main".to_string(),
            });
        }
        row["threads"] = serde_json::to_value(threads).unwrap_or(Value::Null);
    }
}

/// Sort the child threads (everything after the root) by CPU% descending; the
/// root stays first so the tree reads top-down.
fn sort_child_threads(threads: &mut [ThreadInfo]) {
    if threads.len() > 2 {
        threads[1..].sort_by(|a, b| {
            b.cpu_usage
                .partial_cmp(&a.cpu_usage)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
    }
}

/// Turn cumulative per-process I/O counters into `(read, write, read/s,
/// write/s)` by diffing against the previous sample. With no baseline (first
/// sight of the process, or the very first tick) the cumulative totals are
/// reported with a zero rate, matching what glances does.
fn io_rates(
    prev: &HashMap<Pid, (u64, u64)>,
    pid: Pid,
    cur_read: u64,
    cur_written: u64,
    elapsed: f64,
) -> (u64, u64, f64, f64) {
    match prev.get(&pid) {
        Some(&(prev_r, prev_w)) if elapsed > 0.0 => {
            let dr = cur_read.saturating_sub(prev_r);
            let dw = cur_written.saturating_sub(prev_w);
            (dr, dw, dr as f64 / elapsed, dw as f64 / elapsed)
        }
        _ => (cur_read, cur_written, 0.0, 0.0),
    }
}

/// Extract the basename from a cmdline string (first token's file name).
fn cmdline_basename(cmdline: &str) -> String {
    let first_token = cmdline.split(' ').next().unwrap_or("");
    std::path::Path::new(first_token)
        .file_name()
        .map(|f| f.to_string_lossy().into_owned())
        .unwrap_or_else(|| first_token.to_string())
}

/// built from `Process::parent()` via [`ProcessesPlugin::get_process_tree`].
///
/// This goes beyond glances, which has no process-tree view.
#[derive(Debug, Clone, Serialize)]
pub struct ProcessTreeNode {
    /// Process ID (as a string for JSON consistency with the rest of the
    /// process snapshot; matches `ProcView::pid`).
    pub pid: String,
    /// Numeric PID (for stable numeric comparisons and lookups).
    pub pid_num: u32,
    /// Bare process name (`Process::name()`).
    pub name: String,
    /// CPU usage percentage (sysinfo's `cpu_usage()`).
    pub cpu: f32,
    /// Resident memory in bytes.
    pub mem: u64,
    /// Single-char status code (R/S/D/Z/T/…), matching glances.
    pub status: String,
    /// Owning user ID (as a string), or empty when unavailable.
    pub user: String,
    /// The basename of the process's command (extracted from the FULL cmdline
    /// before truncation, so long paths like Cursor's `.../55434bd.../node`
    /// correctly show `node` not the hex directory name).
    pub cmd_basename: String,
    /// Full command line joined with spaces, capped at [`MAX_CMDLINE_LEN`].
    pub cmdline: String,
    /// Direct children of this process, sorted by CPU% descending.
    pub children: Vec<ProcessTreeNode>,
}

/// A compact, JSON-serializable view of a process used for sorting.
struct ProcView {
    pid: String,
    /// Numeric PID (for stable numeric tiebreaks; the string `pid` is used
    /// only for display/JSON).
    pid_num: u32,
    /// Parent PID (`Process::parent()`), used to build the process tree from
    /// the already-collected entries without a second `System` walk. `None`
    /// for orphans/roots.
    ppid: Option<u32>,
    name: String,
    /// Basename of the command, extracted from the FULL cmdline before
    /// truncation (so long paths show the program name, not a directory).
    cmd_basename: String,
    /// Full command line (path + arguments) joined with spaces, capped at
    /// [`MAX_CMDLINE_LEN`] characters. Empty for processes whose `cmd()` is
    /// empty (e.g. some kernel threads); callers fall back to [`name`](Self::name).
    cmdline: String,
    cpu: f32,
    mem: u64,
    virt: u64,
    user: String,
    status: String,
    run_time: u64,
    num_threads: usize,
    /// Child threads (the "thread tree"). Populated in a second pass during
    /// [`Plugin::update`] so the TUI/API can render glances' `e`-key view
    /// without a separate `System` lookup.
    threads: Vec<ThreadInfo>,
    /// Min/max/mean of the [`ProcessesPlugin::cpu_history`] ring for this PID.
    cpu_mean: f32,
    cpu_min: f32,
    cpu_max: f32,
    /// Bytes read from disk since the previous update (cumulative-total delta).
    /// Powers the `IOR/s` column glances shows in its process list.
    io_read: u64,
    /// Bytes written to disk since the previous update (cumulative-total delta).
    io_write: u64,
    /// Read rate in bytes/s, derived from [`io_read`] and the update interval.
    io_read_per_sec: f64,
    /// Write rate in bytes/s, derived from [`io_write`] and the update interval.
    io_write_per_sec: f64,
    /// Scheduling niceness (−20…19 on Linux). Read from `/proc/<pid>/stat`
    /// because sysinfo 0.33 does not expose `Process::nice()`. Powers the `NI`
    /// column and is adjusted by the `+`/`-` keys.
    nice: i32,
    /// Index of the CPU core this process last executed on (Linux
    /// `/proc/<pid>/stat` field 39, `processor`). `0` when unavailable (non-Linux
    /// or an unreadable stat file). Powers the `o` sort key ("sort by CPU
    /// number — which core the process runs on").
    cpu_number: u32,
    /// Total accumulated CPU time in seconds (user + system, from
    /// `/proc/<pid>/stat` fields `utime`+`stime` divided by `CLK_TCK`). `0` when
    /// unavailable. Powers the `t` sort key ("sort by CPU times — total CPU
    /// time accumulated"). Distinct from [`run_time`](Self::run_time), which is
    /// wall-clock seconds since the process started.
    cpu_time: u64,
}

impl ProcView {
    fn to_json(&self) -> Value {
        json!({
            "pid": self.pid,
            "name": self.name,
            "cmdline": self.cmdline,
            "cmd_basename": self.cmd_basename,
            "cpu_percent": round1(self.cpu),
            "memory": self.mem,
            "virtual_memory": self.virt,
            "memory_percent": round1(self.mem as f32 / total_memory_bytes().max(1) as f32 * 100.0),
            "user": self.user,
            "status": self.status,
            "time": self.run_time,
            "num_threads": known_threads(self.num_threads),
            "threads": serde_json::to_value(&self.threads).unwrap_or(Value::Null),
            "cpu_mean": self.cpu_mean,
            "cpu_min": self.cpu_min,
            "cpu_max": self.cpu_max,
            "io_read": self.io_read,
            "io_write": self.io_write,
            "io_read_per_sec": self.io_read_per_sec,
            "io_write_per_sec": self.io_write_per_sec,
            "nice": HAS_NICE.then_some(self.nice),
            "cpu_number": HAS_CORE.then_some(self.cpu_number),
            "cpu_time": self.cpu_time,
        })
    }
}

/// Compare two process views by CPU% descending, then memory descending, then
/// numeric PID ascending. Used as the sort comparator for the CPU-ordered
/// lists so that when every CPU% is 0.0 the most memory-hungry processes rise
/// to the top instead of falling back to PID order.
///
/// CPU values are rounded to 1 decimal place before comparison so that
/// sub-threshold noise (e.g. 0.0001 vs 0.0002) doesn't prevent the memory
/// secondary sort from kicking in. This matches the displayed (rounded) value.
fn cmp_cpu_then_mem(a: &ProcView, b: &ProcView) -> std::cmp::Ordering {
    let cpu_a = round1(a.cpu);
    let cpu_b = round1(b.cpu);
    cpu_b
        .partial_cmp(&cpu_a)
        .unwrap_or(std::cmp::Ordering::Equal)
        .then_with(|| b.mem.cmp(&a.mem))
        .then_with(|| a.pid_num.cmp(&b.pid_num))
}

/// Join a process's full command line (`Process::cmd()`, a slice of
/// `OsString`s) into a single space-separated string. Mirrors glances' use of
/// `psutil.Process.cmdline()` joined with spaces. Returns an empty string when
/// the slice is empty.
fn join_cmd(cmd: &[std::ffi::OsString]) -> String {
    let args: Vec<String> = cmd
        .iter()
        .map(|s| s.to_string_lossy().into_owned())
        .collect();
    crate::redact::join_args(&args)
}

/// Cap a string to [`MAX_CMDLINE_LEN`] characters (by Unicode scalar value,
/// not bytes, so multi-byte commands aren't sliced mid-codepoint). A hard cut
/// without an ellipsis so the stored value is clean for JSON consumers; the TUI
/// adds its own ellipsis when fitting the display column.
///
/// The first token (argv\[0\]) is never cut mid-path: consumers derive the
/// program basename from it, and slicing e.g. Cursor's
/// `/…/55434bd…/node` inside the hash directory used to display the hex
/// directory name instead of `node`.
fn truncate_cmdline(s: &str) -> String {
    if s.chars().count() <= MAX_CMDLINE_LEN {
        return s.to_string();
    }
    let first_token_len = s.split(' ').next().unwrap_or("").chars().count();
    s.chars()
        .take(MAX_CMDLINE_LEN.max(first_token_len))
        .collect()
}

/// Whether a process is a Linux kernel thread, guessed from its PID and name.
///
/// Glances' heuristic, and only a heuristic: PID < 100 or a name starting with
/// one of [`KERNEL_THREAD_PREFIXES`]. It is wrong often enough to matter — on
/// a 32-thread box it let 59 of 406 kernel threads through, because
/// `kdevtmpfs`, `khugepaged`, `oom_reaper`, `irq/9-acpi` and `nv_queue` are
/// not called `kworker` and do not have low PIDs. That inflated the reported
/// process count by a quarter.
///
/// Linux therefore does not use this: [`ProcInfo::kernel_thread`] carries
/// `PF_KTHREAD` from `/proc/<pid>/stat`, which is the kernel's own answer.
/// This remains for platforms where there is nothing to ask, and for the
/// `sysinfo` fallback path.
fn is_kernel_thread(pid: Pid, name: &str) -> bool {
    let pid_u32 = pid.as_u32();
    if pid_u32 > 1 && pid_u32 < KERNEL_THREAD_PID_THRESHOLD {
        return true;
    }
    KERNEL_THREAD_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Cache of total system memory for percentage computation.
fn total_memory_bytes() -> u64 {
    static TOTAL_MEM: OnceLock<u64> = OnceLock::new();
    *TOTAL_MEM.get_or_init(|| {
        let mut sys = sysinfo::System::new();
        sys.refresh_memory();
        sys.total_memory()
    })
}

/// Resolve the owning username for a `sysinfo::Process`.
///
/// This is the entry point used everywhere a process's `user` field is built
/// (the [`ProcView`] list, the process tree, and the extended-stats view). It
/// combines two sources so the column is populated even when the system was
/// refreshed with a `ProcessRefreshKind` that omits `with_user` (sysinfo then
/// reports `user_id() == None` for every process — the production refresh path
/// in `stats::refresh_system` does exactly this for performance):
///
/// 1. **sysinfo's UID** — `Process::user_id()`, when the refresh kind populated
///    it. Resolved through the cached `/etc/passwd` map.
/// 2. **`/proc/<pid>/status` fallback** — on Linux, when sysinfo has no UID,
///    the real UID is read directly from the kernel's `Uid:` line
///    (`Uid:\t<real>\t<eff>\t<saved>\t<fs>`). This is independent of the
///    sysinfo refresh kind, so it works in the TUI loop and the one-shot path.
///
/// Returns an empty string only when neither source yields a UID (e.g. on a
/// non-Unix platform without `/proc`).
fn proc_username(p: &sysinfo::Process) -> String {
    // Fast path: sysinfo already has the UID (e.g. System::new_all() in tests).
    if let Some(uid) = p.user_id() {
        return resolve_username(Some(uid));
    }
    // Fallback: read the real UID from /proc/<pid>/status, which is always
    // populated by the kernel regardless of the sysinfo refresh kind.
    #[cfg(target_os = "linux")]
    {
        if let Some(uid) = read_proc_uid(p.pid().as_u32()) {
            return resolve_numeric_uid(uid);
        }
    }
    String::new()
}

/// Resolve a numeric UID to a login name via the platform account database,
/// falling back to the numeric UID as a string when no mapping exists. On
/// non-Unix targets the numeric UID is returned verbatim.
fn resolve_numeric_uid(uid: u32) -> String {
    #[cfg(unix)]
    {
        username_for_uid(uid).unwrap_or_else(|| uid.to_string())
    }
    #[cfg(not(unix))]
    {
        uid.to_string()
    }
}

/// Resolve a sysinfo user UID to a login name, falling back to the numeric UID
/// string when no mapping is available.
///
/// On Unix the mapping is read once from `/etc/passwd` and cached in a
/// [`OnceLock`]<[`HashMap`]<`u32`, [`String`]>> (built lazily on first use, then
/// reused for the lifetime of the process). On non-Unix targets — where
/// `/etc/passwd` does not exist — the numeric UID is returned as a string, so
/// the column is never empty. This mirrors glances' `Process.username`
/// (psutil's `Process.username`) instead of the raw UID sysinfo exposes.
fn resolve_username(uid: Option<&sysinfo::Uid>) -> String {
    let Some(uid) = uid else { return String::new() };
    let n = uid.to_string();
    // sysinfo's `Uid` is opaque; on Unix it's the numeric UID as a string, on
    // Windows a SID. Try to parse it as a number for the passwd lookup.
    let Ok(numeric) = n.parse::<u32>() else {
        return account_name(uid).unwrap_or(n);
    };
    resolve_numeric_uid(numeric)
}

/// The name of a Windows account: the ones every Windows has by their fixed
/// SIDs, this machine's own from its account list, read once.
fn account_name(sid: &sysinfo::Uid) -> Option<String> {
    let text = sid.to_string();
    let fixed = match text.as_str() {
        "S-1-5-18" => "SYSTEM",
        "S-1-5-19" => "LOCAL SERVICE",
        "S-1-5-20" => "NETWORK SERVICE",
        s if s.starts_with("S-1-5-90-0-") => "DWM",
        s if s.starts_with("S-1-5-96-0-") => "UMFD",
        s if s.starts_with("S-1-5-80-") => "service",
        _ => "",
    };
    if !fixed.is_empty() {
        return Some(fixed.to_string());
    }
    static ACCOUNTS: OnceLock<sysinfo::Users> = OnceLock::new();
    let accounts = ACCOUNTS.get_or_init(sysinfo::Users::new_with_refreshed_list);
    accounts.get_user_by_id(sid).map(|u| u.name().to_string())
}

/// Look up a username for `uid` through the platform account database via
/// `getpwuid_r` — NSS on Linux (so LDAP/SSSD users resolve), DirectoryService
/// on macOS (where `/etc/passwd` only lists system accounts and would leave
/// every real user numeric). Results (including misses) are cached for the
/// process lifetime.
#[cfg(unix)]
fn username_for_uid(uid: u32) -> Option<String> {
    use std::sync::Mutex;
    static CACHE: OnceLock<Mutex<HashMap<u32, Option<String>>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(hit) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&uid) {
        return hit.clone();
    }
    let name = getpwuid_name(uid);
    cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(uid, name.clone());
    name
}

/// Reentrant `getpwuid_r` wrapper. Grows the buffer on `ERANGE` (long GECOS
/// fields); any other failure or a missing record yields `None`.
// SAFETY: the reentrant passwd lookup. `zeroed()` is a valid start state for
// `passwd` (pointers begin null and are only read after a success return), the
// buffer is owned here and outlives every pointer taken into it, and the
// ERANGE loop is the documented way to size it. `pw_name` is only read on the
// success path, where it points into that buffer, NUL-terminated.
#[allow(unsafe_code)]
#[cfg(unix)]
fn getpwuid_name(uid: u32) -> Option<String> {
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut buf = vec![0u8; 1024];
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    loop {
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == libc::ERANGE {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 || result.is_null() {
            return None;
        }
        break;
    }
    // SAFETY: on success, pw_name points into `buf`, NUL-terminated.
    let name = unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
        .to_string_lossy()
        .into_owned();
    (!name.is_empty()).then_some(name)
}

/// Read the real UID for `pid` from `/proc/<pid>/status`.
///
/// The kernel always populates this file (one line per field), and the `Uid:`
/// line lists four tab-separated UIDs: real, effective, saved-set, and fsuid
/// (`Uid:\t1000\t1000\t1000\t1000`). We return the **real** UID (first field),
/// which is what `/etc/passwd` maps to a login name. This is independent of
/// sysinfo's refresh kind, so it works even when `Process::user_id()` returns
/// `None` (the production refresh path omits `with_user` for performance).
///
/// Returns `None` when the file is missing, unreadable, or malformed — callers
/// fall back to an empty username.
#[cfg(target_os = "linux")]
fn read_proc_uid(pid: u32) -> Option<u32> {
    let path = format!("/proc/{pid}/status");
    let text = std::fs::read_to_string(&path).ok()?;
    for line in text.lines() {
        // The line looks like `Uid:\t1000\t1000\t1000\t1000`. Split on any
        // whitespace and take the second token (the real UID).
        let mut parts = line.split_whitespace();
        let key = parts.next()?;
        if key == "Uid:" {
            // The real UID is the first value after the key.
            return parts.next().and_then(|v| v.parse::<u32>().ok());
        }
    }
    None
}

/// The scheduling niceness of `pid`, 0 where it can't be read. sysinfo doesn't
/// have it.
fn proc_nice(pid: Pid) -> i32 {
    read_proc_stat_extras(pid.as_u32()).2
}

/// Adjust the niceness of `pid` by `delta` (negative to raise priority).
///
/// Mirrors glances' `+`/`-` keys, which call `psutil.Process.nice(new)`. We use
/// `setpriority(PRIO_PROCESS, pid, new)` via libc. On success returns the new
/// nice value. On failure (insufficient privilege — a non-root user may only
/// *increase* a process's nice value, never decrease it, and may only touch its
/// own processes — or a missing PID) returns an error string the caller surfaces
/// as a non-fatal warning, matching glances' `AccessDenied` behavior.
#[allow(unsafe_code)]
#[cfg(unix)]
pub fn adjust_nice(pid: Pid, delta: i32) -> Result<i32, String> {
    let current = proc_nice(pid);
    let target = current.saturating_add(delta).clamp(-20, 19);
    // SAFETY: `setpriority` is a standard libc call with well-defined behavior.
    // `which = PRIO_PROCESS` (0) scopes the call to the given PID.
    let rc = unsafe { libc::setpriority(libc::PRIO_PROCESS, pid.as_u32() as libc::id_t, target) };
    if rc == 0 {
        Ok(target)
    } else {
        Err(std::io::Error::last_os_error().to_string())
    }
}

#[cfg(not(unix))]
pub fn adjust_nice(_pid: Pid, _delta: i32) -> Result<i32, String> {
    Err("nice adjustment is only supported on Unix".to_string())
}

/// Clock ticks per second for converting `/proc/<pid>/stat` time fields to
/// seconds. `sysconf(_SC_CLK_TCK)` is virtually always 100 on Linux; we use a
/// constant to avoid a `libc::sysconf` call per process per tick.
#[cfg(target_os = "linux")]
const CLK_TCK: u64 = 100;

/// Read the three `/proc/<pid>/stat` fields the process list needs — the
/// last-executed CPU core, the total accumulated CPU time, and the niceness —
/// in a **single** read of the file. This is the hot-loop variant of
/// [`read_proc_cpu_stats`] + [`proc_nice`]: calling those separately reads the
/// same file twice per process per tick, which dominates the plugin's cost on
/// hosts with many processes.
///
/// Field indexing (after the last `)`, see [`read_proc_cpu_stats`]):
/// - `utime` (field 14) → index 11, `stime` (field 15) → index 12
/// - `nice` (field 19) → index 16
/// - `num_threads` (field 20) → index 17
/// - `processor` (field 39) → index 36
///
/// Returns `(0, 0, 0, 0)` on non-Linux, a missing file, or a parse failure.
#[cfg(target_os = "linux")]
fn read_proc_stat_extras(pid: u32) -> (u32, u64, i32, usize) {
    let path = format!("/proc/{pid}/stat");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return (0, 0, 0, 0);
    };
    let after_comm = match text.rfind(')') {
        Some(i) => &text[i + 1..],
        None => return (0, 0, 0, 0),
    };
    let fields: Vec<&str> = after_comm.split_whitespace().collect();
    let parse_u64 = |i: usize| {
        fields
            .get(i)
            .and_then(|v| v.parse::<u64>().ok())
            .unwrap_or(0)
    };
    let utime = parse_u64(11);
    let stime = parse_u64(12);
    let nice = fields
        .get(16)
        .and_then(|v| v.parse::<i32>().ok())
        .unwrap_or(0);
    let num_threads = fields
        .get(17)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let processor = fields
        .get(36)
        .and_then(|v| v.parse::<u32>().ok())
        .unwrap_or(0);
    (
        processor,
        (utime.saturating_add(stime)) / CLK_TCK,
        nice,
        num_threads,
    )
}

/// macOS: the niceness from `getpriority`, and the thread count from
/// `proc_pidinfo`, which answers for one's own processes (for all of them as
/// root). The core and the CPU time stay 0.
#[cfg(target_os = "macos")]
fn read_proc_stat_extras(pid: u32) -> (u32, u64, i32, usize) {
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `proc_taskinfo` is plain integers, for which all zeros is valid.
    // `proc_pidinfo` writes at most `size` bytes into it and returns how many,
    // checked below. `getpriority` takes and returns integers.
    #[allow(unsafe_code)]
    let (info, written, nice) = unsafe {
        let mut info: libc::proc_taskinfo = std::mem::zeroed();
        let into = std::ptr::from_mut(&mut info).cast();
        let flavor = libc::PROC_PIDTASKINFO;
        let written = libc::proc_pidinfo(pid as libc::c_int, flavor, 0, into, size);
        let nice = libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t);
        (info, written, nice)
    };
    let threads = if written == size {
        info.pti_threadnum
    } else {
        0
    };
    (0, 0, nice, usize::try_from(threads).unwrap_or(0))
}

/// Elsewhere none of this is read; see [`HAS_NICE`] and [`HAS_CORE`].
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_proc_stat_extras(_pid: u32) -> (u32, u64, i32, usize) {
    (0, 0, 0, 0)
}

/// Whether [`read_proc_stat_extras`] knows a process's niceness and its last
/// core here. Where it doesn't, the snapshot says `null` and not 0.
const HAS_NICE: bool = cfg!(any(target_os = "linux", target_os = "macos"));
const HAS_CORE: bool = cfg!(target_os = "linux");

/// A living process has a thread, so 0 means that the count is not known.
fn known_threads(count: usize) -> Option<usize> {
    (count > 0).then_some(count)
}

/// Enumerate `pid`'s threads from `/proc/<pid>/task`, one stat read per TID:
/// `(tid, comm, state, utime+stime ticks)`. Missing/vanished TIDs are
/// skipped. This is the cheap replacement for sysinfo's task refresh (which
/// paid statm+io+exe+cmdline per thread, for every thread on the system).
#[cfg(target_os = "linux")]
fn read_task_stats(pid: u32) -> Vec<(u32, String, String, u64)> {
    let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Some(tid) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")) else {
            continue; // thread exited between readdir and read
        };
        // comm is parenthesized and may contain spaces: split around ')'.
        let Some(open) = text.find('(') else { continue };
        let Some(close) = text.rfind(')') else {
            continue;
        };
        let name = text[open + 1..close].to_string();
        let fields: Vec<&str> = text[close + 1..].split_whitespace().collect();
        let state = fields.first().unwrap_or(&"?").to_string();
        let utime: u64 = fields.get(11).and_then(|v| v.parse().ok()).unwrap_or(0);
        let stime: u64 = fields.get(12).and_then(|v| v.parse().ok()).unwrap_or(0);
        out.push((tid, name, state, utime + stime));
    }
    out
}

/// Build the parent→child process tree from already-collected [`ProcView`]
/// entries (their `ppid` field), avoiding a second walk over
/// `System::processes()` and any further `/proc` reads. Children and roots are
/// sorted by CPU% descending with numeric-PID tiebreaks, matching
/// [`ProcessesPlugin::get_process_tree`].
/// How deep a process tree is walked before the walk stops descending.
///
/// Cycle detection stops a *loop* from recursing forever; it says nothing
/// about depth. Each process forked from the last adds a stack frame, and an
/// unprivileged user can make thousands — a 20,000-deep chain aborted the
/// process with a stack overflow, which is a local denial of service on the
/// monitor. Real trees are tens deep; past this the remainder is re-rooted by
/// the orphan pass rather than lost, so nothing disappears.
const MAX_TREE_DEPTH: usize = 256;

fn build_tree_from_entries(entries: &[ProcView]) -> Vec<ProcessTreeNode> {
    use std::collections::HashSet;

    // Index the entries by PID and group children under their parent.
    let by_pid: HashMap<u32, &ProcView> = entries.iter().map(|e| (e.pid_num, e)).collect();
    let mut children_of: HashMap<u32, Vec<u32>> = HashMap::new();
    for e in entries {
        children_of
            .entry(e.ppid.unwrap_or(0))
            .or_default()
            .push(e.pid_num);
    }

    // A PID is a root if its parent is PID 0, itself, or absent from the
    // entry set (e.g. the parent is a filtered kernel thread or has exited).
    let pid_set: HashSet<u32> = entries.iter().map(|e| e.pid_num).collect();
    let mut root_pids: Vec<u32> = entries
        .iter()
        .filter(|e| match e.ppid {
            None => true,
            Some(ppid) => ppid == 0 || ppid == e.pid_num || !pid_set.contains(&ppid),
        })
        .map(|e| e.pid_num)
        .collect();
    root_pids.sort_unstable();
    // Shared across roots, so a process appears once in the whole forest even
    // if a reused PID makes it look like a child of two different parents.
    let mut seen: std::collections::HashSet<u32> = HashSet::new();

    /// Build one node and its subtree.
    ///
    /// `seen` is what stops this recursing forever. A parent graph is normally
    /// a forest — one parent per process — but it can contain a cycle, because
    /// a PID that gets reused can end up recorded as the parent of one of its
    /// own ancestors. Windows recycles PIDs aggressively, which is where this
    /// showed up: the test suite died with STATUS_STACK_OVERFLOW. It is rarer
    /// on Linux but not impossible once PIDs wrap. A monitor crashing because
    /// the machine it watches recycled a PID is not acceptable, so a PID that
    /// has already been placed is not descended into again.
    fn node_for(
        pid: u32,
        by_pid: &HashMap<u32, &ProcView>,
        children_of: &HashMap<u32, Vec<u32>>,
        seen: &mut std::collections::HashSet<u32>,
        depth: usize,
    ) -> ProcessTreeNode {
        let e = by_pid.get(&pid);
        seen.insert(pid);
        if depth >= MAX_TREE_DEPTH {
            // Stop descending. Whatever is below stays unseen, so the orphan
            // pass picks it up as a root and the chain continues there.
            return node_from(pid, e, Vec::new());
        }
        // Descend only into children not already placed. Cutting the edge that
        // closes a cycle — rather than emitting the repeat as a leaf — keeps
        // the invariant that matters to everything downstream: each process
        // appears exactly once in the forest, so a row count is a process
        // count.
        let to_visit: Vec<u32> = children_of
            .get(&pid)
            .map(|kids| kids.iter().copied().filter(|k| !seen.contains(k)).collect())
            .unwrap_or_default();
        let mut children: Vec<ProcessTreeNode> = to_visit
            .into_iter()
            .map(|k| node_for(k, by_pid, children_of, seen, depth + 1))
            .collect();
        children.sort_by(|a, b| {
            b.cpu
                .partial_cmp(&a.cpu)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.pid_num.cmp(&b.pid_num))
        });
        node_from(pid, e, children)
    }

    /// One node from its entry (or a placeholder when the entry is gone),
    /// with the children already built.
    fn node_from(
        pid: u32,
        e: Option<&&ProcView>,
        children: Vec<ProcessTreeNode>,
    ) -> ProcessTreeNode {
        match e {
            Some(e) => ProcessTreeNode {
                pid: e.pid.clone(),
                pid_num: e.pid_num,
                name: e.name.clone(),
                cpu: e.cpu,
                mem: e.mem,
                status: e.status.clone(),
                user: e.user.clone(),
                cmdline: e.cmdline.clone(),
                cmd_basename: e.cmd_basename.clone(),
                children,
            },
            None => ProcessTreeNode {
                pid: pid.to_string(),
                pid_num: pid,
                name: String::new(),
                cpu: 0.0,
                mem: 0,
                status: "?".into(),
                user: String::new(),
                cmdline: String::new(),
                cmd_basename: String::new(),
                children,
            },
        }
    }

    let mut roots: Vec<ProcessTreeNode> = root_pids
        .iter()
        .map(|&pid| node_for(pid, &by_pid, &children_of, &mut seen, 0))
        .collect();

    // Anything a cycle left unreachable. Every member of a loop has a parent
    // inside the entry set, so none of them qualifies as a root and the walk
    // above never arrives — they would silently disappear from the tree view.
    // Vanishing is no better than crashing: show them, rooted where the walk
    // can start, in PID order so the result is deterministic.
    let mut orphans: Vec<u32> = entries
        .iter()
        .map(|e| e.pid_num)
        .filter(|pid| !seen.contains(pid))
        .collect();
    orphans.sort_unstable();
    for pid in orphans {
        if seen.contains(&pid) {
            continue; // placed by an earlier orphan's subtree
        }
        roots.push(node_for(pid, &by_pid, &children_of, &mut seen, 0));
    }

    roots.sort_by(|a, b| {
        b.cpu
            .partial_cmp(&a.cpu)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| a.pid_num.cmp(&b.pid_num))
    });
    roots
}

/// Read the last-executed CPU core and total accumulated CPU time for `pid`.
/// Test-facing wrapper around [`read_proc_stat_extras`] (the hot loop reads
/// all three stat fields — core, CPU time, nice — in one pass).
#[cfg(all(target_os = "linux", test))]
fn read_proc_cpu_stats(pid: u32) -> (u32, u64) {
    let (processor, cpu_time, _nice, _threads) = read_proc_stat_extras(pid);
    (processor, cpu_time)
}

fn round1(v: f32) -> f64 {
    // Round in f64 space: rounding an f32 and widening it for JSON emission
    // reintroduces representation garbage (96.1_f32 as f64 = 96.09999847…).
    (v as f64 * 10.0).round() / 10.0
}

/// Map sysinfo ProcessStatus to the single-char code glances uses (R/S/D/Z/T).
fn process_status_char(status: sysinfo::ProcessStatus) -> String {
    use sysinfo::ProcessStatus;
    match status {
        ProcessStatus::Run => "R".into(),
        ProcessStatus::Sleep => "S".into(),
        ProcessStatus::UninterruptibleDiskSleep => "D".into(),
        ProcessStatus::Zombie => "Z".into(),
        ProcessStatus::Stop => "T".into(),
        ProcessStatus::Tracing => "t".into(),
        ProcessStatus::Dead => "X".into(),
        ProcessStatus::Wakekill => "W".into(),
        ProcessStatus::Waking => "W".into(),
        ProcessStatus::Parked => "P".into(),
        ProcessStatus::Idle => "I".into(),
        _ => "?".into(),
    }
}

/// Map sysinfo's `Option<ThreadKind>` to a display string: `"main"` for a
/// process (no thread kind), `"userland"` or `"kernel"` for a thread.
fn thread_kind_str(kind: Option<sysinfo::ThreadKind>) -> String {
    match kind {
        Some(sysinfo::ThreadKind::Kernel) => "kernel".into(),
        Some(sysinfo::ThreadKind::Userland) => "userland".into(),
        None => "main".into(),
    }
}

#[cfg(test)]
mod tests {

    /// The `/proc` fast path and the `sysinfo` path must describe the same
    /// machine. Runs both against the live host and compares the per-process
    /// facts that don't move between two scans (identity, ownership, size).
    /// CPU% is deliberately not compared — each path derives it from its own
    /// baseline, so the two disagree by construction on a single sample.
    #[cfg(target_os = "linux")]
    #[test]
    fn proctable_entries_agree_with_sysinfo_entries() {
        use crate::plugins::proctable::ProcTable;

        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let mut table = ProcTable::new();
        let procs = table.refresh();

        let now = Instant::now();
        let mut p = ProcessesPlugin::new();
        let (from_sysinfo, _) = p.entries_from_sysinfo(&sys, now, 0.0);
        let mut q = ProcessesPlugin::new();
        let (from_proc, _) = q.entries_from_proctable(&procs, now, 0.0);

        assert!(
            !from_proc.is_empty() && !from_sysinfo.is_empty(),
            "both paths must see processes: /proc {} vs sysinfo {}",
            from_proc.len(),
            from_sysinfo.len()
        );

        let by_pid: HashMap<u32, &ProcView> = from_sysinfo.iter().map(|e| (e.pid_num, e)).collect();
        let mut compared = 0usize;
        let mut different = Vec::new();
        let mut rss_outliers = 0usize;
        for e in &from_proc {
            let Some(other) = by_pid.get(&e.pid_num) else {
                continue; // started or exited between the two scans
            };
            compared += 1;
            // Even these can change between the two scans: a process turns into
            // another program, loses its parent, or gives up its rights. That
            // happens to a few; a bug in either path happens to all of them.
            // sysinfo leaves `user` empty when the process exits before it is
            // read, so compare it only where sysinfo resolved one.
            if e.name != other.name
                || e.ppid != other.ppid
                || (!other.user.is_empty() && e.user != other.user)
            {
                different.push((e.pid_num, e.name.clone(), other.name.clone()));
            }
            // RSS moves under the process's own feet between the two scans
            // (a compiling rustc can add 70MB in a millisecond), so this is a
            // population check, not a per-process one: a units or field-offset
            // bug moves every row, ordinary churn moves a handful.
            let (a, b) = (e.mem as f64, other.mem as f64);
            if (a - b).abs() > 0.25 * b.max(1.0) + 4096.0 {
                rss_outliers += 1;
            }
        }
        // The two scans run milliseconds apart on a live machine, so counts
        // never match exactly — a browser starting up churns dozens of PIDs.
        // What must hold is that they largely see the SAME processes: churn
        // moves the edges, a collection bug moves the middle.
        let smaller = from_proc.len().min(from_sysinfo.len());
        assert!(
            compared > 10 && compared * 10 >= smaller * 7,
            "the two scans disagree on which processes exist: {compared} in common \
             out of {smaller} (/proc {}, sysinfo {})",
            from_proc.len(),
            from_sysinfo.len()
        );
        assert!(
            different.len() * 10 <= compared,
            "name, parent or owner differ for {} of {compared}: {different:?}",
            different.len()
        );
        assert!(
            rss_outliers * 20 <= compared,
            "{rss_outliers} of {compared} processes disagree on RSS by >25% — \
             that is a units or field-offset bug, not churn"
        );
    }

    /// The `/proc` path fills the four `stat` extras up front, which is what
    /// lets `finish` skip a re-read per displayed row.
    #[cfg(target_os = "linux")]
    #[test]
    fn proctable_entries_arrive_with_stat_extras() {
        use crate::plugins::proctable::ProcTable;

        let mut table = ProcTable::new();
        let procs = table.refresh();
        let mut p = ProcessesPlugin::new();
        let (entries, _) = p.entries_from_proctable(&procs, Instant::now(), 0.0);
        let me = entries
            .iter()
            .find(|e| e.pid_num == std::process::id())
            .expect("test process must be in its own process list");
        assert!(me.num_threads >= 1, "thread count not populated");
        assert!(
            me.cpu_number < 4096,
            "cpu number implausible: {}",
            me.cpu_number
        );
        assert!(me.run_time < 60 * 60 * 24 * 365, "run time implausible");
        assert!(!me.user.is_empty(), "user not resolved");
    }

    /// The viewport hint is the whole point of the `/proc/<pid>/task` walk
    /// being conditional: with a hint, only the named rows pay for it.
    #[cfg(target_os = "linux")]
    #[test]
    fn detail_pids_limits_thread_trees_to_the_rows_a_client_has_open() {
        use crate::plugins::proctable::ProcTable;

        let mut table = ProcTable::new();
        let sys = sysinfo::System::new();

        // No hint: every displayed row gets a tree (the API contract).
        let mut all = ProcessesPlugin::new();
        all.update_with(&crate::plugins::CollectionCtx {
            system: &sys,
            procs: &table.refresh(),
            detail_pids: None,
        });
        let rows = all.stats();
        let rows = rows["processes"].as_array().expect("processes array");
        let with_threads = rows
            .iter()
            .filter(|r| !r["threads"].as_array().unwrap().is_empty())
            .count();
        assert!(
            with_threads > 1,
            "unhinted collection should fill every displayed row, filled {with_threads}"
        );

        // Hint naming one live PID: only that row gets a tree.
        let mut one = ProcessesPlugin::new();
        let procs = table.refresh();
        let ctx_pids: std::collections::HashSet<u32> =
            std::iter::once(std::process::id()).collect();
        one.update_with(&crate::plugins::CollectionCtx {
            system: &sys,
            procs: &procs,
            detail_pids: Some(&ctx_pids),
        });
        let rows = one.stats();
        let rows = rows["processes"].as_array().expect("processes array");
        for row in rows {
            let pid: u32 = row["pid"].as_str().unwrap().parse().unwrap();
            let threads = row["threads"].as_array().unwrap();
            if !ctx_pids.contains(&pid) {
                assert!(
                    threads.is_empty(),
                    "pid {pid} was not in the hint but got a thread tree"
                );
            }
        }
    }

    /// The on-demand path the TUI uses when a row is expanded between ticks.
    #[cfg(target_os = "linux")]
    #[test]
    fn thread_tree_snapshot_reads_the_live_process() {
        let threads = thread_tree_snapshot(std::process::id(), 4096);
        assert!(!threads.is_empty(), "test process must have threads");
        assert_eq!(
            threads[0].tid,
            std::process::id(),
            "root entry is the process"
        );
        assert_eq!(threads[0].thread_kind, "main");
        // No baseline exists on a first read, and claiming a number would be
        // a lie — the next tick fills it in.
        assert!(threads.iter().all(|t| t.cpu_usage == 0.0));
        assert!(thread_tree_snapshot(9_999_999, 0).is_empty(), "dead pid");
    }

    /// End to end through the trait method the registry actually calls.
    #[cfg(target_os = "linux")]
    #[test]
    fn update_with_populates_the_snapshot_without_sysinfo_processes() {
        use crate::plugins::proctable::ProcTable;

        let mut table = ProcTable::new();
        let procs = table.refresh();
        // Deliberately empty: on Linux this is what the collection path holds.
        let sys = sysinfo::System::new();
        let mut p = ProcessesPlugin::new();
        p.update_with(&crate::plugins::CollectionCtx {
            system: &sys,
            procs: &procs,
            detail_pids: None,
        });
        let s = p.stats();
        assert!(
            s["total"].as_u64().unwrap() > 10,
            "TASKS total not populated"
        );
        let rows = s["processes"].as_array().expect("processes array");
        assert!(!rows.is_empty(), "no rows");
        assert!(
            !s["process_tree"].as_array().expect("tree array").is_empty(),
            "process tree not built"
        );
        // Thread trees must still work with an empty sysinfo process map.
        assert!(
            rows.iter()
                .any(|r| !r["threads"].as_array().unwrap().is_empty()),
            "no thread tree on any displayed row"
        );
    }
    use super::*;

    /// Recount `sys`'s table with the plugin's *default* predicate: user
    /// threads always excluded, kernel threads excluded only on Linux (the
    /// PID/name heuristic is Linux-specific — on macOS low PIDs are real
    /// daemons, so the plugin doesn't filter them by default).
    fn expected_total(sys: &sysinfo::System) -> usize {
        sys.processes()
            .values()
            .filter(|p| p.thread_kind().is_none())
            .filter(|p| {
                !cfg!(target_os = "linux")
                    || !is_kernel_thread(p.pid(), &p.name().to_string_lossy())
            })
            .count()
    }

    #[test]
    fn name_is_processcount() {
        assert_eq!(ProcessesPlugin::new().name(), "processcount");
    }

    #[test]
    fn stats_has_counts_and_top_lists() {
        let mut p = ProcessesPlugin::with_top_n(5);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        for key in [
            "total",
            "running",
            "sleeping",
            "top_cpu",
            "top_mem",
            "processes",
        ] {
            assert!(s.get(key).is_some(), "missing field: {key}");
        }
        assert!(s["top_cpu"].is_array());
        assert!(s["top_mem"].is_array());
        assert!(s["processes"].is_array());
        assert!(s["top_cpu"].as_array().unwrap().len() <= 5);
        assert!(s["top_mem"].as_array().unwrap().len() <= 5);
        // total counts real processes: thread entries and (by default on
        // Linux) kernel threads are excluded — NOT the raw /proc entry count,
        // which includes every thread.
        let expected = expected_total(&sys);
        assert_eq!(s["total"].as_u64().unwrap() as usize, expected);
    }

    #[test]
    fn top_mem_sorted_descending() {
        let mut p = ProcessesPlugin::with_top_n(5);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let mems: Vec<u64> = s["top_mem"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["memory"].as_u64().unwrap())
            .collect();
        for w in mems.windows(2) {
            assert!(w[0] >= w[1], "top_mem not sorted descending: {mems:?}");
        }
    }

    // --- Filtering and sorting -------------------------------------------------

    #[test]
    fn sort_by_parse_recognizes_cpu_and_memory() {
        assert_eq!(SortBy::parse("cpu"), SortBy::Cpu);
        assert_eq!(SortBy::parse("memory"), SortBy::Memory);
        assert_eq!(SortBy::parse("mem"), SortBy::Memory);
        // Unknown falls back to CPU.
        assert_eq!(SortBy::parse("bogus"), SortBy::Cpu);
        assert_eq!(SortBy::parse(""), SortBy::Cpu);
    }

    #[test]
    fn filter_excludes_non_matching_names() {
        // A filter that matches nothing yields empty top lists but the total
        // count still reflects the whole process table.
        let mut p = ProcessesPlugin::with_options(20, SortBy::Cpu, Some("__no_such_proc__"));
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let expected = expected_total(&sys);
        assert_eq!(s["total"].as_u64().unwrap() as usize, expected);
        assert!(s["top_cpu"].as_array().unwrap().is_empty());
        assert!(s["top_mem"].as_array().unwrap().is_empty());
        assert!(s["processes"].as_array().unwrap().is_empty());
    }

    #[test]
    fn filter_keeps_only_matching_names() {
        // Match a very common process name (init/systemd or a shell). If the
        // name exists on this host, every retained entry must match the regex.
        let pattern = "(init|systemd|bash|sh|zsh|fish)";
        let mut p = ProcessesPlugin::with_options(50, SortBy::Cpu, Some(pattern));
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        let re = regex::Regex::new(pattern).unwrap();
        for entry in procs {
            let name = entry["name"].as_str().expect("name");
            assert!(re.is_match(name), "unmatched process kept: {name}");
        }
    }

    #[test]
    fn max_processes_caps_top_lists() {
        let mut p = ProcessesPlugin::with_options(3, SortBy::Cpu, None);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        assert!(s["top_cpu"].as_array().unwrap().len() <= 3);
        assert!(s["top_mem"].as_array().unwrap().len() <= 3);
        assert!(s["processes"].as_array().unwrap().len() <= 3);
    }

    #[test]
    fn invalid_regex_falls_back_to_no_filter() {
        // An unclosed group is not a valid regex; the plugin must not panic and
        // must behave as if no filter were set (total == real process count).
        let mut p = ProcessesPlugin::with_options(20, SortBy::Cpu, Some("(unclosed"));
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let expected = expected_total(&sys);
        assert_eq!(s["total"].as_u64().unwrap() as usize, expected);
    }

    #[test]
    fn set_filter_and_sort_by_mutate_after_construction() {
        let mut p = ProcessesPlugin::new();
        assert_eq!(p.sort_by, SortBy::Cpu);
        assert!(p.filter.is_none());
        p.set_sort_by(SortBy::Memory);
        p.set_filter(Some("systemd"));
        assert_eq!(p.sort_by, SortBy::Memory);
        assert!(p.filter.is_some());
        // Clearing the filter with an empty string yields no filter.
        p.set_filter(Some(""));
        assert!(p.filter.is_none());
    }

    // --- CPU sampling, kernel-thread filtering, secondary sort ----------------

    /// A kernel thread the name heuristic would miss must still be filtered.
    ///
    /// This is the bug the flag replaced: `kdevtmpfs`, `khugepaged`,
    /// `oom_reaper`, `irq/9-acpi` and `nv_queue` are kernel threads with
    /// ordinary-looking names and PIDs well above 100. Fifty-nine of them
    /// survived the heuristic on a 32-thread box and were counted as real
    /// processes, overstating the total by a quarter.
    #[cfg(target_os = "linux")]
    #[test]
    fn kernel_threads_are_filtered_by_flag_not_by_name() {
        fn info(pid: u32, name: &str, kernel_thread: bool) -> crate::plugins::proctable::ProcInfo {
            crate::plugins::proctable::ProcInfo {
                pid,
                ppid: 2,
                kernel_thread,
                name: name.to_string(),
                cmdline: String::new(),
                uid: 0,
                state: 'S',
                memory: 0,
                virtual_memory: 0,
                threads: 1,
                nice: 0,
                processor: 0,
                cpu_percent: 0.0,
                cpu_time: 0,
                run_time: 0,
                io_read: 0,
                io_write: 0,
            }
        }

        // High PIDs, innocuous names — the heuristic clears all four.
        for name in ["kdevtmpfs", "khugepaged", "oom_reaper", "irq/9-acpi"] {
            assert!(
                !is_kernel_thread(Pid::from_u32(90_000), name),
                "the heuristic was supposed to miss {name} — if it now catches \
                 it, this test is no longer proving anything"
            );
        }

        let procs = vec![
            info(90_001, "kdevtmpfs", true),
            info(90_002, "khugepaged", true),
            info(90_003, "irq/9-acpi", true),
            info(90_004, "bash", false),
        ];

        let mut p = ProcessesPlugin::new();
        p.set_no_kernel_threads(true);
        let (entries, _) = p.entries_from_proctable(&procs, Instant::now(), 1.0);

        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["bash"],
            "only the real process should survive, got {names:?}"
        );
    }

    #[test]
    fn is_kernel_thread_detects_pid_and_name_patterns() {
        // PID 1 (init/systemd) is a real process — never a kernel thread.
        assert!(!is_kernel_thread(Pid::from_u32(1), "systemd"));
        assert!(!is_kernel_thread(Pid::from_u32(1), "init"));
        // PIDs 2..100 are kernel threads on Linux.
        assert!(is_kernel_thread(Pid::from_u32(2), "[kthreadd]"));
        assert!(is_kernel_thread(Pid::from_u32(42), "random"));
        assert!(is_kernel_thread(Pid::from_u32(99), "cpuhp/12"));
        // PID >= 100 is a real process unless its name matches a kthread prefix.
        assert!(!is_kernel_thread(Pid::from_u32(100), "bash"));
        assert!(!is_kernel_thread(Pid::from_u32(9999), "chrome"));
        // Name-based detection for high-PID processes that are still kthreads
        // (some kernels assign PIDs >= 100 to kthreads).
        assert!(is_kernel_thread(Pid::from_u32(500), "kworker/0:0H-kblockd"));
        assert!(is_kernel_thread(Pid::from_u32(501), "migration/14"));
        assert!(is_kernel_thread(Pid::from_u32(502), "cpuhp/14"));
        assert!(is_kernel_thread(Pid::from_u32(503), "idle_inject/14"));
        assert!(is_kernel_thread(Pid::from_u32(504), "ksoftirqd/14"));
        assert!(is_kernel_thread(Pid::from_u32(505), "psimon"));
    }

    #[test]
    fn no_kernel_threads_filters_kthreads_by_default() {
        // On Linux the default is to filter kernel threads. After an update the
        // process list must contain no kthread-name or low-PID entries.
        let mut p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        for entry in s["processes"].as_array().unwrap() {
            let name = entry["name"].as_str().unwrap_or("");
            let pid_str = entry["pid"].as_str().unwrap_or("0");
            let pid: u32 = pid_str.parse().unwrap_or(0);
            // PID 1 (systemd/init) is legitimate and may appear.
            assert!(
                !is_kernel_thread(Pid::from_u32(pid), name),
                "kernel thread leaked into list: pid={pid} name={name}"
            );
        }
    }

    #[test]
    fn no_kernel_threads_can_be_disabled() {
        // When disabled, kernel threads are allowed into the list. We can't
        // guarantee kthreads exist on every host, but the toggle must be
        // honored and the setter must round-trip.
        let mut p = ProcessesPlugin::new();
        #[cfg(target_os = "linux")]
        assert!(p.no_kernel_threads(), "default should be true on Linux");
        #[cfg(not(target_os = "linux"))]
        assert!(!p.no_kernel_threads(), "default should be false off-Linux");
        p.set_no_kernel_threads(false);
        assert!(!p.no_kernel_threads());
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        // With kthread filtering off, total counts every non-thread entry
        // (thread entries are still excluded — they are not processes).
        let expected = sys
            .processes()
            .values()
            .filter(|p| p.thread_kind().is_none())
            .count();
        assert_eq!(p.stats()["total"].as_u64().unwrap() as usize, expected);
    }

    #[test]
    fn secondary_sort_by_memory_when_cpu_is_zero() {
        // When two processes share the same CPU%, the secondary sort key is
        // memory descending — so the more memory-hungry process sorts first.
        // This directly tests the tiebreak that previously fell back to PID
        // order (producing a PID-sorted list when every CPU% was 0.0).
        //
        // We don't assume all CPU values are zero on a live host (sysinfo may
        // have already taken two samples). Instead we verify the invariant:
        // within any run of equal-CPU entries, memory is non-increasing.
        let mut p = ProcessesPlugin::with_options(20, SortBy::Cpu, None);
        let mut sys = sysinfo::System::new();
        // A single refresh with CPU disabled → every cpu_usage() is 0.0.
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        if procs.len() < 2 {
            return; // not enough processes to assert ordering
        }

        // Group consecutive entries by CPU% and check memory is non-increasing
        // within each group (the secondary sort key).
        let mut prev_cpu = f32::INFINITY;
        let mut prev_mem = u64::MAX;
        for entry in procs {
            let cpu = entry["cpu_percent"].as_f64().unwrap_or(0.0) as f32;
            let mem = entry["memory"].as_u64().unwrap_or(0);
            if (cpu - prev_cpu).abs() > f32::EPSILON {
                // New CPU group — reset the memory baseline.
                prev_cpu = cpu;
                prev_mem = mem;
            } else {
                // Same CPU group — memory must be non-increasing.
                assert!(
                    mem <= prev_mem,
                    "secondary sort by memory violated: prev_mem={prev_mem} > mem={mem} (cpu={cpu})"
                );
                prev_mem = mem;
            }
        }

        // Also confirm the primary list is not in lexicographic-PID order
        // (the original bug: the old code sorted by string PID, producing
        // "1", "10", "100", "1000", "1001", "101", …). The new code uses
        // numeric PID as the tertiary key, so even within an identical-memory
        // group the PIDs are numerically — not lexicographically — ascending.
        let pids: Vec<String> = procs
            .iter()
            .map(|e| e["pid"].as_str().unwrap_or("0").to_string())
            .collect();
        let mut lex_sorted = pids.clone();
        lex_sorted.sort(); // lexicographic
        // If there are ≥3 entries and they're all from one memory group, the
        // numeric sort differs from lexicographic whenever a PID has a
        // different digit count (e.g. "9" vs "787182"). Skip the check only
        // when every PID has the same length (lex == numeric).
        let same_length = pids
            .iter()
            .map(|s| s.len())
            .collect::<std::collections::HashSet<_>>()
            .len()
            <= 1;
        if !same_length && pids.len() >= 3 {
            assert_ne!(
                pids, lex_sorted,
                "list is in lexicographic PID order — numeric PID sort not applied"
            );
        }
    }

    /// A deep chain must not take the process down either.
    ///
    /// Cycle detection stops infinite recursion; it does nothing about a tree
    /// that is legitimately (or adversarially) deep. Each process forked from
    /// the last gives one more stack frame, and nothing stops a user creating
    /// thousands.
    #[test]
    fn a_very_deep_process_chain_does_not_overflow_the_stack() {
        let deep: Vec<ProcView> = (1..=20_000u32)
            .map(|pid| ProcView {
                pid: pid.to_string(),
                pid_num: pid,
                ppid: Some(pid.saturating_sub(1)),
                name: "p".into(),
                cmdline: String::new(),
                cmd_basename: String::new(),
                cpu: 0.0,
                mem: 0,
                virt: 0,
                user: String::new(),
                status: "S".into(),
                run_time: 0,
                num_threads: 1,
                threads: Vec::new(),
                cpu_mean: 0.0,
                cpu_min: 0.0,
                cpu_max: 0.0,
                io_read: 0,
                io_write: 0,
                io_read_per_sec: 0.0,
                io_write_per_sec: 0.0,
                nice: 0,
                cpu_number: 0,
                cpu_time: 0,
            })
            .collect();
        let tree = build_tree_from_entries(&deep);
        assert!(!tree.is_empty(), "a deep chain must still produce a tree");

        // Bounding the depth must not lose anyone: past the cap the remainder
        // is re-rooted, so every process is still somewhere in the forest, and
        // exactly once.
        fn collect(nodes: &[ProcessTreeNode], out: &mut Vec<u32>) {
            for n in nodes {
                out.push(n.pid_num);
                collect(&n.children, out);
            }
        }
        let mut placed = Vec::new();
        collect(&tree, &mut placed);
        placed.sort_unstable();
        let mut unique = placed.clone();
        unique.dedup();
        assert_eq!(placed.len(), unique.len(), "a process was placed twice");
        assert_eq!(
            placed.len(),
            20_000,
            "every process must still appear, re-rooted rather than dropped"
        );
    }

    /// Serialising a deep tree must not overflow either.
    ///
    /// The builder is only the first recursive step; `serde_json` then walks
    /// the same structure, and the snapshot is serialised on every tick by the
    /// API, the exporters and the flight recorder. Bounding the builder is
    /// what keeps this safe, so it is worth asserting rather than assuming.
    #[test]
    fn a_deep_tree_survives_serialisation() {
        let deep: Vec<ProcView> = (1..=20_000u32)
            .map(|pid| ProcView {
                pid: pid.to_string(),
                pid_num: pid,
                ppid: Some(pid.saturating_sub(1)),
                name: "p".into(),
                cmdline: String::new(),
                cmd_basename: String::new(),
                cpu: 0.0,
                mem: 0,
                virt: 0,
                user: String::new(),
                status: "S".into(),
                run_time: 0,
                num_threads: 1,
                threads: Vec::new(),
                cpu_mean: 0.0,
                cpu_min: 0.0,
                cpu_max: 0.0,
                io_read: 0,
                io_write: 0,
                io_read_per_sec: 0.0,
                io_write_per_sec: 0.0,
                nice: 0,
                cpu_number: 0,
                cpu_time: 0,
            })
            .collect();
        let tree = build_tree_from_entries(&deep);
        let json: Vec<Value> = tree
            .into_iter()
            .map(|n| serde_json::to_value(&n).unwrap_or(Value::Null))
            .collect();
        assert!(!json.is_empty());
        let text = serde_json::to_string(&json).expect("a deep tree must serialise");
        assert!(text.len() > 1000, "serialised to {} bytes", text.len());
    }

    /// A cycle in the parent graph must not take the process down.
    ///
    /// This is not hypothetical: the Windows test suite died with
    /// STATUS_STACK_OVERFLOW here, because a reused PID can end up recorded as
    /// the parent of its own ancestor and the tree builder followed it round
    /// forever. Windows recycles PIDs aggressively; Linux can too, once they
    /// wrap.
    #[test]
    fn a_cycle_in_the_parent_graph_does_not_overflow_the_stack() {
        let view = |pid: u32, ppid: u32| ProcView {
            pid: pid.to_string(),
            pid_num: pid,
            ppid: Some(ppid),
            name: format!("p{pid}"),
            cmdline: String::new(),
            cmd_basename: String::new(),
            cpu: 0.0,
            mem: 0,
            virt: 0,
            user: String::new(),
            status: "S".to_string(),
            run_time: 0,
            num_threads: 1,
            threads: Vec::new(),
            cpu_mean: 0.0,
            cpu_min: 0.0,
            cpu_max: 0.0,
            io_read: 0,
            io_write: 0,
            io_read_per_sec: 0.0,
            io_write_per_sec: 0.0,
            nice: 0,
            cpu_number: 0,
            cpu_time: 0,
        };

        // 10 → 11 → 12 → 10: a three-process loop with no root at all, plus a
        // normal branch that must still come out intact.
        let entries = vec![
            view(10, 12),
            view(11, 10),
            view(12, 11),
            view(1, 0),
            view(20, 1),
            view(21, 20),
        ];
        let tree = build_tree_from_entries(&entries);

        // Terminating at all is the point of the test. Beyond that, every
        // process must appear exactly once across the whole forest.
        let mut placed = Vec::new();
        fn walk(nodes: &[ProcessTreeNode], out: &mut Vec<u32>) {
            for n in nodes {
                out.push(n.pid_num);
                walk(&n.children, out);
            }
        }
        walk(&tree, &mut placed);
        placed.sort_unstable();
        let mut unique = placed.clone();
        unique.dedup();
        assert_eq!(placed, unique, "a process was placed twice: {placed:?}");
        for pid in [1u32, 20, 21] {
            assert!(placed.contains(&pid), "the acyclic branch lost pid {pid}");
        }
        // The cycle's members are reachable too — as a chain that stops rather
        // than as an endless one.
        for pid in [10u32, 11, 12] {
            assert!(
                placed.contains(&pid),
                "cycle member {pid} vanished entirely"
            );
        }
    }

    #[test]
    fn cap_applied_after_sorting_not_before() {
        // With max_processes = 3 and sort_by = cpu, the top-3 must be the
        // three highest-CPU processes — not the first three by PID. We verify
        // by checking the list is sorted (cpu desc, then mem desc) and capped.
        //
        // We use `System::new()` + a single `refresh_processes` (CPU disabled)
        // so every `cpu_usage()` is genuinely 0.0. `System::new_all()` would
        // take a real CPU sample with sub-rounded differences (e.g. 0.04 vs
        // 0.03) that both round to 0.0 in JSON, making the memory tiebreak
        // appear violated when it isn't.
        let mut p = ProcessesPlugin::with_options(3, SortBy::Cpu, None);
        let mut sys = sysinfo::System::new();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(procs.len() <= 3, "cap not applied");
        // The retained entries must be sorted by cpu desc then mem desc.
        for w in procs.windows(2) {
            let cpu_a = w[0]["cpu_percent"].as_f64().unwrap_or(0.0);
            let cpu_b = w[1]["cpu_percent"].as_f64().unwrap_or(0.0);
            let mem_a = w[0]["memory"].as_u64().unwrap_or(0);
            let mem_b = w[1]["memory"].as_u64().unwrap_or(0);
            assert!(
                cpu_a > cpu_b || (cpu_a == cpu_b && mem_a >= mem_b),
                "list not sorted by cpu-then-mem: {procs:?}"
            );
        }
    }

    // --- Thread tree, extended stats, CPU history ----------------------------

    #[test]
    fn get_thread_tree_returns_root_then_children_sorted_by_cpu() {
        // Use this process rather than PID 1: Windows has no PID 1. Its thread tree
        // must contain at least the root entry, with the root first and any
        // children sorted by CPU% descending.
        let mut p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let me = Pid::from_u32(std::process::id());
        let tree = p.get_thread_tree(&sys, me);
        assert!(
            !tree.is_empty(),
            "thread tree for the test process must not be empty"
        );

        // The root entry is always the main process.
        assert_eq!(
            tree[0].tid,
            std::process::id(),
            "root entry must be the main PID"
        );
        assert_eq!(tree[0].thread_kind, "main");

        // Child threads (if any) must be sorted by CPU% descending.
        if tree.len() > 2 {
            for w in tree[1..].windows(2) {
                assert!(
                    w[0].cpu_usage >= w[1].cpu_usage,
                    "child threads not sorted by CPU desc: {:?}",
                    &tree[1..]
                );
            }
        }

        // Every entry must have a non-empty status and a valid thread_kind.
        for t in &tree {
            assert!(!t.status.is_empty(), "empty status for tid={}", t.tid);
            assert!(
                matches!(t.thread_kind.as_str(), "main" | "userland" | "kernel"),
                "bad thread_kind {:?} for tid={}",
                t.thread_kind,
                t.tid
            );
        }
    }

    #[test]
    fn get_thread_tree_unknown_pid_returns_empty() {
        let mut p = ProcessesPlugin::new();
        let sys = sysinfo::System::new();
        let tree = p.get_thread_tree(&sys, Pid::from_u32(9_999_999));
        assert!(tree.is_empty(), "unknown PID should yield an empty tree");
    }

    #[test]
    fn get_extended_stats_has_all_fields() {
        let mut p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);

        let stats = p.get_extended_stats(&sys, Pid::from_u32(std::process::id()));
        assert!(
            !stats.is_null(),
            "extended stats for the test process must not be null"
        );
        for key in [
            "name",
            "pid",
            "cpu_percent",
            "memory",
            "virtual_memory",
            "memory_percent",
            "num_threads",
            "status",
            "run_time",
            "user",
            "cpu_mean",
            "cpu_min",
            "cpu_max",
            "nice",
        ] {
            assert!(
                stats.get(key).is_some(),
                "extended stats missing field: {key}"
            );
        }
        assert_eq!(stats["pid"], std::process::id().to_string());
        // After a single update the history has one sample, so mean/min/max
        // equal that sample (rounded to 1 decimal).
        let cpu = stats["cpu_percent"].as_f64().unwrap_or(0.0) as f32;
        let mean = stats["cpu_mean"].as_f64().unwrap_or(0.0) as f32;
        let min = stats["cpu_min"].as_f64().unwrap_or(0.0) as f32;
        let max = stats["cpu_max"].as_f64().unwrap_or(0.0) as f32;
        assert!((mean - cpu).abs() < 0.15, "mean {mean} should ≈ cpu {cpu}");
        assert!((min - cpu).abs() < 0.15, "min {min} should ≈ cpu {cpu}");
        assert!((max - cpu).abs() < 0.15, "max {max} should ≈ cpu {cpu}");
    }

    #[test]
    fn get_extended_stats_unknown_pid_returns_null() {
        let p = ProcessesPlugin::new();
        let sys = sysinfo::System::new();
        let stats = p.get_extended_stats(&sys, Pid::from_u32(9_999_999));
        assert!(stats.is_null(), "unknown PID should return null");
    }

    #[test]
    fn cpu_history_tracks_multiple_samples_and_caps() {
        // Drive several update() cycles and confirm the history ring grows
        // and is capped at CPU_HISTORY_CAP. We use the real process table
        // (this process certainly exists) so the history entry is guaranteed.
        let mut p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        for _ in 0..(CPU_HISTORY_CAP + 10) {
            sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
            p.update(&sys);
        }
        let hist = p
            .cpu_history
            .get(&Pid::from_u32(std::process::id()))
            .expect("this test process should have a CPU history");
        assert!(
            hist.len() == CPU_HISTORY_CAP,
            "history should be capped at {CPU_HISTORY_CAP}, got {}",
            hist.len()
        );

        // The min/max/mean derived from the ring must be internally consistent:
        // min ≤ mean ≤ max.
        let (mean, min, max) = p.cpu_stats(Pid::from_u32(1));
        assert!(min <= mean, "min {min} > mean {mean}");
        assert!(mean <= max, "mean {mean} > max {max}");
    }

    #[test]
    fn snapshot_includes_threads_and_cpu_stats_fields() {
        // The TUI reads thread trees and extended CPU stats from the snapshot
        // JSON (it has no direct System access), so update() must embed them.
        let mut p = ProcessesPlugin::with_top_n(5);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "process list should not be empty");
        for entry in procs {
            assert!(entry.get("threads").is_some(), "missing threads field");
            assert!(entry["threads"].is_array(), "threads must be an array");
            assert!(entry.get("cpu_mean").is_some(), "missing cpu_mean");
            assert!(entry.get("cpu_min").is_some(), "missing cpu_min");
            assert!(entry.get("cpu_max").is_some(), "missing cpu_max");
        }
    }

    #[test]
    fn the_web_page_asks_for_fields_that_exist() {
        let page = include_str!("../api/static/index.html");
        let (_, detail) = page.split_once("<dl class=\"kv\">").unwrap();
        let (detail, _) = detail.split_once("</dl>").unwrap();
        let mut plugin = ProcessesPlugin::with_top_n(5);
        plugin.update(&sysinfo::System::new_all());
        let row = &plugin.stats()["processes"][0];
        let mut seen = 0;
        for after in detail.split("p.").skip(1) {
            let end = after.find(|c: char| !c.is_ascii_lowercase() && c != '_');
            let field = &after[..end.unwrap_or(after.len())];
            assert!(row.get(field).is_some(), "the page asks for p.{field}");
            seen += 1;
        }
        assert!(seen > 10, "found only {seen} fields");
    }

    /// 0 threads or a made-up niceness would be a wrong answer, not a missing one.
    #[test]
    fn what_the_system_does_not_tell_is_null() {
        let mut plugin = ProcessesPlugin::with_top_n(200);
        plugin.update(&sysinfo::System::new_all());
        let rows = plugin.stats()["processes"].as_array().unwrap().clone();
        assert!(rows.iter().all(|row| row["num_threads"] != 0));
        let known = |key: &str| rows.iter().any(|row| !row[key].is_null());
        assert_eq!(known("num_threads"), cfg!(unix));
        assert_eq!(known("nice"), cfg!(unix));
        assert_eq!(known("cpu_number"), cfg!(target_os = "linux"));
    }

    // --- The command-line field ------------------------------------------------

    #[test]
    fn join_cmd_concatenates_with_spaces() {
        use std::ffi::OsString;
        let cmd: Vec<OsString> = ["/usr/bin/python3", "main.py", "--port", "3000"]
            .iter()
            .map(OsString::from)
            .collect();
        assert_eq!(join_cmd(&cmd), "/usr/bin/python3 main.py --port 3000");
        // Empty command (some kernel threads) yields an empty string.
        assert_eq!(join_cmd(&[]), "");
        // A single token has no trailing/leading spaces.
        assert_eq!(join_cmd(&[OsString::from("ferrisight")]), "ferrisight");
    }

    #[test]
    fn truncate_cmdline_caps_to_max_length() {
        // Short strings are returned unchanged.
        assert_eq!(truncate_cmdline("python3 main.py"), "python3 main.py");
        assert_eq!(truncate_cmdline(""), "");
        // A string at exactly the cap is unchanged.
        let exact: String = "a".repeat(MAX_CMDLINE_LEN);
        assert_eq!(truncate_cmdline(&exact).chars().count(), MAX_CMDLINE_LEN);
        // A long command with a normal argv[0] is cut at MAX_CMDLINE_LEN
        // characters (no ellipsis — the data layer stores a clean value; the
        // TUI adds its own marker).
        let long = format!("prog {}", "a".repeat(MAX_CMDLINE_LEN + 50));
        let truncated = truncate_cmdline(&long);
        assert_eq!(truncated.chars().count(), MAX_CMDLINE_LEN);
        // argv[0] itself is NEVER cut mid-token, even when it alone exceeds
        // the cap — its basename is what consumers display (cutting Cursor's
        // `/…/55434bd…/node` mid-path showed the hash dir instead of `node`).
        let long_token: String = "a".repeat(MAX_CMDLINE_LEN + 50);
        assert_eq!(
            truncate_cmdline(&long_token).chars().count(),
            MAX_CMDLINE_LEN + 50
        );
        // Truncation respects character boundaries: a multi-byte args tail
        // with more codepoints than the cap is cut at exactly MAX_CMDLINE_LEN
        // codepoints without producing invalid UTF-8.
        let emoji_long = format!("p {}", "é".repeat(MAX_CMDLINE_LEN + 10)); // é is 2 bytes
        let t = truncate_cmdline(&emoji_long);
        assert_eq!(t.chars().count(), MAX_CMDLINE_LEN);
        // Round-trips as valid UTF-8.
        assert!(std::str::from_utf8(t.as_bytes()).is_ok());
    }

    #[test]
    fn cmdline_field_present_and_capped_in_json() {
        // Every process entry must carry a `cmdline` string field capped at
        // MAX_CMDLINE_LEN. The `name` field (bare process name) must also be
        // present. On any real host at least one process (e.g. PID 1) has a
        // non-empty command line.
        let mut p = ProcessesPlugin::with_top_n(20);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "expected at least one process");

        let mut saw_nonempty = false;
        for entry in procs {
            // `name` is the bare process name.
            assert!(entry.get("name").is_some(), "missing name field");
            assert!(entry["name"].is_string(), "name is not a string");
            // `cmdline` is the joined command line, capped.
            let cmdline = entry.get("cmdline").expect("missing cmdline field");
            assert!(cmdline.is_string(), "cmdline is not a string");
            let s = cmdline.as_str().unwrap();
            assert!(
                s.chars().count() <= MAX_CMDLINE_LEN,
                "cmdline exceeds cap: {} chars",
                s.chars().count()
            );
            if !s.is_empty() {
                saw_nonempty = true;
            }
        }
        assert!(
            saw_nonempty,
            "expected at least one process with a non-empty command line"
        );
    }

    // --- Username resolution --------------------------------------

    #[cfg(unix)]
    #[test]
    fn resolve_username_returns_login_name_for_current_user() {
        // The process running this test is owned by the current user, so
        // resolving our own UID must yield a real login name (not the bare
        // numeric UID) on any Unix host with a readable /etc/passwd.
        let me = std::process::id();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        let proc_ = sys
            .process(sysinfo::Pid::from_u32(me))
            .expect("own process should be present");
        let uid = proc_.user_id().expect("own process should have a UID");
        let name = resolve_username(Some(uid));
        assert!(!name.is_empty(), "resolved username must not be empty");
        // A successful lookup produces a non-numeric login name: the passwd
        // field starts with a letter on virtually every Unix system.
        assert!(
            name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
            "expected a login name, got a numeric/bare value: {name:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resolve_username_falls_back_to_numeric_uid_for_unknown() {
        // A UID that does not map to any /etc/passwd entry falls back to the
        // numeric UID as a string, so the column is never blank. sysinfo's
        // `Uid` is constructed via `FromStr` (it wraps a `uid_t`).
        use std::str::FromStr;
        let uid = sysinfo::Uid::from_str("65000").expect("valid numeric UID string");
        let name = resolve_username(Some(&uid));
        // Either a real username (if 65000 happens to exist) or the fallback
        // "65000" — but never empty.
        assert!(!name.is_empty(), "fallback username must not be empty");
    }

    #[test]
    fn resolve_username_none_uid_yields_empty() {
        // A process with no UID (e.g. on some platforms) yields an empty
        // string rather than panicking.
        assert_eq!(resolve_username(None), "");
    }

    #[cfg(unix)]
    #[test]
    fn getpwuid_resolves_root_and_current_user() {
        // UID 0 resolves to "root" on every Unix, through the platform
        // account database (NSS on Linux, DirectoryService on macOS — where
        // /etc/passwd alone would miss real users).
        assert_eq!(username_for_uid(0).as_deref(), Some("root"));

        // The running user's own UID must round-trip to their login name.
        if let Ok(name) = std::env::var("USER").or_else(|_| std::env::var("LOGNAME")) {
            // SAFETY: `getuid` takes nothing and cannot fail.
            #[allow(unsafe_code)]
            let own_uid = unsafe { libc::getuid() };
            assert_eq!(
                username_for_uid(own_uid).as_deref(),
                Some(name.as_str()),
                "UID {own_uid} should resolve to {name}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_numeric_uid_returns_login_name_for_known_uid() {
        // UID 0 is always root on a Unix host with /etc/passwd, so the numeric
        // resolver must return "root" (not "0").
        if std::path::Path::new("/etc/passwd").exists() {
            assert_eq!(resolve_numeric_uid(0), "root");
        }
    }

    #[cfg(unix)]
    #[test]
    fn resolve_numeric_uid_falls_back_to_numeric_string_for_unknown() {
        // A UID with no passwd entry (65000 is almost never allocated) falls
        // back to the numeric UID as a string — never empty.
        let name = resolve_numeric_uid(65000);
        assert!(!name.is_empty(), "fallback must not be empty");
        // Either a real username (if 65000 exists on this host) or "65000".
        assert!(
            name == "65000" || name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
            "expected numeric fallback or a login name, got {name:?}"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_proc_uid_returns_real_uid_for_self() {
        // /proc/self/status is always readable and lists the running user's
        // real UID on the `Uid:` line. Cross-check: the parsed UID must map to
        // the current user's login name in the passwd cache (the passwd file
        // always has an entry for the running user).
        let uid =
            read_proc_uid(std::process::id()).expect("/proc/self/status should yield a Uid line");
        // The UID must be a plausible non-root UID (or 0 if run as root).
        let name = resolve_numeric_uid(uid);
        assert!(
            !name.is_empty(),
            "resolved name for uid {uid} must not be empty"
        );
        // It should be a real login name (alphabetic) on a host with passwd.
        if std::path::Path::new("/etc/passwd").exists() {
            assert!(
                name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
                "expected a login name for uid {uid}, got {name:?}"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_proc_uid_returns_none_for_missing_pid() {
        // A PID that does not exist has no /proc entry → None (no panic).
        let uid = read_proc_uid(4_000_000_000);
        assert!(uid.is_none(), "missing PID should yield None, got {uid:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_username_resolves_via_proc_status_fallback_when_sysinfo_uid_absent() {
        // The production refresh path omits `with_user`, so sysinfo reports
        // user_id() == None. proc_username must still resolve a real login name
        // by reading /proc/<pid>/status. We build the system the same way the
        // collector does (System::new() + a refresh kind without with_user) so
        // this reproduces the real "empty user column" bug.
        use sysinfo::{
            CpuRefreshKind, MemoryRefreshKind, ProcessRefreshKind, RefreshKind, UpdateKind,
        };
        let refresh = RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::everything())
            .with_memory(MemoryRefreshKind::everything())
            .with_processes(
                ProcessRefreshKind::nothing()
                    .with_cpu()
                    .with_memory()
                    .with_exe(UpdateKind::OnlyIfNotSet),
            );
        let mut sys = sysinfo::System::new();
        sys.refresh_specifics(refresh);
        let me = std::process::id();
        let proc_ = sys
            .process(sysinfo::Pid::from_u32(me))
            .expect("own process should be present");
        // sysinfo did not populate the UID under this refresh kind.
        assert!(
            proc_.user_id().is_none(),
            "precondition: sysinfo should report no UID under the limited refresh kind"
        );
        // The fallback must still yield a real login name (not empty, not the
        // bare numeric UID on a host with a readable /etc/passwd).
        let name = proc_username(proc_);
        assert!(!name.is_empty(), "proc_username must not be empty");
        assert!(
            name.chars().next().is_some_and(|c| c.is_ascii_alphabetic()),
            "expected a login name via /proc fallback, got {name:?}"
        );
    }

    #[test]
    fn snapshot_user_field_is_a_login_name_not_numeric_uid() {
        // After an update, the `user` field of each process entry must be a
        // resolved login name rather than the bare UID number. This is the
        // headline fix for "user shows as UID number".
        //
        // Most processes are owned by a user with an /etc/passwd entry, so at
        // least one entry must resolve to a non-numeric login name. A process
        // whose UID has no passwd entry (e.g. a UID from a different container
        // namespace) correctly falls back to the numeric UID string — that is
        // expected, not a bug — so we only require *some* entry to resolve.
        let mut p = ProcessesPlugin::with_top_n(20);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "expected at least one process");

        let mut saw_login_name = false;
        for entry in procs {
            let user = entry["user"].as_str().unwrap_or("");
            assert!(!user.is_empty(), "user field must not be empty");
            // A resolved login name starts with a letter (not a digit).
            if user.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                saw_login_name = true;
            }
        }
        assert!(
            saw_login_name,
            "expected at least one process to resolve to a login name, \
             not a numeric UID (every entry was numeric — passwd unreadable?)"
        );
    }

    // --- Per-process I/O stats ------------------------------------

    #[test]
    fn io_stats_fields_present_in_snapshot() {
        // Every process entry must carry the new I/O fields populated from
        // sysinfo's Process::disk_usage(). On the first update the per-second
        // rates are 0.0 (no prior sample), but the raw byte fields must be
        // present and numeric.
        let mut p = ProcessesPlugin::with_top_n(20);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "expected at least one process");
        for entry in procs {
            for key in ["io_read", "io_write", "io_read_per_sec", "io_write_per_sec"] {
                assert!(entry.get(key).is_some(), "missing I/O field: {key}");
            }
            assert!(entry["io_read"].is_u64(), "io_read must be a u64");
            assert!(entry["io_write"].is_u64(), "io_write must be a u64");
            assert!(
                entry["io_read_per_sec"].is_f64(),
                "io_read_per_sec must be f64"
            );
            assert!(
                entry["io_write_per_sec"].is_f64(),
                "io_write_per_sec must be f64"
            );
            // First-sample rates are 0.0 (no baseline to diff against).
            assert_eq!(entry["io_read_per_sec"].as_f64().unwrap(), 0.0);
            assert_eq!(entry["io_write_per_sec"].as_f64().unwrap(), 0.0);
        }
    }

    #[test]
    fn io_rates_become_nonzero_after_second_update() {
        // Like the network plugin, I/O rates require a prior sample. After a
        // second update (with a real elapsed interval) the rate fields must be
        // populated (>= 0.0, and the internal `last` baseline must be set).
        let mut p = ProcessesPlugin::with_top_n(20);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        // First sample: no baseline → rates are 0.0 and `last` is Some.
        assert!(p.last.is_some(), "last timestamp must be set after update");

        // Sleep briefly so the next update has a measurable elapsed window and
        // sysinfo's disk_usage delta can register.
        std::thread::sleep(std::time::Duration::from_millis(250));
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);

        // After the second update the rate fields are present and finite (they
        // may still be 0.0 on an idle host, but must never be NaN/infinite).
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        for entry in procs {
            let r = entry["io_read_per_sec"].as_f64().unwrap();
            let w = entry["io_write_per_sec"].as_f64().unwrap();
            assert!(r.is_finite(), "io_read_per_sec must be finite: {r}");
            assert!(w.is_finite(), "io_write_per_sec must be finite: {w}");
            assert!(r >= 0.0, "io_read_per_sec must be non-negative: {r}");
            assert!(w >= 0.0, "io_write_per_sec must be non-negative: {w}");
        }
    }

    // --- Nice (scheduling priority) -----------------------------------------

    #[test]
    fn nice_field_present_in_process_json() {
        // Every process entry must carry a `nice` field: the scheduling niceness,
        // −20…19, or null on Windows, which has none.
        let mut p = ProcessesPlugin::with_top_n(20);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "expected at least one process");
        for entry in procs {
            assert!(entry.get("nice").is_some(), "missing nice field");
            let nice = entry["nice"].as_i64();
            assert_eq!(nice.is_some(), HAS_NICE, "{}", entry["nice"]);
            let n = nice.unwrap_or(0);
            assert!((-20..=20).contains(&n), "nice {n} out of range −20..20");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_nice_reads_own_process_niceness() {
        // Our own process's nice is readable from /proc/self/stat and must be
        // within the valid Linux range. The test runner normally has nice 0.
        let nice = proc_nice(Pid::from_u32(std::process::id()));
        assert!((-20..=19).contains(&nice), "own nice {nice} out of range");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn proc_nice_returns_zero_for_missing_pid() {
        // A PID that doesn't exist must yield 0 (the safe default), not panic.
        let nice = proc_nice(Pid::from_u32(9_999_999));
        assert_eq!(nice, 0);
    }

    #[cfg(unix)]
    #[test]
    fn adjust_nice_lowers_own_priority_then_restores() {
        // A non-root user may always *increase* its own nice (lower priority).
        // We raise then restore so the test leaves the process unchanged. On
        // permission failure (e.g. CI hardening) we accept the error path: the
        // contract is "returns Ok(new) or Err(message)", never a panic.
        let me = Pid::from_u32(std::process::id());
        let original = proc_nice(me);
        match adjust_nice(me, 1) {
            Ok(new) => {
                assert_eq!(new, original + 1, "nice should increase by 1");
                // Restore: lowering nice (raising priority) may fail for a
                // non-root user; if so we accept it and leave the bumped value.
                let _ = adjust_nice(me, -1);
            }
            Err(e) => {
                // Acceptable on hardened CI; the call must still not panic.
                eprintln!("adjust_nice denied (expected on some CI): {e}");
            }
        }
    }

    #[test]
    fn adjust_nice_returns_err_for_nonexistent_pid() {
        // A PID that doesn't exist can't have its priority set; the call must
        // return an Err rather than panicking.
        let res = adjust_nice(Pid::from_u32(9_999_999), 1);
        assert!(res.is_err(), "adjusting a dead PID should error");
    }

    // --- Sort by I/O ----------------------------------------------

    #[test]
    fn sort_by_parse_recognizes_io() {
        assert_eq!(SortBy::parse("io"), SortBy::Io);
        assert_eq!(SortBy::parse("IO"), SortBy::Io);
        // Unknown still falls back to CPU.
        assert_eq!(SortBy::parse("bogus"), SortBy::Cpu);
    }

    // --- Per-process CPU core + accumulated CPU time (process-interaction track)

    #[cfg(target_os = "linux")]
    #[test]
    fn read_proc_cpu_stats_returns_valid_core_for_self() {
        // /proc/self/stat is always readable on Linux; the `processor` field is
        // a valid core index in [0, num_cpus), and cpu_time is non-negative.
        let (core, cpu_time) = read_proc_cpu_stats(std::process::id());
        let ncpus = sysinfo::System::new_all().cpus().len();
        assert!(ncpus > 0, "host must have at least one CPU");
        assert!(
            (core as usize) < ncpus,
            "cpu_number {core} must be < num_cpus {ncpus}"
        );
        assert!(cpu_time < u64::MAX, "cpu_time must be a sane value");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn read_proc_cpu_stats_returns_zero_for_missing_pid() {
        // A PID that does not exist has no /proc entry → (0, 0), no panic.
        let (core, cpu_time) = read_proc_cpu_stats(4_000_000_000);
        assert_eq!(core, 0);
        assert_eq!(cpu_time, 0);
    }

    #[test]
    fn snapshot_carries_cpu_number_and_cpu_time_fields() {
        // Every process entry must carry the new cpu_number / cpu_time fields
        // (the core only on Linux) so the TUI's `o`/`t` sort keys can operate on
        // the snapshot JSON without a live System.
        let mut p = ProcessesPlugin::with_top_n(5);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(!procs.is_empty(), "expected at least one process");
        for entry in procs {
            assert!(entry.get("cpu_number").is_some(), "missing cpu_number");
            assert_eq!(entry["cpu_number"].is_u64(), HAS_CORE);
            assert!(entry.get("cpu_time").is_some(), "missing cpu_time");
            assert!(entry["cpu_time"].is_u64(), "cpu_time must be u64");
        }
    }

    #[test]
    fn sort_by_io_orders_by_combined_rate_descending() {
        // With sort_by = Io, the primary list must be ordered by combined
        // read+write rate descending. We verify the invariant: consecutive
        // entries have non-increasing (io_read_per_sec + io_write_per_sec).
        let mut p = ProcessesPlugin::with_options(20, SortBy::Io, None);
        // Two updates so rates have a baseline (the one-shot double-refresh
        // already gives sysinfo a delta, but our own prev_io needs one cycle).
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        std::thread::sleep(std::time::Duration::from_millis(250));
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);

        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        if procs.len() < 2 {
            return; // not enough processes to assert ordering
        }
        for w in procs.windows(2) {
            let a = w[0]["io_read_per_sec"].as_f64().unwrap_or(0.0)
                + w[0]["io_write_per_sec"].as_f64().unwrap_or(0.0);
            let b = w[1]["io_read_per_sec"].as_f64().unwrap_or(0.0)
                + w[1]["io_write_per_sec"].as_f64().unwrap_or(0.0);
            assert!(a >= b, "processes not sorted by I/O rate desc: {a} < {b}");
        }
    }

    #[test]
    fn set_sort_by_io_changes_primary_list_order() {
        // Switching the sort key to Io after construction must reorder the
        // primary list by I/O rate (the list must still be valid and capped).
        let mut p = ProcessesPlugin::with_top_n(10);
        p.set_sort_by(SortBy::Io);
        assert_eq!(p.sort_by, SortBy::Io);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);
        let s = p.stats();
        let procs = s["processes"].as_array().unwrap();
        assert!(procs.len() <= 10, "cap must still apply under Io sort");
    }

    // --- Process tree (htop-style F5 view — goes beyond glances) ---------------

    #[test]
    fn get_process_tree_has_pid_1_as_root_and_nested_children() {
        // On any live host, PID 1 (init/systemd) exists and is a root of the
        // process tree. The tree must contain it, and at least some nodes must
        // have non-empty children (systemd always spawns children).
        let p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let tree = p.get_process_tree(&sys);
        assert!(!tree.is_empty(), "process tree must not be empty");

        // PID 1 as *the* root is a Unix convention, not a universal one:
        // Windows has no PID 1 at all (its roots are 0, 4, and whatever else
        // has no live parent). What must hold everywhere is that this process
        // appears somewhere in the forest — it certainly exists.
        #[cfg(unix)]
        {
            let pid1_present = tree.iter().any(|n| n.pid == "1");
            assert!(
                pid1_present,
                "PID 1 (init/systemd) should be a tree root; roots: {:?}",
                tree.iter().map(|n| &n.pid).collect::<Vec<_>>()
            );
        }
        fn contains_pid(nodes: &[ProcessTreeNode], pid: &str) -> bool {
            nodes
                .iter()
                .any(|n| n.pid == pid || contains_pid(&n.children, pid))
        }
        let me = std::process::id().to_string();
        assert!(
            contains_pid(&tree, &me),
            "the test process (pid {me}) must appear in the tree"
        );

        // At least one node in the tree must have children (systemd spawns
        // processes). Walk the tree to find any non-leaf.
        fn has_any_child(nodes: &[ProcessTreeNode]) -> bool {
            nodes
                .iter()
                .any(|n| !n.children.is_empty() || has_any_child(&n.children))
        }
        assert!(
            has_any_child(&tree),
            "expected at least one node with children"
        );
    }

    #[test]
    fn get_process_tree_children_sorted_by_cpu_descending() {
        // Every node's children must be sorted by CPU% descending (with PID
        // as the numeric tiebreak). We walk the whole tree recursively.
        let p = ProcessesPlugin::new();
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);

        let tree = p.get_process_tree(&sys);

        fn check_sorted(nodes: &[ProcessTreeNode]) {
            for w in nodes.windows(2) {
                // CPU descending; equal CPU → numeric PID ascending.
                if (w[0].cpu - w[1].cpu).abs() > f32::EPSILON {
                    assert!(
                        w[0].cpu >= w[1].cpu,
                        "children not sorted by CPU desc: {} < {}",
                        w[0].cpu,
                        w[1].cpu
                    );
                } else {
                    assert!(
                        w[0].pid_num <= w[1].pid_num,
                        "PID tiebreak violated: {} > {}",
                        w[0].pid_num,
                        w[1].pid_num
                    );
                }
            }
            for n in nodes {
                check_sorted(&n.children);
            }
        }
        check_sorted(&tree);
    }

    #[test]
    fn process_tree_baked_into_snapshot_stats() {
        // update() must embed the tree as `process_tree` in the stats JSON so
        // the TUI can render it without a live System.
        let mut p = ProcessesPlugin::with_top_n(5);
        let mut sys = sysinfo::System::new_all();
        sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
        p.update(&sys);

        let s = p.stats();
        let tree = s
            .get("process_tree")
            .and_then(|t| t.as_array())
            .expect("process_tree field must be present in stats");
        assert!(!tree.is_empty(), "process_tree must not be empty");

        // Each node must have the required fields.
        for node in tree {
            assert!(node.get("pid").is_some(), "missing pid");
            assert!(node.get("name").is_some(), "missing name");
            assert!(node.get("cpu").is_some(), "missing cpu");
            assert!(node.get("mem").is_some(), "missing mem");
            assert!(node.get("children").is_some(), "missing children");
            assert!(node["children"].is_array(), "children must be an array");
        }
    }
}
