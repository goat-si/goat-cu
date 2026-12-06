// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Detect target processes built on non-native macOS UI toolkits.
//!
//! Two classification levels are provided:
//!
//! 1. [`PointerReadingToolkit`] (`Tk`, `Vcl`, `GdkQuartz`): toolkits whose
//!    background (PID-routed) mouse events cannot reach the requested point or
//!    activate the app instead. Background pixel delivery refuses these targets
//!    so the explicit foreground rung moves the pointer first.
//! 2. [`AppToolkit`]: extends [`PointerReadingToolkit`] with `Qt`, `Java`
//!    (AWT/Swing/JetBrains Runtime), and `Flutter` (`FlutterMacOS`) so callers
//!    can surface diagnostic toolkit metadata and `AXSelectedText` fallback
//!    policies without falsely refusing background pixel clicks.
//!
//! Detection is intentionally cheap and conservative: walk the target's
//! file-backed memory regions with `proc_pidinfo` (same-user, no task port) and
//! match mapped toolkit frameworks or shared libraries. A toolkit loaded only
//! from the dyld shared cache or statically linked into the app binary is not
//! visible via mapped regions; callers with bundle or AX metadata can pass
//! [`ToolkitHints`] to [`classify_toolkit_hints`] or
//! [`classify_toolkit_from_images_and_hints`].

/// A UI toolkit that background (PID-routed) mouse events cannot reach at the
/// requested point.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerReadingToolkit {
    /// Tk derives click locations from the hardware pointer.
    Tk,
    /// LibreOffice's macOS VCL plug-in (`libvclplug_osxlo.dylib`) drops
    /// PID-routed mouse events: a background click or right-click on a Calc
    /// cell leaves the selection where it was (VM check, 8 Oct 2026), and
    /// the AX press its cells accept does not select them either.
    Vcl,
    /// GTK 3's Quartz backend (`libgdk-3.0.dylib`; GnuCash, GIMP 2.10,
    /// Inkscape 1.x). It drops a mouse-down while `NSApp` is inactive and
    /// activates the app instead, so a plain background click raises it.
    /// Background pixel input is refused: the activation route cannot prove
    /// the required process identity and focus invariants.
    GdkQuartz,
}

impl PointerReadingToolkit {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tk => "tk",
            Self::Vcl => "libreoffice-vcl",
            Self::GdkQuartz => "gtk3-quartz",
        }
    }

    /// Why background delivery cannot reach this toolkit, as a clause that
    /// follows "its <name> toolkit".
    pub fn why(self) -> &'static str {
        match self {
            Self::Tk => {
                "derives click locations from the hardware pointer, and background delivery \
                 never moves the pointer, so the click would land wherever the pointer \
                 currently is"
            }
            Self::Vcl => {
                "ignores background (PID-routed) mouse events, so the click would not reach \
                 the target and the selection would stay where it is"
            }
            Self::GdkQuartz => {
                "drops a mouse press while the app is inactive and activates the app instead, \
                 so a background press would raise its window and take the user's focus"
            }
        }
    }
}

/// Fallback policy for `AXSelectedText` text insertion on detected toolkits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextInsertPolicy {
    /// `AXSelectedText` direct insert is safe to attempt first.
    AxSelectedTextFirst,
    /// `AXSelectedText` is often unimplemented or asynchronous; prefer verified
    /// key events (or pasteboard fallback) when readback does not confirm.
    PreferKeyEventsFallback,
    /// `AXSelectedText` must not be attempted (e.g. LibreOffice VCL aborts in
    /// `ImpEditEngine::ImpInsertText`).
    KeyEventsOnly,
}

/// Non-native macOS UI toolkits detectable from mapped image paths or
/// bundle/accessibility metadata.
///
/// Superset of [`PointerReadingToolkit`]: `Qt`, `Java`, and `Flutter` do not
/// trigger the hard background pixel-click refusal in `pixel_route`, while
/// still exposing toolkit diagnostics and `AXSelectedText` fallback guidance.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppToolkit {
    /// Tk derives click locations from the hardware pointer.
    Tk,
    /// LibreOffice's macOS VCL plug-in (`libvclplug_osxlo.dylib`).
    Vcl,
    /// GTK 3's Quartz backend (`libgdk-3.0.dylib`).
    GdkQuartz,
    /// Qt 5 / Qt 6 (`QtGui.framework`, `QtWidgets.framework`, `libqcocoa.dylib`,
    /// `libQt5*.dylib`, `libQt6*.dylib`, `QWidget` — e.g. Telegram, KeePassXC).
    Qt,
    /// Java Swing / AWT / JetBrains Runtime (`libawt_lwawt.dylib`, `libjvm.dylib`,
    /// `JavaNativeFoundation.framework`, IntelliJ / JetBrains IDEs).
    Java,
    /// Flutter macOS embedder (`FlutterMacOS.framework`, `FlutterView`).
    Flutter,
}

impl From<PointerReadingToolkit> for AppToolkit {
    fn from(value: PointerReadingToolkit) -> Self {
        match value {
            PointerReadingToolkit::Tk => Self::Tk,
            PointerReadingToolkit::Vcl => Self::Vcl,
            PointerReadingToolkit::GdkQuartz => Self::GdkQuartz,
        }
    }
}

