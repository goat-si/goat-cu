// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window screenshot via PrintWindow + GDI BitBlt on Windows, with a DXGI
//! Desktop Duplication fast path for fullscreen Direct3D windows.
//!
//! `PW_RENDERFULLCONTENT` (0x2) renders the window contents even if it is
//! occluded or off-screen for GDI-backed surfaces. The result is encoded as
//! base64 PNG in memory.
//!
//! ## Fullscreen Direct3D fast path
//!
//! A fullscreen, flip-model Direct3D swap chain — the presentation mode used
//! by Unity / Unreal games — is scanned out by the display controller instead
//! of being composed into the window's DWM redirection surface. DWM keeps only
//! the last composed copy, so PrintWindow (and a BitBlt from the window DC)
//! can return a stale frame while the display keeps updating. Windows that
//! fully cover a monitor are therefore captured from the real display image
//! through DXGI Desktop Duplication first ([`crate::dxgi_duplication`]); the
//! PrintWindow / WGC / BitBlt ladder below still covers every other window,
//! and every failure of the duplication path.
//!
//! ## UWP / DirectComposition fallback (CUA-542)
//!
//! `PrintWindow` doesn't capture DirectComposition-backed surfaces —
//! modern UWP / WinUI3 apps (Calculator, Photos, Settings, Win 11
//! Notepad) render directly to the GPU compositor and have no GDI back
//! buffer for `PrintWindow` to copy from. Result is an all-black image.
//!
//! A black PrintWindow result falls back to target-only WGC; unusable WGC
//! frames retry using software WARP. A failed target capture is reported and
//! never falls back to a desktop-region capture.

#[cfg(any(target_os = "windows", test))]
use anyhow::bail;
use anyhow::Result;

#[cfg(any(target_os = "windows", test))]
fn affinity_refusal_reason(affinity: u32) -> Option<&'static str> {
    match affinity {
        0 => None,
        1 => Some("display_affinity_monitor"),
        0x11 => Some("display_affinity_exclude_from_capture"),
        _ => Some("display_affinity_unknown"),
    }
}

/// Raw tightly-packed BGRA8 window capture buffer before PNG encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturedWindowBgra {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

/// Pure window capture eligibility decision covering minimized state and
/// `GetWindowDisplayAffinity` (`WDA_MONITOR`, `WDA_EXCLUDEFROMCAPTURE`, or
/// unknown non-zero values).
#[cfg(any(target_os = "windows", test))]
pub fn window_capture_eligibility_reason(minimized: bool, affinity: u32) -> Option<&'static str> {
    if minimized {
        return Some("window_minimized");
    }
    affinity_refusal_reason(affinity)
}

#[cfg(target_os = "windows")]
pub(crate) fn check_window_capture_eligibility(window_id: u64) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowDisplayAffinity, IsIconic, IsWindow};
    let hwnd = HWND(window_id as *mut _);
    if unsafe { IsIconic(hwnd) }.as_bool() {
        return Err(anyhow::Error::new(
            crate::input_refusal::InputRefused::new(
                crate::input_refusal::CAPTURE_EXCLUDED,
                "window_minimized",
                "Cannot capture a minimized window: it has no rendered content. Restore it with bring_to_front first.",
            )
            .with("window_id", window_id),
        ));
    }
    let mut affinity = 0;
    let reason = match unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) } {
        Ok(()) => window_capture_eligibility_reason(false, affinity),
        Err(error) => {
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(error.into());
            }
            tracing::warn!(target: "cua-driver", "GetWindowDisplayAffinity failed for hwnd 0x{window_id:x}: {error}; capturing without the affinity check");
            None
        }
    };
    if let Some(reason) = reason {
        return Err(anyhow::Error::new(
            crate::input_refusal::InputRefused::new(
                crate::input_refusal::CAPTURE_EXCLUDED,
                reason,
                "This window protects its contents from capture, so a screenshot would be black. Use the accessibility tree instead.",
            )
            .with("window_id", window_id),
        ));
    }
    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn check_capture_affinity(window_id: u64) -> Result<()> {
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowDisplayAffinity, IsWindow};
    let hwnd = HWND(window_id as *mut _);
    let mut affinity = 0;
    let reason = match unsafe { GetWindowDisplayAffinity(hwnd, &mut affinity) } {
        Ok(()) => affinity_refusal_reason(affinity),
        Err(error) => {
            if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
                return Err(error.into());
            }
            // A failed query is no evidence of protection, and capturing a
            // protected window yields only black pixels, so capture proceeds.
            tracing::warn!(target: "cua-driver", "GetWindowDisplayAffinity failed for hwnd 0x{window_id:x}: {error}; capturing without the affinity check");
            None
        }
    };
    if let Some(reason) = reason {
        return Err(anyhow::Error::new(crate::input_refusal::InputRefused::new(
            crate::input_refusal::CAPTURE_EXCLUDED, reason,
            "This window protects its contents from capture, so a screenshot would be black. Use the accessibility tree instead.",
        ).with("window_id", window_id)));
    }
    Ok(())
}

#[cfg(test)]
mod affinity_tests {
    use super::{affinity_refusal_reason, window_capture_eligibility_reason};
    #[test]
    fn affinity_values_fail_closed() {
        assert_eq!(affinity_refusal_reason(0), None);
        assert_eq!(affinity_refusal_reason(1), Some("display_affinity_monitor"));
        assert_eq!(
            affinity_refusal_reason(0x11),
            Some("display_affinity_exclude_from_capture")
        );
        for value in [2, 0x10, u32::MAX] {
            assert_eq!(
                affinity_refusal_reason(value),
                Some("display_affinity_unknown")
            );
        }
        assert_eq!(window_capture_eligibility_reason(false, 0), None);
        assert_eq!(
            window_capture_eligibility_reason(true, 0),
            Some("window_minimized")
        );
        assert_eq!(
            window_capture_eligibility_reason(false, 0x11),
            Some("display_affinity_exclude_from_capture")
        );
        assert_eq!(
            window_capture_eligibility_reason(false, 1),
            Some("display_affinity_monitor")
        );
    }

    #[test]
    fn capture_refusal_never_enters_fallback() {
        use std::cell::Cell;
        let called = Cell::new(false);
        let error = anyhow::Error::new(
            crate::input_refusal::InputRefused::new(
                crate::input_refusal::CAPTURE_EXCLUDED,
                "display_affinity_monitor",
                "protected",
            )
            .with("window_id", 42_u64),
        );
        let result: anyhow::Result<()> = super::resolve_window_capture_fallback(Err(error), || {
            called.set(true);
            Ok(())
        });
        assert!(!called.get());
        let refusal = crate::input_refusal::refusal_from_error(&result.unwrap_err())
            .unwrap()
            .structured_content
            .unwrap();
        assert_eq!(refusal["code"], "capture_excluded");
        assert_eq!(refusal["refusal"]["reason"], "display_affinity_monitor");
        assert_eq!(refusal["refusal"]["window_id"], 42);
    }
}
#[cfg(target_os = "windows")]
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::HWND;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, RGBQUAD, SRCCOPY,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Gdi::{GetWindowDC, ReleaseDC};
#[cfg(target_os = "windows")]
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
#[cfg(target_os = "windows")]
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2u32);

mod frame_geometry {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct FrameGeometry {
        pub left: i32,
        pub top: i32,
        pub width: i32,
        pub height: i32,
    }

