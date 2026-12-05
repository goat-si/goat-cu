// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Output and window capture via `ext-image-copy-capture-v1` (staging).
//!
//! The wlroots `zwlr_screencopy_manager_v1` capture path in `mod.rs` works
//! on wlroots compositors (sway, labwc) but is missing from compositors
//! that don't speak wlroots protocols (GNOME mutter, KDE Plasma <6.2).
//! The staging `ext-image-copy-capture-v1` protocol replaces wlr-screencopy
//! across the ecosystem — sway 1.10+, labwc 0.8+, hyprland 0.45+, KDE
//! Plasma 6.2+, GNOME mutter 47+ all implement it. niri (26.04) does not; it
//! keeps wlr-screencopy.
//!
//! Both captures share one session/frame path and differ only in the source:
//!
//! - output: `ext_output_image_capture_source_manager_v1.create_source(wl_output)`
//!   for the FIRST `wl_output` advertised;
//! - window: `ext_foreign_toplevel_image_capture_source_manager_v1.create_source(handle)`
//!   for the `ext_foreign_toplevel_list_v1` handle whose identifier is the one
//!   [`super::ext_toplevel`] assigned the requested window id. The source names
//!   that exact toplevel, so covering windows never appear in the pixels.
//!
//! Then: `ext_image_copy_capture_manager_v1.create_session(source, options)`
//!   → session emits buffer_size + shm_format + done
//!   → allocate wl_shm pool + wl_buffer matching the size/format
//!   → session.create_frame() → frame.attach_buffer(buffer) → frame.capture()
//!   → frame emits ready (success) or failed (error)
//!   → read pixels out of the mmap'd buffer, PNG-encode, destroy

use std::collections::HashMap;
use std::time::Duration;

use wayland_client::{
    event_created_child,
    protocol::{
        wl_buffer::WlBuffer,
        wl_callback::WlCallback,
        wl_output::WlOutput,
        wl_registry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
    },
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self as ext_handle, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{
        self as ext_list, ExtForeignToplevelListV1, EVT_TOPLEVEL_OPCODE,
    },
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{self, ExtImageCopyCaptureManagerV1},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};

#[derive(Default)]
struct CapState {
    /// Bind the toplevel list and its capture-source manager (window capture).
    want_toplevels: bool,
    output: Option<WlOutput>,
    source_mgr: Option<ExtOutputImageCaptureSourceManagerV1>,
    toplevel_source_mgr: Option<ExtForeignToplevelImageCaptureSourceManagerV1>,
    toplevel_list: Option<ExtForeignToplevelListV1>,
    /// Live toplevel handles with the identifier each reported.
    toplevels: HashMap<u32, (ExtForeignToplevelHandleV1, Option<String>)>,
    copy_mgr: Option<ExtImageCopyCaptureManagerV1>,
    shm: Option<WlShm>,
    // Buffer specs reported by the session before we allocate.
    fmt: Option<u32>,
    width: u32,
    height: u32,
    stride: u32,
    done: bool,
    // Frame outcome
    ready: bool,
    failed: bool,
    fail_reason: Option<u32>,
}

/// Connect, bind the advertised globals, and let toplevel handles arrive.
fn connect_capture_state(
    want_toplevels: bool,
) -> anyhow::Result<(Connection, EventQueue<CapState>, CapState)> {
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<CapState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = CapState {
        want_toplevels,
        ..CapState::default()
    };
    queue.roundtrip(&mut state)?;
    for _ in 0..3 {
        queue.roundtrip(&mut state)?;
    }
    Ok((conn, queue, state))
}

/// Capture the first `wl_output` via ext-image-copy-capture-v1, return raw
/// PNG bytes. Falls back to the caller's next tier when the compositor
/// doesn't expose the protocol — surface a typed anyhow::Error so
/// `DisplayRoute::ExtImageCopy` can pass on to the portal.
pub fn screenshot_via_ext_copy() -> anyhow::Result<Vec<u8>> {
    let (conn, mut queue, mut state) = connect_capture_state(false)?;
    let qh = queue.handle();
    let output = state
        .output
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor exposed no wl_output"))?;
    let source_mgr = state.source_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!("compositor does not expose ext_output_image_capture_source_manager_v1")
    })?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&output, &qh, ());
    capture_source(&conn, &mut queue, &mut state, source, None)
}

