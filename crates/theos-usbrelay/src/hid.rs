//! Minimal HID report-descriptor parser and keyboard report decoder.
//!
//! Only usage page 0x07 (keyboard/keypad) Input fields are understood. That is
//! enough to spot the pause chord (Super+Escape) in a keyboard's reports so the
//! relay can withhold it from the VM and send an all-released report instead.

use anyhow::{anyhow, Result};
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
    pressed_order(layout, report).into_iter().collect()
}

/// Like [`pressed`], in report order: bitmap keys first, then the array
/// slots as the device filled them (its slot order is kept when merging).
pub fn pressed_order(layout: &KbdLayout, report: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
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
                        if !out.contains(&(u as u8)) {
                            out.push(u as u8);
                        }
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
                        if !out.contains(&(u as u8)) {
                            out.push(u as u8);
                        }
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

/// Encode a keyboard report holding exactly `keys` (inverse of [`pressed`]),
/// array keys in ascending usage order. See [`encode_seq`].
pub fn encode(layout: &KbdLayout, keys: &BTreeSet<u8>) -> Result<Vec<u8>> {
    encode_seq(layout, &keys.iter().copied().collect::<Vec<_>>())
}

/// Encode a keyboard report holding exactly `keys`. Keys that a bitmap field
/// covers go there; the rest fill the first array field that can represent
/// them, in the order given (a real keyboard fills slots in press order, so a
/// merged report must not sort them). Duplicates are placed once. Errors when
/// an array overflows or a key has no field.
pub fn encode_seq(layout: &KbdLayout, keys: &[u8]) -> Result<Vec<u8>> {
    let mut body = vec![0u8; layout.len - layout.report_id.is_some() as usize];
    let mut rest: Vec<u8> = Vec::new();
    let mut seen = BTreeSet::new();
    for &k in keys.iter().filter(|k| seen.insert(**k)) {
        let mut placed = false;
        for f in &layout.fields {
            if let Field::Bitmap { bit, count, first } = *f {
                let u = k as usize;
                if u >= first as usize && u < first as usize + count {
                    put_bits(&mut body, bit + (u - first as usize), 1, 1);
                    placed = true;
                    break;
                }
            }
        }
        if !placed {
            rest.push(k);
        }
    }
    let mut arrays: Vec<(usize, usize, usize, i32, i32, u16, usize)> = layout
        .fields
        .iter()
        .filter_map(|f| match *f {
            Field::Array { bit, count, size, logical_min, logical_max, first } => Some((bit, count, size, logical_min, logical_max, first, 0)),
            _ => None,
        })
        .collect();
    'key: for k in rest {
        for a in arrays.iter_mut() {
            let v = k as i32 - a.5 as i32 + a.3;
            if k >= 4 && v >= a.3 && v <= a.4 && (v as i64) < (1i64 << a.2) {
                if a.6 >= a.1 {
                    return Err(anyhow!("too many keys for the report's key array ({} slots)", a.1));
                }
                put_bits(&mut body, a.0 + a.6 * a.2, a.2, v as u32);
                a.6 += 1;
                continue 'key;
            }
        }
        return Err(anyhow!("key {k:#04x} has no field in this report"));
    }
    let mut out = Vec::with_capacity(layout.len);
    if let Some(id) = layout.report_id {
        out.push(id);
    }
    out.extend(body);
    Ok(out)
}

fn put_bits(buf: &mut [u8], bit: usize, size: usize, v: u32) {
    for k in 0..size {
        if (v >> k) & 1 == 1 {
            let p = bit + k;
            if let Some(b) = buf.get_mut(p / 8) {
                *b |= 1 << (p % 8);
            }
        }
    }
}

/// One relative axis (or wheel) field of a mouse report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Axis {
    /// Bit offset within the report body (after the id byte).
    pub bit: usize,
    pub size: usize,
    pub min: i32,
    pub max: i32,
}

/// Where the buttons, motion and wheel of one mouse report live on the wire.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MouseLayout {
    pub report_id: Option<u8>,
    /// Total wire length in bytes, including the id byte.
    pub len: usize,
    /// Bit offset of button 1 and the number of one-bit button flags.
    pub buttons_bit: usize,
    pub buttons: usize,
    pub x: Axis,
    pub y: Axis,
    pub wheel: Option<Axis>,
}

struct MAcc {
    id: Option<u8>,
    bits: usize,
    buttons: Option<(usize, usize)>,
    x: Option<Axis>,
    y: Option<Axis>,
    wheel: Option<Axis>,
}