    impl FrameGeometry {
        pub fn from_bounds((left, top, right, bottom): (i32, i32, i32, i32)) -> Option<Self> {
            let width = right.checked_sub(left)?;
            let height = bottom.checked_sub(top)?;
            (width > 0 && height > 0).then_some(Self {
                left,
                top,
                width,
                height,
            })
        }

        pub fn cropped(self, bounds: Option<(i32, i32, i32, i32)>) -> Self {
            let crop = bounds.and_then(|(left, top, right, bottom)| {
                Self::from_bounds((
                    left.checked_add(1)?,
                    top.checked_add(1)?,
                    right.checked_sub(1)?,
                    bottom.checked_sub(1)?,
                ))
            });
            crop.filter(|crop| {
                let x = i64::from(crop.left) - i64::from(self.left);
                let y = i64::from(crop.top) - i64::from(self.top);
                x >= 0
                    && y >= 0
                    && x + i64::from(crop.width) <= i64::from(self.width)
                    && y + i64::from(crop.height) <= i64::from(self.height)
            })
            .unwrap_or(self)
        }

        pub fn local_point(self, x: i32, y: i32) -> Option<(f64, f64)> {
            let x = i64::from(x) - i64::from(self.left);
            let y = i64::from(y) - i64::from(self.top);
            (x >= 0 && y >= 0 && x < i64::from(self.width) && y < i64::from(self.height))
                .then_some((x as f64, y as f64))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::FrameGeometry;

        #[test]
        fn dwm_crop_maps_screen_point_to_actual_frame() {
            let frame = FrameGeometry::from_bounds((-100, 20, 300, 320)).unwrap();
            let crop = frame.cropped(Some((-92, 20, 292, 312)));
            assert_eq!(
                crop,
                FrameGeometry {
                    left: -91,
                    top: 21,
                    width: 382,
                    height: 290
                }
            );
            assert_eq!(crop.local_point(-90, 22), Some((1.0, 1.0)));
            assert_eq!(crop.local_point(291, 22), None);
            assert_eq!(crop.local_point(-92, 22), None);
            assert_eq!(crop.local_point(-90, 311), None);
            assert_eq!(crop.local_point(-90, 20), None);
        }

        #[test]
        fn failed_or_outside_crop_keeps_window_rect_origin() {
            let frame = FrameGeometry::from_bounds((100, -200, 500, 100)).unwrap();
            for bounds in [
                None,
                Some((0, 0, 100, 100)),
                Some((100, -200, 600, 100)),
                Some((100, -200, 101, -199)),
            ] {
                assert_eq!(frame.cropped(bounds), frame);
            }
            assert_eq!(frame.local_point(100, -200), Some((0.0, 0.0)));
            assert_eq!(frame.local_point(499, 99), Some((399.0, 299.0)));
        }

        #[test]
        fn extreme_bounds_and_points_do_not_overflow() {
            assert_eq!(FrameGeometry::from_bounds((i32::MIN, 0, i32::MAX, 1)), None);
            assert_eq!(FrameGeometry::from_bounds((0, 0, 1, 0)), None);
            let frame = FrameGeometry::from_bounds((0, 0, 100, 100)).unwrap();
            assert_eq!(frame.cropped(Some((i32::MAX, 0, i32::MIN, 100))), frame);
            assert_eq!(frame.cropped(Some((i32::MIN, 0, i32::MAX, 100))), frame);
            assert_eq!(frame.local_point(i32::MIN, i32::MAX), None);
        }
    }
}

#[cfg(any(target_os = "windows", test))]
use frame_geometry::FrameGeometry;

/// After GetDIBits we have BGRA bytes from PrintWindow. If essentially every
/// pixel is fully-transparent black or fully-opaque black, treat the capture
/// as "PrintWindow didn't render this surface" and let the caller fall back
/// to Windows.Graphics.Capture.
///
/// We sample sparsely (every 64th pixel) so the heuristic is cheap even on
/// 4K windows. The threshold is intentionally aggressive — UWP apps return
/// all-zeros bitmaps, not just dark frames — so legitimate dark UI doesn't
/// trip the fallback.
fn is_mostly_black_bgra(bgra: &[u8]) -> bool {
    if bgra.len() < 16 {
        return true;
    }
    let pixel_count = bgra.len() / 4;
    if pixel_count == 0 {
        return true;
    }
    let stride = (pixel_count / 1024).max(1);
    let mut sampled = 0usize;
    let mut black = 0usize;
    for i in (0..pixel_count).step_by(stride) {
        let off = i * 4;
        // BGRA layout. We consider a pixel "black" when B+G+R == 0,
        // regardless of alpha — that's the all-zero pattern UWP /
        // DirectComposition leaves behind.
        if bgra[off] == 0 && bgra[off + 1] == 0 && bgra[off + 2] == 0 {
            black += 1;
        }
        sampled += 1;
    }
    // > 99.5% of sampled pixels are black → treat as failed render.
    sampled > 0 && (black * 200) >= (sampled * 199)
}

/// A successful WGC API call does not guarantee usable target pixels. Confirm
/// exact RGB-black rather than reusing the sampled PrintWindow heuristic: a
/// sparse bright mark in an otherwise black window is still a valid frame.
#[cfg(any(target_os = "windows", test))]
fn validate_wgc_frame(pixels: &[u8], width: u32, height: u32) -> Result<()> {
    let expected = (width as usize)
        .checked_mul(height as usize)
        .and_then(|count| count.checked_mul(4));
    if width == 0 || height == 0 || expected != Some(pixels.len()) {
        bail!("WGC returned invalid BGRA dimensions or buffer length");
    }
    if pixels
        .chunks_exact(4)
        .all(|pixel| pixel[0] == 0 && pixel[1] == 0 && pixel[2] == 0)
    {
        bail!("WGC returned an entirely RGB-black frame");
    }
    Ok(())
}

#[cfg(any(target_os = "windows", test))]
type Bounds = (i32, i32, i32, i32);

#[cfg(target_os = "windows")]
unsafe fn window_geometry(hwnd: HWND) -> Result<(FrameGeometry, Option<Bounds>)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let mut rect = RECT::default();
    GetWindowRect(hwnd, &mut rect)?;
    let geometry = FrameGeometry::from_bounds((rect.left, rect.top, rect.right, rect.bottom))
        .ok_or_else(|| anyhow::anyhow!("window has invalid bounds"))?;
    let mut dwm = RECT::default();
    let bounds = DwmGetWindowAttribute(
        hwnd,
        DWMWA_EXTENDED_FRAME_BOUNDS,
        &mut dwm as *mut _ as *mut _,
        std::mem::size_of::<RECT>() as u32,
    )
    .ok()
    .map(|_| (dwm.left, dwm.top, dwm.right, dwm.bottom));
    Ok((geometry, bounds))
}

/// Use the exact same crop validation for capture and pixel/element mapping.
#[cfg(target_os = "windows")]
pub(crate) fn window_capture_origin(hwnd: u64) -> Option<(i32, i32)> {
    let (geometry, dwm) = unsafe { window_geometry(HWND(hwnd as *mut _)) }.ok()?;
    let geometry = geometry.cropped(dwm);
    Some((geometry.left, geometry.top))
}

