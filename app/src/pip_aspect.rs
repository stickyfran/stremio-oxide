//! Proportional-resize enforcement for the PiP window.
//!
//! Tracks the active video's aspect ratio (default 16:9, updated from mpv's
//! `video-params/dw` & `video-params/dh`) and provides `clamp_size_to_aspect`
//! so every platform can keep the PiP window proportional to the video without
//! black bars.
//!
//! On Windows, a `WM_SIZING` window subclass enforces the ratio natively during
//! interactive edge/corner drags. On Linux/macOS, `window_events.rs` clamps
//! `WindowEvent::Resized` using the same shared ratio.

use std::sync::atomic::{AtomicU32, Ordering};

/// Aspect ratio stored as packed `(width_u16 << 16 | height_u16)`.
/// Default 16:9. Updated atomically from the mpv event thread.
static ASPECT: AtomicU32 = AtomicU32::new((16 << 16) | 9);

/// Minimum PiP inner width in physical pixels.
pub const MIN_W: u32 = 120;
/// Minimum PiP inner height in physical pixels.
pub const MIN_H: u32 = 68;

/// Update the enforced aspect ratio from the video dimensions reported by mpv.
/// Returns `true` if the ratio actually changed.
pub fn set_aspect(width: u32, height: u32) -> bool {
    if width == 0 || height == 0 {
        return false;
    }
    let w = width.min(u16::MAX as u32);
    let h = height.min(u16::MAX as u32);
    let packed = (w << 16) | h;
    let prev = ASPECT.swap(packed, Ordering::Relaxed);
    if prev == packed {
        return false;
    }
    let pw = (prev >> 16) as f64;
    let ph = (prev & 0xffff) as f64;
    if pw > 0.0 && ph > 0.0 {
        let prev_ratio = pw / ph;
        let next_ratio = w as f64 / h as f64;
        (prev_ratio - next_ratio).abs() > 0.005
    } else {
        true
    }
}

/// Returns the currently stored `(aspect_w, aspect_h)`.
pub fn get_aspect() -> (u32, u32) {
    let packed = ASPECT.load(Ordering::Relaxed);
    let aw = (packed >> 16).max(1);
    let ah = (packed & 0xffff).max(1);
    (aw, ah)
}

/// Returns `true` when `(width, height)` already matches the stored aspect
/// ratio within 1 physical pixel.
pub fn matches_aspect(width: u32, height: u32) -> bool {
    let (aw, ah) = get_aspect();
    let expected_h = ((width as f64) * (ah as f64) / (aw as f64)).round() as i64;
    (height as i64 - expected_h).abs() <= 1
}

/// Computes a proportional `(width, height)` matching the stored aspect ratio.
///
/// When `prev_size` is provided, whichever axis changed more drives the other
/// axis so dragging horizontal or vertical edges feels natural.
pub fn clamp_size_to_aspect(
    width: u32,
    height: u32,
    prev_size: Option<(u32, u32)>,
    min_w: u32,
    min_h: u32,
    max_w: Option<u32>,
    max_h: Option<u32>,
) -> (u32, u32) {
    let (aw, ah) = get_aspect();
    let ratio = aw as f64 / ah as f64;

    let drive_by_width = match prev_size {
        Some((pw, ph)) => {
            let dw = (width as i64 - pw as i64).abs();
            let dh = (height as i64 - ph as i64).abs();
            dw >= dh
        }
        None => true,
    };

    let (mut w, mut h) = if drive_by_width {
        let w = width.max(min_w) as f64;
        let h = (w / ratio).round();
        (w, h)
    } else {
        let h = height.max(min_h) as f64;
        let w = (h * ratio).round();
        (w, h)
    };

    if w < min_w as f64 {
        w = min_w as f64;
        h = (w / ratio).round();
    }
    if h < min_h as f64 {
        h = min_h as f64;
        w = (h * ratio).round();
    }

    if let Some(mw) = max_w {
        let mw = mw.max(min_w) as f64;
        if w > mw {
            w = mw;
            h = (w / ratio).round();
        }
    }
    if let Some(mh) = max_h {
        let mh = mh.max(min_h) as f64;
        if h > mh {
            h = mh;
            w = (h * ratio).round();
        }
    }

    (
        w.round().max(min_w as f64) as u32,
        h.round().max(min_h as f64) as u32,
    )
}

// ── public no-op stubs for non-Windows targets ──────────────────────────────
#[cfg(not(target_os = "windows"))]
pub fn install(_hwnd: usize) {}

