// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Text grounding from window pixels when the accessibility tree has no node
//! for the text an agent wants to act on (custom-drawn surfaces, canvas
//! content, images of text).
//!
//! The Windows path captures the window, runs the system optical character
//! recognizer (`Windows.Media.Ocr`) over the bitmap, ranks the recognized words
//! and phrases against a query and returns each match's centre as `[x, y]` in
//! window-screenshot pixel space, the same space as the window screenshot.
//!
//! A coordinate is only useful while the window still looks the way it did
//! when it was captured. The window's identity, bounds, DPI and minimized
//! state are therefore fingerprinted before capture and again after
//! recognition, and any change rejects the result ([`verify_ocr_window_stability`])
//! instead of returning coordinates that may point at something else.
//!
//! Ranking, scaling and the stability comparison are pure and tested on every
//! host.

/// Axis-aligned box in bitmap pixels, origin top-left.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OcrRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl OcrRect {
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    /// Smallest box covering both boxes.
    pub fn union(&self, other: &OcrRect) -> OcrRect {
        let left = self.x.min(other.x);
        let top = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        OcrRect {
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
        }
    }
}

/// One recognized word.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrWord {
    pub text: String,
    pub rect: OcrRect,
}

/// One recognized line, words in reading order.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrLine {
    pub words: Vec<OcrWord>,
}

/// How closely a candidate matched the query; higher is better.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum OcrMatchKind {
    /// The query occurs inside the candidate.
    Substring = 1,
    /// The candidate starts with the query.
    Prefix = 2,
    /// The candidate equals the query after normalization.
    Exact = 3,
}

/// A word or run of consecutive words in one line that matched the query.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrMatch {
    /// The matched words as recognized, joined by single spaces.
    pub text: String,
    /// Box covering the matched words.
    pub rect: OcrRect,
    /// Centre of `rect`, rounded to whole pixels.
    pub center: [i32; 2],
    pub kind: OcrMatchKind,
    pub line_index: usize,
    /// First matched word in the line.
    pub word_start: usize,
    /// One past the last matched word in the line.
    pub word_end: usize,
}

/// Lowercase and strip punctuation around a token, so "Save:" and "(save)"
/// both read as "save". Inner punctuation ("e-mail", "3.5") is kept.
fn normalize_token(token: &str) -> String {
    token
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_lowercase()
}

fn normalize_query(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(normalize_token)
        .filter(|token| !token.is_empty())
        .collect()
}

/// Rank every word and run of consecutive words in a line against `query`.
///
/// Matching ignores case, surrounding punctuation and whitespace runs. A
/// candidate is a run of at most as many words as the query has, so a phrase
/// query can match across word boxes, and its box is the union of those
/// words. Results are ordered by match kind (exact, prefix, substring), then
/// by tightness (fewest extra characters), then in reading order (top to
/// bottom, left to right). An empty query matches nothing.
pub fn rank_ocr_matches(lines: &[OcrLine], query: &str) -> Vec<OcrMatch> {
    let query_tokens = normalize_query(query);
    if query_tokens.is_empty() {
        return Vec::new();
    }
    let needle = query_tokens.join(" ");
    let mut found: Vec<(OcrMatch, usize)> = Vec::new();
    for (line_index, line) in lines.iter().enumerate() {
        let tokens: Vec<String> = line
            .words
            .iter()
            .map(|w| normalize_token(&w.text))
            .collect();
        for start in 0..line.words.len() {
            if tokens[start].is_empty() {
                continue;
            }
            let longest = query_tokens.len().min(line.words.len() - start);
            for len in 1..=longest {
                let end = start + len;
                if tokens[end - 1].is_empty() {
                    break;
                }
                let candidate = tokens[start..end].join(" ");
                let kind = if candidate == needle {
                    OcrMatchKind::Exact
                } else if candidate.starts_with(&needle) {
                    OcrMatchKind::Prefix
                } else if candidate.contains(&needle) {
                    OcrMatchKind::Substring
                } else {
                    continue;
                };
                let words = &line.words[start..end];
                let rect = words[1..]
                    .iter()
                    .fold(words[0].rect, |acc, word| acc.union(&word.rect));
                let (cx, cy) = rect.center();
                let text = words
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                let extra = candidate.chars().count() - needle.chars().count();
                found.push((
                    OcrMatch {
                        text,
                        rect,
                        center: [cx.round() as i32, cy.round() as i32],
                        kind,
                        line_index,
                        word_start: start,
                        word_end: end,
                    },
                    extra,
                ));
                // A longer run only adds characters around a match already found.
                break;
            }
        }
    }
    found.sort_by(|(a, a_extra), (b, b_extra)| {
        b.kind
            .cmp(&a.kind)
            .then(a_extra.cmp(b_extra))
            .then(a.rect.y.total_cmp(&b.rect.y))
            .then(a.rect.x.total_cmp(&b.rect.x))
    });
    found.into_iter().map(|(m, _)| m).collect()
}