/// Normalize either documented whole-window or DWM-frame WGC dimensions to
/// the same inset frame used by GDI capture and bitmap_to_screen. Reject a
/// resize race or unknown surface rather than inventing a pixel origin.
#[cfg(any(target_os = "windows", test))]
fn normalize_wgc_frame(
    pixels: Vec<u8>,
    width: u32,
    height: u32,
    window: FrameGeometry,
    dwm: Option<Bounds>,
) -> Result<(Vec<u8>, u32, u32, FrameGeometry)> {
    validate_wgc_frame(&pixels, width, height)?;
    let matches =
        |frame: FrameGeometry| frame.width as u32 == width && frame.height as u32 == height;
    let source = if matches(window) {
        window
    } else {
        dwm.and_then(FrameGeometry::from_bounds)
            .filter(|frame| window.cropped(dwm) != window && matches(*frame))
            .ok_or_else(|| {
                anyhow::anyhow!("WGC frame dimensions do not match current window bounds")
            })?
    };
    let frame = source.cropped(dwm);
    if frame == source {
        return Ok((pixels, width, height, frame));
    }
    let x = (frame.left - source.left) as usize;
    let y = (frame.top - source.top) as usize;
    let stride = width as usize * 4;
    let crop_stride = frame.width as usize * 4;
    let mut cropped = vec![0; crop_stride * frame.height as usize];
    for row in 0..frame.height as usize {
        let start = (y + row) * stride + x * 4;
        cropped[row * crop_stride..(row + 1) * crop_stride]
            .copy_from_slice(&pixels[start..start + crop_stride]);
    }
    validate_wgc_frame(&cropped, frame.width as u32, frame.height as u32)?;
    Ok((cropped, frame.width as u32, frame.height as u32, frame))
}

#[cfg(target_os = "windows")]
fn screenshot_window_via_wgc_checked(hwnd: u64) -> Result<(Vec<u8>, u32, u32, FrameGeometry)> {
    let validate = |frame: (Vec<u8>, u32, u32)| {
        let (geometry, dwm) = unsafe { window_geometry(HWND(hwnd as *mut _)) }?;
        normalize_wgc_frame(frame.0, frame.1, frame.2, geometry, dwm)
    };
    let hardware = crate::wgc::screenshot_window_via_wgc(hwnd).and_then(validate);
    match hardware {
        Ok(frame) => Ok(frame),
        Err(error) => {
            if crate::input_refusal::refusal_from_error(&error).is_some() {
                return Err(error);
            }
            tracing::warn!(target: "cua-driver", "screenshot: hardware WGC unusable for hwnd 0x{hwnd:x}: {error}; retrying with software WARP.");
            crate::wgc::screenshot_window_via_wgc_software(hwnd)
                .and_then(validate)
                .map_err(|software| {
                    if crate::input_refusal::refusal_from_error(&software).is_some() {
                        software
                    } else {
                        anyhow::anyhow!(
                            "hardware WGC failed: {error}; software WGC failed: {software}"
                        )
                    }
                })
        }
    }
}

/// Resolve a window capture attempt with fail-closed Windows.Graphics.Capture
/// fallback, never falling back to a desktop/screen-region BitBlt that could
/// leak pixels from an occluding foreground window.
#[cfg(any(target_os = "windows", test))]
fn resolve_window_capture_fallback<T, F>(primary: Result<T>, wgc_fallback: F) -> Result<T>
where
    F: FnOnce() -> Result<T>,
{
    match primary {
        Ok(capture) => Ok(capture),
        Err(primary_error) => {
            if crate::input_refusal::refusal_from_error(&primary_error).is_some() {
                return Err(primary_error);
            }
            if primary_error.to_string().contains("minimized window") {
                return Err(primary_error);
            }
            wgc_fallback().map_err(|wgc_error| {
                if crate::input_refusal::refusal_from_error(&wgc_error).is_some() {
                    return wgc_error;
                }
                anyhow::anyhow!(
                    "{primary_error:#}; Windows.Graphics.Capture fallback failed: {wgc_error:#}"
                )
            })
        }
    }
}

/// Capture a window by HWND, returning raw PNG bytes.
#[cfg(target_os = "windows")]
pub fn screenshot_window_bytes(hwnd: u64) -> Result<Vec<u8>> {
    let (bytes, occluded) = screenshot_window_bytes_with_occlusion(hwnd)?;
    if occluded {
        bail!(
            "cannot capture occluded window 0x{hwnd:x}: screen-region fallback \
               contains covering-window pixels. Call bring_to_front with this \
               window_id and take a fresh snapshot, or use get_desktop_state."
        );
    }
    Ok(bytes)
}

/// Capture a window by HWND. Returns (png_bytes, occluded_flag).
///
/// Window capture uses PrintWindow(PW_RENDERFULLCONTENT) and
/// Windows.Graphics.Capture only (both read the target window's own
/// composited surface regardless of z-order) and fails closed if both fail,
/// so occluded_flag is always false.
#[cfg(target_os = "windows")]
pub fn screenshot_window_bytes_with_occlusion(hwnd: u64) -> Result<(Vec<u8>, bool)> {
    screenshot_window_mapped(hwnd).map(|(png, occluded, _)| (png, occluded))
}

/// Capture a window by HWND, returning raw BGRA8 pixels directly without PNG
/// encoding (used by zero-encode OCR and screenshot+OCR paths).
#[cfg(target_os = "windows")]
pub(crate) fn screenshot_window_bgra(hwnd: u64) -> Result<CapturedWindowBgra> {
    let (captured, occluded, _) = screenshot_window_bgra_mapped(hwnd)?;
    if occluded {
        bail!(
            "cannot capture occluded window 0x{hwnd:x}: screen-region fallback \
               contains covering-window pixels. Call bring_to_front with this \
               window_id and take a fresh snapshot, or use get_desktop_state."
        );
    }
    Ok(captured)
}

/// Capture a window by HWND as raw BGRA8 pixels together with its live frame
/// geometry, avoiding redundant PNG encode/decode when OCR also runs.
#[cfg(target_os = "windows")]
pub(crate) fn screenshot_window_bgra_with_geometry(
    hwnd: u64,
) -> Result<(
    CapturedWindowBgra,
    Option<cua_driver_core::window_basis::LiveFrame>,
)> {
    let (captured, _, geometry) = screenshot_window_bgra_mapped(hwnd)?;
    Ok((captured, geometry.map(|g| geometry_frame(g, None))))
}

#[cfg(target_os = "windows")]
fn geometry_frame(
    g: FrameGeometry,
    display_scale: Option<f64>,
) -> cua_driver_core::window_basis::LiveFrame {
    cua_driver_core::window_basis::LiveFrame {
        x: i64::from(g.left),
        y: i64::from(g.top),
        width: g.width as u32,
        height: g.height as u32,
        display_scale,
    }
}

/// Read the physical frame using the same crop rule as PrintWindow.
#[cfg(target_os = "windows")]
pub(crate) fn read_live_frame(hwnd: u64) -> Result<cua_driver_core::window_basis::LiveFrame> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let hwnd = HWND(hwnd as *mut _);
    unsafe {
        let mut rect = RECT::default();
        GetWindowRect(hwnd, &mut rect)?;
        let frame = FrameGeometry::from_bounds((rect.left, rect.top, rect.right, rect.bottom))
            .ok_or_else(|| anyhow::anyhow!("Window has invalid bounds"))?;
        let mut dwm = RECT::default();
        let bounds = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut dwm as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .ok()
        .map(|_| (dwm.left, dwm.top, dwm.right, dwm.bottom));
        let dpi = GetDpiForWindow(hwnd);
        if dpi == 0 {
            bail!("GetDpiForWindow failed");
        }
        Ok(geometry_frame(
            frame.cropped(bounds),
            Some(f64::from(dpi) / 96.0),
        ))
    }
}

