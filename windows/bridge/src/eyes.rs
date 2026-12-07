//! Answers to the host's `/eyes` requests. Runs on a blocking worker thread.
//!
//! * `Shot`: DXGI Desktop Duplication of every output, composited at the
//!   outputs' virtual-screen positions into one PNG, box-filtered to `scale`.
//!   Rotated outputs are copied unrotated.
//! * `UiTree`: UI Automation's control view from the desktop root.
//! * `Invoke`: a UIA pattern on the element at an index path.
//! * `Cursor`: `GetCursorPos` (virtual-screen pixels; the process is per-monitor DPI aware).

use anyhow::{anyhow, bail, Context, Result};
use proto::{EyesReq, EyesResp};
use serde_json::{json, Value};
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

/// A tree larger than this is cut off (`"truncated": true` on the root).
const MAX_NODES: usize = 5000;

pub fn answer(req: EyesReq) -> EyesResp {
    let r = match req {
        EyesReq::Shot { scale } => shot(scale).map(EyesResp::Png),
        EyesReq::UiTree { max_depth } => ui_tree(max_depth).map(EyesResp::Tree),
        EyesReq::Invoke { path, action } => invoke(&path, &action).map(|()| EyesResp::Ok),
        EyesReq::Cursor => cursor(),
    };
    r.unwrap_or_else(|e| EyesResp::Err(format!("{e:#}")))
}

fn cursor() -> Result<EyesResp> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p)? };
    Ok(EyesResp::Cursor { x: p.x, y: p.y })
}

// ── Screenshots ─────────────────────────────────────────────────────────────

/// One output's pixels (BGRA, tightly packed) and where it sits.
struct Frame {
    rect: RECT,
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

fn shot(scale: f32) -> Result<Vec<u8>> {
    if !(scale > 0.0 && scale <= 1.0) {
        bail!("scale must be in (0, 1], got {scale}");
    }
    let frames = capture_all()?;
    let left = frames.iter().map(|f| f.rect.left).min().context("no outputs")?;
    let top = frames.iter().map(|f| f.rect.top).min().unwrap();
    let right = frames.iter().map(|f| f.rect.left + f.w as i32).max().unwrap();
    let bottom = frames.iter().map(|f| f.rect.top + f.h as i32).max().unwrap();
    let (cw, ch) = ((right - left) as usize, (bottom - top) as usize);
    let mut rgb = vec![0u8; cw * ch * 3];
    for f in &frames {
        let (ox, oy) = ((f.rect.left - left) as usize, (f.rect.top - top) as usize);
        for y in 0..f.h {
            let src = &f.bgra[y * f.w * 4..(y + 1) * f.w * 4];
            let dst = &mut rgb[((oy + y) * cw + ox) * 3..((oy + y) * cw + ox + f.w) * 3];
            for (d, s) in dst.chunks_exact_mut(3).zip(src.chunks_exact(4)) {
                d.copy_from_slice(&[s[2], s[1], s[0]]);
            }
        }
    }
    let (w, h, rgb) = downscale(cw, ch, rgb, scale);
    let mut png_bytes = Vec::new();
    let mut enc = png::Encoder::new(&mut png_bytes, w as u32, h as u32);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header()?.write_image_data(&rgb)?;
    Ok(png_bytes)
}

/// Box filter: each output pixel is the mean of the source pixels it covers.
fn downscale(w: usize, h: usize, rgb: Vec<u8>, scale: f32) -> (usize, usize, Vec<u8>) {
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

fn capture_all() -> Result<Vec<Frame>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1()? };
    let mut frames = Vec::new();
    let mut ai = 0;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(ai) } {
        ai += 1;
        let mut oi = 0;
        while let Ok(output) = unsafe { adapter.EnumOutputs(oi) } {
            oi += 1;
            let desc = unsafe { output.GetDesc()? };
            if desc.AttachedToDesktop.as_bool() {
                frames.push(capture_output(&adapter, &output, desc.DesktopCoordinates).context("capturing an output")?);
            }
        }
    }
    if frames.is_empty() {
        bail!("no outputs attached to the desktop");
    }
    Ok(frames)
}

