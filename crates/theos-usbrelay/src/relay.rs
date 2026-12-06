//! Async byte relay between QEMU's usb-redir socket and usbredirserver.

use std::collections::{BTreeSet, HashMap};
use std::time::Duration;

use anyhow::{anyhow, Result};
use tokio::io::{split, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::Instant;

use crate::hid::{pressed, release_all, KbdLayout};
use crate::proto::{interrupt_packet, interrupt_payload, Framer, IdState, Side};

/// Minimum spacing between `human_input()` calls.
pub const HUMAN_DEBOUNCE: Duration = Duration::from_millis(500);

const ESC: u8 = 0x29;
const LGUI: u8 = 0xE3;
const RGUI: u8 = 0xE7;

/// Synchronous callbacks; implementations must not block.
pub trait Hooks: Send {
    fn pause(&mut self);
    fn human_input(&mut self);
}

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
    eps: HashMap<(u8, Option<u8>), EpState>,
    chord_active: bool,
    last_human: Option<Instant>,
    last_pause: Option<Instant>,
    hooks: H,
}

enum Action {
    Forward,
    Drop,
    Replace(Vec<u8>),
}

impl<H: Hooks> Filter<H> {
    fn human(&mut self) {
        let now = Instant::now();
        if self.last_human.map_or(true, |t| now.duration_since(t) >= HUMAN_DEBOUNCE) {
            self.last_human = Some(now);
            self.hooks.human_input();
        }
    }

    fn handle(&mut self, ep: u8, data: &[u8], id: u64, ids64: bool) -> Action {
        if !self.layouts.contains_key(&ep) {
            return Action::Forward;
        }
        self.human();
        let layouts = &self.layouts[&ep];
        let first = data.first().copied();
        let Some(layout) = layouts
            .iter()
            .find(|l| l.report_id.is_some() && l.report_id == first)
            .or_else(|| layouts.iter().find(|l| l.report_id.is_none()))
        else {
            return Action::Forward;
        };
        let now = pressed(layout, data);
        let st = self.eps.entry((ep, layout.report_id)).or_default();
        let prev = std::mem::replace(&mut st.prev, now.clone());

        if st.suppressing {
            if now.contains(&ESC) || now.contains(&LGUI) || now.contains(&RGUI) {
                return Action::Drop;
            }
            st.suppressing = false;
            if !self.eps.values().any(|s| s.suppressing) {
                self.chord_active = false;
            }
            return Action::Forward;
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
            return Action::Replace(rel);
        }
        Action::Forward
    }
}

pub async fn relay<A, B, H>(
    qemu: A,
    dev: B,
    layouts: HashMap<u8, Vec<KbdLayout>>,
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
    let mut filter = Filter { layouts, eps: HashMap::new(), chord_active: false, last_human: None, last_pause: None, hooks };

    let to_dev = async {
        let mut buf = vec![0u8; 16384];
        loop {
            let n = qr.read(&mut buf).await?;
            if n == 0 {
                dw.flush().await?;
                return Ok::<(), anyhow::Error>(());
            }
            for p in q_framer.push(&buf[..n]).map_err(|e| anyhow!(e))? {
                dw.write_all(&p.raw).await?;
            }
            dw.flush().await?;
        }
    };
    let to_qemu = async {
        let mut buf = vec![0u8; 16384];
        loop {
            let n = dr.read(&mut buf).await?;
            if n == 0 {
                qw.flush().await?;
                return Ok::<(), anyhow::Error>(());
            }
            for p in d_framer.push(&buf[..n]).map_err(|e| anyhow!(e))? {
                let act = match interrupt_payload(&p) {
                    Some((ep, data)) => filter.handle(ep, data, p.hdr.id, state.ids64()),
                    None => Action::Forward,
                };
                match act {
                    Action::Forward => qw.write_all(&p.raw).await?,
                    Action::Drop => {}
                    Action::Replace(b) => qw.write_all(&b).await?,
                }
            }
            qw.flush().await?;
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
}