/// Capture the final input point against the exact source frame. WGC supplies
/// no proven screen origin, so it cannot produce mapped click evidence yet.
#[cfg(target_os = "windows")]
pub(crate) fn screenshot_window_click_target(
    hwnd: u64,
    screen_x: i32,
    screen_y: i32,
) -> Option<(Vec<u8>, f64, f64)> {
    let (png, occluded, geometry) = screenshot_window_mapped(hwnd).ok()?;
    if occluded {
        return None;
    }
    let (x, y) = geometry?.local_point(screen_x, screen_y)?;
    Some((png, x, y))
}

#[cfg(target_os = "windows")]
fn screenshot_window_bgra_mapped(
    hwnd: u64,
) -> Result<(CapturedWindowBgra, bool, Option<FrameGeometry>)> {
    check_window_capture_eligibility(hwnd)?;
    // Issue #5783: `WS_EX_LAYERED` windows (the Wails floating ball is one)
    // are not drawn through the ordinary GDI window surface. Calling
    // PrintWindow on them drives the compositor into a path that kills the
    // whole process, so an Err-based fallback below cannot help after the
    // fact. Skip the PrintWindow attempt entirely for those windows and read
    // the composited pixels via WGC instead (still failing closed without
    // desktop-region fallback).
    let layered: bool = unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED,
        };
        let target = HWND(hwnd as *mut _);
        (GetWindowLongPtrW(target, GWL_EXSTYLE) as u32 & WS_EX_LAYERED.0) != 0
    };
    let primary = if layered {
        Err(anyhow::anyhow!(
            "skipping PrintWindow for WS_EX_LAYERED window 0x{hwnd:x}"
        ))
    } else {
        unsafe { screenshot_window_bgra_with_occlusion_unsafe(hwnd) }
    };
    resolve_window_capture_fallback(primary, || {
        let (pixels, width, height, geometry) = screenshot_window_via_wgc_checked(hwnd)?;
        Ok((
            CapturedWindowBgra {
                bgra: pixels,
                width,
                height,
            },
            false,
            Some(geometry),
        ))
    })
}

#[cfg(target_os = "windows")]
fn screenshot_window_mapped(hwnd: u64) -> Result<(Vec<u8>, bool, Option<FrameGeometry>)> {
    let (captured, occluded, geometry) = screenshot_window_bgra_mapped(hwnd)?;
    let png = cua_driver_core::image_utils::encode_bgra_to_png(
        &captured.bgra,
        captured.width,
        captured.height,
    )?;
    Ok((png, occluded, geometry))
}

/// Capture a window by HWND, returning (base64_png, width, height).
#[cfg(target_os = "windows")]
pub fn screenshot_window(hwnd: u64) -> Result<(String, u32, u32)> {
    let png_bytes = screenshot_window_bytes(hwnd)?;
    let (w, h) = {
        if png_bytes.len() < 24 {
            bail!("PNG too small");
        }
        let w = u32::from_be_bytes([png_bytes[16], png_bytes[17], png_bytes[18], png_bytes[19]]);
        let h = u32::from_be_bytes([png_bytes[20], png_bytes[21], png_bytes[22], png_bytes[23]]);
        (w, h)
    };
    Ok((BASE64.encode(&png_bytes), w, h))
}

/// Capture a window that fully covers one monitor straight from the display
/// output via DXGI Desktop Duplication.
///
/// A fullscreen, flip-model Direct3D swap chain (the presentation mode Unity /
/// Unreal games use) is scanned out by the display controller instead of being
/// composed into the window's DWM redirection surface. DWM keeps only an old
/// composed copy, so PrintWindow — and a BitBlt from the window DC — can return
/// a stale frame while the display keeps updating. Desktop Duplication reads
/// the real display image.
///
/// The monitor image is cropped to the same DWM frame the other paths return,
/// so `bitmap_to_screen` maps its pixels. Returns `None` unless the target is
/// shown, unmoved and uncovered both before and after the capture, it covers
/// exactly one monitor, and duplication succeeds, so the caller keeps the
/// PrintWindow / WGC ladder for every other case.
#[cfg(target_os = "windows")]
unsafe fn screenshot_via_dxgi_duplication(
    hwnd: HWND,
) -> Option<(Vec<u8>, i32, i32, FrameGeometry)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    use windows::Win32::Foundation::RECT;

    let (window, dwm) = window_geometry(hwnd).ok()?;
    let frame = window.cropped(dwm);
    let window_rect = RECT {
        left: window.left,
        top: window.top,
        right: window.left + window.width,
        bottom: window.top + window.height,
    };
    if !covers_its_monitor(hwnd, window_rect) {
        return None;
    }
    let captured = capture_excluding_overlays(&crate::overlay::CaptureExcluder, |overlay| {
        let overlay = overlay.map(|hidden| HWND(hidden.hwnd() as *mut _));
        if !duplication_shows_target(hwnd, frame, overlay) {
            anyhow::bail!("the window is hidden, moved or covered");
        }
        let captured = crate::dxgi_duplication::capture_output_covered_by(window_rect)?;
        if !duplication_shows_target(hwnd, frame, overlay) {
            anyhow::bail!("the window was hidden, moved or covered during the capture");
        }
        Ok((captured, ResidualCheck::Clean))
    });
    let captured = match captured {
        Ok((captured, _)) => captured,
        Err(error) => {
            tracing::debug!(
                target: "cua-driver",
                "screenshot: DXGI Desktop Duplication fast path unavailable: {error:#}"
            );
            return None;
        }
    };
    let monitor = FrameGeometry::from_bounds((
        captured.desktop_rect.left,
        captured.desktop_rect.top,
        captured.desktop_rect.right,
        captured.desktop_rect.bottom,
    ))?;
    let pixels = crop_bgra(
        &captured.bgra,
        captured.width,
        captured.height,
        monitor,
        frame,
    )?;
    tracing::debug!(
        target: "cua-driver",
        "screenshot: captured window via DXGI Desktop Duplication ({}x{})",
        frame.width,
        frame.height
    );
    Some((pixels, frame.width, frame.height, frame))
}

/// Cut `frame` (screen coordinates) out of a tightly packed BGRA image of
/// `source`. `None` when the image is not `source`-sized or `frame` is not
/// inside it.
#[cfg(any(target_os = "windows", test))]
fn crop_bgra(
    pixels: &[u8],
    width: u32,
    height: u32,
    source: FrameGeometry,
    frame: FrameGeometry,
) -> Option<Vec<u8>> {
    if source.width as u32 != width
        || source.height as u32 != height
        || pixels.len() != width as usize * height as usize * 4
    {
        return None;
    }
    let x = usize::try_from(frame.left.checked_sub(source.left)?).ok()?;
    let y = usize::try_from(frame.top.checked_sub(source.top)?).ok()?;
    let frame_width = frame.width as usize;
    let frame_height = frame.height as usize;
    if x + frame_width > width as usize || y + frame_height > height as usize {
        return None;
    }
    let stride = width as usize * 4;
    let mut cropped = Vec::with_capacity(frame_width * frame_height * 4);
    for row in y..y + frame_height {
        let start = row * stride + x * 4;
        cropped.extend_from_slice(&pixels[start..start + frame_width * 4]);
    }
    Some(cropped)
}

