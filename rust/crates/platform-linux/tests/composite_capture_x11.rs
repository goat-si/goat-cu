#![cfg(target_os = "linux")]

//! A window that extends past the root cannot be read through its window
//! drawable (the server answers BadMatch); capture reads its backing pixmap.

use anyhow::Result;
use platform_linux::capture::screenshot_window_bytes;
use x11rb::connection::Connection;
use x11rb::protocol::xproto::*;
use x11rb::wrapper::ConnectionExt as _;

#[test]
#[ignore = "requires an isolated X11 display"]
fn window_extending_past_the_root_is_captured_whole() -> Result<()> {
    let (conn, screen) = x11rb::connect(None)?;
    let screen = &conn.setup().roots[screen];
    let window = conn.generate_id()?;
    let red = 0x00ff_0000;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        screen.root,
        -40,
        10,
        120,
        80,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(red),
    )?
    .check()?;
    conn.map_window(window)?.check()?;
    conn.sync()?;

    let png = screenshot_window_bytes(window.into())?;
    let image = image::load_from_memory(&png)?.to_rgba8();
    assert_eq!(image.dimensions(), (120, 80));
    // The part left of the root edge is present too.
    assert_eq!(image.get_pixel(5, 40).0, [255, 0, 0, 255]);
    assert_eq!(image.get_pixel(100, 40).0, [255, 0, 0, 255]);

    conn.destroy_window(window)?.check()?;
    Ok(())
}