/// Capture exactly the toplevel that [`super::ext_toplevel`] listed as
/// `window_id`, return raw PNG bytes. Fails when the id was never assigned
/// in this process, the toplevel has closed, or the compositor lacks the
/// toplevel list or its capture-source manager.
pub fn screenshot_window_via_ext_copy(window_id: u64) -> anyhow::Result<Vec<u8>> {
    let identifier = super::ext_toplevel::identifier_for_window_id(window_id).ok_or_else(|| {
        anyhow::anyhow!("window {window_id} was not listed through ext_foreign_toplevel_list_v1")
    })?;
    toplevel_copy(Connection::connect_to_env()?, &identifier, None)
}

/// Capture the toplevel whose `ext_foreign_toplevel_handle_v1` carries
/// `identifier`, return raw PNG bytes. The compositor copies that window's
/// own content, so covering windows and other workspaces never show.
pub fn screenshot_toplevel(identifier: &str) -> anyhow::Result<Vec<u8>> {
    toplevel_copy(Connection::connect_to_env()?, identifier, None)
}

/// [`screenshot_toplevel`] on the attested niri socket, with every round
/// trip bounded by `deadline`, so a stalled niri ends the copy instead of
/// hanging it.
pub(super) fn screenshot_niri_toplevel(
    identifier: &str,
    deadline: std::time::Instant,
) -> anyhow::Result<Vec<u8>> {
    let conn = Connection::from_socket(super::niri::attested_wayland_socket()?)?;
    toplevel_copy(conn, identifier, Some(deadline))
}

fn toplevel_copy(
    conn: Connection,
    identifier: &str,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<Vec<u8>> {
    let mut queue = conn.new_event_queue::<CapState>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut state = CapState {
        want_toplevels: true,
        ..CapState::default()
    };
    sync(&conn, &mut queue, &mut state, deadline)?;
    if state.toplevel_list.is_none() {
        anyhow::bail!("compositor does not expose ext_foreign_toplevel_list_v1");
    }
    let source_mgr = state.toplevel_source_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!(
            "compositor does not expose ext_foreign_toplevel_image_capture_source_manager_v1"
        )
    })?;
    for _ in 0..3 {
        sync(&conn, &mut queue, &mut state, deadline)?;
    }

    let handle = matching_handle(&state.toplevels, identifier).ok_or_else(|| {
        anyhow::anyhow!("the compositor no longer lists toplevel {identifier:?}")
    })?;
    let source: ExtImageCaptureSourceV1 = source_mgr.create_source(&handle, &qh, ());
    capture_source(&conn, &mut queue, &mut state, source, deadline)
}

/// The live handle whose identifier is `identifier`, if exactly one has it.
fn matching_handle<H: Clone>(
    toplevels: &HashMap<u32, (H, Option<String>)>,
    identifier: &str,
) -> Option<H> {
    let mut matches = toplevels
        .values()
        .filter(|(_, id)| id.as_deref() == Some(identifier));
    let (handle, _) = matches.next()?;
    matches.next().is_none().then(|| handle.clone())
}

