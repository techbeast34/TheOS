// TheOS cockpit. One page, several roles (?role=mind|hands|vitals|mindhands|all|memory).
// Event data is untrusted text: it is only ever inserted with textContent.
"use strict";

const ROLE = new URLSearchParams(location.search).get("role") || "all";
const $ = (id) => document.getElementById(id);
const app = $("app");

function el(tag, cls, text) {
  const e = document.createElement(tag);
  if (cls) e.className = cls;
  if (text != null) e.textContent = text;
  return e;
}
const clip = (s, n) => (s && s.length > n ? s.slice(0, n - 1) + "…" : s || "");
// Local time, like the clock in the bar (event timestamps are UTC).
const hhmmss = (ts) => (ts ? new Date(ts).toLocaleTimeString([], { hour12: false }) : "");
const fmtBytes = (b) => {
  if (b == null) return "–";
  const u = ["B", "KB", "MB", "GB"];
  let i = 0;
  while (b >= 1024 && i < u.length - 1) { b /= 1024; i++; }
  return `${b.toFixed(b < 10 && i ? 1 : 0)} ${u[i]}`;
};

// ── page assembly ───────────────────────────────────────────
const TEMPLATES = {
  mind: ["tpl-mind"], hands: ["tpl-hands"], vitals: ["tpl-vitals"],
  mindhands: ["tpl-mind", "tpl-hands"], all: ["tpl-mind", "tpl-hands"], memory: ["tpl-memory"],
};
const LABELS = { mind: "Mind", hands: "Hands", vitals: "Vitals", mindhands: "Mind · Hands", all: "Cockpit", memory: "Memory" };
for (const t of TEMPLATES[ROLE] || TEMPLATES.all) app.appendChild($(t).content.cloneNode(true));
app.dataset.role = TEMPLATES[ROLE] ? ROLE : "all";
$("role-label").textContent = LABELS[app.dataset.role];
document.title = `TheOS · ${LABELS[app.dataset.role].toLowerCase()}`;

// ── event vocabulary ────────────────────────────────────────
function kindInfo(kind) {
  if (kind === "kernel.oom" || kind === "sys.warn") return ["k-alarm", kind === "kernel.oom" ? "OOM" : "WARN"];
  if (kind.startsWith("brain.tool")) return ["k-tool", kind.endsWith("post") ? "DONE" : "TOOL"];
  if (kind === "brain.thinking") return ["k-think", "THINK"];
  if (kind === "brain.text") return ["k-text", "TEXT"];
  if (kind === "brain.prompt") return ["k-prompt", "PROMPT"];
  if (kind.startsWith("brain.")) return ["k-sys", "BRAIN"];
  if (kind.startsWith("act.")) return ["k-act", "ACT"];
  if (kind.startsWith("ask.")) return ["k-ask", "ASK"];
  if (kind.startsWith("human.")) return ["k-human", "HUMAN"];
  if (kind.startsWith("kernel.")) return ["k-kernel", kind.slice(7, 13).toUpperCase()];
  return ["k-sys", "SYS"];
}
const badge = (kind) => { const [c, l] = kindInfo(kind); return el("span", `badge ${c}`, l); };
const isAction = (k) => k === "brain.tool.pre" || (k.startsWith("act.") && k !== "act.gen.log");

// ── state ───────────────────────────────────────────────────
const S = {
  online: false, paused: false, asks: new Map(), working: false,
  lastTool: null, eventTimes: [], actionTimes: [],
  tel: [], // telemetry history
};

function setStatus() {
  const st = $("status");
  let s = "idle", t = "idle — waiting";
  if (!S.online) { s = "offline"; t = "daemon offline"; }
  else if (S.paused) { s = "paused"; t = "paused"; }
  else if (S.asks.size) { s = "asking"; t = "needs a human"; }
  else if (S.working) { s = "working"; t = "working"; }
  st.dataset.state = s;
  $("status-text").textContent = t;
}

// ── chime (synthesized; no assets) ──────────────────────────
let audio;
function chime(urgent) {
  try {
    audio = audio || new AudioContext();
    const now = audio.currentTime;
    (urgent ? [660, 880, 660] : [880]).forEach((f, i) => {
      const o = audio.createOscillator(), g = audio.createGain();
      o.frequency.value = f; o.type = "sine";
      g.gain.setValueAtTime(0.0001, now + i * 0.18);
      g.gain.exponentialRampToValueAtTime(0.25, now + i * 0.18 + 0.02);
      g.gain.exponentialRampToValueAtTime(0.0001, now + i * 0.18 + 0.16);
      o.connect(g).connect(audio.destination);
      o.start(now + i * 0.18); o.stop(now + i * 0.18 + 0.2);
    });
  } catch (_) { /* audio unavailable */ }
}

