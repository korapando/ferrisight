//! What each part of the process refresh costs, per platform.
//!
//! On Linux the process table comes from `plugins::proctable` and this only
//! measures what is left. On macOS there is no `/proc`, so `sysinfo` is the
//! whole story and this is the tool for deciding what to ask it for: every
//! field in a `ProcessRefreshKind` is work per process, and the ones we don't
//! display are work for nothing.
//!
//! Medians over many iterations, because a single refresh on a busy laptop
//! varies by 2x and the differences worth chasing are smaller than that.
//!
//! `cargo run --release --example refreshbench`

use std::time::Instant;

use sysinfo::{
    CpuRefreshKind, MemoryRefreshKind, ProcessRefreshKind, ProcessesToUpdate, RefreshKind, System,
    UpdateKind,
};

const ITERATIONS: usize = 25;

fn bench(name: &str, kind: impl Fn() -> ProcessRefreshKind) {
    let mut system = System::new();
    let mut samples = Vec::with_capacity(ITERATIONS);
    let mut count = 0;
    for i in 0..ITERATIONS {
        let started = Instant::now();
        system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind());
        let elapsed = started.elapsed();
        if i > 0 {
            // The first pass populates every cache and is not representative.
            samples.push(elapsed.as_secs_f64() * 1000.0);
        }
        count = system.processes().len();
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = samples[samples.len() / 2];
    let best = samples[0];
    println!("  {name:<44} {median:6.2}ms  (best {best:5.2}ms, {count} processes)");
}

fn bench_system(name: &str, kind: impl Fn() -> RefreshKind) {
    let mut system = System::new();
    let mut samples = Vec::with_capacity(ITERATIONS);
    for i in 0..ITERATIONS {
        let started = Instant::now();
        system.refresh_specifics(kind());
        let elapsed = started.elapsed();
        if i > 0 {
            samples.push(elapsed.as_secs_f64() * 1000.0);
        }
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    println!(
        "  {name:<52} {:6.2}ms  (best {:5.2}ms)",
        samples[samples.len() / 2],
        samples[0]
    );
}

fn main() {
    println!(
        "process refresh cost, median of {} iterations\n",
        ITERATIONS - 1
    );

    bench(
        "everything() — sysinfo's default",
        ProcessRefreshKind::everything,
    );

    bench("what we ship", || {
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cpu()
            .with_memory()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_disk_usage()
    });

    bench("…minus per-process disk usage", || {
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cpu()
            .with_memory()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_user(UpdateKind::OnlyIfNotSet)
    });

    bench("…minus cmd/exe/user as well", || {
        ProcessRefreshKind::nothing()
            .without_tasks()
            .with_cpu()
            .with_memory()
    });

    bench("cpu only — the floor for a process list", || {
        ProcessRefreshKind::nothing().without_tasks().with_cpu()
    });

    println!();
    println!(
        "system refresh cost (cpu + memory), median of {} iterations\n",
        ITERATIONS - 1
    );
    bench_system(
        "cpu everything() + memory everything() — what we ship",
        || {
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything())
        },
    );
    bench_system("cpu usage only + memory", || {
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_cpu_usage())
            .with_memory(MemoryRefreshKind::everything())
    });
    bench_system("cpu usage + frequency + memory", || {
        RefreshKind::nothing()
            .with_cpu(CpuRefreshKind::nothing().with_cpu_usage().with_frequency())
            .with_memory(MemoryRefreshKind::everything())
    });
    bench_system("memory only", || {
        RefreshKind::nothing().with_memory(MemoryRefreshKind::everything())
    });

    // The tight loop above measures a thread that never yields. A monitor
    // sleeps between ticks — and on Apple Silicon a thread that wakes
    // periodically gets scheduled differently (efficiency cores, lower
    // clock) than one that runs flat out. If that is what dominates, the same
    // call costs several times more here, and no amount of asking sysinfo for
    // less will fix it.
    println!();
    println!("the same refresh, but sleeping between iterations (as a monitor does)\n");
    {
        let kind = || {
            ProcessRefreshKind::nothing()
                .without_tasks()
                .with_cpu()
                .with_memory()
                .with_cmd(UpdateKind::OnlyIfNotSet)
                .with_exe(UpdateKind::OnlyIfNotSet)
                .with_user(UpdateKind::OnlyIfNotSet)
                .with_disk_usage()
        };
        for gap_ms in [0u64, 500, 2000] {
            let mut system = System::new();
            let mut samples = Vec::new();
            for i in 0..8 {
                if gap_ms > 0 {
                    std::thread::sleep(std::time::Duration::from_millis(gap_ms));
                }
                let started = Instant::now();
                system.refresh_processes_specifics(ProcessesToUpdate::All, true, kind());
                let elapsed = started.elapsed();
                if i > 0 {
                    samples.push(elapsed.as_secs_f64() * 1000.0);
                }
            }
            samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "  sleep {gap_ms:>4}ms between refreshes            {:6.2}ms  (best {:5.2}ms)",
                samples[samples.len() / 2],
                samples[0]
            );
        }
    }

    // What `tasks: true` costs — the default nobody asks for. On Linux this
    // was ~50% of per-tick file IO; worth knowing what it is here.
    bench("what we ship, but WITH tasks (the default)", || {
        ProcessRefreshKind::nothing()
            .with_cpu()
            .with_memory()
            .with_cmd(UpdateKind::OnlyIfNotSet)
            .with_exe(UpdateKind::OnlyIfNotSet)
            .with_user(UpdateKind::OnlyIfNotSet)
            .with_disk_usage()
    });
}
