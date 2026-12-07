//! Async byte relay between QEMU's usb-redir socket and usbredirserver.
//!
//! Besides forwarding (and filtering the pause chord), the relay can inject
//! Claude's keys and mouse input into the REAL device's QEMU-bound stream: the
//! same endpoint, the same report layout, merged with what the human holds.
//! The QEMU-bound writer is one place (`to_qemu`), so a real packet and an
//! injected one never interleave mid-packet.
//!
//! A human always wins: any real report from the device (and the pause chord)
//! cancels Claude's running request (the cancel epoch moves on, so its later
//! commands are refused), drops the injected reports still queued, and
//! releases the keys and buttons Claude held.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::io::{split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::hid::{self, encode_mouse, encode_seq, pressed_order, release_all, split_move, KbdLayout, MouseLayout};
use crate::proto::{interrupt_packet, interrupt_payload, Framer, IdState, Side};

/// Minimum spacing between `human_input()` calls.
pub const HUMAN_DEBOUNCE: Duration = Duration::from_millis(500);

const ESC: u8 = 0x29;
const LGUI: u8 = 0xE3;
const RGUI: u8 = 0xE7;

/// usbredir control packet types the relay watches on the QEMU side.
const START_INTERRUPT_RECEIVING: u32 = 15;
const STOP_INTERRUPT_RECEIVING: u32 = 16;

/// Fastest pacing of injected mouse steps (a high-speed bInterval of 1).
pub const MIN_PACE: Duration = Duration::from_micros(125);
/// Pacing when the endpoint's interval is unknown.
const DEFAULT_PACE: Duration = Duration::from_millis(1);

/// Synchronous callbacks; implementations must not block.
pub trait Hooks: Send {
    fn pause(&mut self);
    fn human_input(&mut self);
}

/// What Claude wants on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Cmd {
    /// The keys Claude holds from now on (replaces the previous set; empty =
    /// release everything of Claude's).
    Keys(BTreeSet<u8>),
    /// Buttons Claude holds from now on (bit 0 = button 1), plus a relative
    /// move and a wheel step. Large moves are split to fit the logical range.
    Mouse { buttons: u8, dx: i32, dy: i32, wheel: i8 },
}

/// The refusal for a command whose request a human interrupted.
pub const CANCELLED: &str = "cancelled: human input";

/// A command plus where to say how it went: `Err` carries the refusal.
pub struct Inject {
    pub cmd: Cmd,
    pub reply: Option<oneshot::Sender<std::result::Result<(), String>>>,
    /// The cancel epoch the request began at; refused once a human report has
    /// moved the epoch past it. `None`: not checked.
    pub epoch: Option<u64>,
}

/// Everything beyond plain relaying. `Default` = no injection.
#[derive(Default)]
pub struct Extra {
    /// Mouse layouts per interrupt-IN endpoint.
    pub mouse: HashMap<u8, Vec<MouseLayout>>,
    /// Minimum spacing of injected mouse steps per endpoint (the endpoint's interval).
    pub pace: HashMap<u8, Duration>,
    pub inject: Option<mpsc::Receiver<Inject>>,
    /// Bumped on every real human report (see the module doc); the driver watches it.
    pub cancel: Option<Arc<watch::Sender<u64>>>,
}

type Key = (u8, Option<u8>);

#[derive(Default)]
struct EpState {
    /// Last pressed set seen (unfiltered) for this (endpoint, report id).
    prev: BTreeSet<u8>,
    suppressing: bool,
}

/// pause() is not called again within this long of the previous call.
pub const PAUSE_REFRACTORY: Duration = Duration::from_millis(300);

struct Filter<H> {
    layouts: HashMap<u8, Vec<KbdLayout>>,
    mouse: HashMap<u8, Vec<MouseLayout>>,
    eps: HashMap<Key, EpState>,
    chord_active: bool,
    last_human: Option<Instant>,
    last_pause: Option<Instant>,
    hooks: H,
    /// Keys Windows currently believes the human holds (after the pause
    /// filter), in the device's own slot order.
    shown: HashMap<Key, Vec<u8>>,
    /// Buttons the human holds, per mouse (endpoint, report id).
    human_buttons: HashMap<Key, u8>,
    /// The keyboard (endpoint, report id) the human used last.
    last_kbd: Option<Key>,
    /// Claude's held keys (in press order) and where they were sent.
    claude_keys: Option<(Key, Vec<u8>)>,
    claude_buttons: u8,
    /// Where Claude's buttons were sent.
    claude_mouse: Option<Key>,
    cancel: Option<Arc<watch::Sender<u64>>>,
    /// A human report took over: Claude's queued reports must be dropped.
    took_over: bool,
    /// What Claude held when a human took over, still to be released.
    release_keys: Option<Key>,
    release_mouse: Option<Key>,
    /// Where Claude's last WRITTEN keyboard / mouse report left keys or buttons down (cleared
    /// only when a release is written). A queued release dropped by a takeover is not a release.
    sent_keys: Option<Key>,
    sent_mouse: Option<Key>,
    /// Highest device interrupt id seen, and the private counter of injected ids.
    last_id: u64,
    next_id: u64,
}

enum Action {
    Forward,
    Drop,
    Replace(Vec<u8>),
}

/// A report to send QEMU-ward on a real endpoint.
struct Emit {
    ep: u8,
    data: Vec<u8>,
    /// What writing it leaves Claude holding there.
    sets: Sets,
}

/// Claude's state on a report once an [`Emit`] is written.
#[derive(Clone, Copy)]
enum Sets {
    Keys(Key, bool),
    Mouse(Key, bool),
}

fn is_pause_set(s: &BTreeSet<u8>) -> bool {
    s.contains(&ESC) && (s.contains(&LGUI) || s.contains(&RGUI))
}

impl<H: Hooks> Filter<H> {
    /// A real report from the device: the human takes over (every time), and
    /// the hook is told (debounced).
    fn human(&mut self) {
        if let Some(c) = &self.cancel {
            c.send_modify(|e| *e += 1);
        }
        self.took_over = true;
        let planned = self.claude_keys.take().map(|(k, _)| k);
        if let Some(k) = planned.or(self.sent_keys.take()) {
            self.release_keys = Some(k);
        }
        let planned = if std::mem::take(&mut self.claude_buttons) != 0 { self.claude_mouse.take() } else { None };
        if let Some(k) = planned.or(self.sent_mouse.take()) {
            self.release_mouse = Some(k);
        }
        let now = Instant::now();
        if self.last_human.map_or(true, |t| now.duration_since(t) >= HUMAN_DEBOUNCE) {
            self.last_human = Some(now);
            self.hooks.human_input();
        }
    }