/// Dimensions after shrinking `(width, height)` so neither side exceeds
/// `max_dim`, keeping the aspect ratio. Sizes already within bounds are kept.
pub fn downscale_dims(width: u32, height: u32, max_dim: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= max_dim || max_dim == 0 {
        return (width, height);
    }
    let scale = f64::from(max_dim) / f64::from(longest);
    let shrink = |side: u32| ((f64::from(side) * scale).floor() as u32).clamp(1, max_dim);
    (shrink(width), shrink(height))
}

/// Map a box recognized in a bitmap of `ocr_dims` back to the capture it was
/// scaled from, of `capture_dims`.
pub fn scale_rect_to_capture(
    rect: OcrRect,
    ocr_dims: (u32, u32),
    capture_dims: (u32, u32),
) -> OcrRect {
    if ocr_dims == capture_dims || ocr_dims.0 == 0 || ocr_dims.1 == 0 {
        return rect;
    }
    let sx = capture_dims.0 as f32 / ocr_dims.0 as f32;
    let sy = capture_dims.1 as f32 / ocr_dims.1 as f32;
    OcrRect {
        x: rect.x * sx,
        y: rect.y * sy,
        width: rect.width * sx,
        height: rect.height * sy,
    }
}

/// Maximum UIA element count treated as a sparse tree eligible for automatic
/// OCR fallback when `query` returns zero UIA matches.
pub const SPARSE_UIA_OCR_MAX_ELEMENTS: usize = 3;

/// Whether `get_window_state` should run Windows OCR for this window read.
///
/// Runs when explicitly requested (`include_ocr == Some(true)`), or
/// automatically when `query` is non-empty, UIA matched 0 elements on a sparse
/// tree (`<= 3` total elements on a visible non-minimized window), and
/// `include_ocr != Some(false)`.
pub fn should_run_window_ocr(
    include_ocr: Option<bool>,
    query: Option<&str>,
    uia_total_elements: usize,
    uia_matched_elements: usize,
    minimized: bool,
) -> bool {
    if minimized || include_ocr == Some(false) {
        return false;
    }
    if include_ocr == Some(true) {
        return true;
    }
    query.is_some_and(|q| !q.trim().is_empty())
        && uia_matched_elements == 0
        && uia_total_elements <= SPARSE_UIA_OCR_MAX_ELEMENTS
}

/// Downscale a tightly-packed BGRA8 buffer directly without RGBA conversion or
/// PNG round-tripping.
pub fn downscale_bgra(bgra: &[u8], src: (u32, u32), dst: (u32, u32)) -> Vec<u8> {
    if src == dst || src.0 == 0 || src.1 == 0 || dst.0 == 0 || dst.1 == 0 {
        return bgra.to_vec();
    }
    let expected = (src.0 as usize)
        .saturating_mul(src.1 as usize)
        .saturating_mul(4);
    if bgra.len() < expected {
        return bgra.to_vec();
    }
    let mut out = vec![0u8; (dst.0 as usize) * (dst.1 as usize) * 4];
    let sx = f64::from(src.0) / f64::from(dst.0);
    let sy = f64::from(src.1) / f64::from(dst.1);
    for y in 0..dst.1 {
        let src_y = (((f64::from(y) + 0.5) * sy - 0.5).clamp(0.0, f64::from(src.1 - 1))) as u32;
        let src_row = (src_y as usize) * (src.0 as usize) * 4;
        let dst_row = (y as usize) * (dst.0 as usize) * 4;
        for x in 0..dst.0 {
            let src_x =
                (((f64::from(x) + 0.5) * sx - 0.5).clamp(0.0, f64::from(src.0 - 1))) as u32;
            let s = src_row + (src_x as usize) * 4;
            let d = dst_row + (x as usize) * 4;
            out[d..d + 4].copy_from_slice(&bgra[s..s + 4]);
        }
    }
    out
}

/// Map OCR match rectangles and `[x, y]` centers from native capture pixels
/// into the delivered `get_window_state` screenshot pixel space (respecting
/// `max_image_dimension` downsizing).
pub fn scale_ocr_matches_to_screenshot(
    matches: Vec<OcrMatch>,
    capture_dims: (u32, u32),
    screenshot_dims: (u32, u32),
) -> Vec<OcrMatch> {
    if capture_dims == screenshot_dims
        || capture_dims.0 == 0
        || capture_dims.1 == 0
        || screenshot_dims.0 == 0
        || screenshot_dims.1 == 0
    {
        return matches;
    }
    matches
        .into_iter()
        .map(|mut m| {
            m.rect = scale_rect_to_capture(m.rect, capture_dims, screenshot_dims);
            let (cx, cy) = m.rect.center();
            m.center = [cx.round() as i32, cy.round() as i32];
            m
        })
        .collect()
}