// ── firehose ────────────────────────────────────────────────
function firehose(ev) {
  const f = $("firehose");
  if (!f) return;
  const li = el("li");
  li.append(el("span", "t", hhmmss(ev.ts)), badge(ev.kind));
  const x = el("span", "x");
  if (ev.title) x.append(el("b", null, ev.title));
  x.append(document.createTextNode(clip((ev.text || ev.kind).replace(/\s+/g, " "), 240)));
  li.append(x);
  f.prepend(li);
  while (f.children.length > 140) f.lastChild.remove();
}

// ── MIND ────────────────────────────────────────────────────
function thought(ev) {
  const list = $("thoughts");
  if (!list) return;
  const cls = { "brain.thinking": "think", "brain.prompt": "prompt", "human.message": "prompt" }[ev.kind] || "text";
  const li = el("li", cls);
  li.append(el("time", null, hhmmss(ev.ts)));
  const label = { think: "thinking", prompt: ev.kind === "brain.prompt" ? "prompt" : "human" }[cls];
  if (label) li.append(badge(ev.kind));
  li.append(el("div", "body", clip(ev.text, 3000)));
  list.prepend(li);
  while (list.children.length > 60) list.lastChild.remove();
}

function doing(text, spinning) {
  const d = $("doing");
  if (!d) return;
  d.replaceChildren();
  if (spinning) d.append(el("span", "spin"));
  d.append(el("span", null, text));
}

// ── NOW card ────────────────────────────────────────────────
let nowStart = 0, nowTimer;
function nowCard(ev) {
  const card = $("now");
  if (!card) return;
  card.replaceChildren();
  card.className = "now-card";
  const head = el("div", "head");
  head.append(badge(ev.kind), el("span", "tool", ev.title || ev.kind), el("span", "elapsed"));
  card.append(head);

  if (ev.kind === "act.mem.write" && ev.data) {
    card.append(el("div", "cmd", `pid ${ev.data.pid} @ ${ev.data.addr}`));
    const d = el("div", "diff");
    d.append(el("span", "muted", "before"), el("span", "before", ev.data.before),
             el("span", "muted", "after"), el("span", "after", ev.data.after));
    card.append(d);
  } else {
    card.append(el("div", "cmd", clip(ev.text, 1500)));
  }
  const res = el("div", "result");
  res.id = "now-result";
  card.append(res);
  if (ev.kind === "brain.tool.pre") {
    card.classList.add("running");
    nowStart = Date.parse(ev.ts) || Date.now();
    clearInterval(nowTimer);
    nowTimer = setInterval(() => {
      const e = card.querySelector(".elapsed");
      if (e) e.textContent = `${((Date.now() - nowStart) / 1000).toFixed(1)}s`;
    }, 100);
  } else {
    head.querySelector(".elapsed").textContent = hhmmss(ev.ts);
  }
}

function nowResult(ev) {
  const card = $("now");
  if (!card) return;
  clearInterval(nowTimer);
  card.classList.remove("running");
  const r = $("now-result");
  const out = (ev.data && ev.data.result) || "";
  if (r) r.textContent = out || "(no output)";
  if (/error|failed|denied|not found/i.test(out.slice(0, 300))) card.classList.add("failed");
  const e = card.querySelector(".elapsed");
  if (e && nowStart) e.textContent = `${((Date.parse(ev.ts) - nowStart) / 1000).toFixed(1)}s`;
}

function recent(ev) {
  const r = $("recent");
  if (!r) return;
  const li = el("li");
  li.append(el("b", null, ev.title || ev.kind), document.createTextNode(clip(ev.text, 200)));
  r.prepend(li);
  while (r.children.length > 10) r.lastChild.remove();
}

