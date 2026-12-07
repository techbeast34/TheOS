//! Desk Companion's platform-neutral decisions, kept apart from the Win32
//! code so they are tested on Linux (`cargo test --lib`).

use base64::{engine::general_purpose::STANDARD, Engine};
use proto::{EyesReq, EyesResp};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

// ── Certificate pin ─────────────────────────────────────────────────────────

/// Lowercase hex without separators.
pub fn normalize(fp: &str) -> String {
    fp.chars().filter(|c| c.is_ascii_hexdigit()).map(|c| c.to_ascii_lowercase()).collect()
}

/// SHA-256 of a certificate's DER, lowercase hex: what the config pins.
pub fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der).iter().map(|b| format!("{b:02x}")).collect()
}

/// The DER inside the first PEM block.
pub fn pem_to_der(pem: &str) -> Option<Vec<u8>> {
    let body: String = pem
        .lines()
        .skip_while(|l| !l.starts_with("-----BEGIN"))
        .skip(1)
        .take_while(|l| !l.starts_with("-----END"))
        .collect();
    STANDARD.decode(body.trim()).ok()
}

// ── Screenshots ─────────────────────────────────────────────────────────────

/// Box filter on packed RGB: each output pixel is the mean of the source
/// pixels it covers. At least 1×1.
pub fn downscale(w: usize, h: usize, rgb: Vec<u8>, scale: f32) -> (usize, usize, Vec<u8>) {
    let (nw, nh) = (((w as f32 * scale).round() as usize).max(1), ((h as f32 * scale).round() as usize).max(1));
    if (nw, nh) == (w, h) {
        return (w, h, rgb);
    }
    let mut out = vec![0u8; nw * nh * 3];
    for oy in 0..nh {
        let (y0, y1) = (oy * h / nh, ((oy + 1) * h / nh).max(oy * h / nh + 1));
        for ox in 0..nw {
            let (x0, x1) = (ox * w / nw, ((ox + 1) * w / nw).max(ox * w / nw + 1));
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * w + x) * 3;
                    for c in 0..3 {
                        sum[c] += rgb[p + c] as u32;
                    }
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            for c in 0..3 {
                out[(oy * nw + ox) * 3 + c] = (sum[c] / n) as u8;
            }
        }
    }
    (nw, nh, out)
}

/// The host (axum) refuses websocket frames over 16 MiB, and a PNG travels
/// as base64 inside one JSON frame.
pub const MAX_FRAME: usize = 16 << 20;
/// Largest PNG sent: its base64 plus the envelope stays well under `MAX_FRAME`.
pub const MAX_PNG_BYTES: usize = (MAX_FRAME - (64 << 10)) / 4 * 3;
/// The smallest scale a shot is shrunk to before giving up.
pub const MIN_SCALE: f32 = 0.05;

pub fn b64_len(n: usize) -> usize {
    n.div_ceil(3).saturating_mul(4)
}

pub fn png_fits(png_len: usize) -> bool {
    png_len <= MAX_PNG_BYTES
}

/// The next scale to try when a PNG of `png_len` bytes at `scale` is too
/// big: PNG size goes roughly with the pixel count, so shrink each side by
/// the square root of the excess, with 10% margin.
pub fn smaller_scale(scale: f32, png_len: usize) -> f32 {
    let ratio = (MAX_PNG_BYTES as f64 / png_len.max(1) as f64).sqrt() * 0.9;
    ((scale as f64 * ratio.min(0.9)) as f32).max(MIN_SCALE)
}

// ── Foreground app ──────────────────────────────────────────────────────────

/// `C:\…\Game.exe` -> `Game.exe` (what the host's online-games list holds).
pub fn exe_name(path: &str) -> Option<String> {
    path.rsplit(['\\', '/']).next().filter(|s| !s.is_empty()).map(String::from)
}

// ── UI Automation tree ──────────────────────────────────────────────────────