/// True when a display image of `frame` shows `target`: the target is an
/// opaque top-level window that is visible, not minimized or cloaked, still
/// has `frame` as its DWM frame, and no shown window above it in z-order
/// overlaps `frame`. Only `overlay`, the
/// Driver's cursor overlay while it is excluded from capture, is not counted.
#[cfg(target_os = "windows")]
unsafe fn duplication_shows_target(
    target: HWND,
    frame: FrameGeometry,
    overlay: Option<HWND>,
) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetAncestor, GetWindow, GetWindowRect, GA_ROOT, GW_HWNDPREV,
    };

    // A child window can be clipped by its parent or covered by a sibling,
    // which the z-order walk below does not see; only top-level windows.
    let root = GetAncestor(target, GA_ROOT);
    if root != target
        || !window_is_shown(root)
        || !window_is_opaque(root)
        || window_geometry(target)
            .map(|(window, dwm)| window.cropped(dwm))
            .ok()
            != Some(frame)
    {
        return false;
    }
    let mut above = GetWindow(root, GW_HWNDPREV).ok();
    while let Some(window) = above.filter(|window| !window.is_invalid()) {
        above = GetWindow(window, GW_HWNDPREV).ok();
        if Some(window) == overlay || !window_is_shown(window) {
            continue;
        }
        let mut rect = RECT::default();
        if GetWindowRect(window, &mut rect).is_err()
            || (rect.left.max(frame.left) < rect.right.min(frame.left + frame.width)
                && rect.top.max(frame.top) < rect.bottom.min(frame.top + frame.height))
        {
            return false;
        }
    }
    true
}

/// True when `window_rect` covers the whole monitor nearest `hwnd`, the only
/// shape duplication can serve, so other windows skip the overlay exclusion.
#[cfg(target_os = "windows")]
unsafe fn covers_its_monitor(hwnd: HWND, window_rect: windows::Win32::Foundation::RECT) -> bool {
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };

    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    GetMonitorInfoW(MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST), &mut info).as_bool()
        && crate::dxgi_duplication::rect_covers(window_rect, info.rcMonitor)
}

/// False for a layered or DirectComposition (no redirection bitmap) window, or
/// one with a window region: the display shows whatever lies beneath its
/// transparent or cut-away parts.
#[cfg(target_os = "windows")]
unsafe fn window_is_opaque(window: HWND) -> bool {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetWindowRgnBox, RGN_ERROR};
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOREDIRECTIONBITMAP,
    };

    // RGN_ERROR is the only result for a window with no region set; an
    // empty region (NULLREGION) shows nothing of the window at all.
    let mut region = RECT::default();
    let transparent_capable = WS_EX_LAYERED.0 | WS_EX_NOREDIRECTIONBITMAP.0;
    GetWindowLongPtrW(window, GWL_EXSTYLE) as u32 & transparent_capable == 0
        && GetWindowRgnBox(window, &mut region) == RGN_ERROR
}

/// True when `window` is visible, not minimized and not cloaked by DWM.
#[cfg(target_os = "windows")]
unsafe fn window_is_shown(window: HWND) -> bool {
    use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
    use windows::Win32::UI::WindowsAndMessaging::{IsIconic, IsWindowVisible};

    let mut cloaked = 0u32;
    IsWindowVisible(window).as_bool()
        && !IsIconic(window).as_bool()
        && DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
        && cloaked == 0
}