// ── REPLAY at human speed ───────────────────────────────────
const queue = [];
let replaying = false;
function enqueue(ev) {
  if (!$("replay-card")) return;
  if (ev.kind.startsWith("kernel.") && ev.kind !== "kernel.oom") return;
  if (ev.kind === "brain.tool.post" || ev.kind === "act.gen.log" || ev.kind === "sys.lagged") return;
  queue.push(ev);
  if (queue.length > 400) queue.splice(0, queue.length - 400);
  behind();
  if (!replaying) nextReplay();
}
function behind() {
  const b = $("behind");
  if (!b) return;
  const meta = b.parentElement;
  if (!queue.length) { b.textContent = "live"; meta.classList.remove("behind"); return; }
  const lag = (Date.now() - Date.parse(queue[0].ts)) / 1000;
  b.textContent = `behind live by ${queue.length} event${queue.length > 1 ? "s" : ""} · ${Math.max(0, lag).toFixed(1)}s`;
  meta.classList.add("behind");
}
function nextReplay() {
  const ev = queue.shift();
  if (!ev) { replaying = false; behind(); return; }
  replaying = true;
  // Slow enough to read; faster as the backlog grows so we never fall hopelessly behind.
  const dwell = Math.max(220, 1300 - queue.length * 70);
  const card = $("replay-card");
  const prev = card.dataset.summary;
  if (prev) {
    const t = $("replay-trail");
    t.prepend(el("li", null, prev));
    while (t.children.length > 14) t.lastChild.remove();
  }
  card.replaceChildren();
  const title = el("div", "title");
  title.append(badge(ev.kind), el("span", null, ev.title || ev.kind), el("span", "muted", hhmmss(ev.ts)));
  const bar = el("div", "bar-t"); const fill = el("i"); bar.append(fill);
  card.append(title, el("div", "text", clip(ev.text, 600)), bar);
  card.dataset.summary = `${hhmmss(ev.ts)}  ${ev.title || ev.kind}  ${clip((ev.text || "").replace(/\s+/g, " "), 120)}`;
  fill.animate([{ width: "0%" }, { width: "100%" }], { duration: dwell, fill: "forwards" });
  behind();
  setTimeout(nextReplay, dwell);
}
document.addEventListener("click", (e) => {
  if (e.target.id === "to-live") { queue.length = 0; behind(); }
});

// ── kernel ticker ───────────────────────────────────────────
function ticker(ev) {
  const t = $("ticker");
  if (!t) return;
  const s = el("span", ev.kind === "kernel.oom" ? "oom" : null, `${ev.title} ${clip(ev.text, 90)}`);
  t.prepend(s);
  while (t.children.length > 30) t.lastChild.remove();
}

// ── questions & pause ───────────────────────────────────────
function renderAsk() {
  const box = $("ask");
  const open = [...S.asks.values()].sort((a, b) => a.id - b.id);
  if (!open.length) { box.hidden = true; return; }
  const q = open[0];
  box.hidden = false;
  box.dataset.id = q.id;
  $("ask-q").textContent = (q.data && q.data.question) || q.text;
  const ch = $("ask-choices");
  ch.replaceChildren();
  ((q.data && q.data.choices) || []).forEach((c, i) => {
    const b = el("button", `btn${i === 0 ? " primary" : ""}`, c);
    b.type = "button";
    b.onclick = () => answer(q.id, c);
    ch.append(b);
  });
  $("ask-more").textContent = open.length > 1 ? `${open.length - 1} more question(s) waiting` : `question #${q.id} · asked ${hhmmss(q.ts)}`;
  if (document.activeElement !== $("ask-input")) $("ask-input").focus({ preventScroll: true });
}
function answer(id, text) {
  if (!text) return;
  send({ type: "answer", ask_id: Number(id), answer: text });
  S.asks.delete(Number(id));
  $("ask-input").value = "";
  renderAsk(); setStatus();
}
$("ask-form").onsubmit = (e) => { e.preventDefault(); answer($("ask").dataset.id, $("ask-input").value.trim()); };
$("resume").onclick = () => send({ type: "pause", op: "resume" });
$("night").onclick = () => send({ type: "night" });

// ── presence ────────────────────────────────────────────────
// "I'm here": a human marks themselves present so Claude knows the session
// is attended (`theos presence`). Only this button sets it.
let PRESENT = false;
function setPresence(here) {
  PRESENT = !!here;
  const b = $("presence");
  b.textContent = PRESENT ? "👋 Here" : "🚶 Away";
  b.setAttribute("aria-pressed", String(PRESENT));
  b.classList.toggle("on", PRESENT);
}
$("presence").onclick = () => send({ type: "presence", op: PRESENT ? "away" : "here" });

