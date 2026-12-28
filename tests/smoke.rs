//! Does the binary actually work on this machine?
//!
//! Everything else in the suite tests functions. This runs the shipped
//! executable end to end — collect a real snapshot from the real kernel, format
//! it, exit — and checks that what comes out is plausible.
//!
//! The reason it exists is Windows. That platform compiles and passes 723 unit
//! tests, but no one has ever watched it run, and the unit tests cannot catch
//! the failure that matters: every plugin returning empty because the code that
//! fills them assumed `/proc`. A snapshot of all-zeroes is perfectly valid JSON
//! and would pass every schema check. So these assert on *values* — the machine
//! has memory, it has at least one CPU, the numbers are in range — because that
//! is the difference between "it ran" and "it worked".
//!
//! Written as an integration test rather than a Windows-only CI step so it runs
//! everywhere, on every push, for free.

use std::process::Command;

/// The binary under test, as built by cargo for this test run.
fn ferrisight() -> Command {
    Command::new(env!("CARGO_BIN_EXE_ferrisight"))
}

/// One JSON snapshot, parsed.
fn snapshot() -> serde_json::Value {
    let out = ferrisight()
        .arg("--stdout-json")
        .output()
        .expect("failed to run the ferrisight binary at all");
    assert!(
        out.status.success(),
        "--stdout-json exited {:?}\nstderr: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
        panic!(
            "--stdout-json did not emit valid JSON: {e}\ngot: {}",
            String::from_utf8_lossy(&out.stdout)
                .chars()
                .take(400)
                .collect::<String>()
        )
    })
}

#[test]
fn the_binary_reports_a_machine_that_exists() {
    let snap = snapshot();

    // Memory. Any machine that can run this test has some, and knows how much.
    let total = snap
        .get("mem")
        .and_then(|m| m.get("total"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(
        total > 64 * 1024 * 1024,
        "total memory reported as {total} bytes — the memory plugin is not reading this platform"
    );

    let used_pct = snap
        .get("mem")
        .and_then(|m| m.get("percent"))
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    assert!(
        (0.0..=100.0).contains(&used_pct),
        "memory usage reported as {used_pct}%"
    );

    // CPU. The percentage may legitimately be 0.0 on an idle machine, so the
    // assertion that carries weight is the core count.
    let cores = snap
        .get("cpu")
        .and_then(|c| c.get("cpucore"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    assert!(cores >= 1, "reported {cores} CPU cores");

    let cpu_pct = snap
        .get("cpu")
        .and_then(|c| c.get("total"))
        .and_then(|v| v.as_f64())
        .unwrap_or(-1.0);
    assert!(
        (0.0..=100.0).contains(&cpu_pct),
        "CPU usage reported as {cpu_pct}%"
    );
}

#[test]
fn process_enumeration_finds_at_least_this_process() {
    // Note `processcount`, not `processlist`: the one-shot outputs deliberately
    // omit the full list, which only the TUI and the API ask for. The count is
    // still produced by walking every process, so it is the cheap proof that
    // enumeration works on this platform.
    let snap = snapshot();
    let counts = snap
        .get("processcount")
        .expect("no processcount plugin in the snapshot");
    let total = counts.get("total").and_then(|v| v.as_u64()).unwrap_or(0);
    // A machine running this test has, at minimum, the test binary itself.
    assert!(
        total > 0,
        "process enumeration reported {total} processes — it is not working here"
    );
    // And the states should sum to something sane rather than all landing in
    // one bucket, which is what a platform-specific parse failure looks like.
    let running = counts.get("running").and_then(|v| v.as_u64()).unwrap_or(0);
    let sleeping = counts.get("sleeping").and_then(|v| v.as_u64()).unwrap_or(0);
    assert!(
        running + sleeping > 0,
        "every process is in neither the running nor sleeping state: {counts}"
    );
}

#[test]
fn the_human_readable_output_is_not_blank() {
    let out = ferrisight().arg("--stdout").output().expect("run --stdout");
    assert!(
        out.status.success(),
        "--stdout exited {:?}",
        out.status.code()
    );
    // One summary line: `now: … | cpu.total: … | mem.used: … | load.min1: …`.
    let text = String::from_utf8_lossy(&out.stdout);
    for field in ["cpu.total", "mem.used"] {
        assert!(
            text.contains(field),
            "--stdout is missing {field}, so that plugin produced nothing:\n{text}"
        );
    }
}

#[test]
fn the_csv_output_has_a_header_and_a_row() {
    let out = ferrisight()
        .arg("--stdout-csv")
        .output()
        .expect("run --stdout-csv");
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    let rows: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    assert!(rows.len() >= 2, "expected a header and a row, got: {text}");
    assert_eq!(
        rows[0].matches(',').count(),
        rows[1].matches(',').count(),
        "the CSV header and its row disagree on column count"
    );
}

#[test]
fn check_mode_exits_with_a_health_code() {
    let status = ferrisight().arg("--check").status().expect("run --check");
    // 0 healthy / 1 strained / 2 critical — documented in the man page and
    // relied on by monitoring scripts. Anything else means it failed to start.
    let code = status.code();
    assert!(
        matches!(code, Some(0..=2)),
        "--check exited {code:?}, which is not one of the documented health codes"
    );
}

#[test]
fn an_unknown_plugin_name_fails_loudly() {
    // Regression: `--enable-plugin processes` (the real name is `processcount`)
    // once produced an empty registry and ran happily, which cost two rounds of
    // meaningless measurements before anyone noticed.
    let out = ferrisight()
        .args(["--enable-plugin", "definitely-not-a-plugin", "--stdout"])
        .output()
        .expect("run with a bad plugin name");
    assert_eq!(
        out.status.code(),
        Some(2),
        "a misspelled plugin name must exit 2, not run with nothing enabled"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("cpu") || stderr.contains("mem"),
        "the error should list the valid plugin names, got: {stderr}"
    );
}

/// `ferrisight --stdout-csv | head -1` used to end in a panic: the reader has
/// seen enough and closes the pipe while the program is still printing.
#[test]
fn a_reader_that_stops_early_is_not_an_error() {
    use std::io::Read;
    for args in [["--stdout-csv", "--lean"], ["--stdout-json", "--lean"]] {
        let mut child = ferrisight()
            .args(args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .expect("ferrisight starts");
        let mut start = [0u8; 16];
        let mut pipe = child.stdout.take().expect("a pipe");
        pipe.read_exact(&mut start).expect("some output");
        drop(pipe);
        let out = child.wait_with_output().expect("ferrisight ends");
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(!said.contains("panicked"), "{args:?}: {said}");
        assert!(out.status.success(), "{args:?}: {:?}", out.status);
    }
}
