// TheOS cockpit · MEMORY: a live map of physical RAM (?role=memory).
// One cell per 2 MiB block of physical address space, colored by what most
// of its pages hold right now (from /api/memmap; theosd reads the kernel's
// per-page flags). Blocks that changed since the last scan flash briefly.
"use strict";

(() => {
  if (new URLSearchParams(location.search).get("role") !== "memory") return;
  const $ = (id) => document.getElementById(id);
  const css = (v) => getComputedStyle(document.documentElement).getPropertyValue(v).trim();
  const el = (tag, cls, text) => { const e = document.createElement(tag); if (cls) e.className = cls; if (text != null) e.textContent = text; return e; };
  const gb = (mb) => (mb >= 1024 ? `${(mb / 1024).toFixed(1)} GB` : `${Math.round(mb)} MB`);

  // Category → [label, explanation, color]. Order = legend order.
  const CAT = {
    apps: ["Programs", "memory programs asked for", "--s-blue"],
    cache: ["File cache", "recently read files, kept in case they're read again; freed on demand", "--s-aqua"],
    kernel: ["Kernel & drivers", "the OS itself: buffers, GPU and driver memory", "--s-yellow"],
    pagetables: ["Page tables", "the maps from programs' addresses to these cells", "--s-violet"],
    hugepages: ["Huge pages", "large reserved blocks (e.g. a virtual machine's RAM)", "--s-magenta"],
    reserved: ["Firmware", "set aside by the BIOS/UEFI", "--text-dim"],
    free: ["Free", "unused right now", "--surface-2"],
    hole: ["Not RAM", "address range used by devices (PCI), not memory", null],
  };

  const S = { data: null, prev: null, flash: new Map(), geo: null, raf: 0 };

  function geometry(canvas, n) {
    const w = canvas.clientWidth, h = canvas.clientHeight, padL = 64, padT = 4;
    const W = w - padL, H = h - padT;
    let s = Math.floor(Math.sqrt((W * H) / n));
    while (s > 2 && Math.ceil(n / Math.floor(W / s)) * s > H) s--;
    const cols = Math.max(1, Math.floor(W / s));
    return { w, h, padL, padT, s, cols, rows: Math.ceil(n / cols), gap: s >= 6 ? 1 : 0 };
  }

  function draw(now) {
    S.raf = 0;
    const d = S.data, canvas = $("mm-canvas");
    if (!d || !canvas || !d.map) return;
    const dpr = window.devicePixelRatio || 1;
    const g = (S.geo = geometry(canvas, d.blocks));
    if (canvas.width !== g.w * dpr || canvas.height !== g.h * dpr) { canvas.width = g.w * dpr; canvas.height = g.h * dpr; }
    const c = canvas.getContext("2d");
    c.setTransform(dpr, 0, 0, dpr, 0, 0);
    c.clearRect(0, 0, g.w, g.h);
    const color = {};
    for (const [i, name] of d.categories.entries()) color[d.letters[i]] = CAT[name] && CAT[name][2] ? css(CAT[name][2]) : null;
    const hatch = css("--surface-1"), line = css("--line");
    for (let i = 0; i < d.blocks; i++) {
      const x = g.padL + (i % g.cols) * g.s, y = g.padT + Math.floor(i / g.cols) * g.s, sz = g.s - g.gap;
      const col = color[d.map[i]];
      if (col) { c.fillStyle = col; c.fillRect(x, y, sz, sz); }
      else { c.fillStyle = hatch; c.fillRect(x, y, sz, sz); c.strokeStyle = line; c.beginPath(); c.moveTo(x, y + sz); c.lineTo(x + sz, y); c.stroke(); }
    }
    // Changed blocks: a white flash fading over 1.5 s.
    let live = false;
    for (const [i, t0] of S.flash) {
      const a = 1 - (now - t0) / 1500;
      if (a <= 0) { S.flash.delete(i); continue; }
      live = true;
      c.fillStyle = `rgba(255,255,255,${(0.75 * a).toFixed(3)})`;
      c.fillRect(g.padL + (i % g.cols) * g.s, g.padT + Math.floor(i / g.cols) * g.s, g.s - g.gap, g.s - g.gap);
    }
    // Address axis: physical address at the start of some rows.
    c.fillStyle = css("--text-dim"); c.font = `11px ${css("--mono")}`;
    const rowMb = g.cols * d.block_mb, every = Math.max(1, Math.ceil(28 / g.s));
    for (let r = 0; r < g.rows; r += every) c.fillText(`${((r * rowMb) / 1024).toFixed(1)}G`, 4, g.padT + r * g.s + Math.min(g.s, 11));
    if (live) S.raf = requestAnimationFrame(draw);
  }
  const redraw = () => { if (!S.raf) S.raf = requestAnimationFrame(draw); };

  function side(d) {
    const ram = d.ram_mb || 1;
    $("mm-hint").textContent = `${gb(ram)} · one cell = ${d.block_mb} MB · ${d.blocks.toLocaleString()} cells · scanned in ${d.scan_ms} ms`;
    $("mm-legend").replaceChildren(...Object.entries(CAT).map(([k, [label, why, v]]) => {
      const mb = d.totals_mb[k] || 0;
      const li = el("li", "mm-row");
      const sw = el("span", `mm-sw${v ? "" : " mm-sw-hole"}`);
      if (v) sw.style.background = `var(${v})`;
      const txt = el("div", "mm-txt");
      txt.append(el("div", "mm-name", label), el("div", "mm-why", why));
      li.append(sw, txt, el("div", "mm-val", k === "hole" ? "" : gb(mb)));
      if (k !== "hole") li.title = `${label}: ${gb(mb)} (${((100 * mb) / ram).toFixed(1)}% of RAM)`;
      return li;
    }));
    const max = Math.max(1, ...d.top.map((p) => p.rss_mb));
    $("mm-top").replaceChildren(...d.top.map((p) => {
      const li = el("li", "mm-proc");
      const bar = el("div", "mm-bar"); const fill = el("div"); fill.style.width = `${(100 * p.rss_mb) / max}%`; bar.append(fill);
      li.append(el("span", "mm-pname", p.procs > 1 ? `${p.name} ×${p.procs}` : p.name), el("span", "mm-pval", gb(p.rss_mb)), bar);
      return li;
    }));
  }

  async function poll() {
    try {
      const r = await fetch("/api/memmap", { cache: "no-store" });
      const d = await r.json();
      if (d.error) { $("mm-hint").textContent = `can't read the map: ${d.error}`; }
      else {
        if (S.data && S.data.map && S.data.map.length === d.map.length) {
          const t = performance.now();
          for (let i = 0; i < d.map.length; i++) if (d.map[i] !== S.data.map[i]) S.flash.set(i, t);
        }
        S.data = d; side(d); redraw();
      }
    } catch (e) { /* daemon restarting: try again next tick */ }
    setTimeout(poll, 3000);
  }

  // Hover: which address range a cell covers and what it holds.
  window.addEventListener("load", () => {
    const canvas = $("mm-canvas");
    if (!canvas) return;
    canvas.addEventListener("mousemove", (e) => {
      const g = S.geo, d = S.data;
      if (!g || !d) return;
      const r = canvas.getBoundingClientRect();
      const col = Math.floor((e.clientX - r.left - g.padL) / g.s), row = Math.floor((e.clientY - r.top - g.padT) / g.s);
      const i = row * g.cols + col;
      if (col < 0 || col >= g.cols || i < 0 || i >= d.blocks) { canvas.title = ""; return; }
      const name = d.categories[d.letters.indexOf(d.map[i])];
      const start = i * d.block_mb * 1024 * 1024;
      canvas.title = `0x${start.toString(16).padStart(9, "0")}–0x${(start + d.block_mb * 1048576 - 1).toString(16).padStart(9, "0")}: mostly ${CAT[name] ? CAT[name][0] : name}`;
    });
  });
  window.addEventListener("resize", redraw);
  poll();
})();