#[cfg(target_os = "windows")]
unsafe fn screenshot_window_bgra_with_occlusion_unsafe(
    hwnd: u64,
) -> Result<(CapturedWindowBgra, bool, Option<FrameGeometry>)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

    let hwnd_raw = hwnd;
    let hwnd = HWND(hwnd as *mut _);

    // Bail loudly on minimized (iconic) windows BEFORE attempting any
    // capture path. On Windows, `GetWindowRect` on an iconic HWND returns
    // the off-screen "iconic position" (typically `(-32000, -32000,
    // -31840, -31972)` i.e. w=160, h=28, both positive) and `PrintWindow`
    // paints nothing into the bitmap. The result is a heavily-compressed
    // all-black ~28x160 PNG (~300 bytes) that an upstream agent can't tell
    // apart from a real "blank screen" capture — wasting model turns
    // retrying against a window that's literally minimized to the taskbar.
    //
    // The WGC sibling path at `wgc.rs:58` already short-circuits this case;
    // the GDI/PrintWindow fallback below + the screen-region BitBlt fallback
    // both happily produced the degenerate PNG. Guarding here covers both
    // and matches the WGC error shape so callers can `list_windows` and
    // restore the window before retrying.
    if IsIconic(hwnd).as_bool() {
        bail!(
            "cannot capture minimized window 0x{hwnd_raw:x}: it has no \
             rendered content. Call bring_to_front with this window_id to \
             restore it first. The PrintWindow GDI path and the screen-region \
             BitBlt fallback both return an all-black bitmap for iconic \
             windows."
        );
    }

    // A fullscreen, flip-model Direct3D window (games) bypasses DWM
    // composition: it is scanned out directly by the display controller, so
    // DWM's copy of the window stays frozen at the last composed frame.
    // PrintWindow and a BitBlt from the window DC then return that stale frame
    // while the screen keeps updating. Capture the real display image first.
    if let Some((pixels, w, h, geometry)) = screenshot_via_dxgi_duplication(hwnd) {
        return Ok((
            CapturedWindowBgra {
                bgra: pixels,
                width: w as u32,
                height: h as u32,
            },
            false,
            Some(geometry),
        ));
    }

    // CUA-542 routing: for known XAML / WinUI3 / UWP targets, the
    // PrintWindow GDI path returns black (DirectComposition isn't in
    // the GDI back-buffer). We try Windows.Graphics.Capture (WGC)
    // first — that's the only API that returns the target's actual
    // composited pixels even when it's occluded by another window
    // (the Calculator-behind-terminal regression captured in the
    // autonomous-test journal). On WGC failure, fall through to PrintWindow
    // (which fails closed below if the surface is mostly-black).
    if crate::input::is_xaml_host_hwnd(hwnd_raw) {
        match screenshot_window_via_wgc_checked(hwnd_raw) {
            Ok((pixels, w, h, geometry)) => {
                return Ok((
                    CapturedWindowBgra {
                        bgra: pixels,
                        width: w,
                        height: h,
                    },
                    false, // WGC reads target's own pixels — never occluded by definition
                    Some(geometry),
                ));
            }
            Err(e) => {
                if crate::input_refusal::refusal_from_error(&e).is_some() {
                    return Err(e);
                }
                tracing::warn!(
                    target: "cua-driver",
                    "screenshot: WGC failed for XAML target hwnd 0x{hwnd_raw:x}: {e}; \
                     falling back to PrintWindow."
                );
            }
        }
    }

    // Size the capture buffer to the WHOLE window (GetWindowRect), not
    // just the client area (GetClientRect). PrintWindow draws the entire
    // window at 1:1 starting at (0,0) — if the buffer is sized to the
    // client area only, anything in the non-client region clips. The
    // surprising case is VCL/SAL dialogs (LibreOffice's "Document
    // Recovery", any of its Confirmation modals): VCL puts the bottom
    // button strip OUTSIDE the standard Win32 client area, so a
    // client-sized buffer loses the Save/Cancel/OK row at the bottom.
    // Window-sized buffer captures title bar + body + non-client trim
    // correctly.
    //
    // Under Per-Monitor V2 DPI awareness, GetWindowRect returns PHYSICAL
    // pixels — the same unit GetWindowDC and PrintWindow/BitBlt work in.
    // Use the dimensions as-is; scaling by DPI/96 would allocate an
    // oversized bitmap with the content in its top-left corner and a
    // black margin around it (issue #1879). It also kept the
    // DWMWA_EXTENDED_FRAME_BOUNDS crop below (physical pixels) from
    // matching the bitmap.
    let mut win_rect = RECT::default();
    GetWindowRect(hwnd, &mut win_rect)?;
    let geometry =
        FrameGeometry::from_bounds((win_rect.left, win_rect.top, win_rect.right, win_rect.bottom))
            .ok_or_else(|| anyhow::anyhow!("Window has invalid bounds"))?;
    let w = geometry.width;
    let h = geometry.height;

    let screen_dc = GetWindowDC(Some(hwnd));
    let mem_dc = CreateCompatibleDC(Some(screen_dc));
    let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
    let old_bitmap = SelectObject(mem_dc, bitmap.into());

    let pw_ok = PrintWindow(hwnd, mem_dc, PW_RENDERFULLCONTENT);
    if !pw_ok.as_bool() {
        SelectObject(mem_dc, old_bitmap);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(Some(hwnd), screen_dc);
        bail!("PrintWindow(PW_RENDERFULLCONTENT) failed for hwnd 0x{hwnd_raw:x}");
    }

    // Compute the DWM-extended-frame bounds. On Win10+ the OS draws an
    // invisible drop-shadow margin around every top-level window that
    // GetWindowRect counts in its dimensions but PrintWindow does NOT
    // actually paint into — leaving a black trim around the body in the
    // captured bitmap (except the title bar, which spans the full width
    // and so doesn't pick up the artifact). DWMWA_EXTENDED_FRAME_BOUNDS
    // returns the rectangle WITHOUT the shadow margin. We compute the
    // offsets relative to GetWindowRect and crop the bitmap below.
    //
    // Best-effort: if the DWM call fails (e.g. very old Windows, hooked
    // by some shell extension), we keep the full-window bitmap as-is —
    // user sees a small dark border but no clipping.
    let dwm_rect: Option<RECT> = {
        use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_EXTENDED_FRAME_BOUNDS};
        let mut r = RECT::default();
        let hr = DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut r as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        );
        hr.ok().map(|_| r)
    };

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w,
            biHeight: -h,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            biSizeImage: (w * h * 4) as u32,
            ..Default::default()
        },
        bmiColors: [RGBQUAD::default(); 1],
    };

    let pixel_count = (w * h) as usize;
    let mut pixels = vec![0u8; pixel_count * 4];
    SelectObject(mem_dc, old_bitmap);
    let ok = GetDIBits(
        mem_dc,
        bitmap,
        0,
        h as u32,
        Some(pixels.as_mut_ptr() as *mut _),
        &mut bmi,
        DIB_RGB_COLORS,
    );

    let _ = DeleteObject(bitmap.into());
    let _ = DeleteDC(mem_dc);
    ReleaseDC(Some(hwnd), screen_dc);

    if ok != h {
        bail!("window capture: GetDIBits copied {ok} of {h} scanlines");
    }

    // Crop the bitmap to the DWM extended-frame bounds (computed above)
    // to remove the invisible-shadow margin PrintWindow doesn't paint.
    // Skipped on the DWM-failed branch — caller sees a thin dark trim
    // around the body but the body itself is intact.
    //
    // INSET: DWMWA_EXTENDED_FRAME_BOUNDS reports the rect WITHOUT the
    // invisible shadow margin, but Win11 dialogs paint a 1-2 px dark
    // stroke at the rounded-corner edge that ends up at the very edge
    // of the DWM-extended-frame rect. The visual artifact is a thin
    // black hairline along (typically) the bottom or right edge of the
    // captured bitmap. A 1-px inset on each side removes the hairline
    // without losing actual UI content — anything that close to the
    // edge is window-frame chrome, not content.
    let cropped_geometry =
        geometry.cropped(dwm_rect.map(|dwm| (dwm.left, dwm.top, dwm.right, dwm.bottom)));
    let (pixels, w, h) = if cropped_geometry != geometry {
        let off_x = cropped_geometry.left - geometry.left;
        let off_y = cropped_geometry.top - geometry.top;
        let crop_w = cropped_geometry.width;
        let crop_h = cropped_geometry.height;
        let stride_full = (w * 4) as usize;
        let stride_crop = (crop_w * 4) as usize;
        let mut cropped = vec![0u8; (crop_w * crop_h * 4) as usize];
        for row in 0..crop_h as usize {
            let src_row = (off_y as usize + row) * stride_full + (off_x as usize) * 4;
            let dst_row = row * stride_crop;
            cropped[dst_row..dst_row + stride_crop]
                .copy_from_slice(&pixels[src_row..src_row + stride_crop]);
        }
        (cropped, crop_w, crop_h)
    } else {
        (pixels, w, h)
    };

    // CUA-542: detect the all-black bitmap PrintWindow returns for
    // DirectComposition-backed UWP / WinUI3 surfaces and recover via WGC
    // (occlusion-immune). If WGC also fails, fail closed instead of falling
    // back to a screen-region BitBlt that would capture an occluding window.
    let mostly_black = is_mostly_black_bgra(&pixels);
    if mostly_black {
        match screenshot_window_via_wgc_checked(hwnd_raw) {
            Ok((alt_pixels, w, h, geometry)) => {
                return Ok((
                    CapturedWindowBgra {
                        bgra: alt_pixels,
                        width: w,
                        height: h,
                    },
                    false,
                    Some(geometry),
                ));
            }
            // The caller retries WGC and reports its error alongside this cause.
            Err(e) => {
                if crate::input_refusal::refusal_from_error(&e).is_some() {
                    return Err(e);
                }
                bail!("PrintWindow returned a mostly-black bitmap for hwnd 0x{hwnd_raw:x}");
            }
        }
    }

    // PrintWindow itself reads from the target's own DC, so the bitmap
    // we return here is the target's pixels even when occluded — no
    // occluded warning needed on this path.
    Ok((
        CapturedWindowBgra {
            bgra: pixels,
            width: w as u32,
            height: h as u32,
        },
        false,
        (!mostly_black).then_some(cropped_geometry),
    ))
}

// NOTE: previously this module carried a hand-rolled
// `write_uncompressed_png` + `write_png_chunk` + `zlib_store` +
// `adler32` + `crc32_ieee` (~110 lines) plus a local
// `encode_bgra_to_png` that used them. All of that is replaced by
// `cua_driver_core::image_utils::encode_bgra_to_png` which goes through
// the `image` crate's PNG encoder — already a workspace dep,
// produces ~5x smaller files than the uncompressed-store path.
//
// Same extraction applies to the four pub helpers below
// (`png_bytes_to_jpeg`, `resize_png_if_needed`, `crosshair_png_bytes`,
// `png_dimensions_pub`). They're now thin re-exports of the shared
// `cua_driver_core::image_utils::*` so all three platform crates call the
// same code. See `CUA_DRIVER_RS_DEDUP_AUDIT.md` for the full audit.