// ── displays panel ──────────────────────────────────────────
// Drag the monitors to match the desk. `theos session` does the moving
// (via theosd, as human.displays) and answers with sys.displays events.
const DSP = { open: false, mons: [], pos: {}, orig: {}, pins: {}, origPins: {}, choices: [], mirrors: [], pending: null, timer: null };
const ROLE_LABEL = { mindhands: "MIND · HANDS", mind: "MIND", hands: "HANDS", desk: "DESK", vitals: "VITALS", all: "ALL", memory: "MEMORY" };
const OPENS_PANEL = ["mind", "mindhands", "all"].includes(app.dataset.role);
function displaysOpen() {
  DSP.open = true; $("displays").hidden = false;
  $("displays-note").textContent = "Reading the monitors…"; $("displays-note").className = "displays-note";
  send({ type: "displays", op: "query" });
}
function displaysClose() {
  if (DSP.pending) send({ type: "displays", op: "revert" });
  DSP.open = false; $("displays").hidden = true;
}
function displaysUpdate(d) {
  if (!d || !Array.isArray(d.monitors)) return;
  DSP.mons = d.monitors; DSP.mirrors = d.mirrors || [];
  DSP.orig = {}; DSP.mons.forEach((m) => (DSP.orig[m.name] = { x: m.x, y: m.y }));
  DSP.pos = JSON.parse(JSON.stringify(DSP.orig));
  DSP.choices = d.role_choices || [];
  DSP.origPins = {}; DSP.mons.forEach((m) => (DSP.origPins[m.name] = m.pinned || "auto"));
  DSP.pins = { ...DSP.origPins };
  const err = d.note && !/^(Applied|Saved|Reverted|Nobody)/.test(d.note);
  $("displays-note").textContent = d.note || "";
  $("displays-note").className = "displays-note" + (err ? " err" : "");
  // Capture outputs (e.g. the HD60 X): a copy of a screen, or the live RAM map.
  $("displays-mirrors").replaceChildren(...DSP.mirrors.map((m) => {
    const l = el("label", "displays-role");
    const sel = el("select", "mon-role-select");
    sel.setAttribute("aria-label", `What ${m.name} shows`);
    const copy = el("option", null, `Copy of ${m.source || m.mirror_of || "the cockpit"}`); copy.value = "mirror";
    const mem = el("option", null, "RAM map (live)"); mem.value = "memory";
    sel.append(copy, mem);
    sel.value = m.shows === "memory" ? "memory" : "mirror";
    sel.onchange = () => send({ type: "displays", op: "capture", output: m.name, show: sel.value });
    l.append(el("span", null, `${m.name} (${m.description || "capture"}) shows`), sel);
    return l;
  }));
  clearInterval(DSP.timer); DSP.pending = null;
  if (typeof d.pending_s === "number") {
    DSP.pending = Date.now() + d.pending_s * 1000;
    const tick = () => {
      const left = Math.max(0, Math.ceil((DSP.pending - Date.now()) / 1000));
      $("displays-count").textContent = left;
      if (!left) clearInterval(DSP.timer);
    };
    tick(); DSP.timer = setInterval(tick, 250);
    if (!DSP.open) displaysOpen();
  }
  $("displays-confirm").hidden = !DSP.pending; $("displays-main").hidden = !!DSP.pending;
  displaysRender();
}
function displaysChanged() {
  return DSP.mons.some((m) => DSP.pos[m.name].x !== DSP.orig[m.name].x || DSP.pos[m.name].y !== DSP.orig[m.name].y || DSP.pins[m.name] !== DSP.origPins[m.name]);
}
// Pinning a role on one screen takes it off any other screen that had it.
function roleSelect(m) {
  const sel = el("select", "mon-role-select");
  sel.setAttribute("aria-label", `Cockpit role for ${m.name}`);
  sel.title = "Which part of the cockpit this screen shows";
  const auto = el("option", null, `Auto${m.role ? `: ${ROLE_LABEL[m.role] || m.role}` : ""}`);
  auto.value = "auto"; sel.append(auto);
  [...new Set(DSP.choices)].forEach((r) => { const o = el("option", null, ROLE_LABEL[r] || r.toUpperCase()); o.value = r; sel.append(o); });
  sel.value = DSP.pins[m.name] || "auto";
  sel.onchange = () => {
    if (sel.value !== "auto" && sel.value !== "vitals") DSP.mons.forEach((o) => { if (o.name !== m.name && DSP.pins[o.name] === sel.value) DSP.pins[o.name] = "auto"; });
    DSP.pins[m.name] = sel.value;
    displaysRender();
  };
  return sel;
}
function displaysView() {
  const st = $("displays-stage"), pad = 24;
  const xs = DSP.mons.flatMap((m) => [DSP.pos[m.name].x, DSP.pos[m.name].x + m.w]);
  const ys = DSP.mons.flatMap((m) => [DSP.pos[m.name].y, DSP.pos[m.name].y + m.h]);
  const [x0, x1, y0, y1] = [Math.min(...xs), Math.max(...xs), Math.min(...ys), Math.max(...ys)];
  // Leave room to drag a screen to any side.
  const big = Math.max(...DSP.mons.map((m) => Math.max(m.w, m.h)));
  const W = x1 - x0 + big * 0.5, H = y1 - y0 + big * 0.25;
  const k = Math.min((st.clientWidth - 2 * pad) / W, (st.clientHeight - 2 * pad) / H);
  const ox = (st.clientWidth - (x1 - x0) * k) / 2 - x0 * k, oy = (st.clientHeight - (y1 - y0) * k) / 2 - y0 * k;
  return { k, ox, oy };
}
let DSP_VIEW = null;
function displaysRender() {
  const st = $("displays-stage");
  if (!DSP.open || !DSP.mons.length) { st.replaceChildren(); return; }
  if (!document.querySelector(".mon.dragging")) DSP_VIEW = displaysView();
  const { k, ox, oy } = DSP_VIEW;
  st.replaceChildren(...DSP.mons.map((m) => {
    const b = el("div", "mon");
    b.dataset.name = m.name; b.dataset.role = m.role || "";
    b.tabIndex = 0;
    b.setAttribute("aria-label", `${m.name} ${m.description}, ${ROLE_LABEL[m.role] || ""}. Arrow keys move it.`);
    Object.assign(b.style, { left: `${ox + DSP.pos[m.name].x * k}px`, top: `${oy + DSP.pos[m.name].y * k}px`, width: `${m.w * k}px`, height: `${m.h * k}px` });
    b.append(el("div", "mon-name", m.name), el("div", "mon-desc", m.description || ""), el("div", "mon-res", `${m.w}×${m.h}`));
    if (m.role) b.append(el("div", "mon-role", ROLE_LABEL[m.role] || m.role.toUpperCase()));
    b.onpointerdown = (e) => displaysDrag(e, m, b);
    b.onkeydown = (e) => displaysKey(e, m);
    return b;
  }));
  $("displays-roles").replaceChildren(...(DSP.choices.length > 1 ? DSP.mons : []).map((m) => {
    const l = el("label", "displays-role");
    l.append(el("span", null, `${m.name} shows`), roleSelect(m));
    return l;
  }));
  $("displays-apply").disabled = !displaysChanged();
}
function overlaps(a, b) { return a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h; }
// Put `m` flush against the nearest side of another screen, aligning
// edges or centres when they're close, never overlapping.
function displaysSnap(m) {
  const cur = DSP.pos[m.name], others = DSP.mons.filter((o) => o.name !== m.name);
  if (!others.length) { DSP.pos[m.name] = { x: 0, y: 0 }; return; }
  const thr = DSP_VIEW ? 14 / DSP_VIEW.k : 100; // ~14 screen px
  const clamp = (v, lo, hi) => Math.max(lo, Math.min(hi, v));
  const align = (v, lo, len, olo, olen) => {
    for (const t of [olo, olo + olen - len, olo + (olen - len) / 2]) if (Math.abs(v - t) < thr) return Math.round(t);
    return Math.round(clamp(v, olo - len + 1, olo + olen - 1));
  };
  let best = null;
  for (const o of others) {
    const p = DSP.pos[o.name];
    const cands = [
      { x: p.x + o.w, y: align(cur.y, 0, m.h, p.y, o.h) }, { x: p.x - m.w, y: align(cur.y, 0, m.h, p.y, o.h) },
      { x: align(cur.x, 0, m.w, p.x, o.w), y: p.y - m.h }, { x: align(cur.x, 0, m.w, p.x, o.w), y: p.y + o.h },
    ];
    for (const c of cands) {
      const r = { ...c, w: m.w, h: m.h };
      if (others.some((q) => overlaps(r, { ...DSP.pos[q.name], w: q.w, h: q.h }))) continue;
      const dist = Math.hypot(c.x - cur.x, c.y - cur.y);
      if (!best || dist < best.dist) best = { ...c, dist };
    }
  }
  if (best) DSP.pos[m.name] = { x: best.x, y: best.y };
}
function displaysDrag(e, m, b) {
  if (DSP.pending) return;
  e.preventDefault(); b.setPointerCapture(e.pointerId); b.classList.add("dragging");
  const { k } = DSP_VIEW, sx = e.clientX, sy = e.clientY, start = { ...DSP.pos[m.name] };
  b.onpointermove = (ev) => {
    DSP.pos[m.name] = { x: Math.round(start.x + (ev.clientX - sx) / k), y: Math.round(start.y + (ev.clientY - sy) / k) };
    b.style.left = `${DSP_VIEW.ox + DSP.pos[m.name].x * k}px`; b.style.top = `${DSP_VIEW.oy + DSP.pos[m.name].y * k}px`;
  };
  b.onpointerup = () => {
    b.onpointermove = b.onpointerup = null; b.classList.remove("dragging");
    displaysSnap(m); displaysRender();
  };
}
function displaysKey(e, m) {
  const step = { ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1] }[e.key];
  if (!step || DSP.pending) return;
  e.preventDefault();
  const p = DSP.pos[m.name];
  DSP.pos[m.name] = { x: p.x + step[0] * m.w, y: p.y + step[1] * m.h };
  displaysSnap(m); displaysRender();
  document.querySelector(`.mon[data-name="${m.name}"]`)?.focus();
}
$("displays-btn").onclick = displaysOpen;
$("displays-close").onclick = displaysClose;
$("displays-identify").onclick = () => send({ type: "displays", op: "identify" });
$("displays-apply").onclick = () => {
  $("displays-note").textContent = "Applying…"; $("displays-note").className = "displays-note";
  send({ type: "displays", op: "apply", layout: DSP.pos, roles: DSP.pins });
};
$("displays-keep").onclick = () => send({ type: "displays", op: "keep" });
$("displays-revert").onclick = () => send({ type: "displays", op: "revert" });
$("displays").addEventListener("keydown", (e) => { if (e.key === "Escape") displaysClose(); });
window.addEventListener("resize", () => DSP.open && displaysRender());
function setPaused(p) { S.paused = !!p; $("paused").hidden = !S.paused; setStatus(); }

