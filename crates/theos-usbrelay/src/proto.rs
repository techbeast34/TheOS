//! usbredir wire framing (constants verified against usbredirproto.h 0.15.0).
//! All integers are little-endian.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const HELLO: u32 = 0;
pub const DEVICE_CONNECT: u32 = 1;
pub const DEVICE_DISCONNECT: u32 = 2;
pub const INTERFACE_INFO: u32 = 4;
pub const EP_INFO: u32 = 5;
pub const CONTROL_PACKET: u32 = 100;
pub const INTERRUPT_PACKET: u32 = 103;

/// Bit index of `usb_redir_cap_64bits_ids` in the hello capabilities array.
const CAP_64BITS_IDS: u32 = 5;
/// Hello body: char version[64] then u32 capabilities[].
const HELLO_VERSION_LEN: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub ty: u32,
    /// Body length, excluding the header.
    pub len: u32,
    pub id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Packet {
    pub hdr: Header,
    /// Header + body, exactly as received.
    pub raw: Vec<u8>,
}

/// Which end of the relay a directional `Framer` reads from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Bytes sent by QEMU (the usb-redir client).
    Qemu,
    /// Bytes sent by usbredirserver (the device side).
    Dev,
}

/// 64-bit-id state shared by both directional framers. ids are 64-bit only
/// once BOTH sides' hellos advertised the capability.
#[derive(Debug, Default)]
pub struct IdState {
    qemu_cap: AtomicBool,
    dev_cap: AtomicBool,
}

impl IdState {
    pub fn new() -> Arc<IdState> {
        Arc::new(IdState::default())
    }

    pub fn ids64(&self) -> bool {
        self.qemu_cap.load(Ordering::SeqCst) && self.dev_cap.load(Ordering::SeqCst)
    }

    fn flag(&self, side: Side) -> &AtomicBool {
        match side {
            Side::Qemu => &self.qemu_cap,
            Side::Dev => &self.dev_cap,
        }
    }
}

/// Largest body we accept; anything bigger is treated as stream corruption.
pub const MAX_BODY: u32 = 1 << 20;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError(pub String);

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "usbredir framing error: {}", self.0)
    }
}

impl std::error::Error for FrameError {}

/// Frames one direction of the stream. Create one per direction, sharing one
/// `IdState`.
#[derive(Debug)]
pub struct Framer {
    state: Arc<IdState>,
    side: Side,
    broken: bool,
    buf: Vec<u8>,
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Framer {
    pub fn new(state: Arc<IdState>, side: Side) -> Framer {
        Framer { state, side, broken: false, buf: Vec::new() }
    }

    pub fn ids64(&self) -> bool {
        self.state.ids64()
    }

    /// Feed bytes; returns every packet completed by them. A HELLO updates the
    /// shared state as soon as it is framed, so the rest of the buffer is
    /// framed with the new header size. After an error the framer stays broken.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Vec<Packet>, FrameError> {
        if self.broken {
            return Err(FrameError("framer is broken by an earlier error".into()));
        }
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut pos = 0;
        loop {
            let ids64 = self.state.ids64();
            let hl = if ids64 { 16 } else { 12 };
            let rest = &self.buf[pos..];
            if rest.len() < hl {
                break;
            }
            let ty = u32le(&rest[0..4]);
            let len = u32le(&rest[4..8]);
            if len > MAX_BODY {
                self.broken = true;
                return Err(FrameError(format!("body length {len} exceeds {MAX_BODY}")));
            }
            let len = len as usize;
            if rest.len() < hl + len {
                break;
            }
            let id = if ids64 {
                u64::from_le_bytes(rest[8..16].try_into().unwrap())
            } else {
                u32le(&rest[8..12]) as u64
            };
            let pkt = Packet {
                hdr: Header { ty, len: len as u32, id },
                raw: rest[..hl + len].to_vec(),
            };
            pos += hl + len;
            if ty == HELLO && hello_has_64bit_ids(&pkt) {
                self.state.flag(self.side).store(true, Ordering::SeqCst);
            }
            out.push(pkt);
        }
        self.buf.drain(..pos);
        Ok(out)
    }
}

fn hello_has_64bit_ids(pkt: &Packet) -> bool {
    // Hellos always use the 32-bit-id header.
    let body = pkt.raw.get(12..).unwrap_or(&[]);
    let caps = body.get(HELLO_VERSION_LEN..).unwrap_or(&[]);
    caps.chunks_exact(4)
        .nth((CAP_64BITS_IDS / 32) as usize)
        .map(|c| u32le(c) & (1 << (CAP_64BITS_IDS % 32)) != 0)
        .unwrap_or(false)
}

/// Endpoint and data of an interrupt packet (header 4 bytes: ep u8, status u8,
/// length u16). Header size is inferred from `raw.len() - hdr.len`.
pub fn interrupt_payload(pkt: &Packet) -> Option<(u8, &[u8])> {
    if pkt.hdr.ty != INTERRUPT_PACKET {
        return None;
    }
    let hl = pkt.raw.len().checked_sub(pkt.hdr.len as usize)?;
    let body = pkt.raw.get(hl..)?;
    if body.len() < 4 {
        return None;
    }
    let n = u16::from_le_bytes([body[2], body[3]]) as usize;
    let data = body.get(4..4 + n)?;
    Some((body[0], data))
}