#[cfg(not(target_os = "windows"))]
pub fn uninstall(_hwnd: usize) {}

// ── Windows implementation ───────────────────────────────────────────────────
#[cfg(target_os = "windows")]
mod imp {
    use std::ffi::c_void;

    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                WM_NCDESTROY, WM_SIZING, WMSZ_BOTTOMLEFT, WMSZ_BOTTOMRIGHT, WMSZ_LEFT, WMSZ_RIGHT,
                WMSZ_TOP, WMSZ_TOPLEFT, WMSZ_TOPRIGHT,
            },
        },
    };

    use super::{MIN_H, MIN_W, get_aspect};

    /// Unique subclass ID — must not clash with taskbar_media (0x5052_4E42).
    const SUBCLASS_ID: usize = 0x5052_5049; // "PRPI"

    /// Install the WM_SIZING subclass on the given HWND (as a `usize`).
    /// Safe to call multiple times; re-installs are idempotent via the subclass
    /// ID uniqueness guarantee.
    pub fn install(hwnd_bits: usize) {
        if hwnd_bits == 0 {
            return;
        }
        let hwnd = HWND(hwnd_bits as *mut c_void);
        let ok = unsafe { SetWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID, 0) };
        if !ok.as_bool() {
            tracing::warn!("pip_aspect: could not install WM_SIZING subclass");
        }
    }

    /// Remove the subclass. Safe to call even if never installed.
    pub fn uninstall(hwnd_bits: usize) {
        if hwnd_bits == 0 {
            return;
        }
        let hwnd = HWND(hwnd_bits as *mut c_void);
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
    }

    unsafe extern "system" fn subclass_proc(
        hwnd: HWND,
        umsg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _subclass_id: usize,
        _refdata: usize,
    ) -> LRESULT {
        if umsg == WM_SIZING {
            let rect = unsafe { &mut *(lparam.0 as *mut RECT) };
            clamp_rect(rect, wparam.0 as u32);
            return LRESULT(1);
        }

        if umsg == WM_NCDESTROY {
            let _ = unsafe { RemoveWindowSubclass(hwnd, Some(subclass_proc), SUBCLASS_ID) };
        }

        unsafe { DefSubclassProc(hwnd, umsg, wparam, lparam) }
    }

    /// Adjust `rect` so that the window's client dimensions match the stored
    /// aspect ratio, anchoring the fixed edges according to `edge`.
    fn clamp_rect(rect: &mut RECT, edge: u32) {
        let (aw, ah) = get_aspect();
        let aw = aw as i32;
        let ah = ah as i32;

        let w = (rect.right - rect.left).max(MIN_W as i32);
        let h = (rect.bottom - rect.top).max(MIN_H as i32);

        let constrain_by_width = matches!(
            edge,
            WMSZ_LEFT
                | WMSZ_RIGHT
                | WMSZ_TOPLEFT
                | WMSZ_TOPRIGHT
                | WMSZ_BOTTOMLEFT
                | WMSZ_BOTTOMRIGHT
        );

        if constrain_by_width {
            let new_h = ((w * ah) / aw).max(MIN_H as i32);
            match edge {
                WMSZ_TOPLEFT | WMSZ_TOP | WMSZ_TOPRIGHT => {
                    rect.top = rect.bottom - new_h;
                }
                _ => {
                    rect.bottom = rect.top + new_h;
                }
            }
        } else {
            let new_w = ((h * aw) / ah).max(MIN_W as i32);
            match edge {
                WMSZ_TOP => {
                    rect.top = rect.bottom - h;
                    rect.right = rect.left + new_w;
                }
                _ => {
                    rect.bottom = rect.top + h;
                    rect.right = rect.left + new_w;
                }
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use imp::{install, uninstall};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_ultrawide_and_vertical_proportions() {
        set_aspect(1920, 800);
        let (w, h) = clamp_size_to_aspect(480, 270, None, MIN_W, MIN_H, None, None);
        assert_eq!((w, h), (480, 200));

        // Vertical drag increases height -> width adjusts proportionally.
        let (w2, h2) = clamp_size_to_aspect(480, 300, Some((480, 200)), MIN_W, MIN_H, None, None);
        assert_eq!((w2, h2), (720, 300));

        // Portrait video respects minimum width without breaking ratio.
        set_aspect(9, 16);
        let (pw, ph) = clamp_size_to_aspect(120, 120, None, MIN_W, MIN_H, None, None);
        assert_eq!((pw, ph), (120, 213));

        // Restore default 16:9 for other tests.
        set_aspect(16, 9);
    }
}
