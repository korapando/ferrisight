//! Turning the snapshot's process array into what the list actually shows.
//!
//! Filtering, sorting, and flattening the tree into rows — all of it pure:
//! snapshot in, rows out, no terminal and no mutation. Split out of `mod.rs`
//! because it was already independent of the app; being in the same file as
//! the render loop only made that hard to see.

use serde_json::Value;

use super::{SortKey, TuiState};

/// Filter the raw process array by the active regex in [`TuiState`].
pub(crate) fn filter_processes(raw: &[Value], state: &TuiState) -> Vec<Value> {
    raw.iter()
        .filter(|p| {
            let name = p.get("name").and_then(|v| v.as_str()).unwrap_or("");
            state.matches_filter(name)
        })
        .cloned()
        .collect()
}

/// Compare two process PIDs numerically (not lexicographically), so "9" sorts
/// before "787182". Falls back to lexicographic when either fails to parse.
pub(crate) fn numeric_pid_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    match (a.parse::<u64>(), b.parse::<u64>()) {
        (Ok(an), Ok(bn)) => an.cmp(&bn),
        _ => a.cmp(b),
    }
}

/// Sort a process array by the given [`SortKey`] (descending for CPU/MEM/I/O,
/// ascending for Name/User, Auto = CPU then MEM).
pub(crate) fn sort_processes(procs: &mut [Value], key: SortKey) {
    match key {
        SortKey::Cpu => procs.sort_by(|a, b| {
            let av = a.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let bv = b.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
        }),
        SortKey::Memory => procs.sort_by(|a, b| {
            let av = a
                .get("memory_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let bv = b
                .get("memory_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            bv.partial_cmp(&av).unwrap_or(std::cmp::Ordering::Equal)
        }),
        SortKey::Name => procs.sort_by(|a, b| {
            let an = a.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let bn = b.get("name").and_then(|v| v.as_str()).unwrap_or("");
            an.cmp(bn)
        }),
        SortKey::User => procs.sort_by(|a, b| {
            let au = a.get("user").and_then(|v| v.as_str()).unwrap_or("");
            let bu = b.get("user").and_then(|v| v.as_str()).unwrap_or("");
            au.cmp(bu)
        }),
        SortKey::Io => procs.sort_by(|a, b| {
            // Combined read+write rate (bytes/s) descending, so the processes
            // moving the most disk traffic surface first. Falls back to memory
            // then CPU when I/O is flat (e.g. a fresh snapshot with no deltas).
            let ar = a
                .get("io_read_per_sec")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let aw = a
                .get("io_write_per_sec")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let br = b
                .get("io_read_per_sec")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            let bw = b
                .get("io_write_per_sec")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0);
            (br + bw)
                .partial_cmp(&(ar + aw))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    let am = a.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
                    let bm = b.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
                    bm.cmp(&am)
                })
        }),
        SortKey::CpuNumber => procs.sort_by(|a, b| {
            // Ascending by the CPU core the process last ran on, so processes
            // group by core. Numeric PID breaks ties for a stable order.
            let an = a.get("cpu_number").and_then(|v| v.as_u64()).unwrap_or(0);
            let bn = b.get("cpu_number").and_then(|v| v.as_u64()).unwrap_or(0);
            an.cmp(&bn).then_with(|| {
                let ap = a.get("pid").and_then(|v| v.as_str()).unwrap_or("0");
                let bp = b.get("pid").and_then(|v| v.as_str()).unwrap_or("0");
                numeric_pid_cmp(ap, bp)
            })
        }),
        SortKey::CpuTimes => procs.sort_by(|a, b| {
            // Descending by total accumulated CPU time (user+system seconds),
            // so the longest-running CPU-heavy processes surface first. Falls
            // back to memory then numeric PID.
            let at = a.get("cpu_time").and_then(|v| v.as_u64()).unwrap_or(0);
            let bt = b.get("cpu_time").and_then(|v| v.as_u64()).unwrap_or(0);
            bt.cmp(&at).then_with(|| {
                let am = a.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
                let bm = b.get("memory").and_then(|v| v.as_u64()).unwrap_or(0);
                bm.cmp(&am).then_with(|| {
                    let ap = a.get("pid").and_then(|v| v.as_str()).unwrap_or("0");
                    let bp = b.get("pid").and_then(|v| v.as_str()).unwrap_or("0");
                    numeric_pid_cmp(ap, bp)
                })
            })
        }),
        SortKey::Auto => procs.sort_by(|a, b| {
            let ac = a.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let bc = b.get("cpu_percent").and_then(|v| v.as_f64()).unwrap_or(0.0);
            bc.partial_cmp(&ac)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    let am = a
                        .get("memory_percent")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let bm = b
                        .get("memory_percent")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    bm.partial_cmp(&am).unwrap_or(std::cmp::Ordering::Equal)
                })
        }),
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Process tree flattening (htop-style F5 tree view — goes beyond glances)
// ---------------------------------------------------------------------------

