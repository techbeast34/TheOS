//! usbredir wire framing (constants verified against usbredirproto.h 0.15.0).
//! All integers are little-endian.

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

#[derive(Debug, Default)]
pub struct Framer {
    ids64: bool,
    hellos_with_cap: u8,
    buf: Vec<u8>,
}

fn u32le(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

impl Framer {
    pub fn new() -> Framer {
        Framer::default()
    }

    pub fn ids64(&self) -> bool {
        self.ids64
    }

    fn hdr_len(&self) -> usize {
        if self.ids64 { 16 } else { 12 }
    }

    /// Feed bytes; returns every packet completed by them.
    pub fn push(&mut self, bytes: &[u8]) -> Vec<Packet> {
        self.buf.extend_from_slice(bytes);
        let mut out = Vec::new();
        let mut pos = 0;
        loop {
            let hl = self.hdr_len();
            let rest = &self.buf[pos..];
            if rest.len() < hl {
                break;
            }
            let len = u32le(&rest[4..8]) as usize;
            if rest.len() < hl + len {
                break;
            }
            let id = if self.ids64 {
                u64::from_le_bytes(rest[8..16].try_into().unwrap())
            } else {
                u32le(&rest[8..12]) as u64
            };
            let hdr = Header { ty: u32le(&rest[0..4]), len: len as u32, id };
            let pkt = Packet { hdr, raw: rest[..hl + len].to_vec() };
            pos += hl + len;
            // A hello must be noted by the caller before the next packet is
            // framed, but bytes already buffered use the current header size,
            // which is correct: hellos are the first packet in each direction.
            out.push(pkt);
        }
        self.buf.drain(..pos);
        out
    }

    /// Call with the hello from each side (both through this framer). Once
    /// two hellos advertising 64-bit ids have been noted, headers are 16 bytes.
    pub fn note_hello(&mut self, pkt: &Packet) {
        if pkt.hdr.ty != HELLO {
            return;
        }
        let hl = 12; // hellos always use the 32-bit-id header
        let body = pkt.raw.get(hl..).unwrap_or(&[]);
        let caps = body.get(HELLO_VERSION_LEN..).unwrap_or(&[]);
        let word = (CAP_64BITS_IDS / 32) as usize;
        let has = caps
            .chunks_exact(4)
            .nth(word)
            .map(|c| u32le(c) & (1 << (CAP_64BITS_IDS % 32)) != 0)
            .unwrap_or(false);
        if has {
            self.hellos_with_cap = self.hellos_with_cap.saturating_add(1);
            if self.hellos_with_cap >= 2 {
                self.ids64 = true;
            }
        }
    }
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

    #[test]
    fn split_across_pushes() {
        let mut raw = Vec::new();
        raw.extend_from_slice(&INTERRUPT_PACKET.to_le_bytes());
        raw.extend_from_slice(&4u32.to_le_bytes());
        raw.extend_from_slice(&9u32.to_le_bytes());
        raw.extend_from_slice(&[1, 2, 3, 4]);
        assert_eq!(raw.len(), 16);
        let mut f = Framer::new();
        assert!(f.push(&raw[..5]).is_empty());
        let pkts = f.push(&raw[5..]);
        assert_eq!(pkts.len(), 1);
        assert_eq!(pkts[0].raw, raw);
        assert_eq!(pkts[0].hdr, Header { ty: INTERRUPT_PACKET, len: 4, id: 9 });
    }

    #[test]
    fn ids_switch_to_64bit_after_both_hellos() {
        let mut f = Framer::new();
        let p = f.push(&hello(true));
        f.note_hello(&p[0]);
        assert!(!f.ids64(), "one hello is not enough");
        let p = f.push(&hello(true));
        f.note_hello(&p[0]);
        assert!(f.ids64());
        let pkt = interrupt_packet(1 << 40, 0x81, &[1], true);
        assert_eq!(pkt.len(), 16 + 4 + 1);
        let got = f.push(&pkt);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].hdr.id, 1 << 40);
        assert_eq!(got[0].raw, pkt);
    }

    #[test]
    fn one_sided_cap_stays_32bit() {
        let mut f = Framer::new();
        let a = f.push(&hello(true));
        f.note_hello(&a[0]);
        let b = f.push(&hello(false));
        f.note_hello(&b[0]);
        assert!(!f.ids64());
    }

    #[test]
    fn interrupt_roundtrip() {
        let data = [8, 0, 0x29, 0, 0, 0, 0, 0];
        for ids64 in [false, true] {
            let mut f = Framer::new();
            f.ids64 = ids64;
            let p = f.push(&interrupt_packet(7, 0x81, &data, ids64));
            assert_eq!(p.len(), 1);
            assert_eq!(p[0].hdr.id, 7);
            assert_eq!(interrupt_payload(&p[0]), Some((0x81, &data[..])));
        }
    }
}
