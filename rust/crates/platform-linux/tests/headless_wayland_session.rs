// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

#![cfg(target_os = "linux")]

use platform_linux::desktop::{desktop, Compositor, Desktop};
use wayland_client::{
    globals::{registry_queue_init, GlobalListContents},
    protocol::wl_registry,
    Connection, Dispatch, QueueHandle,
};

fn display_available(name: &str, required: &str) -> bool {
    if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
        return true;
    }
    assert_ne!(
        std::env::var(required).as_deref(),
        Ok("1"),
        "{name} is required"
    );
    eprintln!("skipping: {name} is unset");
    false
}

#[test]
#[ignore]
fn a_headless_wayland_session_is_classified_as_native_wayland() {
    if !display_available("WAYLAND_DISPLAY", "CUA_TEST_REQUIRE_HEADLESS_WAYLAND") {
        return;
    }
    for name in [
        "HYPRLAND_INSTANCE_SIGNATURE",
        "NIRI_SOCKET",
        "CUA_INJECT_SOCKET",
    ] {
        if std::env::var_os(name).is_some_and(|v| !v.is_empty()) {
            eprintln!("skipping: {name} is set");
            return;
        }
    }
    assert_eq!(desktop(), Desktop::Wayland(Compositor::Other));
}

struct Registry;
impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Registry {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[test]
#[ignore]
fn the_headless_compositor_advertises_the_core_globals() {
    if !display_available("WAYLAND_DISPLAY", "CUA_TEST_REQUIRE_HEADLESS_WAYLAND") {
        return;
    }
    let connection = Connection::connect_to_env().expect("connect to Wayland");
    let (globals, _queue) =
        registry_queue_init::<Registry>(&connection).expect("registry roundtrip");
    globals.contents().with_list(|list| {
        eprintln!("Wayland globals: {list:#?}");
        for interface in ["wl_compositor", "wl_shm", "xdg_wm_base"] {
            assert!(
                list.iter().any(|global| global.interface == interface),
                "missing {interface}"
            );
        }
    });
}

#[test]
#[ignore]
fn an_x11_display_without_wayland_is_classified_as_x11() {
    if !display_available("DISPLAY", "CUA_TEST_REQUIRE_HEADLESS_X11") {
        return;
    }
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        assert_ne!(
            std::env::var("CUA_TEST_REQUIRE_HEADLESS_X11").as_deref(),
            Ok("1"),
            "WAYLAND_DISPLAY must be unset"
        );
        eprintln!("skipping: WAYLAND_DISPLAY is set");
        return;
    }
    assert_eq!(desktop(), Desktop::X11);
}
