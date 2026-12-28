//! Render the `--gpu` block against synthetic snapshots.
//!
//! The layout has cases no developer machine reliably produces: eight cards,
//! a device nobody is using next to one that is full, a process holding VRAM
//! while reporting no SM time, a card hot enough to be in trouble. CI has no
//! GPU at all, and a single-card workstation shows exactly one of these at a
//! time — so without this the only way to check that the columns still line up
//! in the multi-GPU case is to find a multi-GPU box.
//!
//! Unit tests assert the grammar (what is grey, what is bold, where a `/` may
//! appear). This is for the part tests are bad at: looking at it.
//!
//! ```console
//! $ cargo run --example gpu-preview
//! ```

use serde_json::{Value, json};

use ferrisight::outputs::gpu::{GpuViewOptions, format_gpu_block};

/// One device. Memory arguments are MiB; power is watts — the snapshot's own
/// units (bytes and milliwatts) are an awkward way to write a fixture.
#[allow(clippy::too_many_arguments)]
fn gpu(
    id: u64,
    name: &str,
    temp: f64,
    util: f64,
    fan: f64,
    watts: f64,
    watt_limit: f64,
    used_mib: f64,
    total_mib: f64,
    gfx_mhz: u64,
    mem_mhz: u64,
) -> Value {
    let mib = |m: f64| (m * 1024.0 * 1024.0) as u64;
    json!({
        "gpu_id": id,
        "name": name,
        "temperature": temp,
        "gpu_percent": util,
        "fan_speed": fan,
        "power_usage_mw": (watts * 1000.0) as u64,
        "power_limit_mw": (watt_limit * 1000.0) as u64,
        "memory_used": mib(used_mib),
        "memory_total": mib(total_mib),
        "memory_percent": used_mib / total_mib * 100.0,
        "clock_graphics_mhz": gfx_mhz,
        "clock_memory_mhz": mem_mhz,
    })
}

/// One compute process. `sm` is the per-process SM share NVML reports, which
/// the driver omits often enough that `None` is a case worth previewing.
fn proc(gpu_id: u64, pid: &str, name: &str, used_mib: f64, sm: Option<u64>) -> Value {
    let mut p = json!({
        "gpu_id": gpu_id,
        "pid": pid,
        "name": name,
        "gpu_memory": (used_mib * 1024.0 * 1024.0) as u64,
    });
    if let Some(sm) = sm {
        p["gpu_util"] = json!(sm);
    }
    p
}

fn snapshot(gpus: Vec<Value>, procs: Vec<Value>) -> Value {
    json!({
        "system": { "hostname": "preview" },
        // Fixed epoch so the frame is byte-identical between runs and a diff
        // shows a layout change rather than the clock ticking.
        "now": { "iso": "2026-08-14T18:30:00-07:00", "epoch_ms": 1_786_505_400_000i64 },
        "gpu": {
            "gpus": gpus,
            "gpu_processes": procs,
            "driver_version": "595.84",
            "cuda_version": "13.0",
        },
    })
}

fn show(title: &str, note: &str, snap: &Value) {
    render(title, note, snap, false, None);
}

/// One captioned frame.
fn render(title: &str, note: &str, snap: &Value, verbose: bool, width: Option<usize>) {
    println!("\x1b[1m{title}\x1b[0m");
    println!("\x1b[90m{note}\x1b[0m\n");
    print!(
        "{}",
        format_gpu_block(
            snap,
            GpuViewOptions {
                color: true,
                processes: true,
                verbose,
                width,
            },
        )
    );
    println!();
}