impl AppToolkit {
    pub fn name(self) -> &'static str {
        match self {
            Self::Tk => PointerReadingToolkit::Tk.name(),
            Self::Vcl => PointerReadingToolkit::Vcl.name(),
            Self::GdkQuartz => PointerReadingToolkit::GdkQuartz.name(),
            Self::Qt => "qt",
            Self::Java => "java",
            Self::Flutter => "flutter",
        }
    }

    /// Return the corresponding [`PointerReadingToolkit`] if this toolkit
    /// cannot accept background (PID-routed) pixel clicks.
    pub fn pointer_reading(self) -> Option<PointerReadingToolkit> {
        match self {
            Self::Tk => Some(PointerReadingToolkit::Tk),
            Self::Vcl => Some(PointerReadingToolkit::Vcl),
            Self::GdkQuartz => Some(PointerReadingToolkit::GdkQuartz),
            Self::Qt | Self::Java | Self::Flutter => None,
        }
    }

    /// Explicit `AXSelectedText` fallback policy for this toolkit.
    pub fn text_insert_policy(self) -> TextInsertPolicy {
        match self {
            Self::Vcl => TextInsertPolicy::KeyEventsOnly,
            Self::Qt | Self::Java | Self::Flutter => TextInsertPolicy::PreferKeyEventsFallback,
            Self::Tk | Self::GdkQuartz => TextInsertPolicy::AxSelectedTextFirst,
        }
    }

    /// Short diagnostic note describing this toolkit's macOS input/AX quirks.
    pub fn diagnostic_note(self) -> &'static str {
        match self {
            Self::Tk => PointerReadingToolkit::Tk.why(),
            Self::Vcl => PointerReadingToolkit::Vcl.why(),
            Self::GdkQuartz => PointerReadingToolkit::GdkQuartz.why(),
            Self::Qt => {
                "Qt/Cocoa widgets often omit AXPress and report asynchronous AXValue or \
                 AXSelectedText updates"
            }
            Self::Java => {
                "Java AWT/Swing (including JetBrains Runtime) uses custom hit-testing and \
                 has limited AXSelectedText/AXValue support"
            }
            Self::Flutter => {
                "FlutterMacOS renders into a custom FlutterView where AXPress and \
                 AXSelectedText behavior differs from native AppKit"
            }
        }
    }
}

/// Pure metadata hints collected from an app bundle or accessibility tree
/// (bundle identifier, app/executable name, or AX class/identifier/subrole
/// tokens) for offline toolkit classification without live OS calls.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ToolkitHints<'a> {
    pub bundle_id: Option<&'a str>,
    pub app_name: Option<&'a str>,
    pub ax_tokens: &'a [&'a str],
}