/// One round trip, bounded by `deadline` when there is one.
fn sync(
    conn: &Connection,
    queue: &mut EventQueue<CapState>,
    state: &mut CapState,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<()> {
    match deadline {
        Some(deadline) => super::bounded_roundtrip(conn, queue, state, deadline),
        None => queue.roundtrip(state).map(drop).map_err(Into::into),
    }
}

/// Run one capture session on `source` and PNG-encode the frame. With a
/// `deadline`, no wait outlasts it.
fn capture_source(
    conn: &Connection,
    queue: &mut EventQueue<CapState>,
    state: &mut CapState,
    source: ExtImageCaptureSourceV1,
    deadline: Option<std::time::Instant>,
) -> anyhow::Result<Vec<u8>> {
    let qh = queue.handle();
    let copy_mgr = state.copy_mgr.clone().ok_or_else(|| {
        anyhow::anyhow!("compositor does not expose ext_image_copy_capture_manager_v1")
    })?;
    let shm = state
        .shm
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor does not expose wl_shm"))?;

    let session: ExtImageCopyCaptureSessionV1 = copy_mgr.create_session(
        &source,
        ext_image_copy_capture_manager_v1::Options::empty(),
        &qh,
        (),
    );

    // Wait for the session to announce buffer dimensions + format + done.
    let within = |wait: Duration| {
        let until = std::time::Instant::now() + wait;
        deadline.map_or(until, |deadline| deadline.min(until))
    };
    let specs_by = within(Duration::from_secs(3));
    while !state.done && std::time::Instant::now() < specs_by {
        sync(conn, queue, state, deadline)?;
        if state.width > 0 && state.height > 0 && state.fmt.is_some() {
            // Some compositors don't emit `done` explicitly — proceed once
            // we have geometry + format.
            state.done = true;
        }
    }
    if !state.done || state.width == 0 || state.height == 0 || state.fmt.is_none() {
        session.destroy();
        source.destroy();
        anyhow::bail!(
            "ext-image-copy-capture session never reported buffer specs (w={}, h={}, fmt={:?})",
            state.width,
            state.height,
            state.fmt
        );
    }

    // Checked arithmetic on compositor-provided sizes. A malicious or
    // buggy compositor could announce dimensions that overflow `usize` on
    // multiplication — we refuse to allocate in that case rather than
    // wrapping and reading past the buffer.
    let stride = if state.stride > 0 {
        state.stride
    } else {
        state.width.checked_mul(4).ok_or_else(|| {
            anyhow::anyhow!(
                "compositor advertised width that overflows stride: {}",
                state.width
            )
        })?
    };
    if stride < state.width.saturating_mul(4) {
        anyhow::bail!(
            "compositor stride {} is smaller than width*4 {}; refusing to allocate (would alias rows)",
            stride, state.width.saturating_mul(4)
        );
    }
    let size = (stride as usize)
        .checked_mul(state.height as usize)
        .ok_or_else(|| {
            anyhow::anyhow!(
                "compositor buffer size overflows usize: stride={} height={}",
                stride,
                state.height
            )
        })?;
    let raw_fmt = state.fmt.unwrap_or_default();
    let fmt: wl_shm::Format = wl_shm::Format::try_from(raw_fmt).map_err(|_| {
        anyhow::anyhow!("compositor advertised unsupported wl_shm format {raw_fmt:#x}")
    })?;

    // Allocate the wl_shm buffer.
    let (fd, ptr) = super::anon_shm(size)?;
    use std::os::fd::AsFd as _;
    let pool_fd = unsafe { super::borrowed_fd(fd) };
    let pool: WlShmPool = shm.create_pool(pool_fd.as_fd(), size as i32, &qh, ());
    let buffer: WlBuffer = pool.create_buffer(
        0,
        state.width as i32,
        state.height as i32,
        stride as i32,
        fmt,
        &qh,
        (),
    );

    // Create + run the frame.
    let frame: ExtImageCopyCaptureFrameV1 = session.create_frame(&qh, ());
    frame.attach_buffer(&buffer);
    frame.capture();
    let mut outcome = sync(conn, queue, state, deadline);

    let frame_by = within(Duration::from_secs(5));
    while outcome.is_ok() && !state.ready && !state.failed && std::time::Instant::now() < frame_by {
        outcome = sync(conn, queue, state, deadline);
    }
    let result = outcome.and_then(|()| {
        if state.failed {
            anyhow::bail!(
                "ext-image-copy-capture frame failed (reason={:?})",
                state.fail_reason
            );
        }
        if !state.ready {
            anyhow::bail!("ext-image-copy-capture frame timed out without ready event");
        }
        let pixels: &[u8] = unsafe { std::slice::from_raw_parts(ptr as *const u8, size) };
        encode_buffer_to_png(pixels, state.width, state.height, stride, fmt)
    });

    frame.destroy();
    session.destroy();
    source.destroy();
    buffer.destroy();
    pool.destroy();
    sync(conn, queue, state, deadline).ok();
    super::cleanup_mmap(ptr, size, fd);
    result
}

fn encode_buffer_to_png(
    pixels: &[u8],
    width: u32,
    height: u32,
    stride: u32,
    fmt: wl_shm::Format,
) -> anyhow::Result<Vec<u8>> {
    // The image crate expects RGBA8888 row-packed. wl_shm gives us Argb8888
    // / Xrgb8888 which in little-endian memory layout is BGRA / BGRX. Swap
    // channels into RGBA and pack rows.
    let mut rgba: Vec<u8> = Vec::with_capacity((width as usize) * (height as usize) * 4);
    for y in 0..(height as usize) {
        let row_start = y * (stride as usize);
        for x in 0..(width as usize) {
            let i = row_start + x * 4;
            let b = pixels[i];
            let g = pixels[i + 1];
            let r = pixels[i + 2];
            let a = match fmt {
                wl_shm::Format::Xrgb8888 => 0xFF,
                _ => pixels[i + 3],
            };
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }

    use image::{codecs::png::PngEncoder, ImageBuffer, Rgba};
    let img: ImageBuffer<Rgba<u8>, _> = ImageBuffer::from_raw(width, height, rgba)
        .ok_or_else(|| anyhow::anyhow!("internal: buffer dims mismatch ({}x{})", width, height))?;
    let mut out: Vec<u8> = Vec::new();
    use image::ImageEncoder;
    PngEncoder::new(&mut out).write_image(
        img.as_raw(),
        width,
        height,
        image::ExtendedColorType::Rgba8,
    )?;
    Ok(out)
}

// ── Wayland Dispatch impls ───────────────────────────────────────────────

wayland_client::delegate_dispatch!(CapState: [WlCallback: super::Answered] => super::Answered);

impl Dispatch<wl_registry::WlRegistry, ()> for CapState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_output" => {
                    if state.output.is_none() {
                        state.output =
                            Some(registry.bind::<WlOutput, _, _>(name, version.min(4), qh, ()));
                    }
                }
                "wl_shm" => {
                    state.shm = Some(registry.bind::<WlShm, _, _>(name, 1, qh, ()));
                }
                "ext_output_image_capture_source_manager_v1" => {
                    state.source_mgr =
                        Some(registry.bind::<ExtOutputImageCaptureSourceManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ));
                }
                "ext_image_copy_capture_manager_v1" => {
                    state.copy_mgr =
                        Some(registry.bind::<ExtImageCopyCaptureManagerV1, _, _>(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_list_v1" if state.want_toplevels => {
                    state.toplevel_list =
                        Some(registry.bind::<ExtForeignToplevelListV1, _, _>(name, 1, qh, ()));
                }
                "ext_foreign_toplevel_image_capture_source_manager_v1" if state.want_toplevels => {
                    state.toplevel_source_mgr = Some(
                        registry.bind::<ExtForeignToplevelImageCaptureSourceManagerV1, _, _>(
                            name,
                            1,
                            qh,
                            (),
                        ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelListV1,
        _: ext_list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }

    event_created_child!(CapState, ExtForeignToplevelListV1, [
        EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for CapState {
    fn event(
        state: &mut Self,
        handle: &ExtForeignToplevelHandleV1,
        event: ext_handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let id = handle.id().protocol_id();
        match event {
            // The identifier never changes for a handle's lifetime.
            ext_handle::Event::Identifier { identifier } => {
                state
                    .toplevels
                    .insert(id, (handle.clone(), Some(identifier)));
            }
            ext_handle::Event::Closed => {
                state.toplevels.remove(&id);
                handle.destroy();
            }
            _ => {
                state
                    .toplevels
                    .entry(id)
                    .or_insert_with(|| (handle.clone(), None));
            }
        }
    }
}

impl Dispatch<ExtForeignToplevelImageCaptureSourceManagerV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtForeignToplevelImageCaptureSourceManagerV1,
        _: <ExtForeignToplevelImageCaptureSourceManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlOutput, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &WlOutput,
        _: <WlOutput as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlShm, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &WlShm,
        _: <WlShm as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlShmPool, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &WlShmPool,
        _: <WlShmPool as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<WlBuffer, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &WlBuffer,
        _: <WlBuffer as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ExtOutputImageCaptureSourceManagerV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtOutputImageCaptureSourceManagerV1,
        _: <ExtOutputImageCaptureSourceManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ExtImageCaptureSourceV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtImageCaptureSourceV1,
        _: <ExtImageCaptureSourceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ExtImageCopyCaptureManagerV1, ()> for CapState {
    fn event(
        _: &mut Self,
        _: &ExtImageCopyCaptureManagerV1,
        _: <ExtImageCopyCaptureManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for CapState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: <ExtImageCopyCaptureSessionV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event as Ev;
        match event {
            Ev::BufferSize { width, height } => {
                state.width = width;
                state.height = height;
            }
            Ev::ShmFormat { format } => {
                if state.fmt.is_none() {
                    if let Ok(f) = format.into_result() {
                        state.fmt = Some(f as u32);
                    }
                }
            }
            Ev::Done => {
                state.done = true;
            }
            _ => {}
        }
    }
}
impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for CapState {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: <ExtImageCopyCaptureFrameV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event as Ev;
        match event {
            Ev::Ready => state.ready = true,
            Ev::Failed { reason } => {
                state.failed = true;
                state.fail_reason = reason.into_result().ok().map(|r| r as u32);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::matching_handle;
    use std::collections::HashMap;

    #[test]
    fn handle_is_chosen_by_identifier_only_when_unique() {
        let mut toplevels = HashMap::new();
        toplevels.insert(1, ("a", Some("id-a".to_string())));
        toplevels.insert(2, ("b", Some("id-b".to_string())));
        toplevels.insert(3, ("pending", None));
        assert_eq!(matching_handle(&toplevels, "id-b"), Some("b"));
        assert_eq!(matching_handle(&toplevels, "id-gone"), None);
        // A duplicate identifier cannot prove which surface is meant.
        toplevels.insert(4, ("b2", Some("id-b".to_string())));
        assert_eq!(matching_handle(&toplevels, "id-b"), None);
    }
}