fn capture_output(adapter: &IDXGIAdapter1, output: &IDXGIOutput, rect: RECT) -> Result<Frame> {
    let mut device = None;
    let mut ctx = None;
    unsafe {
        D3D11CreateDevice(adapter, D3D_DRIVER_TYPE_UNKNOWN, HMODULE::default(), D3D11_CREATE_DEVICE_BGRA_SUPPORT, None, D3D11_SDK_VERSION, Some(&mut device), None, Some(&mut ctx))?;
    }
    let (device, ctx): (ID3D11Device, ID3D11DeviceContext) = (device.context("no device")?, ctx.context("no context")?);
    let dup = unsafe { output.cast::<IDXGIOutput1>()?.DuplicateOutput(&device)? };
    // The first frame after DuplicateOutput carries the whole desktop image;
    // a timeout only means nothing changed yet, so try a few times.
    let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
    let mut resource = None;
    let mut tries = 0;
    loop {
        match unsafe { dup.AcquireNextFrame(500, &mut info, &mut resource) } {
            Ok(()) if info.LastPresentTime != 0 || tries >= 3 => break,
            Ok(()) => unsafe { dup.ReleaseFrame()? },
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT && tries < 3 => {}
            Err(e) => return Err(e.into()),
        }
        tries += 1;
    }
    let tex: ID3D11Texture2D = resource.context("no desktop image")?.cast()?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    unsafe { tex.GetDesc(&mut desc) };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging))? };
    let staging = staging.context("no staging texture")?;
    unsafe {
        ctx.CopyResource(&staging, &tex);
        dup.ReleaseFrame()?;
    }
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    unsafe { ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
    let (w, h) = (desc.Width as usize, desc.Height as usize);
    let mut bgra = vec![0u8; w * h * 4];
    for y in 0..h {
        let row = unsafe { std::slice::from_raw_parts((mapped.pData as *const u8).add(y * mapped.RowPitch as usize), w * 4) };
        bgra[y * w * 4..(y + 1) * w * 4].copy_from_slice(row);
    }
    unsafe { ctx.Unmap(&staging, 0) };
    Ok(Frame { rect, w, h, bgra })
}

// ── UI Automation ───────────────────────────────────────────────────────────

fn automation() -> Result<(IUIAutomation, IUIAutomationTreeWalker)> {
    // MTA on this worker thread; S_FALSE (already initialised) is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let uia: IUIAutomation = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
    let walker = unsafe { uia.ControlViewWalker()? };
    Ok((uia, walker))
}

fn children(walker: &IUIAutomationTreeWalker, el: &IUIAutomationElement) -> impl Iterator<Item = IUIAutomationElement> {
    let walker = walker.clone();
    let first = unsafe { walker.GetFirstChildElement(el) }.ok();
    std::iter::successors(first, move |c| unsafe { walker.GetNextSiblingElement(c) }.ok())
}

fn ui_tree(max_depth: u32) -> Result<Value> {
    let (uia, walker) = automation()?;
    let root = unsafe { uia.GetRootElement()? };
    let mut budget = MAX_NODES;
    let mut tree = node(&walker, &root, String::new(), max_depth, &mut budget);
    if budget == 0 {
        tree["truncated"] = json!(true);
    }
    Ok(tree)
}

/// `{name, role, rect: [x, y, w, h], path, children}`; `path` is the child
/// indices from the root, joined with `/` (the root is `""`).
fn node(walker: &IUIAutomationTreeWalker, el: &IUIAutomationElement, path: String, depth: u32, budget: &mut usize) -> Value {
    *budget = budget.saturating_sub(1);
    let name = unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
    let role = unsafe { el.CurrentControlType() }.map(role_name).unwrap_or("unknown");
    let r = unsafe { el.CurrentBoundingRectangle() }.unwrap_or_default();
    let mut kids = Vec::new();
    if depth > 0 {
        for (i, c) in children(walker, el).enumerate() {
            if *budget == 0 {
                break;
            }
            let p = if path.is_empty() { i.to_string() } else { format!("{path}/{i}") };
            kids.push(node(walker, &c, p, depth - 1, budget));
        }
    }
    json!({"name": name, "role": role, "rect": [r.left, r.top, r.right - r.left, r.bottom - r.top], "path": path, "children": kids})
}

fn element_at(path: &str) -> Result<IUIAutomationElement> {
    let (uia, walker) = automation()?;
    let mut el = unsafe { uia.GetRootElement()? };
    for part in path.split('/').filter(|p| !p.is_empty()) {
        let i: usize = part.parse().map_err(|_| anyhow!("bad path segment {part:?}"))?;
        el = children(&walker, &el).nth(i).ok_or_else(|| anyhow!("no element at {path}"))?;
    }
    Ok(el)
}

fn invoke(path: &str, action: &str) -> Result<()> {
    let el = element_at(path)?;
    unsafe {
        match action {
            "invoke" => el.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)?.Invoke()?,
            "toggle" => el.GetCurrentPatternAs::<IUIAutomationTogglePattern>(UIA_TogglePatternId)?.Toggle()?,
            "select" => el.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)?.Select()?,
            "focus" => el.SetFocus()?,
            _ => bail!("unknown action {action:?} (invoke, toggle, select, focus)"),
        }
    }
    Ok(())
}

/// UIA control type ids (50000..=50040) as short names.
fn role_name(t: UIA_CONTROLTYPE_ID) -> &'static str {
    const NAMES: [&str; 41] = [
        "button", "calendar", "checkbox", "combobox", "edit", "hyperlink", "image", "listitem", "list", "menu",
        "menubar", "menuitem", "progressbar", "radiobutton", "scrollbar", "slider", "spinner", "statusbar", "tab", "tabitem",
        "text", "toolbar", "tooltip", "tree", "treeitem", "custom", "group", "thumb", "datagrid", "dataitem",
        "document", "splitbutton", "window", "pane", "header", "headeritem", "table", "titlebar", "separator", "semanticzoom",
        "appbar",
    ];
    usize::try_from(t.0 - 50000).ok().and_then(|i| NAMES.get(i).copied()).unwrap_or("unknown")
}