    /// Id for an injected packet. QEMU only logs it (redirect.c
    /// usbredir_interrupt_packet), so any value works; keep it above every id
    /// the device sent and never repeat it.
    fn inject_id(&mut self) -> u64 {
        self.next_id = self.next_id.max(self.last_id.wrapping_add(1)).wrapping_add(1);
        self.next_id - 1
    }

    /// One real interrupt report. Returns what to do with it, plus the report
    /// key it was for (when it was a keyboard or mouse report).
    fn handle(&mut self, ep: u8, data: &[u8], id: u64, ids64: bool) -> (Action, Option<Key>) {
        self.last_id = self.last_id.max(id);
        if self.mouse.contains_key(&ep) {
            // A combo endpoint (report ids) may carry keyboard reports too: only
            // real mouse reports stop here, the rest go on to the pause filter.
            if let Some(a) = self.handle_mouse(ep, data) {
                return a;
            }
        }
        let (act, seen) = self.handle_kbd(ep, data, id, ids64);
        let Some((key, human_keys)) = seen else { return (act, None) };
        self.shown.insert(key, human_keys);
        if self.kbd_layout(key).is_some_and(|l| !l.fields.is_empty()) {
            self.last_kbd = Some(key);
        }
        (act, Some(key))
    }

    /// Record what a written report left Claude holding.
    fn written(&mut self, sets: Sets) {
        match sets {
            Sets::Keys(k, true) => self.sent_keys = Some(k),
            Sets::Keys(k, false) => self.sent_keys = self.sent_keys.filter(|s| *s != k),
            Sets::Mouse(k, true) => self.sent_mouse = Some(k),
            Sets::Mouse(k, false) => self.sent_mouse = self.sent_mouse.filter(|s| *s != k),
        }
    }

    /// After a human took over on report `at`: reports releasing what Claude
    /// held elsewhere (the human's own report already leaves it out on `at`).
    fn releases(&mut self, at: Option<Key>) -> Vec<Emit> {
        let mut out = Vec::new();
        if let Some(k) = self.release_keys.take().filter(|k| Some(*k) != at) {
            if let Ok(data) = self.kbd_report(k, &[]) {
                out.push(Emit { ep: k.0, data, sets: Sets::Keys(k, false) });
            }
        }
        if let Some(k) = self.release_mouse.take().filter(|k| Some(*k) != at) {
            if let Some(l) = self.mouse.get(&k.0).and_then(|v| v.iter().find(|l| l.report_id == k.1)) {
                let human = self.human_buttons.get(&k).copied().unwrap_or(0);
                out.push(Emit { ep: k.0, data: encode_mouse(l, human, 0, 0, 0), sets: Sets::Mouse(k, false) });
            }
        }
        out
    }

    fn kbd_layout(&self, key: Key) -> Option<&KbdLayout> {
        self.layouts.get(&key.0)?.iter().find(|l| l.report_id == key.1)
    }

    /// The pause filter. Also returns the key and the keys (in slot order) Windows will see from the human.
    fn handle_kbd(&mut self, ep: u8, data: &[u8], id: u64, ids64: bool) -> (Action, Option<(Key, Vec<u8>)>) {
        if !self.layouts.contains_key(&ep) {
            return (Action::Forward, None);
        }
        self.human();
        let layouts = &self.layouts[&ep];
        let first = data.first().copied();
        let Some(layout) = layouts
            .iter()
            .find(|l| l.report_id.is_some() && l.report_id == first)
            .or_else(|| layouts.iter().find(|l| l.report_id.is_none()))
        else {
            return (Action::Forward, None);
        };
        let key = (ep, layout.report_id);
        let order = pressed_order(layout, data);
        let now: BTreeSet<u8> = order.iter().copied().collect();
        let st = self.eps.entry(key).or_default();
        let prev = std::mem::replace(&mut st.prev, now.clone());

        if st.suppressing {
            if now.contains(&ESC) || now.contains(&LGUI) || now.contains(&RGUI) {
                return (Action::Drop, Some((key, Vec::new())));
            }
            st.suppressing = false;
            if !self.eps.values().any(|s| s.suppressing) {
                self.chord_active = false;
            }
            return (Action::Forward, Some((key, order)));
        }

        let gui = now.contains(&LGUI) || now.contains(&RGUI);
        if gui && now.contains(&ESC) && !prev.contains(&ESC) {
            st.suppressing = true;
            let rel = interrupt_packet(id, ep, &release_all(layout), ids64);
            if !self.chord_active {
                self.chord_active = true;
                let t = Instant::now();
                if self.last_pause.map_or(true, |l| t.duration_since(l) >= PAUSE_REFRACTORY) {
                    self.last_pause = Some(t);
                    self.hooks.pause();
                }
            }
            return (Action::Replace(rel), Some((key, Vec::new())));
        }
        (Action::Forward, Some((key, order)))
    }

    /// `None`: not a mouse report (wrong id or length). The human's report
    /// goes through unchanged: Claude's buttons were released by `human()`.
    fn handle_mouse(&mut self, ep: u8, data: &[u8]) -> Option<(Action, Option<Key>)> {
        let layouts = &self.mouse[&ep];
        let first = data.first().copied();
        let l = layouts.iter().find(|l| l.report_id.is_none() || l.report_id == first)?;
        if data.len() != l.len {
            return None;
        }
        let (key, held) = ((ep, l.report_id), l.buttons_of(data));
        self.human();
        self.human_buttons.insert(key, held);
        Some((Action::Forward, Some(key)))
    }

    /// Boot-style layout (modifier bitmap + key array) on the lowest endpoint,
    /// or failing that the first layout with fields there.
    fn default_kbd(&self) -> Option<Key> {
        let mut eps: Vec<u8> = self.layouts.keys().copied().collect();
        eps.sort();
        let fields = |l: &&KbdLayout| !l.fields.is_empty();
        let boot = |l: &&KbdLayout| {
            l.fields.iter().any(|f| matches!(f, hid::Field::Bitmap { first: 0xE0, count: 8, .. }))
                && l.fields.iter().any(|f| matches!(f, hid::Field::Array { .. }))
        };
        eps.iter()
            .find_map(|e| self.layouts[e].iter().find(boot).map(|l| (*e, l.report_id)))
            .or_else(|| eps.iter().find_map(|e| self.layouts[e].iter().find(fields).map(|l| (*e, l.report_id))))
    }

