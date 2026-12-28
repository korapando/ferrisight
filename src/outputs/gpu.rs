//! `--gpu`: one line per GPU, in the shape `gpustat` made familiar.
//!
//! Why this exists as its own mode: when the question is "what are my GPUs
//! doing right now", a full dashboard is the wrong tool. `gpustat -FP -i 0.5`
//! is popular because it answers exactly that, in one line per device, at
//! whatever cadence you like — and it is small enough to leave running in a
//! corner of the screen.
//!
//! The output is deliberately close to gpustat's so it reads the same way,
//! with the fields ferrisight already collects: temperature, utilisation,
//! power against its limit, memory against total, fan, clocks, and the
//! processes holding memory. Colour appears only on a terminal, so piping it
//! into a file or a script gives clean text.
//!
//! Everything here is a pure function of the snapshot, so it is testable
//! without a GPU present — which matters, because CI has none.

use serde_json::Value;

// ── The colour grammar ──────────────────────────────────────────────────
//
// Two independent channels, which is what makes `gpustat` readable at a
// glance rather than merely colourful:
//
//   hue     = *which* metric this is. Fixed per field, never driven by the
//             value, so the eye learns position-and-colour and stops parsing
//             units: cyan is the fan, magenta is watts, yellow is VRAM.
//   weight  = *how much*. Bold means elevated — nothing else, anywhere.
//
// Only readings get a hue. A limit and a total never change, so they are not
// readings; they are the furniture a reading is measured against, and they go
// grey alongside the separators, labels and PIDs. That is what lets weight mean
// one thing: an earlier draft bolded the live half of every pair to mark it as
// the number that moves, which left an idling card showing bold power at 13% of
// its limit. Position already says which half is live. Brightness is spent
// only on "this is high".
//
// Units are grey too, for the same reason. `W` labels the power field exactly
// as `fan` labels the fan field, and an earlier draft hued the units while
// greying the word-labels — which put a bright magenta `W` immediately after a
// grey power limit and made the most eye-catching glyph in the field the one
// carrying no information. Hue marks a measurement; grey marks everything that
// frames one, with no exceptions.
//
// A `/` on this line always means "out of", and appears only between the two
// halves of a paired metric. Two unrelated readings that happen to sit in one
// field get named instead (`gfx 2400 mem 13801 MHz`), because a `/` between
// them reads as a ratio and invites the question of why the denominator moves.
//
// Temperature is the one deliberate exception to "hue is identity": it keeps a
// real severity ladder, because heat is the only genuine fault a GPU reports.
// Utilisation and VRAM are *work* — a card pinned at 100% serving a model is
// healthy, and painting that like a failure teaches people to ignore colour.
// Red therefore appears nowhere else on the line, which makes it mean exactly
// one thing.
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
/// Structure, not data: separators, field labels, PIDs.
const GRAY: &str = "\x1b[90m";
const RED: &str = "\x1b[31m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const BLUE: &str = "\x1b[34m";
const MAGENTA: &str = "\x1b[35m";
const CYAN: &str = "\x1b[36m";

/// Device index — cyan, as in `gpustat`, so the indices form a scannable
/// column down the left edge of a multi-GPU box.
const HUE_INDEX: &str = CYAN;
/// Device name. Blue and never bold: it is identity, not a reading, and it is
/// the longest run of text on the line — it should recede, not shout.
const HUE_NAME: &str = BLUE;
/// Fan speed.
const HUE_FAN: &str = CYAN;
/// Utilisation. Stable green at every value: a busy GPU is not a hot one.
const HUE_UTIL: &str = GREEN;
/// Power draw and its limit.
const HUE_POWER: &str = MAGENTA;
/// VRAM, on the device line and in the per-process list alike — so the memory
/// on a process row visibly belongs to the total above it.
const HUE_MEM: &str = YELLOW;
/// Clock speeds. Secondary detail, so it stays plain.
const HUE_CLOCK: &str = BLUE;

/// A unit — `W`, `MiB`, `°C`, `%`, `MHz`.
///
/// Grey, because a unit is a label for its field in exactly the way `fan` and
/// `gfx` are, and colouring one kind of label but not the other was the single
/// place this grammar contradicted itself: it put a magenta `W` immediately
/// after a grey power limit, so the brightest thing in the field was the one
/// glyph carrying no information.
///
/// The hue anchor survives without it — the *reading* is still magenta, and it
/// is the reading the eye is hunting for. Losing the coloured unit costs the
/// line nothing and buys a rule with no exceptions: hue marks a measurement,
/// grey marks everything that frames one.
fn unit(text: &str, color: bool) -> String {
    paint(text, GRAY, false, color)
}

/// Temperature at which the reading goes bold — `gpustat`'s threshold. Warm
/// enough to be worth noticing, well short of anything wrong. Temperature is
/// an absolute quantity rather than a share of a capacity, so it is the one
/// metric with its own number here.
const TEMP_BOLD: f64 = 50.0;

/// The share of capacity at which any fractional metric — utilisation, fan,
/// VRAM against total, power against limit — is doing real work rather than
/// idling, and so goes bold.
///
/// One threshold for all four on purpose. `gpustat` uses 30% for utilisation
/// and fan but 40% for power, and bolds VRAM unconditionally; a reader cannot
/// hold three rules, and the whole point of the weight channel is that bold
/// carries the same meaning wherever it appears on the line.
const ENGAGED: f64 = 30.0;

/// How the caller wants it rendered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GpuViewOptions {
    /// Emit ANSI colour. False when stdout is not a terminal.
    pub color: bool,
    /// Include the processes holding VRAM at all.
    pub processes: bool,
    /// Show clocks, and give every process its own aligned row with its PID and
    /// SM share, instead of naming them inline after the memory.
    ///
    /// The compact default is two lines whose height never changes; verbose
    /// grows with the number of processes. Which you want depends on whether
    /// you are answering a question or leaving it running.
    pub verbose: bool,
    /// Columns available, used by the verbose layout to decide how much fits
    /// (see [`fit_to_width`]). `None` means unlimited — the right answer when
    /// the destination is a file or a pipe rather than a window.
    pub width: Option<usize>,
}

impl Default for GpuViewOptions {
    fn default() -> Self {
        Self {
            color: false,
            processes: true,
            verbose: false,
            width: None,
        }
    }
}

/// Columns a rendered string occupies once the terminal has eaten the escapes.
///
/// Two ways to get this wrong, and this avoids both. Laying out against
/// `str::len` counts the escapes, so a coloured block aligns perfectly when
/// piped and falls apart the moment colour is on. Counting `chars` instead
/// fixes that but still treats a CJK glyph or an emoji as one cell when the
/// terminal draws two — and process names are exactly where those turn up.
fn visible_len(s: &str) -> usize {
    use unicode_width::UnicodeWidthChar;

    let mut n = 0;
    let mut in_escape = false;
    for ch in s.chars() {
        if in_escape {
            // A CSI sequence runs until its final byte, which is alphabetic
            // (`m` for the colour ones this module emits).
            in_escape = !ch.is_ascii_alphabetic();
        } else if ch == '\x1b' {
            in_escape = true;
        } else {
            n += ch.width().unwrap_or(0);
        }
    }
    n
}

/// Drop characters off the end until `s` fits `max` columns, marking the cut
/// with `…`. Measured in display cells, so a wide glyph costs the two it draws.
fn elide_tail(s: &str, max: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if max == 0 {
        return String::new();
    }
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        out.push(ch);
    }
    out.push('…');
    out
}