fn main() {
    show(
        "Idle card, nothing running",
        "Nothing is elevated, so nothing is bold. The whole line is quiet.",
        &snapshot(
            vec![gpu(
                0,
                "NVIDIA GeForce RTX 5090",
                31.0,
                0.0,
                0.0,
                24.0,
                575.0,
                660.0,
                32607.0,
                180,
                405,
            )],
            vec![],
        ),
    );

    show(
        "One card serving a model",
        "The classic inference shape: no SM time to speak of, but the VRAM is \
         spoken for — plain green util beside bold yellow memory.",
        &snapshot(
            vec![gpu(
                0,
                "NVIDIA GeForce RTX 5090",
                52.0,
                4.0,
                32.0,
                76.0,
                575.0,
                21644.0,
                32607.0,
                2400,
                13801,
            )],
            vec![proc(0, "3886906", "/app/llama-server", 20974.0, Some(3))],
        ),
    );

    show(
        "One card training, several processes",
        "The identity column is sized to the longest name in the whole block, \
         so the VRAM figures form one column regardless of what is running.",
        &snapshot(
            vec![gpu(
                0,
                "NVIDIA GeForce RTX 5090",
                71.0,
                98.0,
                74.0,
                522.0,
                575.0,
                30188.0,
                32607.0,
                2820,
                13801,
            )],
            vec![
                proc(0, "12044", "python", 24576.0, Some(96)),
                proc(0, "12081", "/usr/lib/xorg/Xorg", 412.0, Some(1)),
                proc(
                    0,
                    "12122",
                    "/opt/conda/envs/train/bin/python3.13",
                    5200.0,
                    None,
                ),
            ],
        ),
    );

    show(
        "Eight cards, mixed",
        "Cyan indices form the scannable column down the left. Card 3 is hot \
         enough to be worth a look; card 5 is idle; the rest are working.",
        &snapshot(
            vec![
                gpu(
                    0,
                    "NVIDIA H100 80GB HBM3",
                    64.0,
                    99.0,
                    62.0,
                    690.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
                gpu(
                    1,
                    "NVIDIA H100 80GB HBM3",
                    61.0,
                    97.0,
                    60.0,
                    664.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
                gpu(
                    2,
                    "NVIDIA H100 80GB HBM3",
                    66.0,
                    99.0,
                    65.0,
                    688.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
                gpu(
                    3,
                    "NVIDIA H100 80GB HBM3",
                    87.0,
                    99.0,
                    98.0,
                    699.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1620,
                    2619,
                ),
                gpu(
                    4,
                    "NVIDIA H100 80GB HBM3",
                    59.0,
                    96.0,
                    58.0,
                    651.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
                gpu(
                    5,
                    "NVIDIA H100 80GB HBM3",
                    33.0,
                    0.0,
                    0.0,
                    71.0,
                    700.0,
                    4.0,
                    81559.0,
                    345,
                    2619,
                ),
                gpu(
                    6,
                    "NVIDIA H100 80GB HBM3",
                    62.0,
                    98.0,
                    61.0,
                    673.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
                gpu(
                    7,
                    "NVIDIA H100 80GB HBM3",
                    63.0,
                    98.0,
                    63.0,
                    681.0,
                    700.0,
                    76210.0,
                    81559.0,
                    1980,
                    2619,
                ),
            ],
            (0..8)
                .filter(|i| *i != 5)
                .map(|i| {
                    proc(
                        i,
                        &format!("{}", 40100 + i),
                        "megatron-lm",
                        75800.0,
                        Some(97),
                    )
                })
                .collect(),
        ),
    );

    show(
        "No GPU on this host",
        "Silence would read as a crash, so the mode says why it has nothing.",
        &json!({ "gpu": { "gpus": [], "gpu_processes": [] } }),
    );

    // The serving card again, this time through --gpu-verbose at a few widths.
    let serving = snapshot(
        vec![gpu(
            0,
            "NVIDIA GeForce RTX 5090",
            52.0,
            4.0,
            32.0,
            76.0,
            575.0,
            21644.0,
            32607.0,
            2400,
            13801,
        )],
        vec![
            proc(0, "3886906", "/app/llama-server", 20974.0, Some(3)),
            proc(0, "12081", "/usr/lib/xorg/Xorg", 412.0, Some(1)),
        ],
    );

    render(
        "--gpu-verbose",
        "Clocks, and a row per process carrying the PID, the full command and \
         the SM share. Grows with the process count.",
        &serving,
        true,
        None,
    );
    render(
        "--gpu-verbose in a 100-column window",
        "Too narrow for the clocks, so they go first — they are the field least \
         often read. Every reading survives.",
        &serving,
        true,
        Some(100),
    );
    render(
        "--gpu-verbose in a 74-column window",
        "Narrower still: `NVIDIA ` goes next, being identical on every card and \
         so carrying nothing. The numbers are the last thing to be given up.",
        &serving,
        true,
        Some(74),
    );

    println!("\x1b[1mPiped, not a terminal\x1b[0m");
    println!(
        "\x1b[90mColour off and no width to fit: a consumer gets every field and \
         decides for itself.\x1b[0m\n"
    );
    print!(
        "{}",
        format_gpu_block(
            &serving,
            GpuViewOptions {
                color: false,
                processes: true,
                verbose: true,
                width: None,
            },
        )
    );
}