    /// The report for `key` with the human's keys in their slot order, then
    /// Claude's in press order (sorting slots would be a fingerprint).
    fn kbd_report(&self, key: Key, claude: &[u8]) -> Result<Vec<u8>, String> {
        let layout = self.kbd_layout(key).ok_or("not injectable")?;
        let mut keys = self.shown.get(&key).cloned().unwrap_or_default();
        for k in claude {
            if !keys.contains(k) {
                keys.push(*k);
            }
        }
        if is_pause_set(&keys.iter().copied().collect()) {
            return Err("refused: would form the pause chord (Super+Escape)".into());
        }
        encode_seq(layout, &keys).map_err(|e| e.to_string())
    }

    /// Plan the reports for one command. `ready(ep)`: QEMU has started
    /// interrupt receiving there (before that, nothing may be sent).
    fn inject(&mut self, cmd: Cmd, ready: &dyn Fn(u8) -> bool) -> Result<Vec<Emit>, String> {
        match cmd {
            Cmd::Keys(set) => {
                if is_pause_set(&set) {
                    return Err("refused: the pause chord (Super+Escape) is never injected".into());
                }
                let mut out = Vec::new();
                let key = match self.last_kbd.filter(|k| self.kbd_layout(*k).is_some_and(|l| !l.fields.is_empty())) {
                    Some(k) => k,
                    None => self.default_kbd().ok_or("not injectable")?,
                };
                // Claude's keys in press order: still-held ones keep their place, new ones go last.
                let mut order: Vec<u8> = self.claude_keys.as_ref().map(|c| c.1.clone()).unwrap_or_default();
                order.retain(|k| set.contains(k));
                for k in &set {
                    if !order.contains(k) {
                        order.push(*k);
                    }
                }
                if let Some((old, held)) = self.claude_keys.clone() {
                    if old != key && !held.is_empty() && ready(old.0) {
                        out.push(Emit { ep: old.0, data: self.kbd_report(old, &[])?, sets: Sets::Keys(old, false) });
                        self.claude_keys = None;
                    }
                }
                if set.is_empty() && self.claude_keys.is_none() {
                    return Ok(out);
                }
                if !ready(key.0) {
                    return Err("not ready: QEMU has not started this endpoint yet".into());
                }
                out.push(Emit { ep: key.0, data: self.kbd_report(key, &order)?, sets: Sets::Keys(key, !set.is_empty()) });
                self.claude_keys = if set.is_empty() { None } else { Some((key, order)) };
                Ok(out)
            }
            Cmd::Mouse { buttons, dx, dy, wheel } => {
                let mut eps: Vec<u8> = self.mouse.keys().copied().collect();
                eps.sort();
                let (ep, l) = eps
                    .iter()
                    .find_map(|e| self.mouse[e].first().map(|l| (*e, l.clone())))
                    .ok_or("not injectable")?;
                if !ready(ep) {
                    return Err("not ready: QEMU has not started this endpoint yet".into());
                }
                let human = self.human_buttons.get(&(ep, l.report_id)).copied().unwrap_or(0);
                self.claude_buttons = buttons;
                self.claude_mouse = (buttons != 0).then_some((ep, l.report_id));
                Ok(split_move(&l, dx, dy)
                    .into_iter()
                    .enumerate()
                    .map(|(i, (sx, sy))| Emit { ep, data: encode_mouse(&l, human | buttons, sx, sy, if i == 0 { wheel } else { 0 }), sets: Sets::Mouse((ep, l.report_id), buttons != 0) })
                    .collect())
            }
        }
    }
}

/// Relay without injection.
pub async fn relay<A, B, H>(qemu: A, dev: B, layouts: HashMap<u8, Vec<KbdLayout>>, hooks: H) -> Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
    H: Hooks,
{
    relay_inject(qemu, dev, layouts, Extra::default(), hooks).await
}

struct Pending {
    emit: Emit,
    reply: Option<oneshot::Sender<std::result::Result<(), String>>>,
}

