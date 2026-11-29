#!/usr/bin/env python3
"""Generate the reproducible GOAT Default dotLottie source (stdlib only)."""

import math
from pathlib import Path
from zipfile import ZipFile

import build_default_theme as cua

OUTPUT = Path(__file__).with_name("goat.default.lottie")
ACTIONS = ("idle", "observe", "click", "drag", "scroll", "text", "key",
           "navigate", "app", "transfer", "record", "system")
HOTSPOT = (48, 30)
COLOR = [13 / 255, 13 / 255, 13 / 255, 1]


def animation(action):
    frames = 120 if action == "idle" else 1
    # 3 canvas units per viewBox unit gives a 57-unit (18.7 pt) arrow,
    # comparable to the built-in pointer's roughly 60-unit height.
    arrow = cua.points([(48, 30), (48, 87), (63, 72), (87, 74.4)],
                       closed=True, name="GOAT arrow")
    layers = []
    # Approximate the radial stops with overlapping translucent disks. The
    # outer-to-inner alpha increments approximate 0, .0605 and .11.
    for radius, alpha in [(42.67, 1.2), (35, 1.3), (27, 1.5),
                          (19.2, 2.1), (13, 2.3), (7, 2.6)]:
        layers.append(cua.shape_layer(len(layers) + 1, "Halo",
                      [cua.ellipse(66, 58, radius * 2, radius * 2, name="Halo"),
                       cua.fill(COLOR, alpha)], frames))
    layers.append(cua.shape_layer(len(layers) + 1, "Arrow",
                  [arrow, cua.fill(COLOR), cua.stroke(cua.WHITE, 4.5)], frames))
    if action == "idle":
        # Sampling at every authored frame reproduces the sin/cos phase of
        # cursor_pose::float_at, including half its 5-canvas-unit lift.
        phases = [(i, 2 * math.pi * i / 120) for i in range(121)]
        pos = cua.animated([(i, [HOTSPOT[0] + (1.6 * 128 / 42) * math.sin(t),
                                    HOTSPOT[1] + (2.0 * 128 / 42) * math.cos(t) - 2.5])
                            for i, t in phases], linear=True)
        rot = cua.animated([(i, 1.2 * math.cos(t)) for i, t in phases], linear=True)
        for layer in layers:
            layer["ks"]["a"] = cua.static(list(HOTSPOT))
            layer["ks"]["p"] = pos
            layer["ks"]["r"] = rot
    return cua.lottie("action_" + action, frames, layers)


def main():
    manifest = {"version": "2", "generator": "GOAT Default cursor generator",
                "animations": [{"id": "action_" + action, "name": "action_" + action}
                               for action in ACTIONS]}
    theme = {"schema": "cua.cursor-theme/2", "id": "goat.default",
             "name": "GOAT Default", "version": "1.0.0", "author": "GOAT",
             "license": "MIT", "compatibility": {"profile": "cua-driver-actions-v2", "semantics": 2},
             "canvas": {"width": 128, "height": 128, "fps": 30},
             "hotspot": {"x": HOTSPOT[0], "y": HOTSPOT[1]},
             "actions": {action: {"animation": "action_" + action, "still_frame": 0}
                         for action in ACTIONS}}
    with ZipFile(OUTPUT, "w") as archive:
        cua.write_entry(archive, "manifest.json", cua.encoded_json(manifest))
        cua.write_entry(archive, "cua/theme.json", cua.encoded_json(theme))
        for action in ACTIONS:
            cua.write_entry(archive, "a/action_" + action + ".json", cua.encoded_json(animation(action)))
    print(OUTPUT)


if __name__ == "__main__":
    main()
