//! Answers to the host's `/eyes` requests. Runs on a blocking worker thread.
//!
//! * `Shot`: DXGI Desktop Duplication of every output, composited at the
//!   outputs' virtual-screen positions into one PNG, box-filtered to `scale`.
//!   Rotated outputs are copied unrotated.
//! * `UiTree`: UI Automation's control view from the desktop root, depth
//!   clamped to 64, cut off (`truncated`) at 5000 nodes or after 10 s. Each UIA
//!   call gives up after 2 s (IUIAutomation2 timeouts), so one hung app can't
//!   stall the walk.
//! * `Invoke`: a UIA pattern on the element at an index path.
//! * `Cursor`: `GetCursorPos` (virtual-screen pixels; the process is per-monitor DPI aware).
//! * `Foreground`: the image name of the process owning `GetForegroundWindow`, looked up in a
//!   Toolhelp process snapshot by pid, so no handle is ever opened to the process (a game's
//!   anti-cheat may watch for that). An error when there is no foreground window (e.g. the
//!   secure desktop) or the pid isn't in the snapshot: the host then refuses input (fail closed).

use anyhow::{anyhow, bail, Context, Result};
use deskcompanion::{clamp_depth, downscale, exe_name, parse_path, png_fits, role_name, smaller_scale, walk, MIN_SCALE, WALK_DEADLINE};
use proto::{EyesReq, EyesResp};
use serde_json::{json, Value};
use std::time::Instant;
use windows::core::Interface;
use windows::Win32::Foundation::{HMODULE, POINT, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_UNKNOWN;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::Foundation::CloseHandle;
use windows::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId};

/// A tree larger than this is cut off (`"truncated": true` on the root).
const MAX_NODES: usize = 5000;
/// IUIAutomation2 connection and transaction timeouts, in ms.
const UIA_TIMEOUT_MS: u32 = 2000;

pub fn answer(req: EyesReq) -> EyesResp {
    let r = match req {
        EyesReq::Shot { scale } => shot(scale),
        EyesReq::UiTree { max_depth } => ui_tree(max_depth).map(EyesResp::Tree),
        EyesReq::Invoke { path, action } => invoke(&path, &action).map(|()| EyesResp::Ok),
        EyesReq::Cursor => cursor(),
        EyesReq::Foreground => foreground(),
    };
    r.unwrap_or_else(|e| EyesResp::Err(format!("{e:#}")))
}

fn cursor() -> Result<EyesResp> {
    let mut p = POINT::default();
    unsafe { GetCursorPos(&mut p)? };
    Ok(EyesResp::Cursor { x: p.x, y: p.y })
}

fn foreground() -> Result<EyesResp> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.is_invalid() {
        bail!("no foreground window");
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    if pid == 0 {
        bail!("the foreground window has no process");
    }
    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? };
    let mut e = PROCESSENTRY32W { dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut found = None;
    let mut ok = unsafe { Process32FirstW(snap, &mut e) }.is_ok();
    while ok {
        if e.th32ProcessID == pid {
            let n = e.szExeFile.iter().position(|c| *c == 0).unwrap_or(e.szExeFile.len());
            found = Some(String::from_utf16_lossy(&e.szExeFile[..n]));
            break;
        }
        ok = unsafe { Process32NextW(snap, &mut e) }.is_ok();
    }
    unsafe {
        let _ = CloseHandle(snap);
    }
    let name = found.with_context(|| format!("foreground pid {pid} is not in the process snapshot"))?;
    Ok(EyesResp::Foreground { exe: exe_name(&name).context("empty image name")? })
}

// ── Screenshots ─────────────────────────────────────────────────────────────

/// One output's pixels (BGRA, tightly packed) and where it sits.
struct Frame {
    rect: RECT,
    w: usize,
    h: usize,
    bgra: Vec<u8>,
}