/// [`elide_tail`] from the other end: keep the *last* `max` columns.
///
/// For paths, where the executable is at the end and the directories in front
/// of it are the part worth losing.
fn elide_front(s: &str, max: usize) -> String {
    use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

    if max == 0 {
        return String::new();
    }
    if s.width() <= max {
        return s.to_string();
    }
    let mut tail: Vec<char> = Vec::new();
    let mut used = 0;
    for ch in s.chars().rev() {
        let w = ch.width().unwrap_or(0);
        if used + w > max - 1 {
            break;
        }
        used += w;
        tail.push(ch);
    }
    tail.push('…');
    tail.iter().rev().collect()
}

/// The escape sequence that rewinds over a previous frame, so a repeating
/// display updates in place instead of scrolling.
///
/// `\x1b[{n}A` moves the cursor up `n` lines; `\x1b[0J` erases from there to
/// the end of the screen. The erase matters as much as the rewind: the frame
/// count changes when a process starts or exits, and without clearing, the
/// tail of a taller previous frame stays on screen as garbage.
///
/// Returns empty when there is nothing to rewind over (the first frame) or
/// when output is not a terminal — piping into a file or `grep` should get one
/// block after another, not escape codes.
pub fn rewind(previous_lines: usize, is_terminal: bool) -> String {
    if previous_lines == 0 || !is_terminal {
        return String::new();
    }
    format!("\x1b[{previous_lines}A\x1b[0J")
}

/// Switch to the alternate screen buffer and hide the cursor.
///
/// This is what `gpustat -i` does, and the difference is bigger than it sounds:
/// the frame is pinned to the top-left of a surface of its own, so it never
/// interleaves with scrollback, never sits at whatever column the prompt left
/// the cursor at, and — the part that actually reads as "unsteady" otherwise —
/// does not shift down the screen when a process appears and the frame grows a
/// line. Leaving restores the previous screen exactly, prompt and all.
///
/// Empty when the destination is not a terminal, so a pipe still receives one
/// clean block after another.
pub fn enter_alt_screen(is_terminal: bool) -> &'static str {
    if is_terminal {
        "\x1b[?1049h\x1b[?25l"
    } else {
        ""
    }
}

/// Undo [`enter_alt_screen`]: show the cursor, restore the previous screen.
///
/// Must run on *every* exit path, including a signal or a panic — a process
/// that dies inside the alternate screen leaves the user staring at a blank
/// terminal with no cursor and no obvious way back.
pub fn leave_alt_screen(is_terminal: bool) -> &'static str {
    if is_terminal {
        "\x1b[?25h\x1b[?1049l"
    } else {
        ""
    }
}

/// Move to the top-left of the alternate screen and clear what is below.
///
/// The counterpart to [`rewind`] for the alt-screen path: because the frame
/// always starts at the same cell, its height can change without moving
/// anything, and there is no line count to track between iterations.
pub fn home(is_terminal: bool) -> &'static str {
    if is_terminal { "\x1b[H\x1b[0J" } else { "" }
}