// ── event dispatch ──────────────────────────────────────────
function handle(ev, live) {
  const now = Date.now();
  if (live) {
    S.eventTimes.push(now);
    if (isAction(ev.kind)) S.actionTimes.push(now);
  }
  firehose(ev);
  const k = ev.kind;
  if (k === "sys.displays" && live) displaysUpdate(ev.data);
  if (k === "human.displays" && live && ev.data && ev.data.op === "open" && OPENS_PANEL) displaysOpen();
  if (k === "brain.text" || k === "brain.thinking" || k === "brain.prompt" || k === "human.message") { thought(ev); }
  if (k === "brain.prompt" || k === "human.message") { S.working = true; doing("Reading the request…", true); }
  if (k === "brain.tool.pre") {
    S.working = true; S.lastTool = ev;
    nowCard(ev); recent(ev);
    doing(`${ev.title}  ${clip(ev.text.replace(/\s+/g, " "), 160)}`, true);
  } else if (k === "brain.tool.post") {
    nowResult(ev);
  } else if (k.startsWith("act.") && k !== "act.gen.log") {
    recent(ev);
    if (k === "act.mem.write" || k === "act.gen" || k === "act.kill") nowCard(ev);
  } else if (k === "brain.stop") {
    S.working = false; doing("Idle — waiting for the next request.", false);
  } else if (k === "brain.notify" && live) {
    chime(false);
  } else if (k === "ask.open") {
    S.asks.set(ev.id, ev); renderAsk(); if (live) chime(true);
  } else if (k === "ask.answer" || k === "ask.timeout") {
    S.asks.delete(ev.data && ev.data.ask_id); renderAsk();
  } else if (k === "human.pause") { setPaused(true); }
  else if (k === "human.resume") { setPaused(false); }
  else if (k === "human.present") { setPresence(true); }
  else if (k === "human.away") { setPresence(false); }
  if (k.startsWith("kernel.")) ticker(ev);
  if (live) enqueue(ev);
  setStatus();
}