/// `UiTree` never walks deeper than this, whatever the host asks.
pub const MAX_DEPTH: u32 = 64;

pub fn clamp_depth(d: u32) -> u32 {
    d.min(MAX_DEPTH)
}

/// UIA control type ids (50000..=50040) as short, language-independent names.
pub fn role_name(id: i32) -> &'static str {
    const NAMES: [&str; 41] = [
        "button", "calendar", "checkbox", "combobox", "edit", "hyperlink", "image", "listitem", "list", "menu",
        "menubar", "menuitem", "progressbar", "radiobutton", "scrollbar", "slider", "spinner", "statusbar", "tab", "tabitem",
        "text", "toolbar", "tooltip", "tree", "treeitem", "custom", "group", "thumb", "datagrid", "dataitem",
        "document", "splitbutton", "window", "pane", "header", "headeritem", "table", "titlebar", "separator", "semanticzoom",
        "appbar",
    ];
    usize::try_from(id - 50000).ok().and_then(|i| NAMES.get(i).copied()).unwrap_or("unknown")
}

/// `"0/3/1"` → `[0, 3, 1]`; `""` is the root.
pub fn parse_path(path: &str) -> Result<Vec<usize>, String> {
    if path.is_empty() {
        return Ok(vec![]);
    }
    path.split('/').map(|p| p.parse().map_err(|_| format!("bad path segment {p:?} in {path:?}"))).collect()
}

struct Walk<C, D, E> {
    children: C,
    describe: D,
    expired: E,
    budget: usize,
    truncated: bool,
}

/// Build `{…describe(n), path, children}` from `root`, at most `max_depth`
/// levels down and `max_nodes` nodes in all, stopping when `expired()` says so.
/// The root gets `"truncated": true` only if a node that exists was left out
/// (the depth limit is what was asked for, so it doesn't count).
pub fn walk<N, I>(root: &N, children: impl FnMut(&N) -> I, describe: impl FnMut(&N) -> Value, max_depth: u32, max_nodes: usize, expired: impl FnMut() -> bool) -> Value
where
    I: Iterator<Item = N>,
{
    let mut w = Walk { children, describe, expired, budget: max_nodes.saturating_sub(1), truncated: false };
    let mut tree = walk_node(root, String::new(), max_depth, &mut w);
    if w.truncated {
        tree["truncated"] = json!(true);
    }
    tree
}

fn walk_node<N, I, C, D, E>(n: &N, path: String, depth: u32, w: &mut Walk<C, D, E>) -> Value
where
    I: Iterator<Item = N>,
    C: FnMut(&N) -> I,
    D: FnMut(&N) -> Value,
    E: FnMut() -> bool,
{
    let mut v = (w.describe)(n);
    let mut kids = Vec::new();
    if depth > 0 && !w.truncated {
        for (i, c) in (w.children)(n).enumerate() {
            if w.budget == 0 || (w.expired)() {
                w.truncated = true;
                break;
            }
            w.budget -= 1;
            let p = if path.is_empty() { i.to_string() } else { format!("{path}/{i}") };
            kids.push(walk_node(&c, p, depth - 1, w));
            if w.truncated {
                break;
            }
        }
    }
    v["path"] = json!(path);
    v["children"] = json!(kids);
    v
}

// ── Requests ────────────────────────────────────────────────────────────────

/// How long one request may take before the reply is `Err("timed out")`.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The overall deadline for a UIA tree walk (it then returns a truncated tree).
pub const WALK_DEADLINE: Duration = Duration::from_secs(10);

/// The answer to give without running the request, if any: `busy` while
/// another request runs, and (R18, honesty over availability) no screen or
/// tree capture while the tray's capture indicator can't be shown.
pub fn precheck(req: &EyesReq, busy: bool, indicator_shown: bool) -> Option<EyesResp> {
    if busy {
        return Some(EyesResp::Err("busy".into()));
    }
    match req {
        EyesReq::Shot { .. } | EyesReq::UiTree { .. } if !indicator_shown => Some(EyesResp::Err("capture indicator unavailable".into())),
        _ => None,
    }
}