/// Convert every recognized OCR line into an [`OcrMatch`] (used for opt-in
/// `include_ocr: true` calls without a `query`).
pub fn ocr_lines_as_matches(lines: &[OcrLine]) -> Vec<OcrMatch> {
    let mut out = Vec::new();
    for (line_index, line) in lines.iter().enumerate() {
        if line.words.is_empty() {
            continue;
        }
        let rect = line.words[1..]
            .iter()
            .fold(line.words[0].rect, |acc, w| acc.union(&w.rect));
        let (cx, cy) = rect.center();
        let text = line
            .words
            .iter()
            .map(|w| w.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        if text.trim().is_empty() {
            continue;
        }
        out.push(OcrMatch {
            text,
            rect,
            center: [cx.round() as i32, cy.round() as i32],
            kind: OcrMatchKind::Exact,
            line_index,
            word_start: 0,
            word_end: line.words.len(),
        });
    }
    out
}

/// Serialize OCR matches into the additive `ocr_matches` JSON array on
/// `get_window_state`.
pub fn ocr_matches_to_json(matches: &[OcrMatch]) -> Vec<serde_json::Value> {
    matches
        .iter()
        .map(|m| {
            let match_kind = match m.kind {
                OcrMatchKind::Exact => "exact",
                OcrMatchKind::Prefix => "prefix",
                OcrMatchKind::Substring => "substring",
            };
            serde_json::json!({
                "text": m.text,
                "center": [m.center[0], m.center[1]],
                "x": m.center[0],
                "y": m.center[1],
                "bounds": {
                    "x": m.rect.x,
                    "y": m.rect.y,
                    "width": m.rect.width,
                    "height": m.rect.height,
                },
                "match_kind": match_kind,
            })
        })
        .collect()
}

/// Outcome of a live window OCR pass, including fail-closed refusal and stale
/// window drift states.
#[derive(Clone, Debug, PartialEq)]
pub enum OcrWindowOutcome {
    Matches {
        matches: Vec<OcrMatch>,
        capture_width: u32,
        capture_height: u32,
    },
    StaleWindow(OcrStaleReason),
    Refused {
        code: &'static str,
        reason: String,
    },
    Unavailable(String),
}

/// Apply an [`OcrWindowOutcome`] onto `get_window_state`'s additive structured
/// output. On window drift, all boxes are discarded and `ocr_stale_window` is
/// reported.
pub fn apply_ocr_outcome_to_structured(
    structured: &mut serde_json::Value,
    outcome: OcrWindowOutcome,
    screenshot_dims: Option<(u32, u32)>,
) {
    match outcome {
        OcrWindowOutcome::Matches {
            matches,
            capture_width,
            capture_height,
        } => {
            let mapped = match screenshot_dims {
                Some(target) => {
                    scale_ocr_matches_to_screenshot(matches, (capture_width, capture_height), target)
                }
                None => matches,
            };
            structured["ocr_matches"] = serde_json::json!(ocr_matches_to_json(&mapped));
        }
        OcrWindowOutcome::StaleWindow(reason) => {
            structured["ocr_stale_window"] = serde_json::json!(true);
            structured["ocr_stale_reason"] = serde_json::json!(reason.to_string());
        }
        OcrWindowOutcome::Refused { code, reason } => {
            structured["ocr_refused"] = serde_json::json!({
                "code": code,
                "reason": reason,
            });
        }
        OcrWindowOutcome::Unavailable(reason) => {
            structured["ocr_unavailable"] = serde_json::json!(reason);
        }
    }
}

/// What identifies a window's on-screen appearance for the stale guard.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OcrWindowFingerprint {
    pub hwnd: u64,
    pub pid: u32,
    /// Window bounds in screen coordinates: left, top, right, bottom.
    pub rect: (i32, i32, i32, i32),
    pub dpi: u32,
    pub minimized: bool,
    /// Process creation timestamp guarding against PID recycling.
    pub process_instance: Option<u64>,
}

/// Why a recognition result no longer describes the window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OcrStaleReason {
    /// The window was destroyed.
    WindowGone,
    /// The handle now belongs to a different process.
    ProcessChanged,
    /// The window was minimized.
    Minimized,
    /// The window's DPI changed, so its layout may have reflowed.
    DpiChanged,
    /// The window changed size.
    Resized,
    /// The window moved without changing size.
    Moved,
}

impl std::fmt::Display for OcrStaleReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::WindowGone => "the window closed",
            Self::ProcessChanged => "the window handle now belongs to another process",
            Self::Minimized => "the window was minimized",
            Self::DpiChanged => "the window's DPI changed",
            Self::Resized => "the window was resized",
            Self::Moved => "the window moved",
        })
    }
}