/// Classify one mapped image path. Pure so the matcher is unit-testable.
///
/// Matches `Tk.framework` bundles, Tk shared libraries (`libtk8.6.dylib`,
/// Tk 9's `libtcl9tk9.0.dylib`), and CPython's `_tkinter` extension module,
/// which either links Tk dynamically or embeds it statically.
pub fn classify_image_path(path: &str) -> Option<PointerReadingToolkit> {
    if path.contains("/Tk.framework/") {
        return Some(PointerReadingToolkit::Tk);
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    let lower = file.to_ascii_lowercase();
    // LibreOffice's macOS VCL plug-in: `libvclplug_osxlo.dylib`.
    if lower.starts_with("libvclplug_osx") && lower.ends_with(".dylib") {
        return Some(PointerReadingToolkit::Vcl);
    }
    // GTK 3's GDK library, which carries the Quartz backend on macOS.
    if lower.starts_with("libgdk-3") && lower.ends_with(".dylib") {
        return Some(PointerReadingToolkit::GdkQuartz);
    }
    if lower.starts_with("_tkinter") && lower.ends_with(".so") {
        return Some(PointerReadingToolkit::Tk);
    }
    if !lower.ends_with(".dylib") {
        return None;
    }
    let rest = lower.strip_prefix("lib")?;
    // Tk 9 prefixes the Tcl major version: `libtcl9tk9.0.dylib`.
    let rest = match rest.strip_prefix("tcl") {
        Some(after_tcl) => {
            let digits = after_tcl.bytes().take_while(u8::is_ascii_digit).count();
            if digits == 0 {
                return None;
            }
            &after_tcl[digits..]
        }
        None => rest,
    };
    let after_tk = rest.strip_prefix("tk")?;
    after_tk
        .bytes()
        .next()
        .filter(u8::is_ascii_digit)
        .map(|_| PointerReadingToolkit::Tk)
}

/// Classify one mapped image path into the broader [`AppToolkit`] set
/// (`Tk`, `Vcl`, `GdkQuartz`, `Qt`, `Java`, `Flutter`). Pure and unit-testable.
pub fn classify_app_toolkit_path(path: &str) -> Option<AppToolkit> {
    if let Some(pointer_toolkit) = classify_image_path(path) {
        return Some(AppToolkit::from(pointer_toolkit));
    }
    if path.is_empty() {
        return None;
    }
    let file = path.rsplit('/').next().unwrap_or(path);
    let lower = file.to_ascii_lowercase();
    if is_qt_image_path(path, file, &lower) {
        return Some(AppToolkit::Qt);
    }
    if is_java_image_path(path, &lower) {
        return Some(AppToolkit::Java);
    }
    if is_flutter_image_path(path, &lower) {
        return Some(AppToolkit::Flutter);
    }
    None
}

fn has_qt_framework_segment(path: &str) -> bool {
    let mut parts = path.split('/').peekable();
    while let Some(seg) = parts.next() {
        // Must be a directory component (followed by another segment inside the bundle).
        if parts.peek().is_none() {
            break;
        }
        if let Some(stem) = seg.strip_suffix(".framework") {
            if let Some(rest) = stem.strip_prefix("Qt") {
                if rest.is_empty()
                    || rest
                        .bytes()
                        .next()
                        .is_some_and(|b| b.is_ascii_uppercase() || b == b'5' || b == b'6')
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_qt_image_path(path: &str, file: &str, lower: &str) -> bool {
    if has_qt_framework_segment(path) {
        return true;
    }
    // Qt macOS platform plugin (`libqcocoa.dylib`, `libqcocoa_debug.dylib`).
    if lower.starts_with("libqcocoa") && lower.ends_with(".dylib") {
        return true;
    }
    let is_shared_lib = lower.ends_with(".dylib") || lower.ends_with(".so");
    if is_shared_lib
        && (file.starts_with("libQt") || lower.starts_with("libqt5") || lower.starts_with("libqt6"))
    {
        return true;
    }
    // PyQt / PySide extension modules (`QtWidgets.abi3.so`, `QtGui.cpython-*.so`).
    if lower.ends_with(".so")
        && ["QtCore", "QtGui", "QtWidgets", "QtQuick", "QtQml"]
            .iter()
            .any(|prefix| file.starts_with(prefix))
    {
        return true;
    }
    false
}

fn is_java_image_path(path: &str, lower: &str) -> bool {
    if path.contains("/JavaNativeFoundation.framework/")
        || path.contains("/JavaRuntimeSupport.framework/")
        || path.contains("/JavaVM.framework/")
    {
        return true;
    }
    if !lower.ends_with(".dylib") {
        return false;
    }
    matches!(
        lower,
        "libawt_lwawt.dylib"
            | "libawt.dylib"
            | "libawt_xawt.dylib"
            | "libosxui.dylib"
            | "libosxapp.dylib"
            | "libjvm.dylib"
            | "libjli.dylib"
            | "libmacscreenmenu64.dylib"
    )
}

fn is_flutter_image_path(path: &str, lower: &str) -> bool {
    if path.contains("/FlutterMacOS.framework/") || path.contains("/Flutter.framework/") {
        return true;
    }
    lower.starts_with("libflutter") && lower.ends_with(".dylib")
}

/// Returns true if `haystack` contains `word` (ASCII case-insensitive) as a
/// standalone token delimited by non-ASCII-alphanumeric boundaries.
fn contains_ascii_word(haystack: &str, word: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|part| part.eq_ignore_ascii_case(word))
}

/// Returns true if `token` contains `prefix` (case-sensitive) at an identifier
/// start boundary (start of string or after non-ASCII-alphanumeric) and not
/// followed by an ASCII lowercase letter (so CamelCase compounds like
/// `QWidgetWindow` or `SwingRootPane` match while `swinging` does not).
fn has_token_prefix(token: &str, prefix: &str) -> bool {
    let bytes = token.as_bytes();
    let mut offset = 0;
    while let Some(pos) = token[offset..].find(prefix) {
        let start = offset + pos;
        let end = start + prefix.len();
        let start_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        let end_ok = end == bytes.len() || !bytes[end].is_ascii_lowercase();
        if start_ok && end_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

/// Returns true if `token` contains a concrete dotted package or reverse-DNS
/// `namespace` (e.g. `"java.awt."`, `"javax.swing."`, `"com.jetbrains."`) at
/// the start of the token (or after a non-alphanumeric, non-`.` delimiter)
/// followed by at least one ASCII alphanumeric identifier character.
fn has_namespace_prefix(token: &str, namespace: &str) -> bool {
    let bytes = token.as_bytes();
    let mut offset = 0;
    while let Some(pos) = token[offset..].find(namespace) {
        let start = offset + pos;
        let end = start + namespace.len();
        let start_ok =
            start == 0 || (!bytes[start - 1].is_ascii_alphanumeric() && bytes[start - 1] != b'.');
        let end_ok = end < bytes.len() && bytes[end].is_ascii_alphanumeric();
        if start_ok && end_ok {
            return true;
        }
        offset = start + 1;
    }
    false
}

fn is_qt_hint_token(token: &str) -> bool {
    const QT_PREFIXES: &[&str] = &[
        "QWidget",
        "QMainWindow",
        "QApplication",
        "QDialog",
        "QNSView",
        "QQuickWindow",
        "QQuickView",
        "Qt5",
        "Qt6",
        "libQt",
        "QtGui",
        "QtWidgets",
        "QtCore",
    ];
    if QT_PREFIXES
        .iter()
        .any(|prefix| has_token_prefix(token, prefix))
    {
        return true;
    }
    token.to_ascii_lowercase().contains("libqcocoa")
}

fn is_java_hint_token(token: &str) -> bool {
    const JAVA_CLASS_PREFIXES: &[&str] = &["AWT", "JavaAWT", "Swing"];
    const JAVA_NAMESPACES: &[&str] = &[
        "java.awt.",
        "javax.swing.",
        "sun.lwawt.",
        "com.jetbrains.",
        "com.intellij.",
    ];
    JAVA_CLASS_PREFIXES
        .iter()
        .any(|prefix| has_token_prefix(token, prefix))
        || JAVA_NAMESPACES
            .iter()
            .any(|ns| has_namespace_prefix(token, ns))
}

fn is_flutter_hint_token(token: &str) -> bool {
    const FLUTTER_PREFIXES: &[&str] = &[
        "FlutterMacOS",
        "FlutterView",
        "FlutterEngine",
        "FlutterTextInputPlugin",
    ];
    FLUTTER_PREFIXES
        .iter()
        .any(|prefix| has_token_prefix(token, prefix))
}

/// Classify an app toolkit purely from bundle ID, app name, and accessibility
/// class/identifier hints. Useful when a toolkit is statically linked (for
/// example Telegram/Qt) or in unit tests without live OS process inspection.
pub fn classify_toolkit_hints(hints: &ToolkitHints<'_>) -> Option<AppToolkit> {
    if let Some(bundle_id) = hints.bundle_id {
        let lower = bundle_id.trim().to_ascii_lowercase();
        if lower.starts_with("org.qt-project.") || lower.starts_with("io.qt.") {
            return Some(AppToolkit::Qt);
        }
        if lower.starts_with("com.jetbrains.")
            || lower == "com.google.android.studio"
            || lower.starts_with("com.google.android.studio.")
            || lower.starts_with("net.java.")
            || lower.starts_with("com.oracle.java.")
            || lower.starts_with("com.apple.java.")
            || lower.starts_with("com.apple.javajdk")
        {
            return Some(AppToolkit::Java);
        }
        if lower.starts_with("io.flutter.") || lower.starts_with("dev.flutter.") {
            return Some(AppToolkit::Flutter);
        }
    }

    for token in hints.ax_tokens {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        if is_qt_hint_token(token) {
            return Some(AppToolkit::Qt);
        }
        if is_java_hint_token(token) {
            return Some(AppToolkit::Java);
        }
        if is_flutter_hint_token(token) {
            return Some(AppToolkit::Flutter);
        }
    }

    if let Some(app_name) = hints.app_name {
        let lower = app_name.to_ascii_lowercase();
        if lower.contains("intellij")
            || lower.contains("jetbrains")
            || contains_ascii_word(app_name, "java")
            || contains_ascii_word(app_name, "javaw")
        {
            return Some(AppToolkit::Java);
        }
        if contains_ascii_word(app_name, "flutter") {
            return Some(AppToolkit::Flutter);
        }
        if contains_ascii_word(app_name, "qt")
            || contains_ascii_word(app_name, "qt5")
            || contains_ascii_word(app_name, "qt6")
        {
            return Some(AppToolkit::Qt);
        }
    }

    None
}

/// Feed one mapped image path into the priority accumulator used by both
/// [`classify_toolkit_from_images_and_hints`] and [`detect_app_toolkit`].
///
/// Returns `true` when a pointer-reading toolkit (`Tk`, `Vcl`, `GdkQuartz`) is
/// found and scanning can stop early. Non-pointer toolkits (`Qt`, `Java`,
/// `Flutter`) are recorded on first sight without stopping the walk, so mixed
/// processes such as LibreOffice (`libjvm.dylib` + `libvclplug_osxlo.dylib`)
/// still resolve to `Vcl`.
fn accumulate_app_toolkit_path(best: &mut Option<AppToolkit>, path: &str) -> bool {
    if let Some(toolkit) = classify_app_toolkit_path(path) {
        if toolkit.pointer_reading().is_some() {
            *best = Some(toolkit);
            return true;
        }
        if best.is_none() {
            *best = Some(toolkit);
        }
    }
    false
}

/// Classify an app toolkit from mapped image paths and fallback metadata hints.
///
/// Mapped images take precedence over metadata hints, and pointer-reading
/// toolkits (`Tk`, `Vcl`, `GdkQuartz`) take precedence over diagnostic-only
/// toolkits (`Qt`, `Java`, `Flutter`) when both appear in the image list.
pub fn classify_toolkit_from_images_and_hints<'a>(
    image_paths: impl IntoIterator<Item = &'a str>,
    hints: &ToolkitHints<'_>,
) -> Option<AppToolkit> {
    let mut best = None;
    for path in image_paths {
        if accumulate_app_toolkit_path(&mut best, path) {
            return best;
        }
    }
    best.or_else(|| classify_toolkit_hints(hints))
}

/// Return the pointer-reading toolkit mapped into `pid`, if any.
#[cfg(target_os = "macos")]
pub fn detect(pid: i32) -> Option<PointerReadingToolkit> {
    // Prefer the vnode-only flavor, which skips anonymous regions; fall back
    // to the full walk on kernels that reject it.
    match walk_regions(pid, PROC_PIDREGIONPATHINFO2) {
        Some(found) => found,
        None => walk_regions(pid, PROC_PIDREGIONPATHINFO).flatten(),
    }
}

#[cfg(not(target_os = "macos"))]
pub fn detect(_pid: i32) -> Option<PointerReadingToolkit> {
    None
}

/// Return the non-native [`AppToolkit`] mapped into `pid`, if any.
///
/// Pointer-reading toolkits (`Tk`, `Vcl`, `GdkQuartz`) take precedence over
/// diagnostic-only toolkits (`Qt`, `Java`, `Flutter`): the region walk keeps
/// scanning after a non-pointer match and only stops early on a pointer-reading
/// toolkit.
#[cfg(target_os = "macos")]
pub fn detect_app_toolkit(pid: i32) -> Option<AppToolkit> {
    match walk_regions_with(pid, PROC_PIDREGIONPATHINFO2, accumulate_app_toolkit_path) {
        Some(found) => found,
        None => {
            walk_regions_with(pid, PROC_PIDREGIONPATHINFO, accumulate_app_toolkit_path).flatten()
        }
    }
}

#[cfg(not(target_os = "macos"))]
pub fn detect_app_toolkit(_pid: i32) -> Option<AppToolkit> {
    None
}

#[cfg(target_os = "macos")]
const PROC_PIDREGIONPATHINFO: libc::c_int = 8;
#[cfg(target_os = "macos")]
const PROC_PIDREGIONPATHINFO2: libc::c_int = 22;
/// Bound the walk so a pathological address space cannot stall a click.
#[cfg(target_os = "macos")]
const MAX_REGIONS: usize = 65_536;

/// `struct proc_regioninfo` from `<sys/proc_info.h>`.
#[cfg(target_os = "macos")]
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcRegionInfo {
    pri_protection: u32,
    pri_max_protection: u32,
    pri_inheritance: u32,
    pri_flags: u32,
    pri_offset: u64,
    pri_behavior: u32,
    pri_user_wired_count: u32,
    pri_user_tag: u32,
    pri_pages_resident: u32,
    pri_pages_shared_now_private: u32,
    pri_pages_swapped_out: u32,
    pri_pages_dirtied: u32,
    pri_ref_count: u32,
    pri_shadow_depth: u32,
    pri_share_mode: u32,
    pri_private_pages_resident: u32,
    pri_shared_pages_resident: u32,
    pri_obj_id: u32,
    pri_depth: u32,
    pri_address: u64,
    pri_size: u64,
}

/// `struct proc_regionwithpathinfo`: region info followed by
/// `struct vnode_info_path` (152-byte `vnode_info` + `MAXPATHLEN` path).
#[cfg(target_os = "macos")]
#[repr(C)]
struct ProcRegionWithPathInfo {
    prp_prinfo: ProcRegionInfo,
    prp_vip_vi: [u8; 152],
    prp_vip_path: [libc::c_char; 1024],
}

/// Walk `pid`'s regions with `flavor`. `None` means the flavor was rejected
/// before any region was read; `Some(result)` is a completed walk.
#[cfg(target_os = "macos")]
fn walk_regions(pid: i32, flavor: libc::c_int) -> Option<Option<PointerReadingToolkit>> {
    walk_regions_with(pid, flavor, |best, path| {
        if let Some(toolkit) = classify_image_path(path) {
            *best = Some(toolkit);
            true
        } else {
            false
        }
    })
}

#[cfg(target_os = "macos")]
fn walk_regions_with<T>(
    pid: i32,
    flavor: libc::c_int,
    mut step: impl FnMut(&mut Option<T>, &str) -> bool,
) -> Option<Option<T>> {
    let size = std::mem::size_of::<ProcRegionWithPathInfo>();
    let mut address: u64 = 0;
    let mut read_any = false;
    let mut best: Option<T> = None;
    for _ in 0..MAX_REGIONS {
        // SAFETY: an all-zero bit pattern is valid for this plain C struct.
        let mut info: ProcRegionWithPathInfo = unsafe { std::mem::zeroed() };
        // SAFETY: the buffer is exactly the kernel structure size and lives for
        // the duration of the call.
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                flavor,
                address,
                (&mut info as *mut ProcRegionWithPathInfo).cast(),
                size as libc::c_int,
            )
        };
        if written <= 0 || (written as usize) < size {
            break;
        }
        read_any = true;
        // SAFETY: the kernel NUL-terminates `vip_path` within MAXPATHLEN.
        let path = unsafe { std::ffi::CStr::from_ptr(info.prp_vip_path.as_ptr()) };
        if step(&mut best, &path.to_string_lossy()) {
            return Some(best);
        }
        let region = info.prp_prinfo;
        let next = region.pri_address.saturating_add(region.pri_size);
        if next <= address {
            break;
        }
        address = next;
    }
    if read_any {
        Some(best)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_tk_images_and_rejects_neighbours() {
        for path in [
            "/Library/Frameworks/Tk.framework/Versions/8.6/Tk",
            "/opt/homebrew/Cellar/tcl-tk/9.0.2/lib/libtcl9tk9.0.dylib",
            "/opt/homebrew/opt/tcl-tk@8/lib/libtk8.6.dylib",
            "/usr/local/lib/python3.12/lib-dynload/_tkinter.cpython-312-darwin.so",
            "/Users/me/.local/share/uv/python/cpython-3.13/lib/python3.13/lib-dynload/_tkinter.cpython-313-darwin.so",
        ] {
            assert_eq!(
                classify_image_path(path),
                Some(PointerReadingToolkit::Tk),
                "{path}"
            );
        }
        for path in [
            "",
            "/usr/lib/libSystem.B.dylib",
            "/opt/homebrew/lib/libtcl9.0.dylib",
            "/opt/homebrew/lib/libtcl8.6.dylib",
            "/opt/homebrew/lib/libtkrzw.dylib",
            "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit",
            "/usr/lib/python3/_tkinter_helper.py",
            "/Applications/Foo.app/Contents/MacOS/tk8.6",
        ] {
            assert_eq!(classify_image_path(path), None, "{path}");
        }
    }

    #[test]
    fn classifies_the_libreoffice_vcl_plugin() {
        assert_eq!(
            classify_image_path(
                "/Applications/LibreOffice.app/Contents/Frameworks/libvclplug_osxlo.dylib"
            ),
            Some(PointerReadingToolkit::Vcl)
        );
        for path in [
            "/Applications/LibreOffice.app/Contents/Frameworks/libvcllo.dylib",
            "/Applications/LibreOffice.app/Contents/Frameworks/libvclplug_osxlo.dylib.bak",
        ] {
            assert_eq!(classify_image_path(path), None, "{path}");
        }
    }

    #[test]
    fn classifies_gtk3_gdk_and_not_its_siblings() {
        for path in [
            "/Applications/Gnucash.app/Contents/Frameworks/libgdk-3.0.dylib",
            "/opt/homebrew/Cellar/gtk+3/3.24.43/lib/libgdk-3.0.dylib",
        ] {
            assert_eq!(
                classify_image_path(path),
                Some(PointerReadingToolkit::GdkQuartz),
                "{path}"
            );
        }
        for path in [
            "/Applications/Gnucash.app/Contents/Frameworks/libgdk_pixbuf-2.0.0.dylib",
            "/Applications/Gnucash.app/Contents/Frameworks/libgtk-3.0.dylib",
            "/opt/homebrew/lib/libgdk-4.1.dylib",
        ] {
            assert_eq!(classify_image_path(path), None, "{path}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn kernel_region_structure_matches_proc_info_layout() {
        assert_eq!(std::mem::size_of::<ProcRegionInfo>(), 96);
        assert_eq!(std::mem::size_of::<ProcRegionWithPathInfo>(), 1272);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn detect_is_negative_for_a_non_tk_process() {
        // The test binary maps no Tk image. A completed negative walk proves the
        // region flavor is readable for a same-user process.
        assert_eq!(detect(std::process::id() as i32), None);
        assert!(walk_regions(std::process::id() as i32, PROC_PIDREGIONPATHINFO).is_some());
    }

    /// Loads `_tkinter` without creating any window. Skips when the host
    /// Python lacks Tk support. Ignored under plain `cargo test`: on a Mac
    /// without the Command Line Tools, `/usr/bin/python3` is a stub that opens
    /// the developer-tools install dialog. The macOS canonical runner's native
    /// lane, which provisions Python for the Tk rows, selects it.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "host desktop: spawns the host python3, which can open the Command Line Tools installer; run by scripts/ci/macos/run-rust-e2e.sh"]
    fn detect_finds_tk_in_a_python_process_that_imported_tkinter() {
        use std::io::BufRead;
        let spawned = std::process::Command::new("python3")
            .args([
                "-c",
                "import _tkinter, sys, time; print('ready', flush=True); time.sleep(30)",
            ])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            eprintln!("skipping: python3 is unavailable");
            return;
        };
        let mut line = String::new();
        let ready = child
            .stdout
            .take()
            .map(|stdout| std::io::BufReader::new(stdout).read_line(&mut line))
            .is_some_and(|read| read.is_ok())
            && line.trim() == "ready";
        let detected = ready.then(|| detect(child.id() as i32));
        let _ = child.kill();
        let _ = child.wait();
        match detected {
            None => eprintln!("skipping: python3 has no importable _tkinter"),
            Some(found) => assert_eq!(found, Some(PointerReadingToolkit::Tk)),
        }
    }

    #[test]
    fn classifies_qt_images_and_rejects_neighbours() {
        for path in [
            "/Applications/KeePassXC.app/Contents/Frameworks/QtGui.framework/Versions/A/QtGui",
            "/Applications/KeePassXC.app/Contents/Frameworks/QtWidgets.framework/Versions/5/QtWidgets",
            "/Applications/App.app/Contents/Frameworks/Qt5Core.framework/Versions/5/Qt5Core",
            "/Applications/App.app/Contents/Frameworks/Qt6Gui.framework/Versions/A/Qt6Gui",
            "/Applications/KeePassXC.app/Contents/PlugIns/platforms/libqcocoa.dylib",
            "/Applications/KeePassXC.app/Contents/PlugIns/platforms/libqcocoa_debug.dylib",
            "/opt/homebrew/opt/qt@5/lib/libQt5Widgets.5.dylib",
            "/opt/homebrew/opt/qt/lib/libQt6Core.6.dylib",
            "/usr/local/lib/libQtGui.dylib",
            "/opt/homebrew/lib/libqt6gui.dylib",
            "/Users/me/.venv/lib/python3.12/site-packages/PyQt6/QtWidgets.abi3.so",
            "/Users/me/.venv/lib/python3.12/site-packages/PySide6/QtGui.cpython-312-darwin.so",
        ] {
            assert_eq!(
                classify_app_toolkit_path(path),
                Some(AppToolkit::Qt),
                "expected Qt for {path}"
            );
            assert_eq!(
                classify_image_path(path),
                None,
                "Qt must not be classified as a background-refusing PointerReadingToolkit: {path}"
            );
        }
        for path in [
            "",
            "/System/Library/Frameworks/QuartzCore.framework/Versions/A/QuartzCore",
            "/System/Library/Frameworks/Quartz.framework/Versions/A/Quartz",
            "/System/Library/Frameworks/QuickTime.framework/Versions/A/QuickTime",
            "/opt/homebrew/lib/libqpdf.dylib",
            "/opt/homebrew/lib/libqrencode.4.dylib",
            "/opt/homebrew/lib/libQt6Gui.6.dylib.bak",
            "/Applications/Foo.app/Contents/MacOS/qt6_helper",
            "/Users/me/scripts/qt_notes.py",
        ] {
            assert_eq!(
                classify_app_toolkit_path(path),
                None,
                "unexpected match for {path}"
            );
        }
    }

    #[test]
    fn classifies_java_awt_swing_jetbrains_images_and_rejects_neighbours() {
        for path in [
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libawt_lwawt.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libawt.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libosxui.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libosxapp.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/server/libjvm.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libjli.dylib",
            "/Applications/PyCharm.app/Contents/jbr/Contents/Home/lib/libmacscreenmenu64.dylib",
            "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home/lib/libawt_lwawt.dylib",
            "/System/Library/Frameworks/JavaNativeFoundation.framework/Versions/A/JavaNativeFoundation",
            "/System/Library/Frameworks/JavaRuntimeSupport.framework/Versions/A/JavaRuntimeSupport",
        ] {
            assert_eq!(
                classify_app_toolkit_path(path),
                Some(AppToolkit::Java),
                "expected Java for {path}"
            );
            assert_eq!(
                classify_image_path(path),
                None,
                "Java must not be classified as a background-refusing PointerReadingToolkit: {path}"
            );
        }
        for path in [
            "",
            "/System/Library/Frameworks/JavaScriptCore.framework/Versions/A/JavaScriptCore",
            "/usr/lib/libjavascriptcore.dylib",
            "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home/lib/libz.dylib",
            "/Applications/IntelliJ IDEA.app/Contents/jbr/Contents/Home/lib/libawt_lwawt.dylib.bak",
            "/Users/me/docs/java_guide.txt",
            "/usr/lib/libSystem.B.dylib",
        ] {
            assert_eq!(
                classify_app_toolkit_path(path),
                None,
                "unexpected match for {path}"
            );
        }
    }

    #[test]
    fn classifies_flutter_images_and_rejects_neighbours() {
        for path in [
            "/Applications/MyApp.app/Contents/Frameworks/FlutterMacOS.framework/Versions/A/FlutterMacOS",
            "/Applications/MyApp.app/Contents/Frameworks/Flutter.framework/Versions/A/Flutter",
            "/Applications/MyApp.app/Contents/Frameworks/libflutter_macos.dylib",
            "/opt/flutter/lib/libflutter_engine.dylib",
        ] {
            assert_eq!(
                classify_app_toolkit_path(path),
                Some(AppToolkit::Flutter),
                "expected Flutter for {path}"
            );
            assert_eq!(
                classify_image_path(path),
                None,
                "Flutter must not be classified as a background-refusing PointerReadingToolkit: {path}"
            );
        }
        for path in [
            "",
            "/Applications/Butterfly.app/Contents/Frameworks/Butterfly.framework/Versions/A/Butterfly",
            "/Applications/MyApp.app/Contents/Frameworks/libflutter_engine.dylib.bak",
            "/Applications/MyApp.app/Contents/Resources/flutter_assets/NOTICES",
        ] {
            assert_eq!(classify_app_toolkit_path(path), None, "unexpected match for {path}");
        }
    }

    #[test]
    fn classifies_app_toolkit_metadata_hints_and_rejects_false_positives() {
        // Qt hints (QWidget / Qt5 / Qt6 / libQt / bundle id)
        for hints in [
            ToolkitHints {
                ax_tokens: &["QWidget"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["QWidgetWindow"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["Qt5Gui"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["Qt6Widgets"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["libQt6Core"],
                ..Default::default()
            },
            ToolkitHints {
                bundle_id: Some("org.qt-project.qtcreator"),
                ..Default::default()
            },
            ToolkitHints {
                app_name: Some("Qt Creator"),
                ..Default::default()
            },
        ] {
            assert_eq!(
                classify_toolkit_hints(&hints),
                Some(AppToolkit::Qt),
                "expected Qt for {hints:?}"
            );
        }

        // Java hints (Java / AWT / Swing / JetBrains / IntelliJ)
        for hints in [
            ToolkitHints {
                bundle_id: Some("com.jetbrains.intellij"),
                ..Default::default()
            },
            ToolkitHints {
                bundle_id: Some("com.google.android.studio"),
                ..Default::default()
            },
            ToolkitHints {
                app_name: Some("IntelliJ IDEA"),
                ..Default::default()
            },
            ToolkitHints {
                app_name: Some("JetBrains Rider"),
                ..Default::default()
            },
            ToolkitHints {
                app_name: Some("Java"),
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["AWTView"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["JavaAWTWindow"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["javax.swing.JPanel"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["SwingRootPane"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["java.awt.Frame"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["sun.lwawt.macosx.CPlatformWindow"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["com.jetbrains.intellij"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["com.intellij.openapi.wm.impl.IdeFrameImpl"],
                ..Default::default()
            },
        ] {
            assert_eq!(
                classify_toolkit_hints(&hints),
                Some(AppToolkit::Java),
                "expected Java for {hints:?}"
            );
        }

        // Flutter hints (FlutterMacOS / FlutterView / bundle id)
        for hints in [
            ToolkitHints {
                ax_tokens: &["FlutterView"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["FlutterViewController"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["FlutterMacOS"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["FlutterEngine"],
                ..Default::default()
            },
            ToolkitHints {
                ax_tokens: &["FlutterTextInputPlugin"],
                ..Default::default()
            },
            ToolkitHints {
                bundle_id: Some("io.flutter.gallery"),
                ..Default::default()
            },
            ToolkitHints {
                app_name: Some("Flutter Gallery"),
                ..Default::default()
            },
        ] {
            assert_eq!(
                classify_toolkit_hints(&hints),
                Some(AppToolkit::Flutter),
                "expected Flutter for {hints:?}"
            );
        }

        // False positives must stay None
        for hints in [
            ToolkitHints::default(),
            ToolkitHints {
                bundle_id: Some("com.apple.TextEdit"),
                app_name: Some("TextEdit"),
                ax_tokens: &["NSTextView", "NSWindow"],
            },
            ToolkitHints {
                bundle_id: Some("com.apple.QuickTimePlayerX"),
                app_name: Some("QuickTime Player"),
                ax_tokens: &["QuartzCore", "QTMovieView"],
            },
            ToolkitHints {
                app_name: Some("JavaScript Playground"),
                ax_tokens: &["JavaScriptCore", "awaitHandler", "upswing"],
                ..Default::default()
            },
            ToolkitHints {
                bundle_id: Some("com.example.butterfly"),
                app_name: Some("Butterfly Notes"),
                ax_tokens: &["ButterflyView"],
            },
            // Chromium / Electron / VS Code identifiers & native AppKit fonts must not false-positive
            ToolkitHints {
                bundle_id: Some("com.microsoft.VSCode"),
                app_name: Some("Visual Studio Code"),
                ax_tokens: &["workbench.view.extension.java"],
            },
            ToolkitHints {
                bundle_id: Some("com.google.Chrome"),
                app_name: Some("Google Chrome"),
                ax_tokens: &["flutter-docs"],
            },
            ToolkitHints {
                bundle_id: Some("com.google.Chrome"),
                app_name: Some("Google Chrome"),
                ax_tokens: &["swing-chart"],
            },
            ToolkitHints {
                bundle_id: Some("com.apple.TextEdit"),
                app_name: Some("TextEdit"),
                ax_tokens: &["JetBrainsMono-Regular"],
            },
            ToolkitHints {
                bundle_id: Some("com.microsoft.VSCode"),
                app_name: Some("Visual Studio Code"),
                ax_tokens: &["workbench.view.extension.qt6", "qt5-docs"],
            },
        ] {
            assert_eq!(
                classify_toolkit_hints(&hints),
                None,
                "unexpected match for {hints:?}"
            );
        }
    }

    #[test]
    fn region_scan_keeps_searching_after_non_pointer_match_for_libreoffice_mixed_process() {
        // LibreOffice maps both `libjvm.dylib` (Java) and `libvclplug_osxlo.dylib` (Vcl).
        // The region-walk accumulator must not short-circuit on `Java`, and must stop once `Vcl`
        // (a pointer-reading toolkit) is reached.
        let mut best = None;
        assert!(
            !accumulate_app_toolkit_path(
                &mut best,
                "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home/lib/server/libjvm.dylib",
            ),
            "non-pointer Java match must not short-circuit region walk"
        );
        assert_eq!(best, Some(AppToolkit::Java));
        assert!(
            accumulate_app_toolkit_path(
                &mut best,
                "/Applications/LibreOffice.app/Contents/Frameworks/libvclplug_osxlo.dylib",
            ),
            "pointer-reading Vcl match must finalize region walk"
        );
        assert_eq!(best, Some(AppToolkit::Vcl));

        assert_eq!(
            classify_toolkit_from_images_and_hints(
                [
                    "/Library/Java/JavaVirtualMachines/temurin-21.jdk/Contents/Home/lib/server/libjvm.dylib",
                    "/Applications/LibreOffice.app/Contents/Frameworks/libvclplug_osxlo.dylib",
                ],
                &ToolkitHints::default(),
            ),
            Some(AppToolkit::Vcl)
        );
    }

    #[test]
    fn electron_path_containing_java_qt_flutter_directories_is_not_misclassified() {
        let path = "/Users/java/projects/qt/flutter/Electron.app/Contents/Frameworks/Electron Framework.framework/Versions/A/Electron Framework";
        assert_eq!(classify_app_toolkit_path(path), None);
        assert_eq!(classify_image_path(path), None);
    }

    #[test]
    fn combined_classifier_prioritizes_pointer_reading_images_and_falls_back_to_hints() {
        let qt_hints = ToolkitHints {
            ax_tokens: &["QWidget"],
            ..Default::default()
        };
        // Statically linked Qt app with no Qt dylib still resolves via hints.
        assert_eq!(
            classify_toolkit_from_images_and_hints(
                ["/Applications/Telegram.app/Contents/MacOS/Telegram"],
                &qt_hints,
            ),
            Some(AppToolkit::Qt)
        );
        // Pointer-reading toolkit image takes precedence over other toolkits/hints.
        assert_eq!(
            classify_toolkit_from_images_and_hints(
                [
                    "/opt/homebrew/opt/qt/lib/libQt6Gui.6.dylib",
                    "/Library/Frameworks/Tk.framework/Versions/8.6/Tk",
                ],
                &qt_hints,
            ),
            Some(AppToolkit::Tk)
        );
        // Dynamic Flutter image takes precedence over empty hints.
        assert_eq!(
            classify_toolkit_from_images_and_hints(
                ["/Applications/Demo.app/Contents/Frameworks/FlutterMacOS.framework/Versions/A/FlutterMacOS"],
                &ToolkitHints::default(),
            ),
            Some(AppToolkit::Flutter)
        );
    }

    #[test]
    fn app_toolkit_metadata_and_text_insert_policy_contract() {
        assert_eq!(AppToolkit::from(PointerReadingToolkit::Tk), AppToolkit::Tk);
        assert_eq!(
            AppToolkit::from(PointerReadingToolkit::Vcl),
            AppToolkit::Vcl
        );
        assert_eq!(
            AppToolkit::from(PointerReadingToolkit::GdkQuartz),
            AppToolkit::GdkQuartz
        );

        assert_eq!(AppToolkit::Tk.name(), "tk");
        assert_eq!(AppToolkit::Vcl.name(), "libreoffice-vcl");
        assert_eq!(AppToolkit::GdkQuartz.name(), "gtk3-quartz");
        assert_eq!(AppToolkit::Qt.name(), "qt");
        assert_eq!(AppToolkit::Java.name(), "java");
        assert_eq!(AppToolkit::Flutter.name(), "flutter");

        assert_eq!(
            AppToolkit::Tk.pointer_reading(),
            Some(PointerReadingToolkit::Tk)
        );
        assert_eq!(
            AppToolkit::Vcl.pointer_reading(),
            Some(PointerReadingToolkit::Vcl)
        );
        assert_eq!(
            AppToolkit::GdkQuartz.pointer_reading(),
            Some(PointerReadingToolkit::GdkQuartz)
        );
        assert_eq!(AppToolkit::Qt.pointer_reading(), None);
        assert_eq!(AppToolkit::Java.pointer_reading(), None);
        assert_eq!(AppToolkit::Flutter.pointer_reading(), None);

        assert_eq!(
            AppToolkit::Vcl.text_insert_policy(),
            TextInsertPolicy::KeyEventsOnly
        );
        assert_eq!(
            AppToolkit::Qt.text_insert_policy(),
            TextInsertPolicy::PreferKeyEventsFallback
        );
        assert_eq!(
            AppToolkit::Java.text_insert_policy(),
            TextInsertPolicy::PreferKeyEventsFallback
        );
        assert_eq!(
            AppToolkit::Flutter.text_insert_policy(),
            TextInsertPolicy::PreferKeyEventsFallback
        );
        assert_eq!(
            AppToolkit::Tk.text_insert_policy(),
            TextInsertPolicy::AxSelectedTextFirst
        );
        assert_eq!(
            AppToolkit::GdkQuartz.text_insert_policy(),
            TextInsertPolicy::AxSelectedTextFirst
        );

        for toolkit in [
            AppToolkit::Tk,
            AppToolkit::Vcl,
            AppToolkit::GdkQuartz,
            AppToolkit::Qt,
            AppToolkit::Java,
            AppToolkit::Flutter,
        ] {
            assert!(!toolkit.diagnostic_note().is_empty(), "{toolkit:?}");
        }
    }
}
