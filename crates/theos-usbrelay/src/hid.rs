//! Minimal HID report-descriptor parser and keyboard report decoder.
//!
//! Only usage page 0x07 (keyboard/keypad) Input fields are understood. That is
//! enough to spot the pause chord (Super+Escape) in a keyboard's reports so the
//! relay can withhold it from the VM and send an all-released report instead.

use std::collections::BTreeSet;

/// Lowest and highest modifier usage ids (LCtrl..RGUI).
pub const MOD_FIRST: u8 = 0xE0;
pub const MOD_LAST: u8 = 0xE7;

/// LGUI or RGUI together with Escape.
pub const PAUSE: [&[u8]; 2] = [&[0xE3, 0x29], &[0xE7, 0x29]];

/// One keyboard-usage Input field inside a report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Field {
    /// `count` one-bit flags starting at `bit`; flag i means usage `first + i`.
    Bitmap { bit: usize, count: usize, first: u16 },
    /// `count` slots of `size` bits each starting at `bit`; each slot holds a
    /// value `v` meaning usage `first + (v - logical_min)`, and 0 / out of
    /// range means "no key".
    Array { bit: usize, count: usize, size: usize, logical_min: i32, logical_max: i32, first: u16 },
}

/// Where the keys of one keyboard report live on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KbdLayout {
    /// Report id; when `Some`, every report starts with this byte.
    pub report_id: Option<u8>,
    /// Total wire length in bytes, including the id byte.
    pub len: usize,
    pub fields: Vec<Field>,
}

/// A set of usage ids held down together.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chord(pub BTreeSet<u8>);

impl Chord {
    pub fn new(keys: &[u8]) -> Chord {
        Chord(keys.iter().copied().collect())
    }
    /// True when exactly Super (either side) + Escape are down, nothing else.
    pub fn is_pause(&self) -> bool {
        PAUSE.iter().any(|p| self.0.iter().copied().eq(sorted(p)))
    }
}

fn sorted(p: &[u8]) -> Vec<u8> {
    let mut v = p.to_vec();
    v.sort();
    v
}

#[derive(Default, Clone)]
struct Global {
    page: u32,
    size: usize,
    count: usize,
    lmin: i32,
    lmax: i32,
    id: Option<u8>,
}

#[derive(Default)]
struct Local {
    umin: Option<u32>,
    umax: Option<u32>,
    usages: Vec<u32>,
}

struct Acc {
    id: Option<u8>,
    bits: usize,
    fields: Vec<Field>,
}

fn signed(v: u32, n: usize) -> i32 {
    match n {
        1 => v as u8 as i8 as i32,
        2 => v as u16 as i16 as i32,
        _ => v as i32,
    }
}