/// The UI thread's answer to "a capture is starting" (`None`: no answer).
/// The capture runs only if the icon is confirmed red; otherwise the request
/// is refused, so no capture ever runs without the indicator (R18).
pub fn capture_ack(red_shown: Option<bool>) -> Option<EyesResp> {
    match red_shown {
        Some(true) => None,
        _ => Some(EyesResp::Err("capture indicator unavailable".into())),
    }
}

// ── Tray ────────────────────────────────────────────────────────────────────

/// While the tray icon can't be shown, try adding it again this often.
pub const ICON_RETRY: Duration = Duration::from_secs(5);

/// When the UI loop must wake on its own: when the red may end, and, while
/// the icon is missing, for the next add attempt. `None`: wait for an event.
pub fn next_wake(now: std::time::Instant, red_until: Option<std::time::Instant>, icon_shown: bool) -> Option<std::time::Instant> {
    let red = red_until.map(|t| t.max(now + Duration::from_millis(50)));
    let retry = (!icon_shown).then(|| now + ICON_RETRY);
    match (red, retry) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NotifyOp {
    Add,
    Modify,
}

/// Show the tray icon through `call` (Shell_NotifyIcon; true on success).
/// Modify when added; if that fails (Explorer restarted and forgot the icon),
/// Add again. Returns whether the icon is now shown.
pub fn show_icon(added: &mut bool, mut call: impl FnMut(NotifyOp) -> bool) -> bool {
    if *added && call(NotifyOp::Modify) {
        return true;
    }
    *added = call(NotifyOp::Add);
    *added
}

// ── Link ────────────────────────────────────────────────────────────────────

/// A websocket ping this often; no pong within `PONG_DEADLINE` drops the link.
pub const PING_EVERY: Duration = Duration::from_secs(20);
pub const PONG_DEADLINE: Duration = Duration::from_secs(40);

pub fn pong_overdue(since_pong: Duration) -> bool {
    since_pong > PONG_DEADLINE
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Page {
    Cockpit,
    Idle,
}

/// What the window should show when the `/eyes` link goes from `was` to `now`
/// connected: only transitions change the page (failed retries every 5 s don't).
pub fn page_for(was: bool, now: bool) -> Option<Page> {
    match (was, now) {
        (false, true) => Some(Page::Cockpit),
        (true, false) => Some(Page::Idle),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proto::{EyesReq, EyesResp};
    use std::time::Duration;

    #[test]
    fn normalize_strips_separators_and_case() {
        assert_eq!(normalize("AB:cd:0F"), "abcd0f");
        assert_eq!(normalize(" ab cd\n"), "abcd");
    }

    #[test]
    fn pem_to_der_reads_the_first_block() {
        let pem = "junk\n-----BEGIN CERTIFICATE-----\nAAEC\nAwQ=\n-----END CERTIFICATE-----\n-----BEGIN CERTIFICATE-----\n/w==\n-----END CERTIFICATE-----\n";
        assert_eq!(pem_to_der(pem), Some(vec![0, 1, 2, 3, 4]));
        assert_eq!(pem_to_der("-----BEGIN X-----\n!!\n-----END X-----"), None);
        assert_eq!(fingerprint(&[]), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
    }

    #[test]
    fn downscale_box_filters() {
        // 2x2 -> 1x1: the mean of the four pixels.
        let rgb = vec![0, 0, 0, 100, 100, 100, 200, 200, 200, 100, 100, 100];
        assert_eq!(downscale(2, 2, rgb.clone(), 0.5), (1, 1, vec![100, 100, 100]));
        // scale 1 is the identity; a tiny scale still leaves one pixel.
        assert_eq!(downscale(2, 2, rgb.clone(), 1.0), (2, 2, rgb.clone()));
        assert_eq!(downscale(2, 2, rgb, 0.01).0, 1);
        // 3x1 -> 2x1 covers every source column.
        assert_eq!(downscale(3, 1, vec![0, 0, 0, 30, 30, 30, 90, 90, 90], 0.67), (2, 1, vec![0, 0, 0, 60, 60, 60]));
    }

    #[test]
    fn shots_fit_the_host_websocket_frame() {
        // base64 of the PNG plus the JSON envelope must stay under 16 MiB.
        assert!(png_fits(1 << 20));
        assert!(png_fits(MAX_PNG_BYTES));
        assert!(!png_fits(MAX_PNG_BYTES + 1));
        assert!(b64_len(MAX_PNG_BYTES) + 4096 <= MAX_FRAME);
        // Too big: a smaller scale, roughly by the pixel ratio, with margin.
        let s = smaller_scale(1.0, 4 * MAX_PNG_BYTES);
        assert!(s < 0.5 && s > 0.3, "{s}");
        assert!(smaller_scale(0.01, usize::MAX) >= MIN_SCALE);
        assert!(smaller_scale(0.5, 2 * MAX_PNG_BYTES) < 0.5);
    }

    #[test]
    fn exe_name_is_the_last_path_component() {
        assert_eq!(exe_name(r"C:\Program Files\Epic Games\Fortnite\FortniteClient-Win64-Shipping.exe"), Some("FortniteClient-Win64-Shipping.exe".into()));
        assert_eq!(exe_name("notepad.exe"), Some("notepad.exe".into()));
        assert_eq!(exe_name(r"C:\dir\"), None);
        assert_eq!(exe_name(""), None);
    }

    #[test]
    fn role_names() {
        assert_eq!(role_name(50000), "button");
        assert_eq!(role_name(50032), "window");
        assert_eq!(role_name(50040), "appbar");
        assert_eq!(role_name(50041), "unknown");
        assert_eq!(role_name(49999), "unknown");
    }

    #[test]
    fn paths_parse() {
        assert_eq!(parse_path(""), Ok(vec![]));
        assert_eq!(parse_path("0/3/1"), Ok(vec![0, 3, 1]));
        assert!(parse_path("0/x").is_err());
        assert!(parse_path("0//1").is_err());
        assert!(parse_path("-1").is_err());
    }

    #[test]
    fn depth_is_clamped() {
        assert_eq!(clamp_depth(8), 8);
        assert_eq!(clamp_depth(u32::MAX), MAX_DEPTH);
    }

    /// A fake tree: node n has children given by `kids[n]`.
    fn fake(kids: Vec<Vec<usize>>, max_depth: u32, max_nodes: usize, expire_after: usize) -> serde_json::Value {
        let mut calls = 0;
        walk(&0usize, |n| kids[*n].clone().into_iter(), |n| serde_json::json!({"name": n.to_string()}), max_depth, max_nodes, || {
            calls += 1;
            calls > expire_after
        })
    }

    #[test]
    fn walk_builds_paths_and_respects_depth() {
        let t = fake(vec![vec![1, 2], vec![3], vec![], vec![]], 8, 100, usize::MAX);
        assert_eq!(t["path"], "");
        assert_eq!(t["children"][0]["path"], "0");
        assert_eq!(t["children"][0]["children"][0]["path"], "0/0");
        assert_eq!(t["children"][1]["path"], "1");
        assert!(t.get("truncated").is_none());
        // Depth 1: the root's children, no grandchildren, and not "truncated".
        let t = fake(vec![vec![1, 2], vec![3], vec![], vec![]], 1, 100, usize::MAX);
        assert_eq!(t["children"][0]["children"], serde_json::json!([]));
        assert!(t.get("truncated").is_none());
    }

    #[test]
    fn walk_truncates_only_when_something_was_left_out() {
        let kids = vec![vec![1, 2], vec![], vec![]];
        // Exactly the cap: complete.
        assert!(fake(kids.clone(), 8, 3, usize::MAX).get("truncated").is_none());
        // One short: truncated.
        let t = fake(kids.clone(), 8, 2, usize::MAX);
        assert_eq!(t["truncated"], true);
        assert_eq!(t["children"].as_array().unwrap().len(), 1);
        // Deadline passed: truncated.
        let t = fake(kids, 8, 100, 0);
        assert_eq!(t["truncated"], true);
    }

    #[test]
    fn precheck_busy_and_indicator() {
        let shot = EyesReq::Shot { scale: 0.5 };
        let tree = EyesReq::UiTree { max_depth: 3 };
        assert_eq!(precheck(&shot, false, true), None);
        assert_eq!(precheck(&shot, true, true), Some(EyesResp::Err("busy".into())));
        assert_eq!(precheck(&shot, false, false), Some(EyesResp::Err("capture indicator unavailable".into())));
        assert_eq!(precheck(&tree, false, false), Some(EyesResp::Err("capture indicator unavailable".into())));
        assert_eq!(precheck(&EyesReq::Cursor, false, false), None);
    }

    #[test]
    fn tray_modify_failure_falls_back_to_add() {
        // Not added yet: one Add.
        let mut added = false;
        let mut ops = vec![];
        assert!(show_icon(&mut added, |op| { ops.push(op); true }));
        assert!(added);
        assert_eq!(ops, [NotifyOp::Add]);
        // Added, Modify works: one Modify.
        ops.clear();
        assert!(show_icon(&mut added, |op| { ops.push(op); true }));
        assert_eq!(ops, [NotifyOp::Modify]);
        // Explorer restarted: Modify fails, Add succeeds.
        ops.clear();
        assert!(show_icon(&mut added, |op| { ops.push(op); op == NotifyOp::Add }));
        assert_eq!(ops, [NotifyOp::Modify, NotifyOp::Add]);
        assert!(added);
        // Nothing works: not shown, not added.
        assert!(!show_icon(&mut added, |_| false));
        assert!(!added);
    }

    #[test]
    fn page_changes_only_on_link_transitions() {
        assert_eq!(page_for(false, true), Some(Page::Cockpit));
        assert_eq!(page_for(true, false), Some(Page::Idle));
        assert_eq!(page_for(true, true), None);
        assert_eq!(page_for(false, false), None);
    }

    #[test]
    fn capture_runs_only_after_a_red_ack() {
        assert_eq!(capture_ack(Some(true)), None);
        let refused = Some(EyesResp::Err("capture indicator unavailable".into()));
        // The UI couldn't show red, or never answered (dropped / timed out).
        assert_eq!(capture_ack(Some(false)), refused);
        assert_eq!(capture_ack(None), refused);
    }

    #[test]
    fn wakes_for_red_end_and_icon_retry() {
        let now = std::time::Instant::now();
        let red = now + Duration::from_secs(2);
        // Icon shown, nothing red: sleep until an event.
        assert_eq!(next_wake(now, None, true), None);
        // Red: wake when it may end (never in the past).
        assert_eq!(next_wake(now, Some(red), true), Some(red));
        assert_eq!(next_wake(now, Some(now - Duration::from_secs(1)), true), Some(now + Duration::from_millis(50)));
        // Icon missing: retry within 5 s; the earlier of the two wins.
        assert_eq!(next_wake(now, None, false), Some(now + ICON_RETRY));
        assert_eq!(next_wake(now, Some(red), false), Some(red));
        assert_eq!(next_wake(now, Some(now + Duration::from_secs(9)), false), Some(now + ICON_RETRY));
    }

    #[test]
    fn pong_deadline() {
        assert!(!pong_overdue(Duration::from_secs(39)));
        assert!(pong_overdue(Duration::from_secs(41)));
    }
}
