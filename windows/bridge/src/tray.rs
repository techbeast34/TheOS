//! The tray icon (Shell_NotifyIcon on the main window): grey "Not connected",
//! green "Connected", red while the host captures the screen. The capture
//! notification names Claude on purpose: it is the humans' honesty cue, so it
//! stays even though it is a stealth tell (design section 7).
//!
//! The icon's visibility is shared with the `/eyes` worker (`shown_flag`):
//! while it can't be shown, screenshots and UI trees are refused (R18).

use deskcompanion::{show_icon, NotifyOp};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use windows::core::{w, BOOL, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum State {
    Idle,
    Connected,
    Capturing,
}

impl State {
    /// RGB.
    pub fn color(self) -> [u8; 3] {
        match self {
            State::Idle => [0x8a, 0x8f, 0x98],
            State::Connected => [0x3f, 0xb9, 0x50],
            State::Capturing => [0xe5, 0x2b, 0x2b],
        }
    }

    fn tip(self) -> &'static str {
        match self {
            State::Idle => "Not connected",
            State::Connected => "Connected",
            State::Capturing => "Claude is looking at the screen",
        }
    }
}

/// A filled circle, `size`×`size` RGBA.
pub fn dot_rgba(rgb: [u8; 3], size: u32) -> Vec<u8> {
    let c = (size as f32 - 1.0) / 2.0;
    let r = size as f32 / 2.0 - 0.5;
    let mut px = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let d = ((x as f32 - c).powi(2) + (y as f32 - c).powi(2)).sqrt();
            let a = ((r - d + 0.5).clamp(0.0, 1.0) * 255.0) as u8;
            px.extend_from_slice(&[rgb[0], rgb[1], rgb[2], a]);
        }
    }
    px
}

fn make_icon(state: State) -> HICON {
    const S: u32 = 16;
    // Pre-multiplied BGRA for a 32-bit colour bitmap with alpha.
    let bgra: Vec<u8> = dot_rgba(state.color(), S)
        .chunks_exact(4)
        .flat_map(|p| {
            let m = |c: u8| (c as u32 * p[3] as u32 / 255) as u8;
            [m(p[2]), m(p[1]), m(p[0]), p[3]]
        })
        .collect();
    let mask = vec![0u8; (S * S / 8) as usize];
    unsafe {
        let color = CreateBitmap(S as i32, S as i32, 1, 32, Some(bgra.as_ptr().cast()));
        let mono = CreateBitmap(S as i32, S as i32, 1, 1, Some(mask.as_ptr().cast()));
        let info = ICONINFO { fIcon: BOOL(1), xHotspot: 0, yHotspot: 0, hbmMask: mono, hbmColor: color };
        let icon = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(color.into());
        let _ = DeleteObject(mono.into());
        icon
    }
}

fn copy_wide<const N: usize>(dst: &mut [u16; N], s: &str) {
    for (d, c) in dst.iter_mut().take(N - 1).zip(s.encode_utf16()) {
        *d = c;
    }
}

pub struct Tray {
    hwnd: HWND,
    icons: [HICON; 3],
    shown: Cell<Option<State>>,
    added: Cell<bool>,
    visible: Arc<AtomicBool>,
}

impl Tray {
    /// `visible` is set while the icon is on the taskbar.
    pub fn new(hwnd: isize, visible: Arc<AtomicBool>) -> anyhow::Result<Tray> {
        let t = Tray {
            hwnd: HWND(hwnd as *mut _),
            icons: [make_icon(State::Idle), make_icon(State::Connected), make_icon(State::Capturing)],
            shown: Cell::new(None),
            added: Cell::new(false),
            visible,
        };
        t.set(State::Idle);
        Ok(t)
    }

    fn data(&self) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW { cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32, hWnd: self.hwnd, uID: 1, ..Default::default() }
    }

    /// Show `state`. Returns whether the icon is on the taskbar.
    pub fn set(&self, state: State) -> bool {
        if self.shown.get() == Some(state) {
            return true;
        }
        let mut d = self.data();
        d.uFlags = NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        d.hIcon = self.icons[state as usize];
        copy_wide(&mut d.szTip, state.tip());
        let mut added = self.added.get();
        let ok = show_icon(&mut added, |op| {
            let msg = match op {
                NotifyOp::Add => NIM_ADD,
                NotifyOp::Modify => NIM_MODIFY,
            };
            unsafe { Shell_NotifyIconW(msg, &d) }.as_bool()
        });
        self.added.set(added);
        self.shown.set(ok.then_some(state));
        self.visible.store(ok, Ordering::SeqCst);
        ok
    }

    /// Explorer restarted (TaskbarCreated): its tray forgot our icon; add it again.
    pub fn taskbar_created(&self) {
        let state = self.shown.get().unwrap_or(State::Idle);
        self.added.set(false);
        self.shown.set(None);
        self.set(state);
    }

    /// Turn red and show the notification (Windows shows it as a toast).
    /// R19: one notification per capture burst (called when the icon turns
    /// red, not on every request); the red icon itself covers every capture.
    /// Returns whether the icon is showing red.
    pub fn notify_capture(&self) -> bool {
        if !self.set(State::Capturing) {
            return false;
        }
        let mut d = self.data();
        d.uFlags = NIF_INFO;
        d.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut d.szInfoTitle, "Screen capture");
        copy_wide(&mut d.szInfo, "Claude is looking at the screen");
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &d);
        }
        true
    }

    /// The icon is on the taskbar.
    pub fn is_shown(&self) -> bool {
        self.shown.get().is_some()
    }

    pub fn remove(&self) {
        self.visible.store(false, Ordering::SeqCst);
        if self.added.replace(false) {
            self.shown.set(None);
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &self.data());
            }
        }
    }
}

/// Call `on_created` (on the window's thread) whenever Explorer broadcasts
/// TaskbarCreated. That message is sent straight to top-level windows'
/// window procedures, so it needs a subclass, not a message-loop hook.
pub fn watch_taskbar(hwnd: isize, on_created: Box<dyn Fn()>) {
    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, _id: usize, data: usize) -> LRESULT {
        let (taskbar_created, cb) = unsafe { &*(data as *const (u32, Box<dyn Fn()>)) };
        if msg == *taskbar_created {
            cb();
        }
        unsafe { DefSubclassProc(hwnd, msg, wp, lp) }
    }
    let id = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };
    // Lives as long as the window: leaked on purpose.
    let data = Box::into_raw(Box::new((id, on_created))) as usize;
    unsafe {
        let _ = SetWindowSubclass(HWND(hwnd as *mut _), Some(proc), 0x7a59, data);
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
        for i in self.icons {
            unsafe {
                let _ = DestroyIcon(i);
            }
        }
    }
}

/// Startup failed (e.g. no WebView2 runtime): say so, since there is no console.
pub fn fatal(msg: &str) {
    let text: Vec<u16> = msg.encode_utf16().chain([0]).collect();
    unsafe {
        MessageBoxW(None, PCWSTR(text.as_ptr()), w!("Desk Companion"), MB_ICONERROR | MB_OK);
    }
}