setInterval(() => {
  const now = Date.now();
  S.eventTimes = S.eventTimes.filter((t) => now - t < 10000);
  S.actionTimes = S.actionTimes.filter((t) => now - t < 60000);
  $("rate").textContent = (S.eventTimes.length / 10).toFixed(1);
  $("apm").textContent = S.actionTimes.length;
  $("clock").textContent = new Date().toLocaleTimeString([], { hour12: false });
  behind();
}, 500);

// ── VITALS ──────────────────────────────────────────────────
const css = (v) => getComputedStyle(document.documentElement).getPropertyValue(v).trim();
const SEQ = Array.from({ length: 10 }, (_, i) => `--q${i}`);

function line(canvas, series, opts) {
  if (!canvas) return;
  const dpr = window.devicePixelRatio || 1;
  const w = canvas.clientWidth, h = canvas.clientHeight;
  if (!w || !h) return;
  canvas.width = w * dpr; canvas.height = h * dpr;
  const c = canvas.getContext("2d");
  c.scale(dpr, dpr);
  const pad = { l: 58, r: series.length > 1 ? 112 : 54, t: 8, b: 16 };
  const n = 120;
  const max = opts.max || Math.max(1, ...series.flatMap((s) => s.values)) * 1.15;
  const x = (i, len) => pad.l + (w - pad.l - pad.r) * (1 - (len - 1 - i) / (n - 1));
  const y = (v) => pad.t + (h - pad.t - pad.b) * (1 - Math.min(v, max) / max);
  // recessive grid + axis labels
  c.strokeStyle = css("--line"); c.lineWidth = 1; c.fillStyle = css("--text-dim"); c.font = `11px ${css("--mono")}`;
  for (const f of [0, 0.5, 1]) {
    const yy = Math.round(y(max * f)) + 0.5;
    c.beginPath(); c.moveTo(pad.l, yy); c.lineTo(w - pad.r, yy); c.stroke();
    c.fillText(opts.fmt(max * f), 2, yy + 4);
  }
  c.fillText("2 min ago", pad.l, h - 2);
  c.fillText("now", w - pad.r - 22, h - 2);
  // series: 2px lines, direct label at the end (nudged apart if they collide)
  const labelY = [];
  for (const s of series) {
    const v = s.values;
    if (!v.length) continue;
    c.strokeStyle = s.color; c.lineWidth = 2; c.lineJoin = "round"; c.beginPath();
    v.forEach((val, i) => (i ? c.lineTo(x(i, v.length), y(val)) : c.moveTo(x(i, v.length), y(val))));
    c.stroke();
    const last = v[v.length - 1];
    c.fillStyle = s.color;
    c.beginPath(); c.arc(x(v.length - 1, v.length), y(last), 4, 0, 7); c.fill();
    let ly = y(last) + 4;
    for (const o of labelY) if (Math.abs(ly - o) < 14) ly = o + (ly <= o && o - 14 > pad.t + 8 ? -14 : 14);
    labelY.push(ly);
    c.fillStyle = css("--text-primary");
    c.fillText(series.length > 1 ? `${s.label} ${opts.fmt(last)}` : opts.fmt(last), w - pad.r + 8, ly);
  }
  canvas._hover = { series, opts, n, pad, w };
}