/// Parse a report descriptor; one layout per report id that has keyboard fields.
pub fn parse_report_descriptor(desc: &[u8]) -> Vec<KbdLayout> {
    let mut g = Global::default();
    let mut stack: Vec<Global> = Vec::new();
    let mut l = Local::default();
    let mut accs: Vec<Acc> = Vec::new();
    let mut any_id = false;
    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xFE {
            // long item: 0xFE, length, tag, data
            i += 3 + desc.get(i + 1).copied().unwrap_or(0) as usize;
            continue;
        }
        let n = match b & 3 {
            3 => 4,
            x => x as usize,
        };
        if i + 1 + n > desc.len() {
            break;
        }
        let mut raw = 0u32;
        for (k, d) in desc[i + 1..i + 1 + n].iter().enumerate() {
            raw |= (*d as u32) << (8 * k);
        }
        let (kind, tag) = ((b >> 2) & 3, b >> 4);
        i += 1 + n;
        match (kind, tag) {
            // Global
            (1, 0x0) => g.page = raw,
            (1, 0x1) => g.lmin = signed(raw, n),
            (1, 0x2) => g.lmax = if g.lmin < 0 { signed(raw, n) } else { raw as i32 },
            (1, 0x7) => g.size = raw as usize,
            (1, 0x8) => {
                g.id = Some(raw as u8);
                any_id = true;
            }
            (1, 0x9) => g.count = raw as usize,
            (1, 0xA) => stack.push(g.clone()),
            (1, 0xB) => {
                if let Some(s) = stack.pop() {
                    g = s;
                }
            }
            // Local
            (2, 0x0) => l.usages.push(raw),
            (2, 0x1) => l.umin = Some(raw),
            (2, 0x2) => l.umax = Some(raw),
            // Main: Input
            (0, 0x8) => {
                let pos = match accs.iter().position(|a| a.id == g.id) {
                    Some(p) => p,
                    None => {
                        accs.push(Acc { id: g.id, bits: 0, fields: vec![] });
                        accs.len() - 1
                    }
                };
                let a = &mut accs[pos];
                let total = g.size * g.count;
                let constant = raw & 1 != 0;
                let variable = raw & 2 != 0;
                if !constant && g.page == 7 {
                    let first = l.umin.or(l.usages.first().copied()).unwrap_or(0);
                    if first <= 0xFF {
                        if variable && g.size == 1 {
                            a.fields.push(Field::Bitmap { bit: a.bits, count: g.count, first: first as u16 });
                        } else if !variable && g.size >= 1 && g.size <= 16 {
                            a.fields.push(Field::Array {
                                bit: a.bits,
                                count: g.count,
                                size: g.size,
                                logical_min: g.lmin,
                                logical_max: g.lmax,
                                first: first as u16,
                            });
                        }
                    }
                }
                a.bits += total;
                l = Local::default();
            }
            (0, _) => l = Local::default(), // Output / Feature / collections clear locals
            _ => {}
        }
    }
    accs.into_iter()
        .filter(|a| !a.fields.is_empty())
        .map(|a| KbdLayout {
            report_id: a.id,
            len: a.bits.div_ceil(8) + any_id as usize,
            fields: a.fields,
        })
        .collect()
}

fn bits(report: &[u8], bit: usize, size: usize) -> Option<u32> {
    let mut v = 0u32;
    for k in 0..size {
        let p = bit + k;
        let byte = *report.get(p / 8)?;
        v |= (((byte >> (p % 8)) & 1) as u32) << k;
    }
    Some(v)
}

/// Usage ids held down in `report` (wire bytes, including any id byte).
/// Returns an empty set if the id does not match or the report is too short.
pub fn pressed(layout: &KbdLayout, report: &[u8]) -> BTreeSet<u8> {
    let mut out = BTreeSet::new();
    let body = match layout.report_id {
        Some(id) => {
            if report.first() != Some(&id) {
                return out;
            }
            &report[1..]
        }
        None => report,
    };
    for f in &layout.fields {
        match *f {
            Field::Bitmap { bit, count, first } => {
                for k in 0..count {
                    let u = first as usize + k;
                    if u != 0 && u <= 0xFF && bits(body, bit + k, 1) == Some(1) {
                        out.insert(u as u8);
                    }
                }
            }
            Field::Array { bit, count, size, logical_min, logical_max, first } => {
                for k in 0..count {
                    let Some(v) = bits(body, bit + k * size, size) else { break };
                    let v = v as i32;
                    if v < logical_min || v > logical_max {
                        continue;
                    }
                    let u = first as i32 + (v - logical_min);
                    // 0 = none, 1..=3 = rollover/error codes
                    if (4..=0xFF).contains(&u) {
                        out.insert(u as u8);
                    }
                }
            }
        }
    }
    out
}