/// Accept a recognition result only if the window still matches the
/// fingerprint taken before capture. `after` is `None` when the window could
/// no longer be read.
pub fn verify_ocr_window_stability(
    before: &OcrWindowFingerprint,
    after: Option<&OcrWindowFingerprint>,
) -> Result<(), OcrStaleReason> {
    let Some(after) = after else {
        return Err(OcrStaleReason::WindowGone);
    };
    if after.hwnd != before.hwnd {
        return Err(OcrStaleReason::WindowGone);
    }
    if after.pid != before.pid || after.process_instance != before.process_instance {
        return Err(OcrStaleReason::ProcessChanged);
    }
    if after.minimized {
        return Err(OcrStaleReason::Minimized);
    }
    if after.dpi != before.dpi {
        return Err(OcrStaleReason::DpiChanged);
    }
    let size = |r: (i32, i32, i32, i32)| (r.2 - r.0, r.3 - r.1);
    if size(after.rect) != size(before.rect) {
        return Err(OcrStaleReason::Resized);
    }
    if after.rect != before.rect {
        return Err(OcrStaleReason::Moved);
    }
    Ok(())
}

/// Matches found in one window capture.
#[derive(Clone, Debug, PartialEq)]
pub struct OcrLocateResult {
    /// Best match first; centres are in window-screenshot pixels.
    pub matches: Vec<OcrMatch>,
    /// Size of the window capture the coordinates refer to.
    pub capture_width: u32,
    pub capture_height: u32,
}

/// How a thread came to be in a COM apartment that can run the recognizer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Apartment {
    /// `CoInitializeEx` succeeded (`S_OK`, or `S_FALSE` when the thread
    /// was already in the multithreaded apartment): each success takes a
    /// reference that a matching `CoUninitialize` releases.
    Joined,
    /// The thread is already in a single-threaded apartment
    /// (`RPC_E_CHANGED_MODE`). WinRT objects work there too, and the
    /// apartment belongs to the thread's owner, so it is left alone.
    Existing,
}

/// `RPC_E_CHANGED_MODE`.
const RPC_E_CHANGED_MODE: i32 = 0x8001_0106_u32 as i32;

/// Interpret a `CoInitializeEx(COINIT_MULTITHREADED)` result; any other
/// failure means COM is unusable on this thread.
fn apartment_from(hresult: i32) -> Result<Apartment, i32> {
    match hresult {
        0 | 1 => Ok(Apartment::Joined),
        RPC_E_CHANGED_MODE => Ok(Apartment::Existing),
        other => Err(other),
    }
}

#[cfg(target_os = "windows")]
pub use windows_ocr::{locate_text_in_window, recognize_window_ocr, window_fingerprint};