// hover: crosshair-style readout of the nearest sample
document.addEventListener("mousemove", (e) => {
  const tip = $("tip");
  const cv = e.target.closest && e.target.closest("canvas.spark");
  if (!cv || !cv._hover) { tip.hidden = true; return; }
  const { series, opts, n, pad, w } = cv._hover;
  const r = cv.getBoundingClientRect();
  const frac = (e.clientX - r.left - pad.l) / (w - pad.l - pad.r);
  const ago = Math.round((1 - Math.min(1, Math.max(0, frac))) * (n - 1));
  const lines = series.map((s) => {
    const v = s.values[s.values.length - 1 - ago];
    return `${s.label}: ${v == null ? "–" : opts.fmt(v)}`;
  });
  tip.textContent = `${ago}s ago · ${lines.join(" · ")}`;
  tip.hidden = false;
  tip.style.left = `${e.clientX + 14}px`; tip.style.top = `${e.clientY + 14}px`;
});

function setHero(id, value, unit, level) {
  const e = $(id);
  if (!e) return;
  e.replaceChildren(document.createTextNode(value));
  if (unit) e.append(el("small", null, unit));
  e.classList.toggle("warn", level === "warn");
  e.classList.toggle("crit", level === "crit");
}
const tempLevel = (t, warn, crit) => (t == null ? null : t >= crit ? "crit" : t >= warn ? "warn" : null);

function vitals(t) {
  if (!$("cores") || !t || !t.cpu) return;
  const hist = S.tel;
  setHero("cpu-total", Math.round(t.cpu.total_pct), "%");
  setHero("cpu-temp", t.cpu.temp_c == null ? "–" : Math.round(t.cpu.temp_c), t.cpu.temp_c == null ? "" : "°C", tempLevel(t.cpu.temp_c, 80, 90));
  $("cpu-model").textContent = t.cpu.model || "";
  const load = (t.host && t.host.load) || [];
  setHero("load", load.map((l) => l.toFixed(1)).join(" / ") || "–");
  const cores = $("cores");
  if (cores.children.length !== t.cpu.cores.length) {
    cores.replaceChildren(...t.cpu.cores.map(() => el("div", "core")));
    cores.style.gridTemplateColumns = `repeat(${Math.min(8, t.cpu.cores.length)}, 1fr)`;
  }
  t.cpu.cores.forEach((p, i) => {
    const c = cores.children[i];
    c.textContent = Math.round(p);
    c.title = `thread ${i}: ${p}%`;
    c.style.background = css(SEQ[Math.min(9, Math.ceil(p / 10))]);
  });
  line($("cpu-chart"), [{ label: "CPU", color: css("--s-blue"), values: hist.map((h) => h.cpu.total_pct) }], { max: 100, fmt: (v) => `${Math.round(v)}%` });

  const g = (t.gpu || [])[0];
  if (g) {
    $("gpu-name").textContent = `${g.name}${g.driver ? " · driver " + g.driver : ""}`;
    setHero("gpu-util", g.util_pct ?? "–", "%");
    setHero("gpu-vram", g.vram_used_mb == null ? "–" : (g.vram_used_mb / 1024).toFixed(1), `/${Math.round((g.vram_total_mb || 0) / 1024)} GB`);
    setHero("gpu-temp", g.temp_c ?? "–", "°C", tempLevel(g.temp_c, 80, 88));
    setHero("gpu-power", g.power_w == null ? "–" : Math.round(g.power_w), "W");
  } else {
    $("gpu-name").textContent = "no NVIDIA GPU visible";
  }
  line($("gpu-chart"), [{ label: "GPU", color: css("--s-blue"), values: hist.map((h) => ((h.gpu || [])[0] || {}).util_pct || 0) }], { max: 100, fmt: (v) => `${Math.round(v)}%` });

  const m = t.mem;
  setHero("mem-used", (m.used_mb / 1024).toFixed(1), " GB");
  $("mem-total").textContent = `used of ${(m.total_mb / 1024).toFixed(0)} GB${m.swap_used_mb ? ` · swap ${m.swap_used_mb} MB` : ""}`;
  $("mem-bar").style.width = `${(100 * m.used_mb) / Math.max(1, m.total_mb)}%`;
  const fs = $("fs");
  fs.replaceChildren(...(t.fs || []).slice(0, 6).map((f) => {
    const li = el("li");
    const bar = el("div", "meterbar"); const fill = el("div"); fill.style.width = `${(100 * f.used_mb) / Math.max(1, f.total_mb)}%`; bar.append(fill);
    li.append(el("span", "m", f.mount), el("span", "v", `${(f.used_mb / 1024).toFixed(0)} / ${(f.total_mb / 1024).toFixed(0)} GB`), bar);
    return li;
  }));

  const sum = (arr, k) => (arr || []).reduce((a, x) => a + (x[k] || 0), 0);
  const rate = (v) => `${fmtBytes(v)}/s`;
  line($("net-chart"), [
    { label: "down", color: css("--s-blue"), values: hist.map((h) => sum(h.net, "rx")) },
    { label: "up", color: css("--s-orange"), values: hist.map((h) => sum(h.net, "tx")) },
  ], { fmt: rate });
  line($("disk-chart"), [
    { label: "read", color: css("--s-blue"), values: hist.map((h) => sum(h.disk, "rx")) },
    { label: "write", color: css("--s-orange"), values: hist.map((h) => sum(h.disk, "tx")) },
  ], { fmt: rate });

  $("proc-count").textContent = `${t.procs.count} running`;
  $("procs").replaceChildren(...t.procs.top.map((p) => {
    const tr = el("tr");
    tr.title = p.cmd;
    tr.append(el("td", null, p.pid), el("td", null, p.user), el("td", null, p.name), el("td", "r", p.cpu_pct.toFixed(1)), el("td", "r", p.rss_mb.toFixed(0)));
    return tr;
  }));
}