pub fn interrupt_packet(id: u64, ep: u8, data: &[u8], ids64: bool) -> Vec<u8> {
    debug_assert!(data.len() <= u16::MAX as usize);
    let mut v = Vec::with_capacity(16 + 4 + data.len());
    v.extend_from_slice(&INTERRUPT_PACKET.to_le_bytes());
    v.extend_from_slice(&((4 + data.len()) as u32).to_le_bytes());
    if ids64 {
        v.extend_from_slice(&id.to_le_bytes());
    } else {
        v.extend_from_slice(&(id as u32).to_le_bytes());
    }
    v.push(ep);
    v.push(0); // status: usb_redir_success
    v.extend_from_slice(&(data.len() as u16).to_le_bytes());
    v.extend_from_slice(data);
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hello(cap64: bool) -> Vec<u8> {
        let mut body = vec![0u8; 64];
        body[..4].copy_from_slice(b"test");
        let caps: u32 = if cap64 { 1 << CAP_64BITS_IDS } else { 0 };
        body.extend_from_slice(&caps.to_le_bytes());
        let mut v = Vec::new();
        v.extend_from_slice(&HELLO.to_le_bytes());
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(&0u32.to_le_bytes());
        v.extend(body);
        v
    }

    fn pair() -> (Framer, Framer) {
        let st = IdState::new();
        (Framer::new(st.clone(), Side::Qemu), Framer::new(st, Side::Dev))
    }

    fn frame_with_ids64(ty: u32, id: u64, body: &[u8]) -> Vec<u8> {
        let mut v = ty.to_le_bytes().to_vec();
        v.extend_from_slice(&(body.len() as u32).to_le_bytes());
        v.extend_from_slice(&id.to_le_bytes());
        v.extend_from_slice(body);
        v
    }

    #[test]
    fn split_across_pushes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&INTERRUPT_PACKET.to_le_bytes());
        raw.extend_from_slice(&4u32.to_le_bytes());
        raw.extend_from_slice(&9u32.to_le_bytes());
        raw.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(raw.len(), 16);
        let (mut f, _) = pair();
        assert!(f.push(&raw[..5]).unwrap().is_empty());
        let pkts = f.push(&raw[5..]).unwrap();
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].raw, raw);
        assert_eq!(pkts[0].hdr, Header { ty: INTERRUPT_PACKET, len: 4, id: 9 });
    }

    #[test]
    fn two_directional_framers_share_id_width() {
        let (mut q, mut d) = pair();
        q.push(&hello(true)).unwrap();
        assert!(!q.ids64() && !d.ids64(), "one hello is not enough");
        d.push(&hello(true)).unwrap();
        assert!(q.ids64() && d.ids64());
        let pkt = interrupt_packet(1 << 40, 0x81, &[1], true);
        assert_eq!(pkt.len(), 16 + 4 + 1);
        for f in [&mut q, &mut d] {
            let got = f.push(&pkt).unwrap();
            assert_eq!(got.len(), 1);
            assert_eq!(got[0].hdr.id, 1 << 40);
            assert_eq!(got[0].raw, pkt);
        }
    }

    #[test]
    fn hello_and_64bit_packet_in_one_push() {
        let (mut q, mut d) = pair();
        q.push(&hello(true)).unwrap();
        let mut buf = hello(true);
        let pkt = interrupt_packet(1 << 33, 0x81, &[5, 6], true);
        buf.extend_from_slice(&pkt);
        let got = d.push(&buf).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].hdr.ty, HELLO);
        assert_eq!(got[1].hdr.id, 1 << 33);
        assert_eq!(got[1].raw, pkt);
    }

    #[test]
    fn repeated_hello_from_one_side_does_not_flip() {
        let (mut q, d) = pair();
        q.push(&hello(true)).unwrap();
        q.push(&hello(true)).unwrap();
        assert!(!q.ids64() && !d.ids64());
    }

    #[test]
    fn one_sided_cap_stays_32bit() {
        let (mut q, mut d) = pair();
        q.push(&hello(true)).unwrap();
        d.push(&hello(false)).unwrap();
        assert!(!q.ids64());
    }

    #[test]
    fn oversized_length_breaks_framer() {
        let (mut q, _) = pair();
        let bad = frame_with_ids64(INTERRUPT_PACKET, 0, &[]);
        let mut bad32 = bad[..12].to_vec();
        bad32[4..8].copy_from_slice(&(MAX_BODY + 1).to_le_bytes());
        assert!(q.push(&bad32).is_err());
        assert!(q.push(&[]).is_err(), "stays broken");
    }

    #[test]
    fn interrupt_roundtrip() {
        let data = [8, 0, 0x29, 0, 0, 0, 0, 0];
        for ids64 in [false, true] {
            let (mut q, mut d) = pair();
            if ids64 {
                q.push(&hello(true)).unwrap();
                d.push(&hello(true)).unwrap();
            }
            let p = q.push(&interrupt_packet(7, 0x81, &data, ids64)).unwrap();
            assert_eq!(p.len(), 1);
            assert_eq!(p[0].hdr.id, 7);
            assert_eq!(interrupt_payload(&p[0]), Some((0x81, &data[..])));
        }
    }
}