/// Parse mouse layouts: one per report id that has buttons-or-motion with
/// relative X and Y (generic desktop page, usages 0x30/0x31, wheel 0x38).
pub fn parse_mouse_layouts(desc: &[u8]) -> Vec<MouseLayout> {
    let mut g = Global::default();
    let mut stack: Vec<Global> = Vec::new();
    let mut l = Local::default();
    let mut accs: Vec<MAcc> = Vec::new();
    let mut any_id = false;
    let mut i = 0;
    while i < desc.len() {
        let b = desc[i];
        if b == 0xFE {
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
            (2, 0x0) => l.usages.push(raw),
            (2, 0x1) => l.umin = Some(raw),
            (2, 0x2) => l.umax = Some(raw),
            (0, 0x8) => {
                let pos = match accs.iter().position(|a| a.id == g.id) {
                    Some(p) => p,
                    None => {
                        accs.push(MAcc { id: g.id, bits: 0, buttons: None, x: None, y: None, wheel: None });
                        accs.len() - 1
                    }
                };
                let a = &mut accs[pos];
                let constant = raw & 1 != 0;
                let variable = raw & 2 != 0;
                let relative = raw & 4 != 0;
                if !constant && variable && g.page == 9 && g.size == 1 && a.buttons.is_none() {
                    a.buttons = Some((a.bits, g.count));
                } else if !constant && variable && relative && g.page == 1 && g.size >= 1 && g.size <= 32 {
                    for k in 0..g.count {
                        let usage = match (l.umin, l.umax) {
                            (Some(lo), Some(hi)) if lo + k as u32 <= hi => lo + k as u32,
                            _ => l.usages.get(k).or(l.usages.last()).copied().unwrap_or(0),
                        };
                        let ax = Axis { bit: a.bits + k * g.size, size: g.size, min: g.lmin, max: g.lmax };
                        match usage & 0xFFFF {
                            0x30 if a.x.is_none() => a.x = Some(ax),
                            0x31 if a.y.is_none() => a.y = Some(ax),
                            0x38 if a.wheel.is_none() => a.wheel = Some(ax),
                            _ => {}
                        }
                    }
                }
                a.bits += g.size * g.count;
                l = Local::default();
            }
            (0, _) => l = Local::default(),
            _ => {}
        }
    }
    accs.into_iter()
        .filter_map(|a| {
            let (x, y) = (a.x?, a.y?);
            let (buttons_bit, buttons) = a.buttons.unwrap_or((0, 0));
            Some(MouseLayout {
                report_id: a.id,
                len: a.bits.div_ceil(8) + any_id as usize,
                buttons_bit,
                buttons,
                x,
                y,
                wheel: a.wheel,
            })
        })
        .collect()
}

fn axis_put(body: &mut [u8], a: &Axis, v: i32) {
    let v = v.clamp(a.min, a.max);
    let mask = if a.size >= 32 { u32::MAX } else { (1u32 << a.size) - 1 };
    put_bits(body, a.bit, a.size, (v as u32) & mask);
}

impl MouseLayout {
    fn body_off(&self) -> usize {
        self.report_id.is_some() as usize
    }

    /// Largest motion per report on both axes (symmetric).
    pub fn step_limit(&self) -> i32 {
        [self.x.max, -self.x.min, self.y.max, -self.y.min].into_iter().min().unwrap_or(0).max(1)
    }

    /// Held buttons (button 1 is bit 0), first 8 only.
    pub fn buttons_of(&self, report: &[u8]) -> u8 {
        if self.report_id.is_some() && report.first() != self.report_id.as_ref() {
            return 0;
        }
        let body = report.get(self.body_off()..).unwrap_or(&[]);
        let mut v = 0u8;
        for k in 0..self.buttons.min(8) {
            if bits(body, self.buttons_bit + k, 1) == Some(1) {
                v |= 1 << k;
            }
        }
        v
    }

    /// `report` with the given buttons OR'ed in.
    pub fn or_buttons(&self, report: &[u8], buttons: u8) -> Vec<u8> {
        let mut r = report.to_vec();
        let off = self.body_off();
        for k in 0..self.buttons.min(8) {
            if buttons & (1 << k) != 0 {
                let p = self.buttons_bit + k;
                if let Some(b) = r.get_mut(off + p / 8) {
                    *b |= 1 << (p % 8);
                }
            }
        }
        r
    }
}

/// Split a move into per-report steps that each fit the logical range.
pub fn split_move(l: &MouseLayout, dx: i32, dy: i32) -> Vec<(i32, i32)> {
    let lim = l.step_limit() as i64;
    let m = (dx as i64).abs().max((dy as i64).abs());
    let n = ((m + lim - 1) / lim).max(1);
    (0..n)
        .map(|i| {
            let part = |d: i32| ((d as i64 * (i + 1)) / n - (d as i64 * i) / n) as i32;
            (part(dx), part(dy))
        })
        .collect()
}