/// Capture the primary display (full screen), returning raw PNG bytes.
#[cfg(target_os = "windows")]
pub fn screenshot_display_bytes() -> Result<Vec<u8>> {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_CXSCREEN, SM_CYSCREEN};
        // Under Per-Monitor V2 DPI awareness, GetSystemMetrics returns
        // PHYSICAL pixels — the same unit BitBlt captures in. Scaling by
        // DPI/96 would allocate an oversized bitmap with black margins
        // (issue #1879).
        let w = GetSystemMetrics(SM_CXSCREEN);
        let h = GetSystemMetrics(SM_CYSCREEN);
        if w <= 0 || h <= 0 {
            bail!("Could not get screen metrics");
        }
        // Fullscreen flip-model Direct3D content is scanned out without
        // passing through DWM's redirection surface, so the GDI BitBlt below
        // can return a stale desktop image. When the foreground window covers
        // the primary monitor, prefer the real display image via DXGI Desktop
        // Duplication. Any other desktop is composed by DWM and goes straight
        // to BitBlt, so it does not wait on duplication for a presented frame.
        use windows::Win32::Foundation::RECT;
        use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowRect};
        let primary_rect = RECT {
            left: 0,
            top: 0,
            right: w,
            bottom: h,
        };
        let mut foreground_rect = RECT::default();
        let fullscreen_foreground = GetWindowRect(GetForegroundWindow(), &mut foreground_rect)
            .is_ok()
            && crate::dxgi_duplication::rect_covers(foreground_rect, primary_rect);
        if let Some(captured) = fullscreen_foreground
            .then(|| crate::dxgi_duplication::capture_output_covered_by(primary_rect).ok())
            .flatten()
        {
            if captured.width as i32 == w && captured.height as i32 == h {
                return cua_driver_core::image_utils::encode_bgra_to_png(
                    &captured.bgra,
                    captured.width,
                    captured.height,
                );
            }
        }
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            bail!("GetDC(NULL) returned an invalid desktop DC");
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            bail!("CreateCompatibleDC returned an invalid memory DC");
        }
        let bitmap = CreateCompatibleBitmap(screen_dc, w, h);
        if bitmap.is_invalid() {
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            bail!("CreateCompatibleBitmap returned an invalid bitmap");
        }
        let old_bitmap = SelectObject(mem_dc, bitmap.into());
        if old_bitmap.is_invalid() {
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(mem_dc);
            ReleaseDC(None, screen_dc);
            bail!("SelectObject failed to select the capture bitmap");
        }
        let blt_result = BitBlt(mem_dc, 0, 0, w, h, Some(screen_dc), 0, 0, SRCCOPY);
        let mut bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (w * h * 4) as u32,
                ..Default::default()
            },
            bmiColors: [RGBQUAD::default(); 1],
        };
        let mut pixels = vec![0u8; (w * h * 4) as usize];
        SelectObject(mem_dc, old_bitmap);
        let ok = GetDIBits(
            mem_dc,
            bitmap,
            0,
            h as u32,
            Some(pixels.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        );
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
        if let Err(error) = blt_result {
            // A locked PC or a disconnected Remote Desktop session: say which.
            if let Some(why) = crate::diagnostics::desktop_unavailable() {
                bail!("{} (BitBlt: {error})", why.message());
            }
            bail!("desktop capture: BitBlt failed: {error}");
        }
        if ok != h {
            bail!("desktop capture: GetDIBits copied {ok} of {h} scanlines");
        }
        cua_driver_core::image_utils::encode_bgra_to_png(&pixels, w as u32, h as u32)
    }
}

/// Capture the primary display for the agent, with the Driver's own cursor
/// overlay kept out of the pixels, and report how that went.
#[cfg(target_os = "windows")]
pub fn screenshot_display_bytes_excluding_overlay() -> Result<(
    Vec<u8>,
    cursor_overlay::capture_exclusion::AgentOverlayCapture,
)> {
    use cursor_overlay::capture_exclusion::{capture_excluding_overlays, ResidualCheck};
    capture_excluding_overlays(&crate::overlay::CaptureExcluder, |_| {
        Ok((screenshot_display_bytes()?, ResidualCheck::Clean))
    })
}

/// Capture primary display, returning (base64_png, width, height).
#[cfg(target_os = "windows")]
pub fn screenshot_display() -> Result<(String, u32, u32)> {
    let png_bytes = screenshot_display_bytes()?;
    let (w, h) = cua_driver_core::image_utils::png_dimensions(&png_bytes)?;
    Ok((BASE64.encode(&png_bytes), w, h))
}

// PNG/JPEG/resize/crosshair helpers — re-exports of the shared
// `cua_driver_core::image_utils` module. The previous file-local copies were
// near-identical to the macOS and Linux versions; the dedup-audit
// (2026-05) moved them all to one place.

/// Convert PNG bytes to JPEG at the given quality (1–95).
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::png_bytes_to_jpeg(png_bytes, quality)
}

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
/// If `max_dim == 0` or the image already fits, returns a copy of the
/// original bytes unchanged.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::resize_png_if_needed(png_bytes, max_dim)
}

/// Draw a red crosshair at pixel (cx, cy) on a PNG image and return
/// modified PNG bytes. Used by recording's click-marker callback to
/// produce click.png.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    cua_driver_core::image_utils::crosshair_png_bytes(png_bytes, cx, cy)
}

/// Parse width and height from a PNG IHDR chunk.
///
/// Suffixed `_pub` because an older private `png_dimensions` predated
/// the `_pub` export; the public alias is what callers use today.
pub fn png_dimensions_pub(data: &[u8]) -> Result<(u32, u32)> {
    cua_driver_core::image_utils::png_dimensions(data)
}

#[cfg(test)]
mod capture_fallback_tests {
    use super::{is_mostly_black_bgra, resolve_window_capture_fallback};

    #[test]
    fn mostly_black_detector_flags_all_zero_bgra_and_keeps_lit_frames() {
        let black = vec![0u8; 64 * 64 * 4];
        assert!(is_mostly_black_bgra(&black));

        let mut lit = vec![0u8; 64 * 64 * 4];
        for pixel in lit.chunks_exact_mut(4).take(128) {
            pixel[0] = 0x40;
            pixel[1] = 0x80;
            pixel[2] = 0xC0;
            pixel[3] = 0xFF;
        }
        assert!(!is_mostly_black_bgra(&lit));
    }

    #[test]
    fn window_capture_fallback_fails_closed_when_primary_and_wgc_fail() {
        let err = resolve_window_capture_fallback::<(Vec<u8>, bool), _>(
            Err(anyhow::anyhow!(
                "PrintWindow(PW_RENDERFULLCONTENT) failed for hwnd 0x1234"
            )),
            || Err(anyhow::anyhow!("WGC unavailable")),
        )
        .unwrap_err();
        for msg in [err.to_string(), format!("{err:#}")] {
            assert!(msg.contains("PrintWindow(PW_RENDERFULLCONTENT) failed"));
            assert!(msg.contains("Windows.Graphics.Capture fallback failed: WGC unavailable"));
            assert!(!msg.contains("screen-region"));
            assert!(!msg.contains("desktop-region"));
        }
    }

