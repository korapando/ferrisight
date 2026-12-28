//! Time one collection tick's process pipeline, in a tight loop.
//!
//! `_timings` in a running ferrisight reports the same numbers, but at a 3s
//! interval each sample is a cold cache on an otherwise busy workstation and
//! the spread swamps the ~1ms differences worth chasing. Looping without a
//! sleep and reporting a median makes those visible.
//!
//! Run with: `cargo run --release --example tickbench`

#[cfg(target_os = "linux")]
fn main() {
    use ferrisight::plugins::proctable::ProcTable;
    use ferrisight::plugins::{CollectionCtx, Plugin, ProcessesPlugin};
    use std::time::Instant;

    const ITERATIONS: usize = 40;

    let nothing_open = std::collections::HashSet::new();
    let mut table = ProcTable::new();
    let mut plugin = ProcessesPlugin::new();
    let system = sysinfo::System::new();

    let mut scans = Vec::with_capacity(ITERATIONS);
    let mut updates = Vec::with_capacity(ITERATIONS);
    let mut count = 0;

    for i in 0..ITERATIONS {
        let started = Instant::now();
        let procs = table.refresh();
        let scan = started.elapsed();
        count = procs.len();

        let ctx = CollectionCtx {
            system: &system,
            procs: &procs,
            // Nothing expanded, which is what an idle TUI frame looks like.
            detail_pids: Some(&nothing_open),
        };
        let started = Instant::now();
        plugin.update_with(&ctx);
        let update = started.elapsed();

        if i > 0 {
            // The first pass fills every cache and is not representative.
            scans.push(scan.as_secs_f64() * 1000.0);
            updates.push(update.as_secs_f64() * 1000.0);
        }
    }

    let median = |v: &mut Vec<f64>| {
        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
        v[v.len() / 2]
    };
    let total_scan = median(&mut scans);
    let total_update = median(&mut updates);
    println!("{count} processes, {} samples", scans.len());
    println!("  /proc scan:        {total_scan:.2}ms");
    println!("  processes plugin:  {total_update:.2}ms");
    println!("  tick total:        {:.2}ms", total_scan + total_update);
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("tickbench measures the Linux /proc collection path");
}