/// A mouse report with `buttons`, motion and wheel, each clamped to its logical range.
pub fn encode_mouse(l: &MouseLayout, buttons: u8, dx: i32, dy: i32, wheel: i8) -> Vec<u8> {
    let mut body = vec![0u8; l.len - l.body_off()];
    for k in 0..l.buttons.min(8) {
        if buttons & (1 << k) != 0 {
            put_bits(&mut body, l.buttons_bit + k, 1, 1);
        }
    }
    axis_put(&mut body, &l.x, dx);
    axis_put(&mut body, &l.y, dy);
    if let Some(w) = &l.wheel {
        axis_put(&mut body, w, wheel as i32);
    }
    let mut out = Vec::with_capacity(l.len);
    if let Some(id) = l.report_id {
        out.push(id);
    }
    out.extend(body);
    out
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

    #[test]
    fn encode_inverts_pressed() {
        for d in [APEX_BOOT, APEX_NKRO, XM2_KBD] {
            let l = &parse_report_descriptor(d)[0];
            for keys in [set(&[]), set(&[0x04]), set(&[0xE1, 0x04]), set(&[0xE0, 0xE3, 0x29, 0x04, 0x05, 0x06]), set(&[0xE7, 0x1E, 0x28])] {
                let r = encode(l, &keys).unwrap();
                assert_eq!(r.len(), l.len);
                assert_eq!(pressed(l, &r), keys, "{keys:?}");
            }
        }
        // empty set equals release_all
        let l = &parse_report_descriptor(XM2_KBD)[0];
        assert_eq!(encode(l, &set(&[])).unwrap(), release_all(l));
    }

    #[test]
    fn encode_overflow_errors() {
        let l = &parse_report_descriptor(APEX_BOOT)[0];
        assert!(encode(l, &set(&[4, 5, 6, 7, 8, 9])).is_ok());
        assert!(encode(l, &set(&[4, 5, 6, 7, 8, 9, 10])).is_err());
        // modifiers do not use array slots
        assert!(encode(l, &set(&[0xE0, 0xE1, 4, 5, 6, 7, 8, 9])).is_ok());
    }

    #[test]
    fn xm2_mouse_layout() {
        let l = parse_mouse_layouts(XM2_MOUSE);
        assert_eq!(l.len(), 1);
        let m = &l[0];
        assert_eq!(m.report_id, Some(1));
        assert_eq!((m.buttons_bit, m.buttons), (0, 8));
        assert_eq!(m.x, Axis { bit: 8, size: 16, min: -32768, max: 32767 });
        assert_eq!(m.y, Axis { bit: 24, size: 16, min: -32768, max: 32767 });
        assert_eq!(m.wheel, Some(Axis { bit: 40, size: 8, min: -127, max: 127 }));
        assert_eq!(m.len, 8);
        assert_eq!(m.step_limit(), 32767);
        // keyboards and vendor interfaces are not mice
        assert!(parse_mouse_layouts(APEX_BOOT).is_empty());
        assert!(parse_mouse_layouts(XM2_KBD).is_empty());
        assert!(parse_mouse_layouts(&[]).is_empty());
    }

    #[test]
    fn encode_mouse_values_and_clamp() {
        let m = &parse_mouse_layouts(XM2_MOUSE)[0];
        let r = encode_mouse(m, 0b101, 300, -2, -1);
        assert_eq!(r, vec![1, 0b101, 0x2C, 0x01, 0xFE, 0xFF, 0xFF, 0]);
        let r = encode_mouse(m, 0, 100_000, -100_000, 127);
        assert_eq!(&r[2..6], &[0xFF, 0x7F, 0x00, 0x80]);
        assert_eq!(m.buttons_of(&encode_mouse(m, 0b1010, 0, 0, 0)), 0b1010);
        assert_eq!(encode_mouse(m, 0, 1, 2, 3).len(), m.len);
        let both = m.or_buttons(&encode_mouse(m, 0b01, 5, 0, 0), 0b10);
        assert_eq!(m.buttons_of(&both), 0b11);
    }

    #[test]
    fn array_slots_keep_the_given_order() {
        // Sorting the array slots by usage would be a fingerprint: keep order.
        let l = &parse_report_descriptor(APEX_BOOT)[0];
        let r = encode_seq(l, &[0x10, 0xE1, 0x05, 0x04]).unwrap();
        assert_eq!(r, vec![0x02, 0, 0x10, 0x05, 0x04, 0, 0, 0]);
        assert_eq!(pressed_order(l, &r), vec![0xE1, 0x10, 0x05, 0x04]);
        // Duplicates are placed once.
        assert_eq!(encode_seq(l, &[0x10, 0x10]).unwrap(), vec![0, 0, 0x10, 0, 0, 0, 0, 0]);
        // encode() (a set) is still ascending.
        assert_eq!(encode(l, &set(&[0x10, 0x05])).unwrap(), vec![0, 0, 0x05, 0x10, 0, 0, 0, 0]);
    }

    #[test]
    fn split_move_sums_and_fits() {
        let m = &parse_mouse_layouts(XM2_MOUSE)[0];
        let s = split_move(m, 70_000, -5);
        assert_eq!(s.len(), 3);
        assert_eq!(s.iter().map(|p| p.0).sum::<i32>(), 70_000);
        assert_eq!(s.iter().map(|p| p.1).sum::<i32>(), -5);
        assert!(s.iter().all(|p| p.0.abs() <= 32767 && p.1.abs() <= 32767));
        assert_eq!(split_move(m, 0, 0), vec![(0, 0)]);
    }
}