#[cfg(target_os = "windows")]
mod windows_ocr {
    use super::{
        apartment_from, downscale_bgra, downscale_dims, ocr_lines_as_matches, rank_ocr_matches,
        scale_rect_to_capture, verify_ocr_window_stability, Apartment, OcrLine, OcrLocateResult,
        OcrRect, OcrStaleReason, OcrWindowFingerprint, OcrWindowOutcome, OcrWord,
    };
    use anyhow::{anyhow, bail, Context as _, Result};
    use windows::Graphics::Imaging::{BitmapAlphaMode, BitmapPixelFormat, SoftwareBitmap};
    use windows::Media::Ocr::OcrEngine;
    use windows::Storage::Streams::DataWriter;
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowRect, GetWindowThreadProcessId, IsIconic, IsWindow,
    };

    /// This thread's COM apartment for the length of one recognition; a
    /// reference this call took is released when it drops.
    struct ApartmentGuard(Apartment);
    impl ApartmentGuard {
        fn enter() -> Result<Self> {
            let hresult = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            apartment_from(hresult.0)
                .map(Self)
                .map_err(|code| anyhow!("COM initialization failed for OCR: 0x{:08x}", code as u32))
        }
    }
    impl Drop for ApartmentGuard {
        fn drop(&mut self) {
            if self.0 == Apartment::Joined {
                unsafe { CoUninitialize() };
            }
        }
    }

    pub fn window_fingerprint(hwnd: u64) -> Option<OcrWindowFingerprint> {
        let native = HWND(hwnd as usize as *mut _);
        unsafe {
            if !IsWindow(Some(native)).as_bool() {
                return None;
            }
            let mut pid = 0_u32;
            if GetWindowThreadProcessId(native, Some(&mut pid)) == 0 || pid == 0 {
                return None;
            }
            let mut rect = RECT::default();
            GetWindowRect(native, &mut rect).ok()?;
            Some(OcrWindowFingerprint {
                hwnd,
                pid,
                rect: (rect.left, rect.top, rect.right, rect.bottom),
                dpi: GetDpiForWindow(native),
                minimized: IsIconic(native).as_bool(),
                process_instance: crate::process_instance::instance_start_time(pid),
            })
        }
    }

    fn capture_bgra_with_png_fallback(
        hwnd: u64,
        pre_captured: Option<&crate::capture::CapturedWindowBgra>,
    ) -> Result<crate::capture::CapturedWindowBgra> {
        if let Some(captured) = pre_captured {
            return Ok(captured.clone());
        }
        match crate::capture::screenshot_window_bgra(hwnd) {
            Ok(captured) => Ok(captured),
            Err(err) => {
                if crate::input_refusal::refusal_from_error(&err).is_some() {
                    return Err(err);
                }
                // Keep PNG decode strictly as a fallback when direct BGRA capture fails.
                let png = crate::capture::screenshot_window_bytes(hwnd)?;
                let rgba = image::load_from_memory(&png)
                    .context("decode window capture for OCR")?
                    .to_rgba8();
                let (width, height) = rgba.dimensions();
                let mut bgra = rgba.into_raw();
                for pixel in bgra.chunks_exact_mut(4) {
                    pixel.swap(0, 2);
                }
                Ok(crate::capture::CapturedWindowBgra {
                    bgra,
                    width,
                    height,
                })
            }
        }
    }

    fn recognize_bgra_lines(
        captured: &crate::capture::CapturedWindowBgra,
    ) -> Result<(Vec<OcrLine>, (u32, u32))> {
        let capture_dims = (captured.width, captured.height);
        let max_dim = OcrEngine::MaxImageDimension().context("read OCR maximum image size")?;
        let ocr_dims = downscale_dims(capture_dims.0, capture_dims.1, max_dim);
        let resized;
        let bgra_slice: &[u8] = if ocr_dims == capture_dims {
            &captured.bgra
        } else {
            resized = downscale_bgra(&captured.bgra, capture_dims, ocr_dims);
            &resized
        };

        let writer = DataWriter::new()?;
        writer.WriteBytes(bgra_slice)?;
        let buffer = writer.DetachBuffer()?;
        let bitmap = SoftwareBitmap::CreateCopyWithAlphaFromBuffer(
            &buffer,
            BitmapPixelFormat::Bgra8,
            ocr_dims.0 as i32,
            ocr_dims.1 as i32,
            BitmapAlphaMode::Ignore,
        )
        .context("build OCR bitmap")?;

        let engine = OcrEngine::TryCreateFromUserProfileLanguages().map_err(|_| {
            anyhow!(
                "no OCR recognizer is available for the user's languages; \
                 install an OCR language pack in Windows Settings"
            )
        })?;
        let recognized = engine
            .RecognizeAsync(&bitmap)
            .context("start OCR")?
            .get()
            .context("run OCR")?;

        let mut lines = Vec::new();
        let recognized_lines = recognized.Lines()?;
        for line_index in 0..recognized_lines.Size()? {
            let line = recognized_lines.GetAt(line_index)?;
            let words = line.Words()?;
            let mut out = Vec::with_capacity(words.Size()? as usize);
            for word_index in 0..words.Size()? {
                let word = words.GetAt(word_index)?;
                let rect = word.BoundingRect()?;
                out.push(OcrWord {
                    text: word.Text()?.to_string_lossy(),
                    rect: scale_rect_to_capture(
                        OcrRect {
                            x: rect.X,
                            y: rect.Y,
                            width: rect.Width,
                            height: rect.Height,
                        },
                        ocr_dims,
                        capture_dims,
                    ),
                });
            }
            lines.push(OcrLine { words: out });
        }
        Ok((lines, capture_dims))
    }

    /// Run guarded `Windows.Media.Ocr` on `hwnd`, reusing an already-captured
    /// BGRA8 buffer when provided.
    ///
    /// Fails closed on security prompts and capture-excluded/minimized windows,
    /// and discards all boxes with [`OcrWindowOutcome::StaleWindow`] if the
    /// window's `(hwnd, pid, rect, dpi, minimized, process_instance)` drifts
    /// between capture and recognition.
    pub fn recognize_window_ocr(
        hwnd: u64,
        query: Option<&str>,
        pre_captured: Option<(&crate::capture::CapturedWindowBgra, OcrWindowFingerprint)>,
    ) -> OcrWindowOutcome {
        if let Err(refused) = crate::security_prompt::refuse_target(
            cua_driver_core::security_prompt::PromptInput::Refuse,
            hwnd,
        ) {
            return OcrWindowOutcome::Refused {
                code: "security_prompt_protected",
                reason: refused.reason.to_owned(),
            };
        }
        if let Err(err) = crate::capture::check_window_capture_eligibility(hwnd) {
            return OcrWindowOutcome::Refused {
                code: "capture_excluded",
                reason: err.to_string(),
            };
        }
        let _apartment = match ApartmentGuard::enter() {
            Ok(guard) => guard,
            Err(err) => return OcrWindowOutcome::Unavailable(err.to_string()),
        };
        let (pre_bgra, before) = match pre_captured {
            Some((bgra, fp)) => (Some(bgra), fp),
            None => {
                let Some(fp) = window_fingerprint(hwnd) else {
                    return OcrWindowOutcome::StaleWindow(OcrStaleReason::WindowGone);
                };
                (None, fp)
            }
        };
        if before.minimized {
            return OcrWindowOutcome::StaleWindow(OcrStaleReason::Minimized);
        }
        let captured = match capture_bgra_with_png_fallback(hwnd, pre_bgra) {
            Ok(captured) => captured,
            Err(err) => {
                if crate::input_refusal::refusal_from_error(&err).is_some() {
                    return OcrWindowOutcome::Refused {
                        code: "capture_excluded",
                        reason: err.to_string(),
                    };
                }
                return OcrWindowOutcome::Unavailable(err.to_string());
            }
        };
        let (lines, capture_dims) = match recognize_bgra_lines(&captured) {
            Ok(res) => res,
            Err(err) => return OcrWindowOutcome::Unavailable(err.to_string()),
        };
        if let Err(reason) = verify_ocr_window_stability(&before, window_fingerprint(hwnd).as_ref())
        {
            return OcrWindowOutcome::StaleWindow(reason);
        }
        let matches = match query.map(str::trim).filter(|q| !q.is_empty()) {
            Some(q) => rank_ocr_matches(&lines, q),
            None => ocr_lines_as_matches(&lines),
        };
        OcrWindowOutcome::Matches {
            matches,
            capture_width: capture_dims.0,
            capture_height: capture_dims.1,
        }
    }

    /// Find `query` in the window's pixels with the system text recognizer.
    ///
    /// Returns every match, best first, with `[x, y]` centres in the pixel space
    /// of the window capture (`capture_width` x `capture_height`). Fails when the
    /// window cannot be captured, no recognizer language is installed, or the
    /// window moved, resized, changed DPI, minimized, closed or changed owner
    /// between capture and recognition; in that last case the error names the
    /// change and no coordinates are returned. An empty match list means the
    /// text was not recognized in the capture.
    pub fn locate_text_in_window(hwnd: u64, query: &str) -> Result<OcrLocateResult> {
        if query.trim().is_empty() {
            bail!("OCR text locate needs a non-empty query");
        }
        // WinRT activation needs an initialized apartment on this thread.
        // Declared first so every WinRT object below is released before it.
        let _apartment = ApartmentGuard::enter()?;
        crate::security_prompt::refuse_target(
            cua_driver_core::security_prompt::PromptInput::Refuse,
            hwnd,
        )
        .map_err(|r| anyhow!("OCR refused for security prompt: {}", r.reason))?;
        crate::capture::check_window_capture_eligibility(hwnd)?;

        let before = window_fingerprint(hwnd)
            .ok_or_else(|| anyhow!("window 0x{hwnd:x} is not a live window"))?;
        if before.minimized {
            bail!("window 0x{hwnd:x} is minimized; restore it before locating text");
        }
        let captured = capture_bgra_with_png_fallback(hwnd, None)?;
        let (lines, capture_dims) = recognize_bgra_lines(&captured)?;

        verify_ocr_window_stability(&before, window_fingerprint(hwnd).as_ref())
            .map_err(|reason| anyhow!("OCR result discarded: {reason} during recognition"))?;

        Ok(OcrLocateResult {
            matches: rank_ocr_matches(&lines, query),
            capture_width: capture_dims.0,
            capture_height: capture_dims.1,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn com_initialization_results_are_interpreted() {
        assert_eq!(apartment_from(0), Ok(Apartment::Joined));
        assert_eq!(apartment_from(1), Ok(Apartment::Joined));
        assert_eq!(apartment_from(RPC_E_CHANGED_MODE), Ok(Apartment::Existing));
        let out_of_memory = 0x8007_000E_u32 as i32;
        assert_eq!(apartment_from(out_of_memory), Err(out_of_memory));
    }

    fn word(text: &str, x: f32, y: f32, width: f32) -> OcrWord {
        OcrWord {
            text: text.to_owned(),
            rect: OcrRect {
                x,
                y,
                width,
                height: 10.0,
            },
        }
    }

    fn line(words: Vec<OcrWord>) -> OcrLine {
        OcrLine { words }
    }

    #[test]
    fn exact_beats_prefix_beats_substring() {
        let lines = vec![
            line(vec![word("Unsaved", 0.0, 0.0, 40.0)]),
            line(vec![word("Saved", 0.0, 20.0, 30.0)]),
            line(vec![word("Save", 0.0, 40.0, 20.0)]),
        ];
        let matches = rank_ocr_matches(&lines, "save");
        let kinds: Vec<_> = matches.iter().map(|m| (m.text.as_str(), m.kind)).collect();
        assert_eq!(
            kinds,
            vec![
                ("Save", OcrMatchKind::Exact),
                ("Saved", OcrMatchKind::Prefix),
                ("Unsaved", OcrMatchKind::Substring),
            ]
        );
        assert_eq!(matches[0].center, [10, 45]);
    }

    #[test]
    fn phrase_spans_consecutive_words_with_a_union_box() {
        let lines = vec![line(vec![
            word("File", 0.0, 0.0, 20.0),
            word("Save", 30.0, 0.0, 20.0),
            word("As", 55.0, 2.0, 15.0),
        ])];
        let matches = rank_ocr_matches(&lines, "save   as");
        assert_eq!(matches.len(), 1);
        let m = &matches[0];
        assert_eq!((m.text.as_str(), m.kind), ("Save As", OcrMatchKind::Exact));
        assert_eq!((m.word_start, m.word_end), (1, 3));
        assert_eq!(
            m.rect,
            OcrRect {
                x: 30.0,
                y: 0.0,
                width: 40.0,
                height: 12.0
            }
        );
        assert_eq!(m.center, [50, 6]);
    }

    #[test]
    fn phrases_do_not_join_words_across_lines() {
        let lines = vec![
            line(vec![word("Save", 0.0, 0.0, 20.0)]),
            line(vec![word("As", 0.0, 20.0, 20.0)]),
        ];
        assert!(rank_ocr_matches(&lines, "save as").is_empty());
    }

    #[test]
    fn equal_matches_follow_reading_order() {
        let lines = vec![
            line(vec![
                word("OK", 80.0, 50.0, 10.0),
                word("OK", 10.0, 50.0, 10.0),
            ]),
            line(vec![word("ok", 50.0, 5.0, 10.0)]),
        ];
        let order: Vec<_> = rank_ocr_matches(&lines, "OK")
            .iter()
            .map(|m| (m.line_index, m.word_start))
            .collect();
        assert_eq!(order, vec![(1, 0), (0, 1), (0, 0)]);
    }

    #[test]
    fn tighter_candidates_rank_first_within_a_kind() {
        let lines = vec![
            line(vec![word("Settings", 0.0, 0.0, 40.0)]),
            line(vec![word("Setting", 0.0, 20.0, 40.0)]),
        ];
        let texts: Vec<_> = rank_ocr_matches(&lines, "set")
            .into_iter()
            .map(|m| m.text)
            .collect();
        assert_eq!(texts, vec!["Setting", "Settings"]);
    }

    #[test]
    fn case_and_surrounding_punctuation_are_ignored() {
        let lines = vec![line(vec![
            word("\"Next:", 0.0, 0.0, 30.0),
            word("(e-mail)", 40.0, 0.0, 30.0),
        ])];
        assert_eq!(
            rank_ocr_matches(&lines, "next")[0].kind,
            OcrMatchKind::Exact
        );
        assert_eq!(
            rank_ocr_matches(&lines, "E-MAIL!")[0].kind,
            OcrMatchKind::Exact
        );
        assert!(rank_ocr_matches(&lines, "email").is_empty());
    }

    #[test]
    fn empty_or_punctuation_only_query_matches_nothing() {
        let lines = vec![line(vec![word("Save", 0.0, 0.0, 20.0)])];
        assert!(rank_ocr_matches(&lines, "").is_empty());
        assert!(rank_ocr_matches(&lines, "   ").is_empty());
        assert!(rank_ocr_matches(&lines, " ... ").is_empty());
    }

    #[test]
    fn downscale_keeps_aspect_and_bounds() {
        assert_eq!(downscale_dims(1000, 500, 2600), (1000, 500));
        assert_eq!(downscale_dims(5200, 2600, 2600), (2600, 1300));
        assert_eq!(downscale_dims(2000, 8000, 2600), (650, 2600));
        assert_eq!(downscale_dims(100_000, 1, 2600), (2600, 1));
    }

    #[test]
    fn boxes_scale_back_to_capture_pixels() {
        let capture = (5200, 2600);
        let ocr = downscale_dims(capture.0, capture.1, 2600);
        let rect = OcrRect {
            x: 100.0,
            y: 50.0,
            width: 20.0,
            height: 10.0,
        };
        assert_eq!(
            scale_rect_to_capture(rect, ocr, capture),
            OcrRect {
                x: 200.0,
                y: 100.0,
                width: 40.0,
                height: 20.0
            }
        );
        assert_eq!(scale_rect_to_capture(rect, capture, capture), rect);
    }

    fn fingerprint() -> OcrWindowFingerprint {
        OcrWindowFingerprint {
            hwnd: 0x1234,
            pid: 77,
            rect: (100, 100, 900, 700),
            dpi: 96,
            minimized: false,
            process_instance: Some(9_001),
        }
    }

    #[test]
    fn unchanged_window_keeps_the_result() {
        assert_eq!(
            verify_ocr_window_stability(&fingerprint(), Some(&fingerprint())),
            Ok(())
        );
    }

    #[test]
    fn every_window_change_discards_the_result() {
        let before = fingerprint();
        let changed = |edit: fn(&mut OcrWindowFingerprint)| {
            let mut after = fingerprint();
            edit(&mut after);
            verify_ocr_window_stability(&before, Some(&after))
        };
        assert_eq!(
            verify_ocr_window_stability(&before, None),
            Err(OcrStaleReason::WindowGone)
        );
        assert_eq!(
            changed(|f| f.hwnd = 0x9999),
            Err(OcrStaleReason::WindowGone)
        );
        assert_eq!(changed(|f| f.pid = 78), Err(OcrStaleReason::ProcessChanged));
        assert_eq!(
            changed(|f| f.minimized = true),
            Err(OcrStaleReason::Minimized)
        );
        assert_eq!(changed(|f| f.dpi = 144), Err(OcrStaleReason::DpiChanged));
        assert_eq!(
            changed(|f| f.rect = (100, 100, 901, 700)),
            Err(OcrStaleReason::Resized)
        );
        assert_eq!(
            changed(|f| f.rect = (150, 90, 950, 690)),
            Err(OcrStaleReason::Moved)
        );
        assert_eq!(
            changed(|f| f.process_instance = Some(9_002)),
            Err(OcrStaleReason::ProcessChanged)
        );
    }

    #[test]
    fn ocr_trigger_rules_respect_opt_in_opt_out_and_sparse_fallback() {
        assert!(should_run_window_ocr(Some(true), None, 50, 10, false));
        assert!(!should_run_window_ocr(Some(true), None, 0, 0, true));
        assert!(!should_run_window_ocr(Some(false), Some("Save"), 1, 0, false));
        assert!(should_run_window_ocr(None, Some("Save"), 3, 0, false));
        assert!(!should_run_window_ocr(None, Some("Save"), 4, 0, false));
        assert!(!should_run_window_ocr(None, Some("Save"), 2, 1, false));
        assert!(!should_run_window_ocr(None, None, 0, 0, false));
    }

    #[test]
    fn screenshot_coordinate_mapping_and_stale_window_reporting() {
        let lines = vec![line(vec![word("Continue", 200.0, 100.0, 80.0)])];
        let matches = rank_ocr_matches(&lines, "continue");
        assert_eq!(matches[0].center, [240, 105]);

        let mut structured = serde_json::json!({
            "window_id": 1,
            "pid": 10,
            "element_count": 0,
            "total_element_count": 0,
            "returned_element_count": 0,
            "elements_complete": true,
            "elements": [],
            "tree_markdown": "",
        });
        apply_ocr_outcome_to_structured(
            &mut structured,
            OcrWindowOutcome::Matches {
                matches,
                capture_width: 1000,
                capture_height: 500,
            },
            Some((500, 250)),
        );
        assert_eq!(structured["ocr_matches"][0]["center"], serde_json::json!([120, 53]));
        assert_eq!(structured["ocr_matches"][0]["x"], 120);
        assert_eq!(structured["ocr_matches"][0]["y"], 53);
        assert!(structured.get("ocr_stale_window").is_none());
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", structured).unwrap()
        );

        let mut stale_structured = serde_json::json!({
            "window_id": 1,
            "pid": 10,
            "element_count": 0,
            "total_element_count": 0,
            "returned_element_count": 0,
            "elements_complete": true,
            "elements": [],
            "tree_markdown": "",
        });
        apply_ocr_outcome_to_structured(
            &mut stale_structured,
            OcrWindowOutcome::StaleWindow(OcrStaleReason::Resized),
            Some((500, 250)),
        );
        assert_eq!(stale_structured["ocr_stale_window"], true);
        assert!(stale_structured.get("ocr_matches").is_none());
        assert!(
            cua_driver_contract::validate_success_output("get_window_state", stale_structured)
                .unwrap()
        );
    }

    #[test]
    fn downscale_bgra_preserves_channel_order_and_dimensions() {
        // 4x2 BGRA8 image filled with distinct B=10, G=20, R=30, A=255.
        let mut src = Vec::with_capacity(4 * 2 * 4);
        for _ in 0..8 {
            src.extend_from_slice(&[10, 20, 30, 255]);
        }
        let dst = downscale_bgra(&src, (4, 2), (2, 1));
        assert_eq!(dst.len(), 2 * 4);
        assert_eq!(&dst[0..4], &[10, 20, 30, 255]);
        assert_eq!(&dst[4..8], &[10, 20, 30, 255]);
    }
}