    #[test]
    fn window_capture_fallback_short_circuits_minimized_windows_without_calling_wgc() {
        let mut wgc_called = false;
        let err = resolve_window_capture_fallback::<(Vec<u8>, bool), _>(
            Err(anyhow::anyhow!("cannot capture minimized window 0x1234")),
            || {
                wgc_called = true;
                Ok((vec![1, 2, 3], false))
            },
        )
        .unwrap_err();
        assert!(!wgc_called);
        assert!(err.to_string().contains("minimized window"));
    }
}

#[cfg(test)]
fn monitors_cover(target: Bounds, monitors: &[Bounds]) -> bool {
    let (left, top, right, bottom) = target;
    if left >= right || top >= bottom {
        return false;
    }
    let clipped: Vec<Bounds> = monitors
        .iter()
        .map(|&(l, t, r, b)| (l.max(left), t.max(top), r.min(right), b.min(bottom)))
        .filter(|&(l, t, r, b)| l < r && t < b)
        .collect();
    let edges = |pick: fn(&Bounds) -> [i32; 2], low: i32, high: i32| {
        let mut edges: Vec<i32> = clipped.iter().flat_map(pick).collect();
        edges.extend([low, high]);
        edges.sort_unstable();
        edges.dedup();
        edges
    };
    let xs = edges(|r| [r.0, r.2], left, right);
    let ys = edges(|r| [r.1, r.3], top, bottom);
    xs.windows(2).all(|x| {
        ys.windows(2).all(|y| {
            clipped
                .iter()
                .any(|&(l, t, r, b)| l <= x[0] && x[1] <= r && t <= y[0] && y[1] <= b)
        })
    })
}

#[cfg(test)]
mod duplication_crop_tests {
    use super::{crop_bgra, FrameGeometry};

    fn geometry(left: i32, top: i32, right: i32, bottom: i32) -> FrameGeometry {
        FrameGeometry::from_bounds((left, top, right, bottom)).unwrap()
    }

    #[test]
    fn crop_keeps_the_dwm_frame_of_a_monitor_on_the_left() {
        // A 4x3 monitor at x = -4 whose pixel bytes are its index; the frame
        // is the 1 px inset DWM crop that bitmap_to_screen maps from.
        let monitor = geometry(-4, 0, 0, 3);
        let pixels: Vec<u8> = (0..12u8).flat_map(|i| [i; 4]).collect();
        let cropped = crop_bgra(&pixels, 4, 3, monitor, geometry(-3, 1, -1, 2)).unwrap();
        assert_eq!(cropped, [[5u8; 4], [6u8; 4]].concat());
    }

    #[test]
    fn crop_rejects_a_frame_outside_the_monitor_or_a_mismatched_image() {
        let monitor = geometry(0, 0, 4, 3);
        let pixels = vec![0u8; 4 * 3 * 4];
        assert_eq!(
            crop_bgra(&pixels, 4, 3, monitor, geometry(-1, 0, 4, 3)),
            None
        );
        assert_eq!(
            crop_bgra(&pixels, 4, 3, monitor, geometry(0, 0, 5, 3)),
            None
        );
        assert_eq!(
            crop_bgra(&pixels, 5, 3, monitor, geometry(0, 0, 4, 3)),
            None
        );
    }
}

#[cfg(test)]
mod wgc_validation_tests {
    use super::{monitors_cover, normalize_wgc_frame, validate_wgc_frame, FrameGeometry};

    #[test]
    fn screen_region_must_lie_on_real_monitors() {
        // A 1920x1080 primary beside a 1280x1024 secondary that starts 200 px
        // lower leaves a gap above the secondary inside the virtual screen.
        let monitors = [(0, 0, 1920, 1080), (1920, 200, 3200, 1224)];
        assert!(monitors_cover((100, 100, 900, 700), &monitors));
        assert!(monitors_cover((1800, 300, 2200, 900), &monitors));
        assert!(!monitors_cover((1800, 100, 2200, 600), &monitors));
        assert!(!monitors_cover((-10, 100, 500, 600), &monitors));
        assert!(!monitors_cover((100, 100, 900, 700), &[]));
    }

    #[test]
    fn overlapping_monitors_neither_double_count_nor_hide_a_gap() {
        // A mirroring pseudo-monitor duplicates the primary's rectangle.
        let mirrored = [(0, 0, 1920, 1080), (0, 0, 1920, 1080)];
        assert!(monitors_cover((100, 100, 900, 700), &mirrored));
        // The doubled 920 px overlap must not stand in for the 920 px strip
        // right of x = 1920 that no monitor covers.
        assert!(!monitors_cover((1000, 100, 2840, 600), &mirrored));
        assert!(monitors_cover(
            (500, 100, 1500, 600),
            &[(0, 0, 1200, 1080), (800, 0, 1920, 1080)]
        ));
    }

    #[test]
    fn black_frames_do_not_depend_on_alpha() {
        assert_eq!(
            validate_wgc_frame(&[0, 0, 0, 0, 0, 0, 0, 255], 2, 1)
                .unwrap_err()
                .to_string(),
            "WGC returned an entirely RGB-black frame"
        );
    }

    #[test]
    fn sparse_nonblack_content_is_preserved() {
        let mut pixels = vec![0; 4096 * 4];
        pixels[4 * 2049 + 2] = 1;
        assert!(validate_wgc_frame(&pixels, 64, 64).is_ok());
    }

    #[test]
    fn malformed_frames_are_rejected() {
        for (pixels, width, height) in [
            (&[][..], 0, 0),
            (&[1, 2, 3][..], 1, 1),
            (&[1, 2, 3, 4][..], 2, 1),
            (&[][..], u32::MAX, u32::MAX),
        ] {
            assert_eq!(
                validate_wgc_frame(pixels, width, height)
                    .unwrap_err()
                    .to_string(),
                "WGC returned invalid BGRA dimensions or buffer length"
            );
        }
    }

    #[test]
    fn whole_window_and_dwm_frames_share_the_input_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let dwm = Some((102, 200, 106, 205));
        for (width, height, first_pixel) in [(8, 6, 12), (4, 5, 6)] {
            let pixels = (0..width * height)
                .flat_map(|index| [index as u8 + 1, 0, 0, 255])
                .collect();
            let (pixels, width, height, geometry) =
                normalize_wgc_frame(pixels, width, height, window, dwm).unwrap();
            assert_eq!((width, height), (2, 3));
            assert_eq!((geometry.left, geometry.top), (103, 201));
            assert_eq!(&pixels[..4], &[first_pixel, 0, 0, 255]);
            assert_eq!(geometry.local_point(103, 201), Some((0.0, 0.0)));
        }
    }

    #[test]
    fn unknown_wgc_dimensions_do_not_invent_an_origin() {
        let window = FrameGeometry::from_bounds((100, 200, 108, 206)).unwrap();
        let error = normalize_wgc_frame(vec![255; 3 * 2 * 4], 3, 2, window, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            "WGC frame dimensions do not match current window bounds"
        );
    }

    #[test]
    fn colored_border_does_not_hide_black_capture_content() {
        let window = FrameGeometry::from_bounds((0, 0, 5, 5)).unwrap();
        let mut pixels = vec![0; 5 * 5 * 4];
        pixels[0] = 1;
        let error = normalize_wgc_frame(pixels, 5, 5, window, Some((0, 0, 5, 5))).unwrap_err();
        assert_eq!(
            error.to_string(),
            "WGC returned an entirely RGB-black frame"
        );
    }
}
