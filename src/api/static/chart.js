/* ═══ ferrisight chart engine ══════════════════════════════════════
   One charting module, shared by the console and the fleet page.

   What it exists to do, beyond drawing a line:

   · SCALE IS LEGIBLE. Every chart states its own y range with nice-number
     ticks (1/2/5 × 10ⁿ) and unit-formatted labels, so "the line went up"
     is always readable as "to 2.4 GB/s". Percent series pin to their real
     ceiling; auto-scaled series round up to a nice number rather than to
     the peak, which made every chart look equally full.
   · VALUES ARE READABLE. Hovering snaps a crosshair to the nearest sample
     and reads out every series at that moment, with its timestamp.
   · TIME IS SHARED. All charts on the page track one cursor: hover the CPU
     chart and the network chart shows the same instant. Drag selects a
     window and every chart zooms to it; double-click restores.

   No build step and no dependencies — it is served as one file and used by
   both pages. Drawing is SVG at CSS pixel size (never a stretched viewBox:
   a viewBox with preserveAspectRatio="none" distorts text and stroke width,
   which is why axis labels could not live in the old charts).
   ═══════════════════════════════════════════════════════════════════ */
(function () {
  "use strict";

  const NS = "http://www.w3.org/2000/svg";
  const svgEl = (name, attrs) => {
    const n = document.createElementNS(NS, name);
    for (const k in attrs) n.setAttribute(k, attrs[k]);
    return n;
  };

  /* ── units ────────────────────────────────────────────────────────
     `axis` is the terse form for tick labels, `value` the precise form
     for the hover readout: an axis reading "2G" is enough to place the
     line, but a readout should say "2.41 GB/s".
     ─────────────────────────────────────────────────────────────── */
  const SIZES = ["B", "K", "M", "G", "T", "P"];
  function scaleBytes(v) {
    let i = 0;
    let n = Math.abs(v);
    while (n >= 1024 && i < SIZES.length - 1) {
      n /= 1024;
      i++;
    }
    return { n: v < 0 ? -n : n, suffix: SIZES[i] };
  }
  const bytesAxis = v => {
    const { n, suffix } = scaleBytes(v);
    return (n >= 100 || n === Math.floor(n) ? n.toFixed(0) : n.toFixed(1)) + suffix;
  };
  const bytesValue = v => {
    const { n, suffix } = scaleBytes(v);
    return n.toFixed(n >= 100 ? 0 : 2) + (suffix === "B" ? " B" : " " + suffix + "B");
  };
  const plain = v => (Math.abs(v) >= 100 || v === Math.floor(v) ? v.toFixed(0) : v.toFixed(2));

  const UNITS = {
    percent: { axis: v => plain(v) + "%", value: v => v.toFixed(1) + "%" },
    bytes: { axis: bytesAxis, value: bytesValue },
    rate: { axis: v => bytesAxis(v) + "/s", value: v => bytesValue(v) + "/s" },
    temp: { axis: v => v.toFixed(0) + "°", value: v => v.toFixed(1) + " °C" },
    number: { axis: plain, value: v => v.toFixed(2) },
  };
  const unitOf = name => UNITS[name] || UNITS.number;

  /* Round a range up to a nice number so the top gridline is a number a
     person would choose: 0–100, 0–2.5M, 0–40°. Heckbert's algorithm. */
  function niceNum(range, round) {
    if (!(range > 0)) return 1;
    const exp = Math.floor(Math.log10(range));
    const frac = range / Math.pow(10, exp);
    let nice;
    if (round) nice = frac < 1.5 ? 1 : frac < 3 ? 2 : frac < 7 ? 5 : 10;
    else nice = frac <= 1 ? 1 : frac <= 2 ? 2 : frac <= 5 ? 5 : 10;
    return nice * Math.pow(10, exp);
  }

  /* Tick values covering [0, max], at most `count` of them. */
  function ticksFor(max, count) {
    const step = niceNum(niceNum(max, false) / Math.max(1, count - 1), true);
    const top = Math.ceil(max / step) * step;
    const out = [];
    for (let v = 0; v <= top + step / 2; v += step) out.push(Math.round(v / step) * step);
    return { ticks: out, top };
  }

  const clockOf = epoch =>
    new Date(epoch * 1000).toLocaleTimeString([], {
      hour12: false,
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });

  /* Elapsed time as a label the eye can scan: -45s, -12m, -2h10m. */
  function agoLabel(seconds) {
    const s = Math.round(seconds);
    if (s <= 0) return "now";
    if (s < 90) return `-${s}s`;
    const m = Math.round(s / 60);
    if (m < 90) return `-${m}m`;
    const h = Math.floor(m / 60);
    const rem = m % 60;
    return rem ? `-${h}h${String(rem).padStart(2, "0")}` : `-${h}h`;
  }

  /* ── shared cursor + zoom ─────────────────────────────────────────
     Instances register here so a hover or a zoom on one chart reaches
     every other chart on the page. Both are keyed by TIMESTAMP, not by
     sample index: charts can hold different series at different lengths.
     ─────────────────────────────────────────────────────────────── */
  const instances = new Set();
  let zoom = null; // [t0, t1] epoch seconds, or null for "everything"
  const zoomListeners = new Set();

  function broadcastCursor(t) {
    instances.forEach(c => c._showCursor(t));
  }
  function setZoom(range) {
    zoom = range;
    instances.forEach(c => c._render());
    zoomListeners.forEach(fn => fn(range));
  }

  /* One stylesheet for every chart, injected once. Colors come from the
     page's CSS variables, so the engine inherits whatever theme it lands
     in rather than carrying its own palette. */
  const CSS = `
.fs-chart { position: relative; width: 100%; display: block; touch-action: pan-y; }
.fs-chart svg { display: block; width: 100%; }
.fs-chart .fs-grid { stroke: var(--rule, #1e2429); stroke-width: 1; shape-rendering: crispEdges; }
.fs-chart .fs-grid.zero { stroke: var(--rule-lit, #2b343a); }
.fs-chart .fs-tick { fill: var(--ink-faint, #49535a); font: 400 9px/1 var(--mono, monospace);
  letter-spacing: .04em; }
.fs-chart .fs-area { opacity: .11; }
.fs-chart .fs-line { fill: none; stroke-width: 1.4; stroke-linejoin: round; stroke-linecap: round; }
.fs-chart .fs-cursor { stroke: var(--ink-dim, #7a868e); stroke-width: 1; stroke-dasharray: 2 3;
  shape-rendering: crispEdges; }
.fs-chart .fs-dot { stroke: var(--panel, #0f1113); stroke-width: 1.5; }
.fs-chart .fs-sel { fill: var(--ember, #e2673c); opacity: .13; }
.fs-chart .fs-peak { fill: var(--ink-faint, #49535a); font: 400 9px/1 var(--mono, monospace); }
.fs-readout {
  position: absolute; top: 0; pointer-events: none; z-index: 5;
  background: var(--panel-hi, #14181b); border: 1px solid var(--rule-lit, #2b343a);
  padding: .3rem .45rem; font: 400 10px/1.45 var(--mono, monospace);
  white-space: nowrap; opacity: 0; transition: opacity .08s linear;
  box-shadow: 0 4px 14px rgba(0,0,0,.5);
}
.fs-readout.on { opacity: 1; }
.fs-readout .t { color: var(--ink-faint, #49535a); letter-spacing: .06em; display: block;
  margin-bottom: .15rem; }
.fs-readout .r { display: flex; gap: .5rem; align-items: baseline; }
.fs-readout .r .k { color: var(--ink-dim, #7a868e); }
.fs-readout .r .v { color: var(--ink, #dfe4e7); margin-left: auto; font-weight: 600; }
.fs-readout .sw { width: 7px; height: 7px; display: inline-block; }
`;
  let cssInjected = false;
  function injectCss() {
    if (cssInjected) return;
    const style = document.createElement("style");
    style.textContent = CSS;
    document.head.appendChild(style);
    cssInjected = true;
  }

  /* Three times the median sample spacing: past that, two samples are not
     neighbours and the line between them would be invention. Derived rather
     than fixed, because spacing depends on the refresh interval and on how
     far back the requested range reaches. */
  const gapCache = new WeakMap();
  function gapThreshold(t) {
    if (t.length < 3) return Infinity;
    const hit = gapCache.get(t);
    if (hit !== undefined) return hit;
    const steps = [];
    for (let i = 1; i < t.length; i++) steps.push(t[i] - t[i - 1]);
    steps.sort((a, b) => a - b);
    const v = Math.max(2, steps[steps.length >> 1] * 3);
    gapCache.set(t, v);
    return v;
  }

  /* Index of the sample nearest `time`, by binary search. */
  function nearestIndex(t, time) {
    if (!t.length) return -1;
    let lo = 0;
    let hi = t.length - 1;
    while (lo < hi) {
      const mid = (lo + hi) >> 1;
      if (t[mid] < time) lo = mid + 1;
      else hi = mid;
    }
    if (lo > 0 && Math.abs(t[lo - 1] - time) <= Math.abs(t[lo] - time)) return lo - 1;
    return lo;
  }

  /* ── a chart ──────────────────────────────────────────────────── */
  class Chart {
    constructor(opts) {
      injectCss();
      this.opts = Object.assign({ height: 52, unit: "number", axes: "compact", series: [] }, opts);
      this.t = [];
      this.data = {};

      this.root = document.createElement("div");
      this.root.className = "fs-chart";
      this.svg = svgEl("svg", { preserveAspectRatio: "none" });
      this.root.appendChild(this.svg);
      this.readout = document.createElement("div");
      this.readout.className = "fs-readout";
      this.root.appendChild(this.readout);

      this.layers = {};
      for (const name of ["grid", "areas", "lines", "cursor", "labels"]) {
        this.layers[name] = svgEl("g", {});
        this.svg.appendChild(this.layers[name]);
      }

      this._bindPointer();
      this._ro = new ResizeObserver(() => this._render());
      this._ro.observe(this.root);
      instances.add(this);
    }

    setOptions(opts) {
      Object.assign(this.opts, opts);
    }

    /** Replace the data.
     *
     * `t` is the default time base (epoch seconds) and `data` maps each
     * series key to either an array aligned to it, or `{t, v}` when that
     * series keeps its own clock — fleet hosts are sampled independently,
     * and lining their samples up by index would put them at each other's
     * timestamps.
     */
    update(t, data) {
      this.t = Array.isArray(t) ? t : [];
      this.data = data || {};
      this._render();
    }

    destroy() {
      this._ro.disconnect();
      instances.delete(this);
      this.root.remove();
    }

    /* Series normalised to `{spec, t, v}`, whatever shape they arrived in. */
    _series() {
      const out = [];
      for (const spec of this.opts.series) {
        const d = this.data[spec.key];
        if (!d) continue;
        const paired = !Array.isArray(d) && Array.isArray(d.v);
        const t = paired ? d.t || this.t : this.t;
        const v = paired ? d.v : d;
        if (Array.isArray(v) && v.length && Array.isArray(t) && t.length) out.push({ spec, t, v });
      }
      return out;
    }

    /* The whole span the data covers, whatever the zoom currently shows. */
    _fullExtent(series) {
      let t0 = Infinity;
      let t1 = -Infinity;
      for (const s of series) {
        t0 = Math.min(t0, s.t[0]);
        t1 = Math.max(t1, s.t[s.t.length - 1]);
      }
      return t1 > t0 ? [t0, t1] : null;
    }

    /* The visible time span and value ceiling, across every series. */
    _bounds(series) {
      let t0 = Infinity;
      let t1 = -Infinity;
      for (const s of series) {
        t0 = Math.min(t0, s.t[0]);
        t1 = Math.max(t1, s.t[s.t.length - 1]);
      }
      if (zoom) {
        t0 = Math.max(t0, zoom[0]);
        t1 = Math.min(t1, zoom[1]);
      }
      if (!(t1 > t0)) t1 = t0 + 1;

      let max = this.opts.fixed || 0;
      if (!this.opts.fixed) {
        for (const s of series) {
          for (let i = 0; i < s.v.length; i++) {
            const time = s.t[i];
            if (time < t0 || time > t1) continue;
            const v = s.v[i];
            if (v != null && isFinite(v) && v > max) max = v;
          }
        }
        // Headroom, then a nice ceiling: an auto-scaled chart that touches
        // its own top edge reads as "at the limit" when it isn't.
        max = niceNum(max * 1.15 || 1, false);
      }
      return { t0, t1, max };
    }

    _geometry() {
      const full = this.opts.axes === "full";
      const w = Math.max(40, this.root.clientWidth || 240);
      const h = this.opts.height;
      return {
        w,
        h,
        padL: full ? 38 : 0,
        padR: full ? 6 : 0,
        padT: 5,
        padB: full ? 15 : 2,
      };
    }

    _scales() {
      const g = this._geometry();
      const series = this._series();
      const plotW = g.w - g.padL - g.padR;
      const plotH = g.h - g.padT - g.padB;
      if (!series.length) return null;
      const { t0, t1, max } = this._bounds(series);
      const tSpan = Math.max(1, t1 - t0);
      // x is linear in TIME, never in sample index: collection skips ticks
      // when nothing is watching, and hosts sample independently, so equal
      // index steps are not equal time steps.
      return {
        g,
        series,
        t0,
        t1,
        tSpan,
        max,
        xAt: time => g.padL + ((time - t0) / tSpan) * plotW,
        y: v => g.padT + plotH - Math.max(0, Math.min(1, v / max)) * plotH,
        plotW,
        plotH,
      };
    }

    _render() {
      const s = this._scales();
      const g = this._geometry();
      this.svg.setAttribute("width", g.w);
      this.svg.setAttribute("height", g.h);
      this.svg.setAttribute("viewBox", `0 0 ${g.w} ${g.h}`);
      this._sc = s;
      for (const k in this.layers) this.layers[k].textContent = "";
      if (!s) return;

      const full = this.opts.axes === "full";
      const compact = this.opts.axes === "compact";
      const fmt = unitOf(this.opts.unit).axis;

      /* y grid + labels */
      if (full || compact) {
        const { ticks } = ticksFor(s.max, full ? 5 : 3);
        for (const v of ticks) {
          if (v > s.max) continue;
          const y = s.y(v);
          this.layers.grid.appendChild(
            svgEl("line", {
              class: "fs-grid" + (v === 0 ? " zero" : ""),
              x1: g.padL,
              y1: y,
              x2: g.w - g.padR,
              y2: y,
            }),
          );
          if (full) {
            const label = svgEl("text", {
              class: "fs-tick",
              x: g.padL - 5,
              y: y + 3,
              "text-anchor": "end",
            });
            label.textContent = fmt(v);
            this.layers.labels.appendChild(label);
          }
        }
        // A compact chart has no room for a tick column, so it states its
        // ceiling once, top-right — enough to read the line against.
        if (compact) {
          const label = svgEl("text", {
            class: "fs-peak",
            x: g.w - 2,
            y: g.padT + 7,
            "text-anchor": "end",
          });
          label.textContent = fmt(s.max);
          this.layers.labels.appendChild(label);
        }
      }

      /* x labels: elapsed time, which reads faster than clock times when
         the question is "how long ago". The exact time is one hover away. */
      if (full) {
        const marks = 4;
        for (let i = 0; i <= marks; i++) {
          const time = s.t0 + (s.tSpan * i) / marks;
          const label = svgEl("text", {
            class: "fs-tick",
            x: Math.max(g.padL + 2, Math.min(g.w - g.padR - 2, s.xAt(time))),
            y: g.h - 4,
            "text-anchor": i === 0 ? "start" : i === marks ? "end" : "middle",
          });
          label.textContent = i === marks ? clockOf(s.t1) : agoLabel(s.t1 - time);
          this.layers.labels.appendChild(label);
        }
      }

      /* series, drawn as one run per unbroken stretch of samples. A gap in
         collection (the server skips ticks when nobody is watching) must
         read as a gap, not as a straight line pretending to be data. */
      for (const ser of s.series) {
        const color = ser.spec.color || "var(--accent, var(--ok, #79b48b))";
        const gapAfter = gapThreshold(ser.t);
        let run = [];
        const flush = () => {
          // A lone sample between two gaps is still data — during an idle
          // stretch every sample is lone, and dropping them left the chart
          // blank for the whole period.
          if (run.length === 1) {
            const [x, y] = run[0].split(",");
            this.layers.lines.appendChild(
              svgEl("circle", { class: "fs-dot", cx: x, cy: y, r: 1.6, fill: color }),
            );
          }
          if (run.length >= 2) {
            if (ser.spec.fill !== false) {
              const first = run[0].split(",")[0];
              const last = run[run.length - 1].split(",")[0];
              this.layers.areas.appendChild(
                svgEl("polygon", {
                  class: "fs-area",
                  fill: color,
                  points: `${first},${g.h - g.padB} ${run.join(" ")} ${last},${g.h - g.padB}`,
                }),
              );
            }
            this.layers.lines.appendChild(
              svgEl("polyline", { class: "fs-line", stroke: color, points: run.join(" ") }),
            );
          }
          run = [];
        };
        for (let i = 0; i < ser.v.length; i++) {
          const time = ser.t[i];
          if (time == null || time < s.t0 || time > s.t1) {
            flush();
            continue;
          }
          const v = ser.v[i];
          if (v == null || !isFinite(v)) {
            flush();
            continue;
          }
          if (run.length && time - ser.t[i - 1] > gapAfter) flush();
          run.push(`${s.xAt(time).toFixed(1)},${s.y(v).toFixed(1)}`);
        }
        flush();
      }

      // An empty grid looks like a broken chart. Say which it is: history
      // has gaps (collection skips ticks when nothing is watching, and it
      // reloads from disk across restarts), and zooming into one should
      // read as "nothing here", not as a rendering failure.
      if (!this.layers.lines.childNodes.length) {
        const note = svgEl("text", {
          class: "fs-tick",
          x: g.padL + (g.w - g.padL - g.padR) / 2,
          y: g.padT + (g.h - g.padT - g.padB) / 2 + 3,
          "text-anchor": "middle",
        });
        note.textContent = zoom ? "no samples in this window" : "collecting…";
        this.layers.labels.appendChild(note);
      }

      if (this._cursorT != null) this._showCursor(this._cursorT);
    }

    /* ── pointer ─────────────────────────────────────────────────── */
    _bindPointer() {
      const root = this.root;
      let dragFrom = null;

      const timeAt = clientX => {
        const s = this._sc;
        if (!s) return null;
        const rect = root.getBoundingClientRect();
        const frac = (clientX - rect.left - s.g.padL) / Math.max(1, s.plotW);
        return s.t0 + Math.max(0, Math.min(1, frac)) * s.tSpan;
      };

      root.addEventListener("pointermove", ev => {
        const time = timeAt(ev.clientX);
        if (time == null) return;
        if (dragFrom != null) this._drawSelection(dragFrom, time);
        broadcastCursor(time);
      });
      root.addEventListener("pointerleave", () => {
        if (dragFrom == null) broadcastCursor(null);
      });
      root.addEventListener("pointerdown", ev => {
        if (ev.button !== 0) return;
        dragFrom = timeAt(ev.clientX);
      });
      root.addEventListener("pointerup", ev => {
        if (dragFrom == null) return;
        const to = timeAt(ev.clientX);
        const from = dragFrom;
        dragFrom = null;
        this.layers.cursor.querySelectorAll(".fs-sel").forEach(n => n.remove());
        // A click is a drag of zero width. Only a selection wide enough to
        // still be a chart zooms.
        const s = this._sc;
        if (to != null && s && Math.abs(to - from) > s.tSpan * 0.02) {
          setZoom([Math.min(from, to), Math.max(from, to)]);
        }
      });
      root.addEventListener("dblclick", () => setZoom(null));

      // Wheel zooms about the pointer, like the TUI's graph view. Zooming
      // back out past the data's own span clears the zoom rather than
      // leaving a window wider than anything that exists.
      root.addEventListener(
        "wheel",
        ev => {
          const s = this._sc;
          const at = timeAt(ev.clientX);
          if (!s || at == null) return;
          const full = this._fullExtent(s.series);
          if (!full) return;
          const factor = ev.deltaY < 0 ? 0.75 : 1 / 0.75;
          const span = s.tSpan * factor;
          if (span >= full[1] - full[0]) {
            if (zoom) {
              ev.preventDefault();
              setZoom(null);
            }
            return;
          }
          // Two samples is the least that can still be a line.
          if (span < 4) return;
          ev.preventDefault();
          const left = (at - s.t0) / s.tSpan;
          let a = at - span * left;
          let b = a + span;
          if (a < full[0]) [a, b] = [full[0], full[0] + span];
          if (b > full[1]) [a, b] = [full[1] - span, full[1]];
          setZoom([a, b]);
        },
        { passive: false },
      );
    }

    _drawSelection(fromTime, toTime) {
      const s = this._sc;
      if (!s) return;
      this.layers.cursor.querySelectorAll(".fs-sel").forEach(n => n.remove());
      const x1 = s.xAt(Math.min(fromTime, toTime));
      const x2 = s.xAt(Math.max(fromTime, toTime));
      this.layers.cursor.appendChild(
        svgEl("rect", {
          class: "fs-sel",
          x: x1,
          y: s.g.padT,
          width: Math.max(1, x2 - x1),
          height: s.plotH,
        }),
      );
    }

    /** Draw the crosshair at timestamp `t` (or clear it when null). */
    _showCursor(t) {
      this._cursorT = t;
      const s = this._sc;
      this.layers.cursor.querySelectorAll(".fs-cursor,.fs-dot").forEach(n => n.remove());
      if (t == null || !s || t < s.t0 || t > s.t1) {
        this.readout.classList.remove("on");
        if (t == null) this._cursorT = null;
        return;
      }
      const x = s.xAt(t);
      this.layers.cursor.appendChild(
        svgEl("line", {
          class: "fs-cursor",
          x1: x,
          y1: s.g.padT,
          x2: x,
          y2: s.g.h - s.g.padB,
        }),
      );

      const fmt = unitOf(this.opts.unit).value;
      const rows = [];
      let stamp = t;
      for (const ser of s.series) {
        // Each series answers for its own clock: the nearest sample it has
        // to the shared instant, and nothing if that is a gap.
        const i = nearestIndex(ser.t, t);
        if (i < 0) continue;
        const gap = gapThreshold(ser.t);
        if (Math.abs(ser.t[i] - t) > gap) continue;
        const v = ser.v[i];
        if (v == null || !isFinite(v)) continue;
        stamp = ser.t[i];
        const color = ser.spec.color || "var(--accent, var(--ok, #79b48b))";
        this.layers.cursor.appendChild(
          svgEl("circle", {
            class: "fs-dot",
            cx: s.xAt(ser.t[i]),
            cy: s.y(v),
            r: 2.6,
            fill: color,
          }),
        );
        rows.push(
          `<div class="r"><span class="sw" style="background:${color}"></span>` +
            `<span class="k">${ser.spec.label || ser.spec.key}</span>` +
            `<span class="v">${fmt(v)}</span></div>`,
        );
      }
      if (!rows.length) {
        this.readout.classList.remove("on");
        return;
      }
      this.readout.innerHTML = `<span class="t">${clockOf(stamp)}</span>${rows.join("")}`;
      this.readout.classList.add("on");
      // Keep the readout inside the chart: past halfway it flips to the
      // other side of the crosshair rather than hanging off the panel.
      const boxW = this.readout.offsetWidth || 110;
      const left = x + 10 + boxW > s.g.w ? Math.max(0, x - 10 - boxW) : x + 10;
      this.readout.style.left = `${left}px`;
    }
  }

  window.FSChart = {
    create: opts => new Chart(opts),
    /** Current zoom window as [t0, t1] epoch seconds, or null. */
    zoom: () => zoom,
    resetZoom: () => setZoom(null),
    onZoom: fn => zoomListeners.add(fn),
    /** Exposed for the pages' own labels, so units read the same everywhere. */
    format: (v, unit) => (v == null || !isFinite(v) ? "—" : unitOf(unit).value(v)),
    /**
     * The pure maths behind the axes, exposed for two reasons: a page that
     * labels something itself should label it the same way a chart does, and
     * this is the part worth testing directly. `tests/chart.test.js` covers
     * it — the tick algorithm and the gap threshold decide whether a chart
     * tells the truth, and neither is visible in a screenshot.
     */
    util: {
      niceNum,
      ticksFor,
      agoLabel,
      clockOf,
      gapThreshold,
      nearestIndex,
      axisLabel: (v, unit) => unitOf(unit).axis(v),
    },
  };
})();
