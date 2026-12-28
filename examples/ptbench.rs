//! Compare the Linux `/proc` fast path against sysinfo's process refresh.
//!
//!     cargo run --release --example ptbench
//!
//! The process refresh is the largest single item in a collection tick, so
//! this is the benchmark to re-run before and after touching it.
#[cfg(target_os = "linux")]
fn main() {
    use ferrisight::plugins::proctable::ProcTable;
    use std::time::Instant;
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let n = 15;
    let mut ours_table = ProcTable::new();
    let procs = ours_table.refresh().len();
    let started = Instant::now();
    for _ in 0..n {
        ours_table.refresh();
    }
    let ours = started.elapsed().as_secs_f64() * 1000.0 / f64::from(n);

    let mut with_io = ProcTable::new();
    with_io.io_for_all = true;
    with_io.refresh();
    let started = Instant::now();
    for _ in 0..n {
        with_io.refresh();
    }
    let ours_io = started.elapsed().as_secs_f64() * 1000.0 / f64::from(n);

    let mut sys = System::new();
    let kind = ProcessRefreshKind::nothing()
        .without_tasks()
        .with_cpu()
        .with_memory()
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_user(UpdateKind::OnlyIfNotSet)
        .with_disk_usage();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    let started = Instant::now();
    for _ in 0..n {
        sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    }
    let theirs = started.elapsed().as_secs_f64() * 1000.0 / f64::from(n);

    println!("{procs} processes");
    println!("  sysinfo (as shipped): {theirs:6.2}ms");
    println!(
        "  proctable + io/all:   {ours_io:6.2}ms   {:.1}x",
        theirs / ours_io
    );
    println!(
        "  proctable (default):  {ours:6.2}ms   {:.1}x",
        theirs / ours
    );
}

#[cfg(not(target_os = "linux"))]
fn main() {
    println!("the /proc fast path is Linux-only; nothing to compare here");
}