/// Depth at and beyond which subtrees are collapsed by default. Level 0 (the
/// root) is expanded; depth 1 (direct children) is expanded but collapsed;
/// deeper levels are collapsed until explicitly expanded with `l`. This shows
/// only depth 2 (root + direct children) by default, keeping the tree
/// manageable even when a root like systemd has hundreds of children.
pub(crate) const TREE_DEFAULT_EXPAND_DEPTH: usize = 1;

/// A flattened view of a process-tree node for rendering/navigation.
///
/// The tree is walked depth-first; each visible node produces one
/// `FlatTreeNode`. Collapsed subtrees contribute only their parent (the
/// children are skipped). The `ancestor_last` stack drives the vertical
/// connector prefix (`│` vs blank) so the tree renders with proper box-drawing
/// lines like htop.
pub(crate) struct FlatTreeNode<'a> {
    /// Borrowed reference to the JSON node in the snapshot's `process_tree`.
    #[allow(dead_code)]
    pub(crate) node: &'a Value,
    /// Depth in the tree (root = 0). Drives indentation.
    pub(crate) depth: usize,
    /// Whether this node is the last child of its parent (→ `└─` connector).
    pub(crate) is_last: bool,
    /// For each ancestor (root→parent), whether that ancestor was the last
    /// child of its own parent. This stack drives the `│`/blank vertical lines
    /// to the left of the node's own connector.
    pub(crate) ancestor_last: Vec<bool>,
    /// Whether this node's subtree is collapsed (children hidden).
    pub(crate) is_collapsed: bool,
    /// Whether this node has any children (drives the ▶/▼/─ indicator).
    pub(crate) has_children: bool,
    // Denormalized fields copied from `node` for convenient access in rendering.
    pub(crate) pid: String,
    pub(crate) name: String,
    pub(crate) cpu: f32,
    pub(crate) mem: u64,
}

/// Whether the subtree at `pid` (a string PID) is collapsed, given the TUI
/// state. A node is collapsed if it's in `tree_collapsed`, or if it's at or
/// beyond the default-expand depth (1) and not in `tree_expanded`.
pub(crate) fn is_tree_node_collapsed(pid: &str, depth: usize, state: &TuiState) -> bool {
    if state.tree_collapsed.contains(pid) {
        return true;
    }
    if depth >= TREE_DEFAULT_EXPAND_DEPTH && !state.tree_expanded.contains(pid) {
        return true;
    }
    false
}

/// Flatten the process tree into the list of visible nodes (depth-first,
/// respecting collapse state). This is the function the cursor navigates.
pub(crate) fn flatten_tree<'a>(roots: &'a [Value], state: &TuiState) -> Vec<FlatTreeNode<'a>> {
    let mut out = Vec::new();
    let n = roots.len();
    for (i, root) in roots.iter().enumerate() {
        flatten_node(root, 0, i == n - 1, &Vec::new(), state, &mut out);
    }
    out
}

/// Recursive worker for [`flatten_tree`].
pub(crate) fn flatten_node<'a>(
    node: &'a Value,
    depth: usize,
    is_last: bool,
    ancestor_last: &[bool],
    state: &TuiState,
    out: &mut Vec<FlatTreeNode<'a>>,
) {
    let pid = node
        .get("pid")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let collapsed = is_tree_node_collapsed(&pid, depth, state);
    let children = node.get("children").and_then(|c| c.as_array());
    let has_children = children.is_some_and(|c| !c.is_empty());

    out.push(FlatTreeNode {
        node,
        depth,
        is_last,
        ancestor_last: ancestor_last.to_vec(),
        is_collapsed: collapsed,
        has_children,
        cpu: node.get("cpu").and_then(|v| v.as_f64()).unwrap_or(0.0) as f32,
        mem: node.get("mem").and_then(|v| v.as_u64()).unwrap_or(0),
        pid,
        name: node
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    });

    // Recurse into children only if not collapsed.
    if !collapsed && let Some(child_arr) = children {
        let mut next_ancestor = ancestor_last.to_vec();
        next_ancestor.push(is_last);
        let n = child_arr.len();
        for (i, child) in child_arr.iter().enumerate() {
            flatten_node(child, depth + 1, i == n - 1, &next_ancestor, state, out);
        }
    }
}