pub async fn relay_inject<A, B, H>(
    qemu: A,
    dev: B,
    layouts: HashMap<u8, Vec<KbdLayout>>,
    extra: Extra,
    hooks: H,
) -> Result<()>
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
    H: Hooks,
{
    let state = IdState::new();
    let (mut qr, mut qw) = split(qemu);
    let (mut dr, mut dw) = split(dev);
    let mut q_framer = Framer::new(state.clone(), Side::Qemu);
    let mut d_framer = Framer::new(state.clone(), Side::Dev);
    let Extra { mouse, pace, inject: mut rx, cancel } = extra;
    let mut filter = Filter {
        layouts,
        mouse,
        eps: HashMap::new(),
        chord_active: false,
        last_human: None,
        last_pause: None,
        hooks,
        shown: HashMap::new(),
        human_buttons: HashMap::new(),
        last_kbd: None,
        claude_keys: None,
        claude_buttons: 0,
        claude_mouse: None,
        cancel,
        took_over: false,
        release_keys: None,
        release_mouse: None,
        sent_keys: None,
        sent_mouse: None,
        last_id: 0,
        next_id: 0,
    };
    let started: Arc<Mutex<HashSet<u8>>> = Arc::default();

    let to_dev = async {
        let mut buf = vec![0u8; 16384];
        loop {
            let n = qr.read(&mut buf).await?;
            if n == 0 {
                dw.flush().await?;
                return Ok::<(), anyhow::Error>(());
            }
            for p in q_framer.push(&buf[..n]).map_err(|e| anyhow!(e))? {
                if p.hdr.ty == START_INTERRUPT_RECEIVING || p.hdr.ty == STOP_INTERRUPT_RECEIVING {
                    if let Some(ep) = p.raw.get(p.raw.len() - p.hdr.len as usize).copied().filter(|_| p.hdr.len > 0) {
                        let mut s = started.lock().unwrap();
                        if p.hdr.ty == START_INTERRUPT_RECEIVING {
                            s.insert(ep);
                        } else {
                            s.remove(&ep);
                        }
                    }
                }
                dw.write_all(&p.raw).await?;
            }
            dw.flush().await?;
        }
    };
    let to_qemu = async {
        let mut buf = vec![0u8; 16384];
        let mut pending: VecDeque<Pending> = VecDeque::new();
        let mut next_at = Instant::now();
        loop {
            tokio::select! {
                n = dr.read(&mut buf) => {
                    let n = n?;
                    if n == 0 {
                        qw.flush().await?;
                        return Ok::<(), anyhow::Error>(());
                    }
                    for p in d_framer.push(&buf[..n]).map_err(|e| anyhow!(e))? {
                        let (act, at) = match interrupt_payload(&p) {
                            Some((ep, data)) => filter.handle(ep, data, p.hdr.id, state.ids64()),
                            None => (Action::Forward, None),
                        };
                        match act {
                            Action::Forward => qw.write_all(&p.raw).await?,
                            Action::Drop => {}
                            Action::Replace(b) => qw.write_all(&b).await?,
                        }
                        if std::mem::take(&mut filter.took_over) {
                            // The human's hands win: nothing queued of Claude's goes out.
                            for q in pending.drain(..) {
                                if let Some(r) = q.reply {
                                    let _ = r.send(Err(CANCELLED.into()));
                                }
                            }
                            for e in filter.releases(at) {
                                let id = filter.inject_id();
                                qw.write_all(&interrupt_packet(id, e.ep, &e.data, state.ids64())).await?;
                                filter.written(e.sets);
                            }
                        }
                    }
                    qw.flush().await?;
                }
                Some(inj) = async {
                    match rx.as_mut() {
                        Some(r) => r.recv().await,
                        None => std::future::pending().await,
                    }
                } => {
                    let ready = |ep: u8| started.lock().unwrap().contains(&ep);
                    let stale = match (inj.epoch, &filter.cancel) {
                        (Some(e), Some(c)) => e < *c.borrow(),
                        _ => false,
                    };
                    let planned = if stale { Err(CANCELLED.to_string()) } else { filter.inject(inj.cmd, &ready) };
                    match planned {
                        Err(e) => {
                            if let Some(r) = inj.reply {
                                let _ = r.send(Err(e));
                            }
                        }
                        Ok(emits) => {
                            let n = emits.len();
                            let mut reply = inj.reply;
                            if n == 0 {
                                if let Some(r) = reply.take() {
                                    let _ = r.send(Ok(()));
                                }
                            }
                            for (i, emit) in emits.into_iter().enumerate() {
                                let reply = if i + 1 == n { reply.take() } else { None };
                                pending.push_back(Pending { emit, reply });
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_at), if !pending.is_empty() => {
                    let Pending { emit, reply } = pending.pop_front().unwrap();
                    let id = filter.inject_id();
                    let bytes = interrupt_packet(id, emit.ep, &emit.data, state.ids64());
                    let r = qw.write_all(&bytes).await;
                    if r.is_ok() {
                        filter.written(emit.sets);
                    }
                    let r = match r { Ok(()) => qw.flush().await, e => e };
                    if let Some(t) = reply {
                        let _ = t.send(r.as_ref().map(|_| ()).map_err(|e| e.to_string()));
                    }
                    r?;
                    let p = pace.get(&emit.ep).copied().unwrap_or(DEFAULT_PACE).max(MIN_PACE);
                    next_at = Instant::now() + p;
                }
            }
        }
    };
    tokio::select! {
        r = to_dev => r,
        r = to_qemu => r,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid::Field;
    use crate::proto::CONTROL_PACKET;
    use std::sync::{Arc, Mutex};
    use tokio::io::{duplex, DuplexStream};

    #[derive(Clone, Default)]
    struct Rec(Arc<Mutex<(u32, u32)>>);
    impl Hooks for Rec {
        fn pause(&mut self) {
            self.0.lock().unwrap().0 += 1;
        }
        fn human_input(&mut self) {
            self.0.lock().unwrap().1 += 1;
        }
    }

    fn boot() -> KbdLayout {
        KbdLayout {
            report_id: None,
            len: 8,
            fields: vec![
                Field::Bitmap { bit: 0, count: 8, first: 0xE0 },
                Field::Array { bit: 16, count: 6, size: 8, logical_min: 0, logical_max: 255, first: 0 },
            ],
        }
    }
    const LG: u8 = 0x08; // LGUI modifier bit
    fn rep(m: u8, keys: &[u8]) -> Vec<u8> {
        let mut r = vec![m, 0, 0, 0, 0, 0, 0, 0];
        r[2..2 + keys.len()].copy_from_slice(keys);
        r
    }
    fn pkt(id: u64, ep: u8, r: &[u8]) -> Vec<u8> {
        interrupt_packet(id, ep, r, false)
    }

    struct Rig {
        qemu: DuplexStream,
        dev: DuplexStream,
        rec: Rec,
        h: tokio::task::JoinHandle<Result<()>>,
    }
    fn rig(eps: &[u8]) -> Rig {
        let (qemu, qa) = duplex(1 << 20);
        let (dev, db) = duplex(1 << 20);
        let rec = Rec::default();
        let layouts = eps.iter().map(|e| (*e, vec![boot()])).collect();
        let h = tokio::spawn(relay(qa, db, layouts, rec.clone()));
        Rig { qemu, dev, rec, h }
    }
    /// Close the device, finish the relay, return everything QEMU received.
    async fn finish(mut r: Rig) -> (Vec<u8>, (u32, u32)) {
        r.dev.shutdown().await.unwrap();
        r.h.await.unwrap().unwrap();
        let mut out = Vec::new();
        r.qemu.read_to_end(&mut out).await.unwrap();
        let c = *r.rec.0.lock().unwrap();
        (out, c)
    }

    #[tokio::test(start_paused = true)]
    async fn passthrough_is_byte_identical() {
        let mut r = rig(&[0x81]);
        let mut seed = 12345u64;
        let mut all = Vec::new();
        for i in 0..1000u32 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let n = (seed >> 33) as usize % 40;
            let body: Vec<u8> = (0..n).map(|k| (seed >> (k % 7)) as u8).collect();
            let mut p = Vec::new();
            p.extend_from_slice(&CONTROL_PACKET.to_le_bytes());
            p.extend_from_slice(&(n as u32).to_le_bytes());
            p.extend_from_slice(&i.to_le_bytes());
            p.extend_from_slice(&body);
            all.extend_from_slice(&p);
        }
        r.dev.write_all(&all).await.unwrap();
        let (out, c) = finish(r).await;
        assert_eq!(out, all);
        assert_eq!(c, (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn qemu_to_dev_unchanged() {
        let mut r = rig(&[0x81]);
        let data = pkt(1, 0x01, &[1, 2, 3]);
        r.qemu.write_all(&data).await.unwrap();
        let mut got = vec![0u8; data.len()];
        r.dev.read_exact(&mut got).await.unwrap();
        assert_eq!(got, data);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_chord_suppressed() {
        let mut r = rig(&[0x81]);
        let seq = [
            rep(LG, &[]),
            rep(LG, &[0x29]),
            rep(LG, &[]),
            rep(0, &[]),
            rep(0, &[0x04]),
        ];
        for (i, s) in seq.iter().enumerate() {
            r.dev.write_all(&pkt(i as u64, 0x81, s)).await.unwrap();
        }
        let (out, c) = finish(r).await;
        let mut want = pkt(0, 0x81, &seq[0]);
        want.extend(pkt(1, 0x81, &rep(0, &[])));
        want.extend(pkt(3, 0x81, &seq[3]));
        want.extend(pkt(4, 0x81, &seq[4]));
        assert_eq!(out, want);
        assert_eq!(c.0, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn super_e_passes() {
        let mut r = rig(&[0x81]);
        let a = pkt(0, 0x81, &rep(LG, &[]));
        let b = pkt(1, 0x81, &rep(LG, &[0x08]));
        r.dev.write_all(&a).await.unwrap();
        r.dev.write_all(&b).await.unwrap();
        let (out, c) = finish(r).await;
        assert_eq!(out, [a, b].concat());
        assert_eq!(c.0, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn held_key_restored() {
        let mut r = rig(&[0x81]);
        let seq = [
            rep(0, &[0x04]),
            rep(LG, &[0x04]),
            rep(LG, &[0x04, 0x29]),
            rep(LG, &[0x04]),
            rep(0, &[0x04]),
        ];
        for (i, s) in seq.iter().enumerate() {
            r.dev.write_all(&pkt(i as u64, 0x81, s)).await.unwrap();
        }
        let (out, c) = finish(r).await;
        let mut want = pkt(0, 0x81, &seq[0]);
        want.extend(pkt(1, 0x81, &seq[1]));
        want.extend(pkt(2, 0x81, &rep(0, &[])));
        want.extend(pkt(4, 0x81, &seq[4]));
        assert_eq!(out, want);
        assert_eq!(c.0, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn two_endpoints_one_pause() {
        let mut r = rig(&[0x81, 0x82]);
        for (i, ep) in [0x81u8, 0x82].iter().enumerate() {
            r.dev.write_all(&pkt(i as u64, *ep, &rep(LG, &[0x29]))).await.unwrap();
        }
        for (i, ep) in [0x81u8, 0x82].iter().enumerate() {
            r.dev.write_all(&pkt(10 + i as u64, *ep, &rep(0, &[]))).await.unwrap();
        }
        let (out, c) = finish(r).await;
        let mut want = pkt(0, 0x81, &rep(0, &[]));
        want.extend(pkt(1, 0x82, &rep(0, &[])));
        want.extend(pkt(10, 0x81, &rep(0, &[])));
        want.extend(pkt(11, 0x82, &rep(0, &[])));
        assert_eq!(out, want);
        assert_eq!(c.0, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn human_input_debounced() {
        let mut r = rig(&[0x81]);
        for i in 0..3u64 {
            r.dev.write_all(&pkt(i, 0x81, &rep(0, &[0x04]))).await.unwrap();
        }
        // Let the relay drain, then advance past the debounce.
        tokio::time::sleep(Duration::from_millis(600)).await;
        r.dev.write_all(&pkt(9, 0x81, &rep(0, &[]))).await.unwrap();
        let (_, c) = finish(r).await;
        assert_eq!(c.1, 2);
    }

    const RG: u8 = 0x80;
    const SHIFT: u8 = 0x02;

    #[tokio::test(start_paused = true)]
    async fn super_shift_s_passes() {
        let mut r = rig(&[0x81]);
        let seq = [rep(LG | SHIFT, &[]), rep(LG | SHIFT, &[0x16])];
        let want: Vec<u8> = seq.iter().enumerate().flat_map(|(i, s)| pkt(i as u64, 0x81, s)).collect();
        r.dev.write_all(&want).await.unwrap();
        let (out, c) = finish(r).await;
        assert_eq!(out, want);
        assert_eq!(c.0, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn rgui_esc_pauses() {
        let mut r = rig(&[0x81]);
        r.dev.write_all(&pkt(0, 0x81, &rep(RG, &[0x29]))).await.unwrap();
        let (out, c) = finish(r).await;
        assert_eq!(out, pkt(0, 0x81, &rep(0, &[])));
        assert_eq!(c.0, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn esc_first_then_super_does_not_pause() {
        let mut r = rig(&[0x81]);
        let seq = [rep(0, &[0x29]), rep(LG, &[0x29])];
        let want: Vec<u8> = seq.iter().enumerate().flat_map(|(i, s)| pkt(i as u64, 0x81, s)).collect();
        r.dev.write_all(&want).await.unwrap();
        let (out, c) = finish(r).await;
        assert_eq!(out, want);
        assert_eq!(c.0, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn second_pause_within_refractory_is_skipped() {
        let mut r = rig(&[0x81, 0x82]);
        r.dev.write_all(&pkt(0, 0x81, &rep(LG, &[0x29]))).await.unwrap();
        r.dev.write_all(&pkt(1, 0x81, &rep(0, &[]))).await.unwrap();
        // B shows the chord after A has left suppression.
        r.dev.write_all(&pkt(2, 0x82, &rep(LG, &[0x29]))).await.unwrap();
        r.dev.write_all(&pkt(3, 0x82, &rep(0, &[]))).await.unwrap();
        tokio::time::sleep(Duration::from_millis(400)).await;
        r.dev.write_all(&pkt(4, 0x81, &rep(LG, &[0x29]))).await.unwrap();
        let (_, c) = finish(r).await;
        assert_eq!(c.0, 2); // first chord (A+B merged) and the one after 400 ms
    }

    #[tokio::test(start_paused = true)]
    async fn ids64_replacement_carries_64bit_id() {
        let (mut qemu, qa) = duplex(1 << 20);
        let (mut dev, db) = duplex(1 << 20);
        let rec = Rec::default();
        let h = tokio::spawn(relay(qa, db, HashMap::from([(0x81, vec![boot()])]), rec.clone()));
        let mut body = vec![0u8; 64];
        body.extend_from_slice(&(1u32 << 5).to_le_bytes());
        let mut hello = 0u32.to_le_bytes().to_vec();
        hello.extend_from_slice(&(body.len() as u32).to_le_bytes());
        hello.extend_from_slice(&0u32.to_le_bytes());
        hello.extend(body);
        qemu.write_all(&hello).await.unwrap();
        dev.write_all(&hello).await.unwrap();
        // Hellos must be framed before the next packet is read.
        let mut got = vec![0u8; hello.len()];
        qemu.read_exact(&mut got).await.unwrap();
        assert_eq!(got, hello);
        let id = 0x1_0000_0002u64;
        dev.write_all(&interrupt_packet(id, 0x81, &rep(LG, &[0x29]), true)).await.unwrap();
        dev.shutdown().await.unwrap();
        h.await.unwrap().unwrap();
        let mut out = Vec::new();
        qemu.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, interrupt_packet(id, 0x81, &rep(0, &[]), true));
        assert_eq!(rec.0.lock().unwrap().0, 1);
    }

    fn id_layouts() -> Vec<KbdLayout> {
        vec![
            KbdLayout {
                report_id: Some(1),
                len: 9,
                fields: vec![
                    Field::Bitmap { bit: 0, count: 8, first: 0xE0 },
                    Field::Array { bit: 16, count: 6, size: 8, logical_min: 0, logical_max: 255, first: 0 },
                ],
            },
            KbdLayout { report_id: Some(2), len: 3, fields: vec![] },
        ]
    }
    fn irep(m: u8, keys: &[u8]) -> Vec<u8> {
        let mut v = vec![1];
        v.extend(rep(m, keys));
        v
    }

    #[tokio::test(start_paused = true)]
    async fn consumer_report_mid_chord_does_not_end_suppression() {
        let (mut qemu, qa) = duplex(1 << 20);
        let (mut dev, db) = duplex(1 << 20);
        let rec = Rec::default();
        let h = tokio::spawn(relay(qa, db, HashMap::from([(0x81, id_layouts())]), rec.clone()));
        let cons = vec![2u8, 0xE9, 0x00];
        let seq = [
            irep(LG, &[]),
            irep(LG, &[0x29]),
            cons.clone(),
            irep(LG, &[0x29]),
            irep(0, &[0x04]),
        ];
        for (i, s) in seq.iter().enumerate() {
            dev.write_all(&pkt(i as u64, 0x81, s)).await.unwrap();
        }
        dev.shutdown().await.unwrap();
        h.await.unwrap().unwrap();
        let mut out = Vec::new();
        qemu.read_to_end(&mut out).await.unwrap();
        let mut want = pkt(0, 0x81, &seq[0]);
        want.extend(pkt(1, 0x81, &[1, 0, 0, 0, 0, 0, 0, 0, 0])); // release_all keeps the id byte
        want.extend(pkt(2, 0x81, &cons));
        want.extend(pkt(4, 0x81, &seq[4]));
        assert_eq!(out, want);
        assert_eq!(rec.0.lock().unwrap().0, 1);
    }

    // ---- injection ----

    const XM2_MOUSE: &[u8] = include_bytes!("../tests/fixtures/xm2-0002.bin");

    struct IRig {
        qemu: DuplexStream,
        dev: DuplexStream,
        tx: mpsc::Sender<Inject>,
        cancel: Arc<tokio::sync::watch::Sender<u64>>,
        h: tokio::task::JoinHandle<Result<()>>,
    }

    /// Relay with injection; QEMU has started interrupt receiving on `started`.
    async fn irig(kbd: &[(u8, KbdLayout)], mouse: &[(u8, MouseLayout)], started: &[u8]) -> IRig {
        let (mut qemu, qa) = duplex(1 << 20);
        let (mut dev, db) = duplex(1 << 20);
        let (tx, rx) = mpsc::channel(16);
        let mut layouts: HashMap<u8, Vec<KbdLayout>> = HashMap::new();
        for (e, l) in kbd {
            layouts.entry(*e).or_default().push(l.clone());
        }
        let mut m: HashMap<u8, Vec<MouseLayout>> = HashMap::new();
        for (e, l) in mouse {
            m.entry(*e).or_default().push(l.clone());
        }
        let cancel = Arc::new(tokio::sync::watch::channel(0u64).0);
        let extra = Extra { mouse: m, pace: HashMap::from([(0x82u8, Duration::from_micros(125))]), inject: Some(rx), cancel: Some(cancel.clone()) };
        let h = tokio::spawn(relay_inject(qa, db, layouts, extra, Rec::default()));
        for ep in started {
            let mut p = START_INTERRUPT_RECEIVING.to_le_bytes().to_vec();
            p.extend_from_slice(&1u32.to_le_bytes());
            p.extend_from_slice(&0u32.to_le_bytes());
            p.push(*ep);
            qemu.write_all(&p).await.unwrap();
            let mut got = vec![0u8; p.len()];
            dev.read_exact(&mut got).await.unwrap(); // the relay has seen it
        }
        IRig { qemu, dev, tx, cancel, h }
    }
    async fn send(tx: &mpsc::Sender<Inject>, cmd: Cmd) -> std::result::Result<(), String> {
        send_at(tx, cmd, None).await
    }
    /// Send as part of a request that began at cancel epoch `epoch`.
    async fn send_at(tx: &mpsc::Sender<Inject>, cmd: Cmd, epoch: Option<u64>) -> std::result::Result<(), String> {
        let (r, rx) = oneshot::channel();
        tx.send(Inject { cmd, reply: Some(r), epoch }).await.unwrap();
        rx.await.unwrap()
    }
    /// Everything QEMU got after the device closed, as (ep, data) interrupt packets.
    async fn drain(mut r: IRig) -> Vec<(u8, Vec<u8>)> {
        r.dev.shutdown().await.unwrap();
        r.h.await.unwrap().unwrap();
        let mut out = Vec::new();
        r.qemu.read_to_end(&mut out).await.unwrap();
        let mut v = Vec::new();
        let mut i = 0;
        while i < out.len() {
            let len = u32::from_le_bytes(out[i + 4..i + 8].try_into().unwrap()) as usize;
            let body = &out[i + 12..i + 12 + len];
            v.push((body[0], body[4..].to_vec()));
            i += 12 + len;
        }
        v
    }
    fn keys(k: &[u8]) -> Cmd {
        Cmd::Keys(k.iter().copied().collect())
    }
    /// One QEMU-bound interrupt packet (32-bit ids): (id, ep, data).
    async fn read_pkt(q: &mut DuplexStream) -> (u32, u8, Vec<u8>) {
        let mut h = [0u8; 12];
        q.read_exact(&mut h).await.unwrap();
        assert_eq!(u32::from_le_bytes(h[0..4].try_into().unwrap()), crate::proto::INTERRUPT_PACKET);
        let len = u32::from_le_bytes(h[4..8].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len];
        q.read_exact(&mut body).await.unwrap();
        (u32::from_le_bytes(h[8..12].try_into().unwrap()), body[0], body[4..].to_vec())
    }
    fn xm2() -> MouseLayout {
        crate::hid::parse_mouse_layouts(XM2_MOUSE).remove(0)
    }

    #[tokio::test(start_paused = true)]
    async fn injected_key_merges_human_shift() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        r.dev.write_all(&pkt(5, 0x81, &rep(SHIFT, &[]))).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(SHIFT, &[]));
        send(&r.tx, keys(&[0x04])).await.unwrap();
        let (id1, ep, d) = read_pkt(&mut r.qemu).await;
        assert_eq!((ep, d), (0x81, rep(SHIFT, &[0x04])));
        assert!(id1 > 5);
        send(&r.tx, keys(&[])).await.unwrap();
        let (id2, _, d) = read_pkt(&mut r.qemu).await;
        assert_eq!(d, rep(SHIFT, &[])); // human-held only
        assert_ne!(id1, id2);
    }

    #[tokio::test(start_paused = true)]
    async fn human_report_releases_claude_keys_and_cancels() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        let e = *r.cancel.borrow();
        send_at(&r.tx, keys(&[0x04]), Some(e)).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x04]));
        // The human's report goes through as is: Claude's key is gone from it.
        r.dev.write_all(&pkt(1, 0x81, &rep(SHIFT, &[]))).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(SHIFT, &[]));
        // The request that was running is over.
        assert!(*r.cancel.borrow() > e);
        assert_eq!(send_at(&r.tx, keys(&[0x04, 0x05]), Some(e)).await.unwrap_err(), "cancelled: human input");
        // A new request (current epoch) may inject again.
        send_at(&r.tx, keys(&[0x05]), Some(*r.cancel.borrow())).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(SHIFT, &[0x05]));
    }

    #[tokio::test(start_paused = true)]
    async fn human_report_on_another_endpoint_releases_claude_keys_there() {
        let mut r = irig(&[(0x81, boot()), (0x83, boot())], &[], &[0x81, 0x83]).await;
        send(&r.tx, keys(&[0x04])).await.unwrap();
        let (_, ep, d) = read_pkt(&mut r.qemu).await;
        assert_eq!((ep, d), (0x81, rep(0, &[0x04])));
        // The human types on 0x83: their report, then a release of Claude's key on 0x81.
        r.dev.write_all(&pkt(1, 0x83, &rep(0, &[0x06]))).await.unwrap();
        let got = drain(r).await;
        assert_eq!(got, vec![(0x83, rep(0, &[0x06])), (0x81, rep(0, &[]))]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_queued_release_drained_by_a_human_is_still_released() {
        let mut r = irig(&[(0x81, boot()), (0x83, boot())], &[], &[0x81, 0x83]).await;
        send(&r.tx, keys(&[0x04])).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x04]));
        // Claude's release is planned and queued (paced), but not yet written...
        let tx = r.tx.clone();
        let rel = tokio::spawn(async move { send(&tx, keys(&[])).await });
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        // ...when the human types on the other endpoint and the queue is dropped.
        r.dev.write_all(&pkt(1, 0x83, &rep(0, &[0x06]))).await.unwrap();
        assert_eq!(rel.await.unwrap().unwrap_err(), "cancelled: human input");
        let got = drain(r).await;
        // Windows must still see Claude's key go up.
        assert_eq!(got, vec![(0x83, rep(0, &[0x06])), (0x81, rep(0, &[]))]);
    }

    #[tokio::test(start_paused = true)]
    async fn merged_report_keeps_human_slot_order_then_claude_press_order() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        // The human holds two keys in a non-ascending slot order.
        r.dev.write_all(&pkt(1, 0x81, &rep(0, &[0x10, 0x05]))).await.unwrap();
        read_pkt(&mut r.qemu).await;
        send(&r.tx, keys(&[0x20])).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x10, 0x05, 0x20]));
        send(&r.tx, keys(&[0x20, 0x08])).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x10, 0x05, 0x20, 0x08]));
        send(&r.tx, keys(&[0x08])).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x10, 0x05, 0x08]));
    }

    /// A relay plus Claude's driver on top, wired with the cancel epoch.
    fn driver(r: &IRig) -> crate::inject::Driver {
        crate::inject::Driver::new(r.tx.clone(), crate::inject::Rng::new(3)).cancel_on(r.cancel.subscribe())
    }

    #[tokio::test(start_paused = true)]
    async fn human_report_mid_text_cancels_the_rest() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        let mut d = driver(&r);
        let run = tokio::spawn(async move { d.run(crate::inject::Req::Text("abcdefgh".into())).await });
        // Claude's 'a' goes down; the human touches a key while it is held.
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x04]));
        r.dev.write_all(&pkt(1, 0x81, &rep(0, &[0x2C]))).await.unwrap();
        assert_eq!(run.await.unwrap().unwrap_err(), "cancelled: human input");
        // Nothing of Claude's after the human's report (no 'b'..'h', no stray key).
        let got = drain(r).await;
        assert_eq!(got, vec![(0x81, rep(0, &[0x2C]))]);
    }

    #[tokio::test(start_paused = true)]
    async fn pause_chord_cancels_and_releases() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        let mut d = driver(&r);
        let run = tokio::spawn(async move { d.run(crate::inject::Req::Text("abcdefgh".into())).await });
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(0, &[0x04]));
        r.dev.write_all(&pkt(1, 0x81, &rep(LG, &[0x29]))).await.unwrap();
        assert_eq!(run.await.unwrap().unwrap_err(), "cancelled: human input");
        let got = drain(r).await;
        // The chord report became an all-released report; nothing of Claude's follows.
        assert_eq!(got, vec![(0x81, rep(0, &[]))]);
    }

    #[tokio::test(start_paused = true)]
    async fn human_mouse_report_drops_pending_moves_and_releases_buttons() {
        let mut r = irig(&[], &[(0x82, xm2())], &[0x82]).await;
        let l = xm2();
        let e = *r.cancel.borrow();
        send_at(&r.tx, Cmd::Mouse { buttons: 0b01, dx: 0, dy: 0, wheel: 0 }, Some(e)).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, encode_mouse(&l, 0b01, 0, 0, 0));
        // A big move is queued as 3 paced steps; the human moves after the first.
        let tx = r.tx.clone();
        let mv = tokio::spawn(async move { send_at(&tx, Cmd::Mouse { buttons: 0b01, dx: 70_000, dy: 0, wheel: 0 }, Some(e)).await });
        read_pkt(&mut r.qemu).await;
        r.dev.write_all(&pkt(1, 0x82, &encode_mouse(&l, 0, 3, 0, 0))).await.unwrap();
        assert_eq!(mv.await.unwrap().unwrap_err(), "cancelled: human input");
        let got = drain(r).await;
        // Only the human's report (no Claude button in it), no more queued steps.
        assert_eq!(got, vec![(0x82, encode_mouse(&l, 0, 3, 0, 0))]);
    }

    #[tokio::test(start_paused = true)]
    async fn injected_reports_use_device_endpoint() {
        // No human yet: lowest endpoint.
        let mut r = irig(&[(0x83, boot()), (0x81, boot())], &[], &[0x81, 0x83]).await;
        send(&r.tx, keys(&[0x04])).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.1, 0x81);
        send(&r.tx, keys(&[])).await.unwrap();
        read_pkt(&mut r.qemu).await;
        // The human typed on 0x83: follow it.
        r.dev.write_all(&pkt(1, 0x83, &rep(0, &[0x05]))).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.1, 0x83);
        send(&r.tx, keys(&[0x06])).await.unwrap();
        let (_, ep, d) = read_pkt(&mut r.qemu).await;
        assert_eq!((ep, d), (0x83, rep(0, &[0x05, 0x06])));
    }

    #[tokio::test(start_paused = true)]
    async fn injection_waits_for_qemu_to_start_the_endpoint() {
        let r = irig(&[(0x81, boot())], &[], &[]).await;
        assert!(send(&r.tx, keys(&[0x04])).await.unwrap_err().starts_with("not ready"));
    }

    #[tokio::test(start_paused = true)]
    async fn pause_chord_injection_refused() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        assert!(send(&r.tx, keys(&[0xE3, 0x29])).await.unwrap_err().contains("pause"));
        assert!(send(&r.tx, keys(&[0xE7, 0x29, 0x04])).await.unwrap_err().contains("pause"));
        // Human holds Super: Claude's Escape would complete the chord on the guest.
        r.dev.write_all(&pkt(1, 0x81, &rep(LG, &[]))).await.unwrap();
        read_pkt(&mut r.qemu).await;
        assert!(send(&r.tx, keys(&[0x29])).await.unwrap_err().contains("pause"));
        // nothing was written for the refusals
        r.dev.shutdown().await.unwrap();
        r.h.await.unwrap().unwrap();
        let mut rest = Vec::new();
        r.qemu.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn human_super_plus_claude_esc_never_reaches_guest() {
        // Claude holds Esc; the human then presses Super: guest must not see both.
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        send(&r.tx, keys(&[0x29])).await.unwrap();
        read_pkt(&mut r.qemu).await;
        r.dev.write_all(&pkt(1, 0x81, &rep(LG, &[]))).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, rep(LG, &[])); // human only
    }

    #[tokio::test(start_paused = true)]
    async fn large_move_is_split() {
        let mut r = irig(&[], &[(0x82, xm2())], &[0x82]).await;
        let t0 = Instant::now();
        send(&r.tx, Cmd::Mouse { buttons: 0, dx: 70_000, dy: -5, wheel: 0 }).await.unwrap();
        assert!(t0.elapsed() >= Duration::from_micros(250)); // 3 steps paced at 125 us
        let mut sum = (0i32, 0i32);
        for _ in 0..3 {
            let (_, ep, d) = read_pkt(&mut r.qemu).await;
            assert_eq!((ep, d.len(), d[0]), (0x82, 8, 1));
            sum.0 += i16::from_le_bytes([d[2], d[3]]) as i32;
            sum.1 += i16::from_le_bytes([d[4], d[5]]) as i32;
        }
        assert_eq!(sum, (70_000, -5));
    }

    #[tokio::test(start_paused = true)]
    async fn mouse_button_or_human() {
        let mut r = irig(&[], &[(0x82, xm2())], &[0x82]).await;
        let l = xm2();
        r.dev.write_all(&pkt(1, 0x82, &encode_mouse(&l, 0b001, 0, 0, 0))).await.unwrap();
        read_pkt(&mut r.qemu).await;
        send(&r.tx, Cmd::Mouse { buttons: 0b010, dx: 0, dy: 0, wheel: 0 }).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, encode_mouse(&l, 0b011, 0, 0, 0));
        // a human move while Claude holds the button takes over: Claude's button is released
        r.dev.write_all(&pkt(2, 0x82, &encode_mouse(&l, 0b001, 4, 0, 0))).await.unwrap();
        assert_eq!(read_pkt(&mut r.qemu).await.2, encode_mouse(&l, 0b001, 4, 0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn bootloader_not_injectable() {
        let r = irig(&[], &[], &[0x81]).await;
        assert_eq!(send(&r.tx, keys(&[0x04])).await.unwrap_err(), "not injectable");
        assert_eq!(send(&r.tx, Cmd::Mouse { buttons: 0, dx: 1, dy: 1, wheel: 0 }).await.unwrap_err(), "not injectable");
        // a keyboard relay refuses mouse commands, a mouse relay key commands
        let r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        assert_eq!(send(&r.tx, Cmd::Mouse { buttons: 0, dx: 1, dy: 1, wheel: 0 }).await.unwrap_err(), "not injectable");
        let r = irig(&[], &[(0x82, xm2())], &[0x82]).await;
        assert_eq!(send(&r.tx, keys(&[4])).await.unwrap_err(), "not injectable");
    }

    #[tokio::test(start_paused = true)]
    async fn real_and_injected_packets_do_not_interleave() {
        let mut r = irig(&[(0x81, boot())], &[], &[0x81]).await;
        for i in 0..50u64 {
            r.dev.write_all(&pkt(i, 0x81, &rep(0, &[(4 + i % 10) as u8]))).await.unwrap();
            let (r1, r2) = (send(&r.tx, keys(&[0x20])), send(&r.tx, keys(&[])));
            let _ = tokio::join!(r1, r2);
        }
        r.dev.shutdown().await.unwrap();
        r.h.await.unwrap().unwrap();
        let mut out = Vec::new();
        r.qemu.read_to_end(&mut out).await.unwrap();
        // every byte belongs to a well-formed 24-byte interrupt packet
        assert_eq!(out.len() % 24, 0);
        for c in out.chunks(24) {
            assert_eq!(&c[0..8], &[103, 0, 0, 0, 12, 0, 0, 0]);
            assert_eq!(c[12], 0x81);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn combo_endpoint_keyboard_reports_still_filtered() {
        // One endpoint: mouse report id 1 + keyboard report id 2.
        let mut kb = boot();
        kb.report_id = Some(2);
        kb.len = 9;
        let (mut qemu, qa) = duplex(1 << 20);
        let (mut dev, db) = duplex(1 << 20);
        let rec = Rec::default();
        let extra = Extra { mouse: HashMap::from([(0x81, vec![xm2()])]), pace: HashMap::new(), inject: None, cancel: None };
        let h = tokio::spawn(relay_inject(qa, db, HashMap::from([(0x81, vec![kb])]), extra, rec.clone()));
        let l = xm2();
        let m1 = pkt(1, 0x81, &encode_mouse(&l, 1, 3, 4, 0));
        let esc = |m: u8| {
            let mut v = vec![2u8];
            v.extend(rep(m, &[0x29]));
            v
        };
        dev.write_all(&m1).await.unwrap();
        dev.write_all(&pkt(2, 0x81, &esc(LG))).await.unwrap();
        dev.shutdown().await.unwrap();
        h.await.unwrap().unwrap();
        let mut out = Vec::new();
        qemu.read_to_end(&mut out).await.unwrap();
        let mut want = m1;
        want.extend(pkt(2, 0x81, &[2, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert_eq!(out, want);
        assert_eq!(rec.0.lock().unwrap().0, 1);
    }
}