/// Render the whole block: a header line, then one line per GPU (plus
/// processes). Returns a message rather than nothing when no GPU is present —
/// silence would look like a bug.
pub fn format_gpu_block(snap: &Value, opts: GpuViewOptions) -> String {
    let gpus = snap
        .get("gpu")
        .and_then(|g| g.get("gpus"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = String::new();
    out.push_str(&header_line(snap, opts));
    out.push('\n');

    if gpus.is_empty() {
        out.push_str(
            "no NVIDIA GPU detected (NVML unavailable, or no supported device on this host)\n",
        );
        return out;
    }

    let procs = snap
        .get("gpu")
        .and_then(|g| g.get("gpu_processes"))
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    // One identity-column width for the whole block, not one per device, so
    // the VRAM figures line up in a single column even on a box where GPU 0
    // runs `python` and GPU 1 runs something with a long path.
    let label_width = procs
        .iter()
        .map(|p| ProcLabel::from(p).width())
        .max()
        .unwrap_or(0);

    for gpu in &gpus {
        let id = gpu.get("gpu_id").and_then(Value::as_u64);
        let mine = processes_for(&procs, id);
        // Compact names the processes inline as a fourth group, so the frame is
        // two lines whose height never changes. Verbose gives each one its own
        // aligned row — more to read, but it has the PID and SM share on it.
        let inline: &[&Value] = if opts.verbose || !opts.processes {
            &[]
        } else {
            &mine
        };
        out.push_str(&gpu_line(gpu, inline, opts));
        out.push('\n');
        if opts.processes && opts.verbose {
            for line in process_lines(&mine, opts, label_width) {
                out.push_str(&line);
                out.push('\n');
            }
        }
    }
    out
}

/// The processes attributed to one device.
///
/// A process and a device that both name an id must agree; when the snapshot
/// carries no id at all, the process is shown under every card rather than
/// hidden — an unattributed process holding VRAM is still worth seeing.
fn processes_for(procs: &[Value], gpu_id: Option<u64>) -> Vec<&Value> {
    procs
        .iter()
        .filter(
            |p| match (gpu_id, p.get("gpu_id").and_then(Value::as_u64)) {
                (Some(want), Some(has)) => want == has,
                _ => true,
            },
        )
        .collect()
}

/// `basalt   Sat Aug 14 2026  18:39:01   driver 595.84  cuda 13.0`
///
/// Everything after the hostname is context rather than a reading, so it is all
/// grey — under the rule that only measurements get a hue, the clock and the
/// driver are furniture.
fn header_line(snap: &Value, opts: GpuViewOptions) -> String {
    let c = opts.color;
    let host = snap
        .get("system")
        .and_then(|s| s.get("hostname"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let gpu = snap.get("gpu");
    let field = |key: &str| {
        gpu.and_then(|g| g.get(key))
            .and_then(Value::as_str)
            .unwrap_or("")
    };

    let mut line = format!(
        "{}  {}",
        paint(host, "", true, c),
        paint(&human_time(snap), GRAY, false, c),
    );
    // Both are omitted rather than shown empty when the driver is silent.
    let driver = field("driver_version");
    if !driver.is_empty() {
        line.push_str(&paint(&format!("   driver {driver}"), GRAY, false, c));
    }
    let cuda = field("cuda_version");
    if !cuda.is_empty() {
        line.push_str(&paint(&format!("  cuda {cuda}"), GRAY, false, c));
    }
    line
}

/// `Sat Aug 14 2026  18:39:01` — a header a person glances at, so it is written
/// the way a person writes a date. An RFC-3339 stamp is the right thing to put
/// in the snapshot and the wrong thing to put on screen.
///
/// Built from `now.epoch_ms` rather than by reparsing `now.iso`: the epoch is
/// already in the snapshot, so this needs no error path for a malformed string
/// and no assumption about which RFC-3339 spelling the producer chose. Falls
/// back to the raw `iso` text when the epoch is missing, so a snapshot from an
/// older producer still shows a time rather than a blank.
fn human_time(snap: &Value) -> String {
    use chrono::TimeZone;

    let now = snap.get("now");
    if let Some(ms) = now.and_then(|n| n.get("epoch_ms")).and_then(Value::as_i64)
        && let Some(dt) = chrono::Local.timestamp_millis_opt(ms).single()
    {
        // `%e` space-pads the day, so `Aug  4` and `Aug 14` stay one width and
        // the time after them does not shuffle between frames.
        return dt.format("%a %b %e %Y  %H:%M:%S").to_string();
    }
    now.and_then(|n| n.get("iso"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

/// `[0] NVIDIA GeForce RTX 5090 | 45°C,   0 %,   0 %,  24 / 575 W | 660 / 32607 MiB | python(500M)`
///
/// ## Why the separators are not all the same
///
/// The line is **three groups** — identity, then the thermal-and-power cluster,
/// then memory — with a fourth carrying either the clocks (verbose) or the
/// processes holding VRAM (compact). Bars divide the groups; commas divide the
/// readings inside the cluster.
///
/// An earlier draft put a bar between every field, which produced seven peers
/// in a row and no hierarchy at all: nothing told the eye that temperature, fan,
/// utilisation and power are four facets of one question ("how hard is this card
/// working, and is it coping") while VRAM is a different question entirely.
/// Seven flat items is at the edge of what anyone scans without reading; three
/// groups is immediate. This is `gpustat`'s structure, and it is the single
/// biggest reason its line is easier to take in than ours was.
///
/// Order inside the cluster is `gpustat`'s too — temperature, fan, utilisation,
/// power. The fan carries no label: it is the only cyan on the line, and sitting
/// between a temperature and a utilisation it is unambiguous by position.
fn gpu_line(gpu: &Value, inline_procs: &[&Value], opts: GpuViewOptions) -> String {
    let c = opts.color;
    let num = |k: &str| gpu.get(k).and_then(Value::as_f64);
    let id = gpu.get("gpu_id").and_then(Value::as_u64).unwrap_or(0);
    let name = gpu.get("name").and_then(Value::as_str).unwrap_or("GPU");

    // ── the thermal-and-power cluster ──────────────────────────────────
    let mut fields: Vec<String> = Vec::new();

    // Temperature: the severity ladder, and the only red on the line.
    if let Some(t) = num("temperature") {
        let hue = temp_hue(t);
        fields.push(format!(
            "{}{}",
            paint(&format!("{t:>3.0}"), hue, t >= TEMP_BOLD, c),
            unit("°C", c),
        ));
    }
    // The fan and the utilisation are both a bare percentage, and what tells
    // them apart is the hue — cyan against green. Colour is deliberately off
    // when this is piped, and there the words have to come back: `0 %, 0 %` in
    // a log file or in front of a script cannot be resolved by anyone. The
    // label and the hue are alternatives, so exactly one of them is present.
    let word = |w: &str| if c { String::new() } else { format!("{w} ") };
    if let Some(f) = num("fan_speed") {
        fields.push(format!(
            "{}{} {}",
            word("fan"),
            paint(&format!("{f:>3.0}"), HUE_FAN, f >= ENGAGED, c),
            unit("%", c),
        ));
    }
    if let Some(u) = num("gpu_percent") {
        fields.push(format!(
            "{}{} {}",
            word("util"),
            paint(&format!("{u:>3.0}"), HUE_UTIL, u >= ENGAGED, c),
            unit("%", c),
        ));
    }
    // Power against its limit. The draw is the reading; the limit is a constant
    // of the card, so it goes grey and only the draw can brighten.
    if let (Some(used), Some(limit)) = (num("power_usage_mw"), num("power_limit_mw")) {
        let share = if limit > 0.0 {
            used / limit * 100.0
        } else {
            0.0
        };
        fields.push(format!(
            "{} {} {} {}",
            paint(
                &format!("{:>3.0}", used / 1000.0),
                HUE_POWER,
                share >= ENGAGED,
                c
            ),
            paint("/", GRAY, false, c),
            paint(&format!("{:>3.0}", limit / 1000.0), GRAY, false, c),
            unit("W", c),
        ));
    }
    // ── the groups after the cluster ───────────────────────────────────
    // A device that reported none of the four readings contributes no cluster
    // at all; pushing an empty one would leave a separator with nothing on
    // either side of it.
    let mut groups: Vec<String> = Vec::new();
    if !fields.is_empty() {
        groups.push(fields.join(&paint(", ", GRAY, false, c)));
    }

    // VRAM against total. Yellow here is the same yellow the process entries
    // use, so it is obvious which of them holds the total.
    if let (Some(used), Some(total)) = (num("memory_used"), num("memory_total")) {
        let mib = |v: f64| (v / 1024.0 / 1024.0).round();
        let share = if total > 0.0 {
            used / total * 100.0
        } else {
            0.0
        };
        groups.push(format!(
            "{} {} {} {}",
            paint(&format!("{:>6.0}", mib(used)), HUE_MEM, share >= ENGAGED, c),
            paint("/", GRAY, false, c),
            paint(&format!("{:>6.0}", mib(total)), GRAY, false, c),
            unit("MiB", c),
        ));
    }
    if opts.verbose {
        // Clocks are two independent live readings — graphics and memory — not
        // a value against a reference. Writing them as `2400/13801` borrowed
        // the `/` that power and VRAM use for "out of", so the field read as a
        // ratio whose denominator inexplicably moved. Naming each one removes
        // the false pair and keeps `/` meaning one thing everywhere.
        //
        // Both stay plain: without a max clock to measure against there is no
        // honest way to say whether a frequency is high, and inventing a
        // per-card threshold to bold would be a guess dressed as a reading.
        if let (Some(g), Some(m)) = (num("clock_graphics_mhz"), num("clock_memory_mhz")) {
            groups.push(format!(
                "{} {} {} {} {}",
                paint("gfx", GRAY, false, c),
                paint(&format!("{g:>4.0}"), HUE_CLOCK, false, c),
                paint("mem", GRAY, false, c),
                paint(&format!("{m:>5.0}"), HUE_CLOCK, false, c),
                unit("MHz", c),
            ));
        }
    } else if !inline_procs.is_empty() {
        // Compact names the holders right here, `gpustat`-style, so the whole
        // answer is one line: basename and rounded VRAM, nothing else.
        groups.push(
            inline_procs
                .iter()
                .map(|p| {
                    let label = ProcLabel::from(p);
                    let mem = proc_memory(p)
                        .map(|m| format!("{:.0}M", m / 1024.0 / 1024.0))
                        .unwrap_or_else(|| "?".into());
                    format!(
                        "{}{}{}{}",
                        paint(label.basename(), HUE_NAME, false, c),
                        paint("(", GRAY, false, c),
                        paint(&mem, HUE_MEM, false, c),
                        paint(")", GRAY, false, c),
                    )
                })
                .collect::<Vec<_>>()
                .join(" "),
        );
    }

    let bar = paint(" | ", GRAY, false, c);
    let identity = |name: &str| {
        format!(
            "{} {}",
            paint(&format!("[{id}]"), HUE_INDEX, false, c),
            paint(name, HUE_NAME, false, c),
        )
    };
    let assemble = |name: &str, groups: &[String]| {
        if groups.is_empty() {
            // Nothing to separate from: a device that reported nothing is just
            // its own name, not a name trailing an empty bar.
            identity(name)
        } else {
            format!("{}{bar}{}", identity(name), groups.join(&bar))
        }
    };

    let line = assemble(name, &groups);
    match opts.width {
        // Compact may shorten its name but never drop a group: its trailing
        // group is the list of processes holding the card, which is the most
        // valuable thing on the line, not the least.
        Some(w) if visible_len(&line) > w => {
            fit_to_width(name, &groups, w, opts.verbose, &assemble)
        }
        _ => line,
    }
}

/// Shortest device name worth rendering. Below this an abbreviation stops
/// identifying anything — `…` in place of a name is not a shorter name, it is a
/// missing one — so the line is allowed to overflow instead.
const MIN_NAME: usize = 10;

/// Shrink an over-long line to `width`, giving up the least useful thing first.
///
/// Three steps, in order of what a reader can most afford to lose:
///
/// 1. **The vendor prefix.** `NVIDIA ` is identical on every card in the box,
///    so removing it costs literally nothing and is always worth doing first.
/// 2. **The trailing group**, but only when `may_drop_groups` — that is, in
///    verbose, where it is the clocks: the field least often read, and the
///    reason this layout overflows at all. Compact's trailing group is the list
///    of processes holding the card, which is the most valuable thing on the
///    line rather than the least, so compact never reaches this step.
/// 3. **The tail of the name**, down to [`MIN_NAME`] and no further.
///
/// The readings are never sacrificed, and neither is the name entirely: past
/// the floor the line simply overflows and the terminal wraps it, which is what
/// `gpustat` does at every width. An over-long line is a nuisance; one that has
/// dropped the numbers, or abbreviated a card to `…`, is a lie about fitting.
fn fit_to_width(
    name: &str,
    groups: &[String],
    width: usize,
    may_drop_groups: bool,
    assemble: &dyn Fn(&str, &[String]) -> String,
) -> String {
    // 1. The vendor prefix, which carries no information on any row.
    let short = name.strip_prefix("NVIDIA ").unwrap_or(name);
    let mut kept = groups.to_vec();
    if visible_len(&assemble(short, &kept)) <= width {
        return assemble(short, &kept);
    }

    // 2. Trailing groups, down to cluster + memory — verbose only.
    if may_drop_groups {
        while kept.len() > 2 && visible_len(&assemble(short, &kept)) > width {
            kept.pop();
        }
        if visible_len(&assemble(short, &kept)) <= width {
            return assemble(short, &kept);
        }
    }

    // 3. Elide the tail of the name: as far as is needed, never below
    //    [`MIN_NAME`], and never mistaking "cannot fit" for "need not try".
    //    An earlier form bailed out whenever the target was unreachable, which
    //    meant a device reporting a 300-character name kept every one of them
    //    precisely when trimming would have helped most.
    let over = visible_len(&assemble(short, &kept)) - width;
    let len = visible_len(short);
    let budget = len.saturating_sub(over).max(MIN_NAME);
    if budget >= len {
        return assemble(short, &kept);
    }
    assemble(&elide_tail(short, budget), &kept)
}

/// One indented line per process holding memory on this device.
///
/// The VRAM figure is painted in the same yellow as the device's memory total,
/// which is the point of the list: the eye pairs `30080 MiB` here with
/// `30750 / 32607 MiB` above and the question "what is holding my card" is
/// answered without reading a word. Identity — user and PID — stays grey.
///
/// `label_width` is the identity column measured across every process in the
/// block, so the VRAM figures form one column down the whole frame rather than
/// stepping in and out with each process name.
fn process_lines(mine: &[&Value], opts: GpuViewOptions, label_width: usize) -> Vec<String> {
    let c = opts.color;
    if mine.is_empty() {
        return vec![format!(
            "    {}",
            paint("no compute processes", GRAY, false, c)
        )];
    }
    mine.iter()
        .map(|p| {
            let label = ProcLabel::from(p);
            let mem = proc_memory(p);
            let util = p.get("gpu_util").and_then(Value::as_f64);

            let mut line = String::from("    ");
            // A user the snapshot does not carry is left out entirely rather
            // than emitting an empty pair of escapes.
            if let Some(u) = &label.user {
                line.push_str(&paint(&format!("{u}:"), GRAY, false, c));
            }
            line.push_str(&paint(&label.name, HUE_NAME, false, c));
            line.push_str(&paint(&format!("({})", label.pid), GRAY, false, c));
            // Pad *after* painting, so the escapes around the identity never
            // count toward the column width.
            line.push_str(&" ".repeat(label_width.saturating_sub(label.width())));

            match mem {
                Some(m) => {
                    let mib = m / 1024.0 / 1024.0;
                    line.push_str(&paint(&format!("  {mib:>6.0}"), HUE_MEM, true, c));
                    line.push_str(&unit(" MiB", c));
                }
                // Right-aligned in the same column so a process whose memory
                // the snapshot omits does not shift the rows around it.
                None => line.push_str(&paint("       ?    ", GRAY, false, c)),
            }
            if let Some(u) = util {
                line.push_str(&paint(&format!("  {u:>3.0}"), HUE_UTIL, u >= ENGAGED, c));
                line.push_str(&unit(" %", c));
            }
            line
        })
        .collect()
}

/// Bytes of VRAM a process holds.
///
/// The gpu plugin emits this as `gpu_memory`; `memory` and `used_memory` are
/// accepted too so a snapshot from another producer still renders. Reading only
/// `memory` was once the reason every real process row showed `?`.
fn proc_memory(p: &Value) -> Option<f64> {
    p.get("gpu_memory")
        .or_else(|| p.get("memory"))
        .or_else(|| p.get("used_memory"))
        .and_then(Value::as_f64)
}

/// The identity half of a process row — `user:name(pid)` — kept as parts so
/// each piece keeps its own colour, and measurable as a whole so the VRAM
/// figures downstream can be aligned into a column.
///
/// Width is computed from the *text*, never from the rendered string: the ANSI
/// escapes are zero-width on screen but not in a `str`, and padding to the
/// latter is the classic way to get a column that looks ragged only when
/// colour is on.
struct ProcLabel {
    user: Option<String>,
    name: String,
    pid: String,
}

impl ProcLabel {
    /// Longest identity this renders before the name is elided. Chosen so a
    /// deeply-nested container path cannot push the VRAM column off screen.
    const MAX_NAME: usize = 32;

    fn from(p: &Value) -> Self {
        let raw = p
            .get("name")
            .or_else(|| p.get("process_name"))
            .and_then(Value::as_str)
            .unwrap_or("?");
        // Elide from the front: the tail of a path is the executable, which is
        // the part worth keeping when something has to go.
        let name = elide_front(raw, Self::MAX_NAME);
        Self {
            user: p
                .get("user")
                .and_then(Value::as_str)
                .map(ToString::to_string),
            name,
            pid: p
                .get("pid")
                .map(|v| match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                })
                .unwrap_or_default(),
        }
    }

    /// Just the executable, for the compact line — `/app/llama-server` is a
    /// fact about a container layout, not about what is using the card, and on
    /// a line that names every holder it is the part that does not fit.
    fn basename(&self) -> &str {
        self.name
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.name)
    }

    /// Display columns this occupies once rendered, escapes excluded.
    ///
    /// Display cells rather than `chars`: this is what the VRAM column is
    /// padded against, so a CJK process name counted as narrow would shove
    /// every figure after it out of line.
    fn width(&self) -> usize {
        use unicode_width::UnicodeWidthStr;
        self.user.as_deref().map_or(0, |u| u.width() + 1) + self.name.width() + self.pid.width() + 2
    }
}

/// Wrap `text` in a metric hue, bold when `hot`.
///
/// Returns the text untouched when colour is off, which is what lets the
/// layout above be written once instead of as two parallel code paths — the
/// piped output is the coloured output minus the escapes, by construction.
fn paint(text: &str, hue: &str, hot: bool, color: bool) -> String {
    // Never wrap nothing in escapes: a snapshot missing a hostname or a user
    // would otherwise emit a styled span with no glyphs in it, which is
    // invisible on screen but real in the string a test or a pipe sees.
    if !color || text.is_empty() {
        return text.to_string();
    }
    if hot {
        format!("{BOLD}{hue}{text}{RESET}")
    } else {
        format!("{hue}{text}{RESET}")
    }
}

/// Temperature is the only GPU metric with a genuine danger ladder, so it is
/// the only one whose hue tracks its value.
///
/// The breakpoints are the tool-wide thermal ladder (see
/// `tui::palette::color_for_temperature`) — 50 warm, 70 hot, 85 critical —
/// rather than the 80/90 this mode used to apply on its own. The hues differ
/// from the TUI's on purpose: the shared theme paints CAREFUL blue, which is
/// the wrong signal for a temperature, so this ladder runs green → yellow →
/// red. Combined with bold at 50°C that gives four legible states — cool,
/// warm, hot, critical — from two channels.
fn temp_hue(c: f64) -> &'static str {
    if c >= 85.0 {
        RED
    } else if c >= 70.0 {
        YELLOW
    } else {
        GREEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn snap() -> Value {
        json!({
            "system": { "hostname": "host" },
            // Both spellings: the human header is built from the epoch, and the
            // ISO text is the fallback when a producer omits it.
            "now": { "iso": "2026-08-04T00:02:21-07:00", "epoch_ms": 1_785_830_541_000i64 },
            "gpu": {
                "driver_version": "595.84",
                "cuda_version": "13.0",
                "gpus": [{
                    "gpu_id": 0,
                    "name": "NVIDIA GeForce RTX 5090",
                    "temperature": 45,
                    "gpu_percent": 12.0,
                    "fan_speed": 30,
                    "power_usage_mw": 23578,
                    "power_limit_mw": 575000,
                    "memory_used": 692191232u64,
                    "memory_total": 34190917632u64,
                    "memory_percent": 2.0,
                    "clock_graphics_mhz": 180,
                    "clock_memory_mhz": 405,
                }],
                // `gpu_memory` is the key the gpu plugin actually emits — the
                // fixture used to say `memory`, so this test passed while the
                // real snapshot rendered "?".
                "gpu_processes": [
                    { "pid": "4212", "name": "python3", "gpu_memory": 524288000u64, "gpu_util": 97 }
                ],
            },
        })
    }

    /// The two-line default, without a flag.
    fn compact() -> GpuViewOptions {
        GpuViewOptions::default()
    }

    /// Clocks, and a row per process.
    fn verbose() -> GpuViewOptions {
        GpuViewOptions {
            verbose: true,
            ..GpuViewOptions::default()
        }
    }

    #[test]
    fn one_line_carries_every_field_gpustat_shows() {
        let out = format_gpu_block(&snap(), compact());
        let gpu_line = out.lines().nth(1).expect("a gpu line");
        for expected in ["[0]", "RTX 5090", "45°C", "12 %", "575 W", "MiB"] {
            assert!(
                gpu_line.contains(expected),
                "missing {expected}: {gpu_line}"
            );
        }
        // Memory in MiB, not bytes: 692191232 / 1024² = 660.
        assert!(gpu_line.contains("660"), "got {gpu_line}");
        // …of 32607 MiB total (34190917632 / 1024²).
        assert!(gpu_line.contains("32607"), "got {gpu_line}");
        // Clocks are the field nobody watches, so they wait for --gpu-verbose.
        assert!(!gpu_line.contains("MHz"), "got {gpu_line}");
        assert!(
            format_gpu_block(&snap(), verbose())
                .lines()
                .nth(1)
                .is_some_and(|l| l.contains("MHz")),
            "verbose keeps the clocks"
        );
    }

    /// Three groups, not seven peers: bars divide the groups, commas divide the
    /// readings inside the thermal-and-power cluster. This is the hierarchy the
    /// flat all-bars version lacked.
    #[test]
    fn the_line_is_grouped_rather_than_a_row_of_equal_fields() {
        let line = format_gpu_block(&snap(), compact())
            .lines()
            .nth(1)
            .expect("a gpu line")
            .to_string();
        // identity | cluster | memory | processes
        assert_eq!(line.matches('|').count(), 3, "got {line}");
        // temp, fan, util, power — three commas between four readings.
        assert_eq!(line.matches(',').count(), 3, "got {line}");
    }

    /// Hue and label are alternatives for the same job, so a piped line — the
    /// one a script or a log actually reads — must not be left with two bare
    /// percentages and no way to tell the fan from the utilisation.
    #[test]
    fn a_line_without_colour_names_the_fields_colour_would_have_distinguished() {
        let plain = format_gpu_block(&snap(), compact());
        let line = plain.lines().nth(1).expect("a gpu line");
        assert!(line.contains("fan  30 %"), "got {line}");
        assert!(line.contains("util  12 %"), "got {line}");

        // With colour on the hue does that work, and the words are noise.
        let colored = format_gpu_block(
            &snap(),
            GpuViewOptions {
                color: true,
                ..compact()
            },
        );
        let line = colored.lines().nth(1).expect("a gpu line");
        assert!(!line.contains("fan"), "no redundant label: {line:?}");
        assert!(!line.contains("util"), "no redundant label: {line:?}");
        // The readings are still there, still told apart by hue alone.
        assert!(
            line.contains(&format!("{CYAN} 30")),
            "fan is cyan: {line:?}"
        );
        assert!(
            line.contains(&format!("{GREEN} 12")),
            "util is green: {line:?}"
        );
    }

    /// `gpustat`'s order, because that is the order the muscle memory expects:
    /// temperature, fan, utilisation, power.
    #[test]
    fn the_cluster_follows_gpustats_field_order() {
        let mut s = snap();
        s["gpu"]["gpus"][0]["fan_speed"] = json!(41);
        s["gpu"]["gpus"][0]["gpu_percent"] = json!(62.0);
        let line = format_gpu_block(&s, compact())
            .lines()
            .nth(1)
            .expect("a gpu line")
            .to_string();
        let cluster = line.split('|').nth(1).expect("the cluster");
        let at = |needle: &str| cluster.find(needle).expect(needle);
        assert!(at("45") < at("41"), "temp before fan: {cluster}");
        assert!(at("41") < at("62"), "fan before util: {cluster}");
        assert!(at("62") < at("24"), "util before power: {cluster}");
    }

    /// Verbose gives each holder a row of its own, with the PID and SM share
    /// that do not fit on a shared line.
    #[test]
    fn verbose_lists_each_process_on_its_own_row() {
        let out = format_gpu_block(&snap(), verbose());
        assert!(out.contains("python3(4212)"), "got {out}");
        assert!(out.contains("500 MiB"), "500 MiB of VRAM: {out}");
        assert!(out.contains("97 %"), "per-process utilisation: {out}");
    }

    /// Compact names them inline instead, so the frame stays two lines: the
    /// basename and its rounded VRAM, and nothing else.
    #[test]
    fn compact_names_processes_inline_after_the_memory() {
        let out = format_gpu_block(&snap(), compact());
        assert!(out.contains("python3(500M)"), "got {out}");
        assert!(!out.contains("4212"), "no PID on the compact line: {out}");
        assert_eq!(out.lines().count(), 2, "header + one card: {out}");
    }

    /// The compact line drops the directories a container path carries — they
    /// describe an image layout, not what is using the card.
    #[test]
    fn compact_names_the_executable_not_its_path() {
        let mut s = snap();
        s["gpu"]["gpu_processes"][0]["name"] = json!("/usr/local/bin/llama-server");
        let out = format_gpu_block(&s, compact());
        assert!(out.contains("llama-server("), "got {out}");
        assert!(!out.contains("/usr/local/bin"), "got {out}");
        // Verbose keeps the full path: there it has a row to itself.
        let out = format_gpu_block(&s, verbose());
        assert!(out.contains("/usr/local/bin/llama-server"), "got {out}");
    }

    #[test]
    fn rewind_moves_up_exactly_the_previous_frame() {
        assert_eq!(rewind(3, true), "\x1b[3A\x1b[0J");
        // First frame: nothing to rewind over.
        assert_eq!(rewind(0, true), "");
        // Not a terminal: a piped consumer gets clean blocks, not escapes.
        assert_eq!(rewind(3, false), "");
    }

    /// The frame's line count is what the next rewind depends on, so it has to
    /// match what was actually printed.
    #[test]
    fn line_count_matches_what_was_printed() {
        let out = format_gpu_block(&snap(), compact());
        assert!(out.ends_with('\n'), "every line is terminated");
        // header + gpu line = 2
        assert_eq!(out.lines().count(), 2, "got {out}");
        // header + gpu line + one process row = 3
        let out = format_gpu_block(&snap(), verbose());
        assert_eq!(out.lines().count(), 3, "got {out}");
    }

    /// The reason compact is the default for something left running: its height
    /// is a function of the number of cards alone, so the frame never jumps
    /// when a job starts or exits.
    #[test]
    fn the_compact_frame_keeps_its_height_as_processes_come_and_go() {
        let busy = format_gpu_block(&snap(), compact()).lines().count();
        let mut s = snap();
        s["gpu"]["gpu_processes"] = json!([]);
        let idle = format_gpu_block(&s, compact()).lines().count();
        assert_eq!(
            busy, idle,
            "compact height must not depend on process count"
        );

        // Verbose is explicitly the opposite trade: it grows a row per process.
        let mut two = snap();
        two["gpu"]["gpu_processes"] = json!([
            { "pid": "1", "name": "a", "gpu_memory": 1u64 },
            { "pid": "2", "name": "b", "gpu_memory": 2u64 },
        ]);
        assert_eq!(format_gpu_block(&two, verbose()).lines().count(), 4);
        assert_eq!(format_gpu_block(&s, verbose()).lines().count(), 3);
    }

    #[test]
    fn no_gpu_says_so_rather_than_printing_nothing() {
        let out = format_gpu_block(&json!({"gpu": {"gpus": []}}), GpuViewOptions::default());
        assert!(out.contains("no NVIDIA GPU detected"), "got {out}");
    }

    /// Verbose has a row to spare, so it says so; compact would have to grow a
    /// line to tell you nothing, and simply ends after the memory instead.
    #[test]
    fn an_idle_card_lists_no_processes_explicitly() {
        let mut s = snap();
        s["gpu"]["gpu_processes"] = json!([]);
        let out = format_gpu_block(&s, verbose());
        assert!(out.contains("no compute processes"), "got {out}");
        let out = format_gpu_block(&s, compact());
        assert_eq!(out.lines().count(), 2, "got {out}");
    }

    /// Piped output must be clean text — a script reading this should not have
    /// to strip escapes.
    #[test]
    fn colour_is_opt_in() {
        let plain = format_gpu_block(&snap(), GpuViewOptions::default());
        assert!(!plain.contains('\x1b'), "no escapes when colour is off");
        let colored = format_gpu_block(
            &snap(),
            GpuViewOptions {
                color: true,
                processes: true,
                verbose: true,
                width: None,
            },
        );
        assert!(colored.contains('\x1b'), "colour when asked for");
    }

    /// A hot card is the one thing that should look alarming; a busy one is
    /// not distress.
    #[test]
    fn only_temperature_uses_the_hot_ladder() {
        assert_eq!(temp_hue(45.0), GREEN);
        assert_eq!(temp_hue(75.0), YELLOW);
        assert_eq!(temp_hue(95.0), RED);
    }

    /// Red is reserved for heat. A card pinned at 100% with full VRAM is doing
    /// its job, and if that renders the same as a thermal fault the colour
    /// stops carrying information.
    #[test]
    fn a_fully_loaded_card_is_never_painted_red() {
        let mut s = snap();
        s["gpu"]["gpus"][0]["gpu_percent"] = json!(100.0);
        s["gpu"]["gpus"][0]["memory_used"] = s["gpu"]["gpus"][0]["memory_total"].clone();
        s["gpu"]["gpus"][0]["memory_percent"] = json!(100.0);
        s["gpu"]["gpus"][0]["power_usage_mw"] = json!(575_000);
        s["gpu"]["gpus"][0]["temperature"] = json!(45);
        let out = format_gpu_block(
            &s,
            GpuViewOptions {
                color: true,
                processes: true,
                verbose: true,
                width: None,
            },
        );
        assert!(!out.contains(RED), "nothing but heat may be red: {out:?}");
    }

    /// Hue is identity: the same metric keeps its colour regardless of value,
    /// which is what lets the eye skip the units.
    #[test]
    fn metric_hues_do_not_move_with_the_value() {
        let line = |util: f64| {
            let mut s = snap();
            s["gpu"]["gpus"][0]["gpu_percent"] = json!(util);
            gpu_line(
                &s["gpu"]["gpus"][0],
                &[],
                GpuViewOptions {
                    color: true,
                    processes: false,
                    verbose: true,
                    width: None,
                },
            )
        };
        // Idle and saturated: green either way, and only the weight differs.
        assert!(line(0.0).contains(&format!("{GREEN}  0")));
        assert!(line(100.0).contains(&format!("{BOLD}{GREEN}100")));
    }

    /// Everything that is not a measurement is grey — units included. A unit
    /// labels its field the way `fan` labels the fan field, and hueing one kind
    /// of label but not the other left a bright `W` sitting against a grey
    /// limit, drawing the eye to the one glyph with nothing to say.
    #[test]
    fn units_are_furniture_not_measurements() {
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                color: true,
                processes: false,
                verbose: true,
                width: None,
            },
        );
        for (u, hue, what) in [
            ("W", MAGENTA, "power"),
            ("MiB", YELLOW, "VRAM"),
            ("MHz", BLUE, "clock"),
            ("°C", GREEN, "temperature"),
        ] {
            assert!(
                line.contains(&format!("{GRAY}{u}")),
                "{what} unit should be grey: {line:?}"
            );
            assert!(
                !line.contains(&format!("{hue}{u}")),
                "{what} unit should not take its metric hue: {line:?}"
            );
        }
    }

    /// A limit and a total never move, so they are furniture rather than
    /// readings: grey, and never a candidate for bold.
    #[test]
    fn references_are_grey_not_a_metric_hue() {
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                color: true,
                processes: false,
                verbose: true,
                width: None,
            },
        );
        assert!(
            line.contains(&format!("{GRAY}575")),
            "power limit: {line:?}"
        );
        assert!(
            line.contains(&format!("{GRAY} 32607")),
            "VRAM total: {line:?}"
        );
        assert!(
            !line.contains(&format!("{MAGENTA}575")),
            "the limit is not a power reading: {line:?}"
        );
    }

    /// Bold means elevated, and nothing else. This fixture is an idle card —
    /// 24W of 575 and 660 MiB of 32607 — so neither may brighten, which is the
    /// bug an earlier "always bold the live half" rule produced.
    #[test]
    fn an_idle_card_bolds_no_fractional_metric() {
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                color: true,
                processes: false,
                verbose: true,
                width: None,
            },
        );
        assert!(
            line.contains(&format!("{MAGENTA} 24")),
            "4% of the limit is not elevated: {line:?}"
        );
        assert!(
            line.contains(&format!("{YELLOW}   660")),
            "2% of VRAM is not elevated: {line:?}"
        );
        assert!(
            !line.contains(&format!("{BOLD}{MAGENTA}")),
            "no bold power at idle: {line:?}"
        );
        assert!(
            !line.contains(&format!("{BOLD}{YELLOW}")),
            "no bold VRAM at idle: {line:?}"
        );
    }

    /// …and the same fields do brighten once the card is genuinely working.
    #[test]
    fn a_working_card_bolds_the_reading_but_never_the_reference() {
        let mut g = snap()["gpu"]["gpus"][0].clone();
        g["power_usage_mw"] = json!(400_000); // 70% of 575 W
        g["memory_used"] = json!(24_000_000_000u64); // 70% of 32607 MiB
        let line = gpu_line(
            &g,
            &[],
            GpuViewOptions {
                color: true,
                processes: false,
                verbose: true,
                width: None,
            },
        );
        assert!(line.contains(&format!("{BOLD}{MAGENTA}400")), "{line:?}");
        assert!(line.contains(&format!("{BOLD}{YELLOW} 22888")), "{line:?}");
        // The references stay grey and unbolded regardless of load.
        assert!(line.contains(&format!("{GRAY}575")), "{line:?}");
        assert!(line.contains(&format!("{GRAY} 32607")), "{line:?}");
    }

    /// The header is for a person, so the timestamp is written the way a
    /// person writes one — not as the RFC-3339 text the snapshot carries.
    #[test]
    fn the_header_reads_as_a_date_not_a_machine_stamp() {
        let out = format_gpu_block(&snap(), GpuViewOptions::default());
        let header = out.lines().next().expect("a header");
        assert!(header.starts_with("host  "), "got {header:?}");
        // A weekday and a spelled month, and none of the ISO punctuation.
        assert!(
            header.contains("Aug") && header.contains("2026"),
            "got {header:?}"
        );
        assert!(
            !header.contains("2026-08-04T"),
            "no machine stamp: {header:?}"
        );
    }

    /// A snapshot that predates `epoch_ms` still shows a time rather than an
    /// empty gap where the clock should be.
    #[test]
    fn a_snapshot_without_an_epoch_falls_back_to_its_iso_text() {
        let mut s = snap();
        s["now"] = json!({ "iso": "2026-08-04T00:02:21-07:00" });
        let out = format_gpu_block(&s, GpuViewOptions::default());
        let header = out.lines().next().expect("a header");
        assert!(
            header.contains("2026-08-04T00:02:21-07:00"),
            "got {header:?}"
        );
    }

    /// The driver is a property of the host, so it belongs in the header.
    #[test]
    fn the_header_carries_the_driver_and_cuda_versions() {
        let out = format_gpu_block(&snap(), GpuViewOptions::default());
        let header = out.lines().next().expect("a header");
        assert!(header.contains("driver 595.84"), "got {header:?}");
        assert!(header.contains("cuda 13.0"), "got {header:?}");
    }

    /// A driver-only host reports no CUDA version, and a header should not
    /// advertise an empty field for it.
    #[test]
    fn versions_the_driver_does_not_report_are_omitted() {
        let mut s = snap();
        s["gpu"].as_object_mut().unwrap().remove("cuda_version");
        s["gpu"].as_object_mut().unwrap().remove("driver_version");
        let out = format_gpu_block(&s, GpuViewOptions::default());
        let header = out.lines().next().expect("a header");
        assert!(!header.contains("cuda"), "got {header:?}");
        assert!(!header.contains("driver"), "got {header:?}");
    }

    /// Verbose trims itself to the window rather than wrapping, giving up the
    /// least useful thing first: the clocks, then the vendor prefix that is the
    /// same on every card, then the tail of the name.
    #[test]
    fn verbose_gives_up_the_clocks_before_it_gives_up_a_reading() {
        let g = &snap()["gpu"]["gpus"][0];
        let at = |w: usize| {
            gpu_line(
                g,
                &[],
                GpuViewOptions {
                    verbose: true,
                    width: Some(w),
                    ..GpuViewOptions::default()
                },
            )
        };
        // Roomy: everything fits. Thresholds below are derived from this width
        // rather than written down, so the test measures the *policy* and does
        // not have to be renumbered whenever a field changes length.
        let wide = at(usize::MAX);
        assert!(wide.contains("MHz") && wide.contains("NVIDIA GeForce RTX 5090"));
        let full = visible_len(&wide);

        // One cell short: the vendor prefix goes first, because it is identical
        // on every card and so costs nothing — and that alone is enough.
        let prefixless = at(full - 1);
        assert!(!prefixless.contains("NVIDIA "), "got {prefixless}");
        assert!(prefixless.contains("MHz"), "clocks still fit: {prefixless}");
        assert!(visible_len(&prefixless) < full);

        // Tighter than the prefix can pay for: the clocks go, readings stay.
        let narrow = at(full - 30);
        assert!(!narrow.contains("MHz"), "clocks dropped: {narrow}");
        assert!(visible_len(&narrow) <= full - 30);
        for kept in ["45°C", "24 / 575 W", "32607"] {
            assert!(narrow.contains(kept), "reading survives: {narrow}");
        }

        // Absurdly narrow: the name shrinks to the floor and stops. The
        // readings are never given up, so the line may still overflow — the
        // terminal wraps it, which is what `gpustat` does at every width.
        let tiny = at(20);
        assert!(visible_len(&tiny) < visible_len(&narrow), "shrank: {tiny}");
        assert!(tiny.contains('…'), "name elided: {tiny}");
        for kept in ["45°C", "24 / 575 W", "32607"] {
            assert!(tiny.contains(kept), "reading survives: {tiny}");
        }
    }

    /// The floor must never be read as "cannot fit, so do not try": a device
    /// reporting an absurd name is exactly when trimming helps most, and an
    /// earlier form of the rule kept all 300 characters of it.
    #[test]
    fn a_pathologically_long_name_is_still_trimmed() {
        let mut g = snap()["gpu"]["gpus"][0].clone();
        g["name"] = json!("N".repeat(300));
        let line = gpu_line(
            &g,
            &[],
            GpuViewOptions {
                verbose: true,
                width: Some(40),
                ..GpuViewOptions::default()
            },
        );
        assert!(
            visible_len(&line) < 120,
            "trimmed hard: {}",
            visible_len(&line)
        );
        assert!(line.contains('…'), "got {line}");
        // …down to the floor and no further. MIN_NAME counts the ellipsis, so
        // ten columns of name is nine characters plus the mark that says more
        // was there.
        assert!(
            line.contains(&format!("{}…", "N".repeat(MIN_NAME - 1))),
            "{line}"
        );
        assert!(line.contains("32607"), "readings survive: {line}");
    }

    /// A device that reported none of the four readings is just its name — not
    /// a name trailing a separator with nothing after it.
    #[test]
    fn a_device_with_no_readings_grows_no_dangling_separator() {
        let out = format_gpu_block(
            &json!({ "gpu": { "gpus": [{ "gpu_id": 0, "name": "Tesla T4" }] } }),
            compact(),
        );
        let line = out.lines().nth(1).expect("a gpu line");
        assert_eq!(line, "[0] Tesla T4", "got {line:?}");
    }

    /// Compact's trailing group is the list of processes holding the card —
    /// the most valuable thing on the line, not the least. A narrow window may
    /// shorten the device name but must never cost the reader that list.
    #[test]
    fn a_narrow_window_never_costs_compact_its_processes() {
        let s = snap();
        let out = format_gpu_block(
            &s,
            GpuViewOptions {
                width: Some(60),
                ..GpuViewOptions::default()
            },
        );
        assert!(out.contains("python3(500M)"), "processes survive: {out}");
        assert!(out.contains("32607"), "readings survive: {out}");
    }

    /// Fitting must measure what the terminal shows, not what the string holds,
    /// or every escape would count as a column and colour would shrink the line.
    #[test]
    fn width_is_measured_in_columns_not_bytes() {
        assert_eq!(visible_len("plain"), 5);
        assert_eq!(visible_len(&format!("{GRAY}plain{RESET}")), 5);
        assert_eq!(visible_len(&format!("{BOLD}{MAGENTA}42{RESET}")), 2);
        // On a real line: the escapes cost nothing, so the measured width
        // matches the same text with every escape removed.
        //
        // Note this is *not* the same as saying a coloured line and its plain
        // twin are equal — they are deliberately not. Without colour the fan
        // and utilisation labels come back, which is several cells the
        // coloured form spends on hue instead.
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                color: true,
                ..GpuViewOptions::default()
            },
        );
        let mut stripped = String::new();
        let mut in_escape = false;
        for ch in line.chars() {
            if in_escape {
                in_escape = !ch.is_ascii_alphabetic();
            } else if ch == '\x1b' {
                in_escape = true;
            } else {
                stripped.push(ch);
            }
        }
        assert_eq!(visible_len(&line), visible_len(&stripped));
        assert!(!stripped.contains('\x1b'));
    }

    /// A glyph the terminal draws in two cells must be counted as two, or the
    /// column it is padded against drifts. Process names are exactly where
    /// wide characters turn up.
    #[test]
    fn width_is_measured_in_cells_not_characters() {
        // Three CJK characters: three chars, six columns.
        assert_eq!(visible_len("推理服"), 6);
        assert_eq!(visible_len(&format!("{GRAY}推理服{RESET}")), 6);
        // Eliding respects that too, from either end.
        assert!(visible_len(&elide_tail("推理服务器", 6)) <= 6);
        assert!(visible_len(&elide_front("推理服务器", 6)) <= 6);
        assert!(elide_front("/opt/bin/server", 9).starts_with('…'));
        assert!(elide_tail("/opt/bin/server", 9).ends_with('…'));
        // Nothing to do when it already fits.
        assert_eq!(elide_tail("short", 20), "short");
        assert_eq!(elide_front("short", 20), "short");
    }

    /// The VRAM column is padded against [`ProcLabel::width`], so a wide name
    /// counted as narrow would push every figure after it out of line.
    #[test]
    fn a_wide_process_name_does_not_skew_the_vram_column() {
        use unicode_width::UnicodeWidthStr;
        let mut s = snap();
        s["gpu"]["gpu_processes"] = json!([
            { "pid": "1", "name": "推理服务器", "gpu_memory": 1048576u64 },
            { "pid": "2", "name": "python3", "gpu_memory": 2097152u64 },
        ]);
        let out = format_gpu_block(&s, verbose());
        // Process rows are the indented ones; the device line carries "MiB" too.
        let rows: Vec<&str> = out.lines().filter(|l| l.starts_with("    ")).collect();
        assert_eq!(rows.len(), 2, "got {out}");
        // Both rows put "MiB" in the same column.
        let col = |l: &str| l.find("MiB").map(|b| l[..b].width());
        assert_eq!(col(rows[0]), col(rows[1]), "got {out}");
    }

    /// A pipe has no width, so nothing is trimmed for it — the consumer gets
    /// every field and decides for itself.
    #[test]
    fn a_pipe_is_never_trimmed() {
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                verbose: true,
                width: None,
                ..GpuViewOptions::default()
            },
        );
        assert!(line.contains("MHz"), "got {line}");
        assert!(line.contains("NVIDIA GeForce RTX 5090"), "got {line}");
    }

    /// `/` carries one meaning on this line: "out of". The two clocks are
    /// independent readings, so they are named rather than stacked into a
    /// ratio whose denominator would appear to drift.
    #[test]
    fn independent_readings_are_named_not_written_as_a_ratio() {
        let line = gpu_line(
            &snap()["gpu"]["gpus"][0],
            &[],
            GpuViewOptions {
                color: false,
                processes: false,
                verbose: true,
                width: None,
            },
        );
        let clocks: Vec<&str> = line
            .rsplit('|')
            .next()
            .expect("a clock field")
            .split_whitespace()
            .collect();
        assert_eq!(clocks, ["gfx", "180", "mem", "405", "MHz"], "{line}");
        // The genuine pairs keep theirs.
        assert_eq!(line.matches('/').count(), 2, "power and VRAM only: {line}");
    }

    /// Regression: the plugin emits `gpu_memory`, and reading only `memory`
    /// meant every real process row rendered its VRAM as "?".
    #[test]
    fn process_vram_reads_the_key_the_plugin_emits() {
        for opts in [compact(), verbose()] {
            let out = format_gpu_block(&snap(), opts);
            assert!(out.contains("500"), "got {out}");
            assert!(!out.contains('?'), "no unresolved field: {out}");
        }
    }

    /// A snapshot without a user must not leave a stray pair of escapes where
    /// the name would have been.
    #[test]
    fn a_missing_user_leaves_no_empty_escape_pair() {
        let colored = format_gpu_block(
            &snap(),
            GpuViewOptions {
                color: true,
                processes: true,
                verbose: true,
                width: None,
            },
        );
        assert!(
            !colored.contains(&format!("{GRAY}{RESET}")),
            "empty styled span: {colored:?}"
        );
    }

    /// Fields the driver did not report are omitted, not shown as zero.
    #[test]
    fn missing_fields_are_omitted_not_zeroed() {
        let sparse = json!({
            "gpu": { "gpus": [{ "gpu_id": 1, "name": "Tesla T4", "temperature": 60 }] }
        });
        let out = format_gpu_block(&sparse, GpuViewOptions::default());
        let line = out.lines().nth(1).unwrap();
        assert!(line.contains("60°C"));
        assert!(
            !line.contains("W"),
            "no power reported, so no power field: {line}"
        );
        assert!(!line.contains("MHz"), "no clocks reported: {line}");
    }
}