/// The PNG plus where it sits on the virtual screen. A PNG too big for the
/// host's websocket frame is re-encoded smaller; the reply's `scale` is the one used.
fn shot(scale: f32) -> Result<EyesResp> {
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
    let mut scale = scale;
    loop {
        let (w, h, small) = downscale(cw, ch, rgb.clone(), scale);
        let mut png_bytes = Vec::new();
        let mut enc = png::Encoder::new(&mut png_bytes, w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()?.write_image_data(&small)?;
        if png_fits(png_bytes.len()) {
            return Ok(EyesResp::Png { png: png_bytes, origin: [left, top], size: [cw as u32, ch as u32], scale });
        }
        if scale <= MIN_SCALE {
            bail!("screenshot too large ({} bytes even at scale {scale})", png_bytes.len());
        }
        scale = smaller_scale(scale, png_bytes.len());
    }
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
    // The first frame after DuplicateOutput normally carries the whole desktop.
    // If it reports no present yet (LastPresentTime 0), wait briefly for a newer
    // one, but keep the first as the fallback when nothing new arrives.
    let mut staging: Option<ID3D11Texture2D> = None;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    for _ in 0..4 {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource = None;
        match unsafe { dup.AcquireNextFrame(500, &mut info, &mut resource) } {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                if staging.is_some() {
                    break;
                }
                continue;
            }
            Err(e) => return Err(e.into()),
        }
        let copied = (|| -> Result<()> {
            let tex: ID3D11Texture2D = resource.context("no desktop image")?.cast()?;
            if staging.is_none() {
                unsafe { tex.GetDesc(&mut desc) };
                staging = Some(staging_texture(&device, &desc)?);
            }
            unsafe { ctx.CopyResource(staging.as_ref().unwrap(), &tex) };
            Ok(())
        })();
        unsafe { dup.ReleaseFrame()? };
        copied?;
        if info.LastPresentTime != 0 {
            break;
        }
    }
    let staging = staging.context("no desktop frame arrived")?;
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

/// A CPU-readable copy target matching the desktop texture.
fn staging_texture(device: &ID3D11Device, desc: &D3D11_TEXTURE2D_DESC) -> Result<ID3D11Texture2D> {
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
    staging.context("no staging texture")
}

// ── UI Automation ───────────────────────────────────────────────────────────

fn automation() -> Result<(IUIAutomation, IUIAutomationTreeWalker)> {
    // MTA on this worker thread; S_FALSE (already initialised) is fine.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // CUIAutomation8 (Windows 8+) implements IUIAutomation2, which has the timeouts.
    let uia2: IUIAutomation2 = unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        uia2.SetConnectionTimeout(UIA_TIMEOUT_MS)?;
        uia2.SetTransactionTimeout(UIA_TIMEOUT_MS)?;
    }
    let uia: IUIAutomation = uia2.cast()?;
    let walker = unsafe { uia.ControlViewWalker()? };
    Ok((uia, walker))
}

fn children(walker: &IUIAutomationTreeWalker, el: &IUIAutomationElement) -> impl Iterator<Item = IUIAutomationElement> {
    let walker = walker.clone();
    let first = unsafe { walker.GetFirstChildElement(el) }.ok();
    std::iter::successors(first, move |c| unsafe { walker.GetNextSiblingElement(c) }.ok())
}

/// `{name, role, rect: [x, y, w, h], path, children}` (paths and limits: `walk`).
fn ui_tree(max_depth: u32) -> Result<Value> {
    let (uia, walker) = automation()?;
    let root = unsafe { uia.GetRootElement()? };
    let deadline = Instant::now() + WALK_DEADLINE;
    Ok(walk(&root, |el| children(&walker, el), describe, clamp_depth(max_depth), MAX_NODES, || Instant::now() >= deadline))
}

fn describe(el: &IUIAutomationElement) -> Value {
    let name = unsafe { el.CurrentName() }.map(|b| b.to_string()).unwrap_or_default();
    let role = unsafe { el.CurrentControlType() }.map(|t| role_name(t.0)).unwrap_or("unknown");
    let r = unsafe { el.CurrentBoundingRectangle() }.unwrap_or_default();
    json!({"name": name, "role": role, "rect": [r.left, r.top, r.right - r.left, r.bottom - r.top]})
}

fn element_at(path: &str) -> Result<IUIAutomationElement> {
    let (uia, walker) = automation()?;
    let mut el = unsafe { uia.GetRootElement()? };
    for i in parse_path(path).map_err(|e| anyhow!(e))? {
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