/// An all-keys-released report: id prefix (if any), zeros elsewhere.
pub fn release_all(layout: &KbdLayout) -> Vec<u8> {
    let mut r = vec![0u8; layout.len];
    if let Some(id) = layout.report_id {
        r[0] = id;
    }
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    const APEX_BOOT: &[u8] = include_bytes!("../tests/fixtures/apex-pro-0006.bin");
    const APEX_NKRO: &[u8] = include_bytes!("../tests/fixtures/apex-pro-0008.bin");
    const APEX_VENDOR: &[u8] = include_bytes!("../tests/fixtures/apex-pro-0007.bin");
    const APEX_CONSUMER: &[u8] = include_bytes!("../tests/fixtures/apex-pro-0009.bin");
    const XM2_MOUSE: &[u8] = include_bytes!("../tests/fixtures/xm2-0002.bin");
    const XM2_KBD: &[u8] = include_bytes!("../tests/fixtures/xm2-0003.bin");

    fn set(k: &[u8]) -> BTreeSet<u8> {
        k.iter().copied().collect()
    }

    #[test]
    fn boot_kbd_super_escape() {
        let l = parse_report_descriptor(APEX_BOOT);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].report_id, None);
        assert_eq!(l[0].len, 8);
        let p = pressed(&l[0], &[0x08, 0, 0x29, 0, 0, 0, 0, 0]);
        assert_eq!(p, set(&[0xE3, 0x29]));
        assert!(Chord(p).is_pause());
    }

    #[test]
    fn nkro_super_escape() {
        let l = parse_report_descriptor(APEX_NKRO);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].len, 32);
        let mut r = vec![0u8; 32];
        r[0x29 / 8] |= 1 << (0x29 % 8);
        r[0xE3 / 8] |= 1 << (0xE3 % 8);
        let p = pressed(&l[0], &r);
        assert_eq!(p, set(&[0xE3, 0x29]));
        assert!(Chord(p).is_pause());
    }

    #[test]
    fn right_super_escape_is_pause() {
        let l = parse_report_descriptor(APEX_BOOT);
        let p = pressed(&l[0], &[0x80, 0, 0x29, 0, 0, 0, 0, 0]);
        assert!(Chord(p).is_pause());
    }

    #[test]
    fn super_e_is_not_pause() {
        assert!(!Chord::new(&[0xE3, 0x08]).is_pause());
        assert!(!Chord::new(&[0xE3, 0x29, 0x04]).is_pause());
        assert!(!Chord::new(&[0x29]).is_pause());
        assert!(Chord::new(&[0x29, 0xE3]).is_pause());
    }

    #[test]
    fn non_keyboard_interface_yields_none() {
        assert!(parse_report_descriptor(XM2_MOUSE).is_empty());
        assert!(parse_report_descriptor(APEX_VENDOR).is_empty());
        assert!(parse_report_descriptor(APEX_CONSUMER).is_empty());
        assert!(parse_report_descriptor(&[]).is_empty());
    }

    #[test]
    fn report_id_keyboard() {
        let l = parse_report_descriptor(XM2_KBD);
        assert_eq!(l.len(), 1);
        assert_eq!(l[0].report_id, Some(2));
        assert_eq!(l[0].len, 8); // id + mods + reserved + 5 keys
        let r = [2, 0x08, 0, 0x29, 0, 0, 0, 0];
        assert_eq!(pressed(&l[0], &r), set(&[0xE3, 0x29]));
        // wrong id: nothing
        assert!(pressed(&l[0], &[3, 0x08, 0, 0x29, 0, 0, 0, 0]).is_empty());
        assert!(pressed(&l[0], &[]).is_empty());
    }

    #[test]
    fn release_all_shapes() {
        let b = parse_report_descriptor(APEX_BOOT);
        assert_eq!(release_all(&b[0]), vec![0u8; 8]);
        let n = parse_report_descriptor(APEX_NKRO);
        assert_eq!(release_all(&n[0]), vec![0u8; 32]);
        let k = parse_report_descriptor(XM2_KBD);
        assert_eq!(release_all(&k[0]), vec![2, 0, 0, 0, 0, 0, 0, 0]);
        assert!(pressed(&k[0], &release_all(&k[0])).is_empty());
    }

    #[test]
    fn short_report_does_not_panic() {
        let l = parse_report_descriptor(APEX_NKRO);
        assert!(pressed(&l[0], &[0xFF; 3]).len() <= 24);
    }
}