/// Compute the list of visible PID strings (in cursor order) for tree mode.
/// Used by `TuiApp::collect` to cache `tree_visible_pids` so `h`/`l` can
/// resolve the selected node in `handle_key` without a snapshot.
pub(crate) fn visible_tree_pids(snapshot: &Value, state: &TuiState) -> Vec<String> {
    let roots = snapshot
        .get("processcount")
        .and_then(|p| p.get("process_tree"))
        .and_then(|t| t.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    flatten_tree(roots, state)
        .into_iter()
        .map(|n| n.pid)
        .collect()
}

// ---------------------------------------------------------------------------
// Inline process-thread expansion (glances `e` key, reworked to expand inline)
// ---------------------------------------------------------------------------

/// A flattened display row for the process list. Each process produces one
/// row; an inline-expanded process (`e` key) additionally produces one row per
/// child thread, indented with `├─`/`└─` connectors.
pub(crate) struct ProcessDisplayRow<'a> {
    /// The source process JSON (borrowed from the snapshot).
    pub(crate) process: &'a Value,
    /// When `Some`, this is a thread row (indented beneath its process). The
    /// value is the thread JSON from the process's `threads` array.
    pub(crate) thread: Option<&'a Value>,
    /// Whether this is the last thread in its group (→ `└─` connector).
    pub(crate) is_last: bool,
}

/// Build the flat display-row list for the process list: process rows plus
/// inline-expanded thread rows (indented with `├─`/`└─` connectors). Threads
/// are shown only for processes whose PID is in [`TuiState::expanded_processes`].
/// The main thread (TID == PID) is skipped since it duplicates the process row.
pub(crate) fn build_process_display_rows<'a>(
    processes: &'a [Value],
    state: &TuiState,
) -> Vec<ProcessDisplayRow<'a>> {
    let mut rows = Vec::new();
    for p in processes {
        rows.push(ProcessDisplayRow {
            process: p,
            thread: None,
            is_last: false,
        });
        let pid = p.get("pid").and_then(|v| v.as_str()).unwrap_or("");
        if !state.expanded_processes.contains(pid) {
            continue;
        }
        // Inline-expanded: append child threads (skip the main thread, whose
        // TID equals the PID, since it duplicates the process row).
        let pid_u64 = pid.parse::<u64>().ok();
        if let Some(threads) = p.get("threads").and_then(|v| v.as_array()) {
            let child_threads: Vec<&Value> = threads
                .iter()
                .filter(|t| {
                    let tid = t.get("tid").and_then(|v| v.as_u64()).unwrap_or(0);
                    // Skip the main thread (TID == PID).
                    pid_u64.is_none_or(|pid| tid != pid)
                })
                .collect();
            let n = child_threads.len();
            for (i, t) in child_threads.iter().enumerate() {
                rows.push(ProcessDisplayRow {
                    process: p,
                    thread: Some(t),
                    is_last: i == n - 1,
                });
            }
        }
    }
    rows
}

/// Compute the list of PID strings (in cursor order) for the flat process list
/// (processes + inline-expanded threads). Each row contributes its process's
/// PID — thread rows resolve to their parent process's PID so `e` can toggle
/// expansion from any row within an expanded group. Used by `TuiApp::collect`
/// and after `e` toggles to cache [`TuiState::process_visible_pids`].
pub(crate) fn visible_process_pids(snapshot: &Value, state: &TuiState) -> Vec<String> {
    let raw = snapshot
        .get("processcount")
        .and_then(|p| p.get("processes"))
        .and_then(|t| t.as_array())
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut processes = filter_processes(raw, state);
    sort_processes(&mut processes, state.sort_key);
    let rows = build_process_display_rows(&processes, state);
    rows.iter()
        .map(|r| {
            r.process
                .get("pid")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        })
        .collect()
}