// Claude's own usage limits (from Claude Code's status line, via theosd).
function usage(u) {
  const box = $("usage");
  if (!u || !u.five_hour) { box.hidden = true; return; }
  box.hidden = false;
  const fmt = (el, l) => {
    const p = typeof l.used_pct === "number" ? Math.round(l.used_pct) : null;
    el.textContent = p === null ? "–" : `${p}%`;
    el.className = p >= 95 ? "crit" : p >= 80 ? "warn" : "";
  };
  fmt($("u5"), u.five_hour);
  fmt($("u7"), u.seven_day);
  const when = (s) => s ? new Date(s * 1000).toLocaleString([], { weekday: "short", hour: "2-digit", minute: "2-digit", hour12: false }) : "?";
  box.title = `Claude's usage limits. 5-hour window resets ${when(u.five_hour.resets_at)}; weekly resets ${when(u.seven_day.resets_at)}.`;
}

function telemetry(t) {
  if (!t || !t.cpu) return;
  if ("claude_usage" in t) usage(t.claude_usage);
  S.tel.push(t);
  if (S.tel.length > 120) S.tel.shift();
  if (typeof t.paused === "boolean" && t.paused !== S.paused) setPaused(t.paused);
  vitals(t);
}

// ── connection ──────────────────────────────────────────────
let ws, backoff = 500;
function send(m) { if (ws && ws.readyState === 1) ws.send(JSON.stringify(m)); }
function connect() {
  ws = new WebSocket(`${location.protocol === "https:" ? "wss" : "ws"}://${location.host}/ws`);
  ws.onopen = () => { backoff = 500; };
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data);
    if (msg.type === "hello") {
      S.online = true;
      S.asks.clear();
      ["firehose", "thoughts", "recent", "ticker"].forEach((id) => $(id) && $(id).replaceChildren());
      (msg.history || []).forEach((e) => handle(e, false));
      S.asks.clear();
      (msg.state.asks || []).forEach((a) => S.asks.set(a.id, a));
      renderAsk();
      setPaused(msg.state.paused);
      setPresence(msg.state.presence && msg.state.presence.present);
      S.tel = [];
      (msg.telemetry_history || []).forEach(telemetry);
      setStatus();
    } else if (msg.type === "event") {
      handle(msg.event, true);
    } else if (msg.type === "telemetry") {
      telemetry(msg.data);
    }
  };
  ws.onclose = () => {
    S.online = false; setStatus();
    setTimeout(connect, backoff);
    backoff = Math.min(backoff * 2, 5000);
  };
}
window.addEventListener("resize", () => S.tel.length && vitals(S.tel[S.tel.length - 1]));
setStatus();
connect();
