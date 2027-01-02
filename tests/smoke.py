#!/usr/bin/env python3
"""Runs the PointKeys program against a small simulated Wayland display.

Usage: python3 tests/smoke.py [target/release/pointkeys] [--data DIR]

It clicks and touches keys, plays the part of text fields (also ones that
report late or in steps, as Firefox does), and checks the text, key presses
and learned words that come out. It needs no desktop, installs nothing and
uses a temporary home folder for every case: Linux, Python 3.9+, libxkbcommon
and XKB data are enough. Exit code 1 means that a check failed.

It models only the parts of the protocols PointKeys uses, so it can't replace
trying a real desktop. Click positions assume the default US layout, and slot
numbers the shipped dictionary: update them when either changes.
"""

import argparse
import array
import ctypes as ct
import os
import select
import shutil
import socket
import struct
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def encode(*args):
    data = bytearray()
    for value in args:
        if isinstance(value, str):
            raw = value.encode() + b"\0"
            data += struct.pack("=I", len(raw)) + raw + b"\0" * (-len(raw) % 4)
        else:
            data += struct.pack("=I", int(value) & 0xFFFFFFFF)
    return data


def keymap(layout):
    x = ct.CDLL("libxkbcommon.so.0")
    ptr = ct.c_void_p

    def bind(name, ret, *params):
        fn = getattr(x, name)
        fn.restype, fn.argtypes = ret, params
        return fn

    context = bind("xkb_context_new", ptr, ct.c_int)(0)
    if not context:
        raise RuntimeError("Could not initialize libxkbcommon")
    names = (ct.c_char_p * 5)(None, None, layout.encode(), None, None)
    key = bind("xkb_keymap_new_from_names", ptr, ptr, ptr, ct.c_int)(context, names, 0)
    if not key:
        raise ValueError(f"No XKB layout {layout}")
    data = bind("xkb_keymap_get_as_string", ptr, ptr, ct.c_int)(key, 1)
    if not data:
        raise RuntimeError("Could not serialize XKB map")
    result = ct.string_at(data) + b"\0"
    ct.CDLL(None).free(ct.c_void_p(data))
    bind("xkb_keymap_unref", None, ptr)(key)
    bind("xkb_context_unref", None, ptr)(context)
    return result


class Display:
    """One private Wayland display per test. Supports only PointKeys' required requests."""

    def __init__(self, exe, data, layout="us", config="", screen=None, seat=7):
        self.tmp = tempfile.TemporaryDirectory(prefix="pk-test-")
        self.home = Path(self.tmp.name)
        self.out = self.home / ".local/share/pointkeys"
        self.out.mkdir(parents=True)
        for name in ["words.txt", "next.txt"]:
            shutil.copyfile(Path(data) / name, self.out / name)
        cfg = self.home / ".config/pointkeys/config"
        cfg.parent.mkdir(parents=True)
        cfg.write_text(config)
        self.socket, child = socket.socketpair()
        env = {
            "PATH": "/usr/bin:/bin",
            "LANG": "C.UTF-8",
            "HOME": str(self.home),
            "XDG_RUNTIME_DIR": str(self.home),
            "WAYLAND_SOCKET": str(child.fileno()),
            "DBUS_SESSION_BUS_ADDRESS": "unix:path=" + str(self.home / "no-bus"),
        }
        self.log = (self.home / "status").open("w+")
        with child:
            self.process = subprocess.Popen(
                [str(Path(exe).resolve(strict=True))],
                env=env,
                cwd=self.home,
                pass_fds=(child.fileno(),),
                stderr=self.log,
                stdout=self.log,
            )
        self.globals = {
            "wl_compositor": 4,
            "wl_shm": 1,
            "zwlr_layer_shell_v1": 4,
            "wl_seat": seat,
            "org_kde_kwin_fake_input": 4,
        }
        self.globals["zwp_input_method_v1"] = 1
        self.screen = screen
        if screen:
            self.globals["wl_output"] = 2
            self.globals["zxdg_output_manager_v1"] = 3
        self.map = keymap(layout)
        self.pending = b""
        self.fds = []
        self.objects = {1: "wl_display"}
        self.ids = {}
        self.events = []
        self.pools = {}
        self.buffers = {}
        self.attached = None
        self.frames = []
        self.configured = False
        self.entered = False
        self.image = None
        self.commits = 0
        self.margin = None
        self.ctx = 0xFEFFFFFF
        try:
            self.run(8, start=True)
            if (
                self.image is None
                or "wl_keyboard" not in self.ids
                or "org_kde_kwin_fake_input" not in self.ids
            ):
                raise RuntimeError(
                    "No display frame, keymap or virtual key target. "
                    + (self.home / "status").read_text()
                )
        except BaseException:
            self.close()
            raise

    def __enter__(self):
        return self

    def __exit__(self, *unused):
        self.close()

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=2)
            except subprocess.TimeoutExpired:
                self.process.kill()
                self.process.wait()
        for fd in [*self.fds, *self.pools.values(), *[b[0] for b in self.buffers.values()]]:
            os.close(fd)
        self.socket.close()
        self.log.close()
        self.tmp.cleanup()

    def name(self, obj, kind):
        self.objects[obj] = kind
        self.ids[kind] = obj

    def send(self, obj, opcode, *args, fd=None):
        if isinstance(obj, str):
            obj = self.ids[obj]
        payload = encode(*args)
        data = encode(obj, (len(payload) + 8) * 65536 + opcode) + payload
        if fd is None:
            self.socket.sendall(data)
        else:
            self.socket.sendmsg(
                [data], [(socket.SOL_SOCKET, socket.SCM_RIGHTS, array.array("i", [fd]))]
            )

    def run(self, seconds=0.04, start=False):
        end = time.monotonic() + seconds
        while time.monotonic() < end:
            if not select.select([self.socket], [], [], max(0, end - time.monotonic()))[0]:
                break
            data, ctrl, _, _ = self.socket.recvmsg(131072, 512)
            if not data:
                raise RuntimeError("Client closed early. " + (self.home / "status").read_text())
            for level, kind, block in ctrl:
                if kind == socket.SCM_RIGHTS:
                    self.fds.extend(array.array("i", block))
            self.pending += data
            while len(self.pending) >= 8:
                obj, op, size = struct.unpack_from("=IHH", self.pending)
                if size < 8 or size % 4:
                    raise RuntimeError("Malformed Wayland event")
                if len(self.pending) < size:
                    break
                msg = self.pending[8:size]
                self.pending = self.pending[size:]
                self.handle(
                    self.objects.get(obj), obj, op, struct.unpack("=" + "I" * (len(msg) // 4), msg), msg
                )
            if start and self.image and "wl_keyboard" in self.ids:
                end = min(end, time.monotonic() + 0.15)

    # Wayland opcodes are relative to each interface. Supply registry, seat,
    # keymap, layer configuration and frame callbacks. Only edit requests,
    # commits and outgoing key events are relevant to these tests.
    def handle(self, kind, obj, op, args, body):
        if kind == "wl_display":
            if op == 1:
                self.name(args[0], "wl_registry")
                for n, (interface, v) in enumerate(self.globals.items()):
                    self.send(args[0], 0, n + 1, interface, v)
            if op == 0:
                self.send(args[0], 0, 1)
                self.send(1, 1, args[0])
        elif kind == "wl_registry":
            interface = body[8 : 8 + args[1] - 1].decode()
            self.name(args[-1], interface)
            if interface == "wl_seat":
                self.send(args[-1], 1, "test")
                self.send(args[-1], 0, 7)
            if interface == "wl_shm":
                for fmt in (0, 1):
                    self.send(args[-1], 0, fmt)
        elif kind == "wl_seat" and op < 3:
            self.name(args[0], ("wl_pointer", "wl_keyboard", "wl_touch")[op])
            if op == 1:
                self.send_map()
                self.send(args[0], 5, 25, 400)
        elif kind == "wl_compositor" and op == 0:
            self.name(args[0], "wl_surface")
            self.entered = self.configured = False
        elif kind == "zxdg_output_manager_v1" and op == 1:
            self.name(args[0], "xdg_output")
            self.resize_screen(*self.screen)
        elif kind == "zwlr_layer_shell_v1" and op == 0:
            self.name(args[0], "layer")
        elif kind == "layer":
            if op == 0:
                self.size = args
            if op == 3:
                self.margin = struct.unpack("=4i", body)
            if op == 7:
                self.send(1, 1, obj)
        elif kind == "wl_shm":
            self.pools[args[0]] = self.fds.pop(0)
            self.name(args[0], "pool")
        elif kind == "pool":
            if op == 0:
                self.name(args[0], "buffer")
                self.buffers[args[0]] = (os.dup(self.pools[obj]), *args[1:5])
            if op == 1:
                os.close(self.pools.pop(obj))
                self.send(1, 1, obj)
        elif kind == "buffer" and op == 0:
            os.close(self.buffers.pop(obj)[0])
            self.send(1, 1, obj)
        elif kind == "wl_surface":
            if op == 0:
                self.send(1, 1, obj)
            if op == 1:
                self.attached = args[0]
            if op == 3:
                self.frames.append(args[0])
            if op == 6:
                if not self.configured:
                    self.configured = True
                    self.send("layer", 0, 1, *self.size)
                if self.attached:
                    self.commits += 1
                    fd, off, w, h, stride = self.buffers[self.attached]
                    self.image = (w, h, stride, os.pread(fd, h * stride, off))
                    self.send(self.attached, 0)
                    self.attached = None
                for callback in self.frames:
                    self.send(callback, 0, 200)
                    self.send(1, 1, callback)
                self.frames.clear()
        elif kind == "context":
            if op == 1:
                self.events.append(("text", body[8 : 8 + args[1] - 1].decode()))
            if op == 5:
                self.events.append(("delete", struct.unpack_from("=i", body)[0], args[1]))
        elif kind == "org_kde_kwin_fake_input" and op == 10:
            self.events.append(("key", args[0], args[1]))

    def send_map(self, layout=None):
        if layout:
            self.map = keymap(layout)
        with tempfile.TemporaryFile(dir=self.home) as stream:
            stream.write(self.map)
            stream.seek(0)
            self.send("wl_keyboard", 0, 1, len(self.map), fd=stream.fileno())

    def resize_screen(self, width, height):
        self.send("wl_output", 0, 0, 0, 0, 0, 0, "test", "test", 0)
        self.send("wl_output", 1, 3, width, height, 60000)
        self.send("xdg_output", 0, 0, 0)
        self.send("xdg_output", 1, width, height)
        self.send("wl_output", 2)

    def focus(self, text="", pos=None, purpose=0, anchor=None):
        self.ctx += 1
        self.name(self.ctx, "context")
        self.send("zwp_input_method_v1", 0, self.ctx)
        self.send(self.ctx, 2, 0, purpose)
        self.report(text, pos, anchor)

    def report(self, text, pos=None, anchor=None):
        pos = len(text.encode()) if pos is None else pos
        self.send(self.ctx, 0, text, pos, pos if anchor is None else anchor)
        self.send(self.ctx, 4, 9)
        self.run(0.045)

    # Convert PointKeys' logical 15-column grid to wl_fixed coordinates.
    def pos(self, key):
        coords = {
            " ": (6, 5.3),
            "bk": (14, 1.3),
            "ctrl": (0.6, 5.3),
            "enter": (14, 3.3),
            "hide": (14.6, 0.4),
            "grip": (13.75, 0.4),
            "resize": (14.6, 5.3),
            "left": (11.75, 5.3),
            "right": (13.75, 5.3),
            "shift": (0.6, 4.3),
            "altgr": (10.75, 5.3),
            "esc": (0.55, 0.4),
            "tab": (0.6, 2.3),
        }
        if isinstance(key, int):
            x, y = 1.25 + 2.4 * (key + 0.5), 0.4
        elif key in coords:
            x, y = coords[key]
        else:
            rows = [
                ("`1234567890-=", 0),
                ("qwertyuiop[]", 1.5),
                ("asdfghjkl;'", 1.75),
                ("zxcvbnm,./", 2.25),
            ]
            for j, (row, start) in enumerate(rows):
                if key in row:
                    x, y = row.index(key) + start + 0.5, j + 1.3
                    break
            else:
                raise ValueError(key)
        w, h = self.size
        return round((6 + x * (w - 12) / 15) * 256), round((6 + y * (h - 12) / 5.8) * 256)

    def label_pixels(self, key):
        """The central 32 x 32 pixels of a key at the default size."""
        x, y = (coord // 256 for coord in self.pos(key))
        _, _, stride, pixels = self.image
        return b"".join(
            pixels[row * stride + (x - 16) * 4 : row * stride + (x + 16) * 4]
            for row in range(y - 16, y + 16)
        )

    def click(self, key, right=False, hold=0, touch=False):
        x, y = self.pos(key)
        commits = self.commits
        if touch:
            self.send("wl_touch", 0, 51, 53, self.ids["wl_surface"], 2, x, y)
            self.send("wl_touch", 3)
            if hold:
                self.run(hold)
            self.send("wl_touch", 1, 52, 70, 2)
            self.send("wl_touch", 3)
        else:
            self.point(x, y)
            for state in (1, 0):
                self.send("wl_pointer", 3, 30, 30, 273 if right else 272, state)
                self.send("wl_pointer", 5)
                if state and hold:
                    self.run(hold)
        self.settle(commits)

    def point(self, x, y):
        if not self.entered:
            self.send("wl_pointer", 0, 12, self.ids["wl_surface"], x, y)
            self.entered = True
        self.send("wl_pointer", 2, 25, x, y)
        self.send("wl_pointer", 5)

    def scroll(self, key, notches, natural=False):
        """Turn the wheel over a key; down is positive. A seat from version 8
        reports 120ths of a notch, an older one whole notches."""
        self.point(*self.pos(key))
        if self.globals["wl_seat"] >= 9:
            self.send("wl_pointer", 10, 0, int(natural))
        if self.globals["wl_seat"] >= 8:
            self.send("wl_pointer", 9, 0, round(notches * 120))
        else:
            self.send("wl_pointer", 8, 0, notches)
        self.send("wl_pointer", 4, 70, 0, round(notches * 15 * 256))
        self.send("wl_pointer", 5)
        self.run(0.08)

    def alpha(self, key):
        """The alpha near a key's bottom left corner, clear of its label."""
        x, y = (v // 256 for v in self.pos(key))
        w, h, stride, data = self.image
        return data[(y + 14) * stride + (x - 14) * 4 + 3]

    def panel_alpha(self):
        """The alpha of the border left of the keys."""
        w, h, stride, data = self.image
        return data[h // 2 * stride + 3 * 4 + 3]

    def press_again(self):
        """Press and release with no movement: a button event has no position."""
        commits = self.commits
        for state in (1, 0):
            self.send("wl_pointer", 3, 31, 31, 272, state)
            self.send("wl_pointer", 5)
        self.settle(commits)

    def settle(self, commits):
        """Every click redraws the keyboard, and requests arrive in order: once
        a new frame is here, so is what the click sent. On a busy machine that
        can take a while."""
        self.run(0.12)
        end = time.monotonic() + 3
        while self.commits == commits and time.monotonic() < end:
            self.run(0.05)

    def type(self, txt, pre="", echo=True):
        for x in txt:
            self.click(x)
            pre += x
            if echo:
                self.report(pre)

    def type_late(self, txt, pre=""):
        """Type into a field that reports one key behind, as Firefox on Fedora
        does: each key brings the report of the text before it."""
        for x in txt:
            self.click(x)
            self.report(pre)
            pre += x

    def save(self):
        """Hide the keyboard, which saves the learned words, and read them."""
        config = self.home / ".config/pointkeys/config"
        self.point(*self.pos("hide"))
        for state in (1, 0):
            self.send("wl_pointer", 3, 41, 41, 272, state)
            self.send("wl_pointer", 5)
        end = time.monotonic() + 3
        while "start_visible = false" not in config.read_text():
            if time.monotonic() > end:
                raise RuntimeError("The panel did not hide. Check the key coordinates.")
            self.run(0.05)
        self.run(0.1)
        return {p.name: p.read_text().strip().splitlines() for p in self.out.glob("learned*.txt")}


def hold(t, key, touch=False):
    x, y = t.pos(key)
    if touch:
        t.send("wl_touch", 0, 51, 53, t.ids["wl_surface"], 2, x, y)
        t.send("wl_touch", 3)
    else:
        t.send("wl_pointer", 0, 12, t.ids["wl_surface"], x, y)
        t.entered = True
        t.send("wl_pointer", 2, 25, x, y)
        t.send("wl_pointer", 5)
        t.send("wl_pointer", 3, 30, 30, 272, 1)
        t.send("wl_pointer", 5)
    t.run(0.13)


def release(t, touch=False):
    if touch:
        t.send("wl_touch", 1, 52, 70, 2)
        t.send("wl_touch", 3)
    else:
        t.send("wl_pointer", 3, 30, 630, 272, 0)
        t.send("wl_pointer", 5)
    t.run(0.05)


def fingers(t, *steps):
    """Several fingers: ("down", finger, key or position) or ("up", finger)."""
    for step in steps:
        if step[0] == "down":
            x, y = t.pos(step[2]) if isinstance(step[2], str) else step[2]
            t.send("wl_touch", 0, 51, 53, t.ids["wl_surface"], step[1], x, y)
        else:
            t.send("wl_touch", 1, 52, 70, step[1])
        t.send("wl_touch", 3)
        t.run(0.03)


def refocus(t):
    t.send("zwp_input_method_v1", 1, t.ctx)
    t.focus("keep")


def run_checks(binary, data):
    total = 0
    failures = []

    def app(**kw):
        return Display(binary, data, **kw)

    def check(title, actual, expected):
        nonlocal total
        total += 1
        if actual != expected:
            failures.append(title)
            print(f"FAIL  {title}\n      expected {expected!r}\n      received {actual!r}", flush=True)
        else:
            print(f"PASS  {title}", flush=True)

    def history(t):
        return t.save().get("learned.txt", [])

    # Linux key numbers: Ctrl 29, C 46, Backspace 14.
    shortcut = [("key", 29, 1), ("key", 46, 1), ("key", 46, 0), ("key", 29, 0)]
    for touch in [False, True]:
        with app() as t:
            t.focus("hello", 5, anchor=0)
            t.click("ctrl", right=not touch, hold=0.65 if touch else 0, touch=touch)
            t.click("c", hold=0.62, touch=touch)
            check(
                "Hold C after arming Ctrl with " + ("touch" if touch else "mouse"), t.events, shortcut
            )

    # Watch A without touching or hovering over it. Compare frames from the
    # same run, after clicks: the initial frame can precede the keymap.
    with app(layout="pl") as t:
        t.click("shift", right=True)
        shifted = t.label_pixels("a")
        t.click("shift")
        plain = t.label_pixels("a")
        t.click("altgr", right=True)
        altgr = t.label_pixels("a")
        check("Arming AltGr changes a to ą", altgr not in (plain, shifted), True)
        t.click("e")
        check("One-shot AltGr labels clear after typing", t.label_pixels("a") == plain, True)
        t.click("altgr", right=True)
        t.click("altgr", right=True)
        t.click("shift", right=True)
        check("Shift with locked AltGr shows Ą", t.label_pixels("a") not in (plain, shifted, altgr), True)
        t.click("e")
        check("Only Shift clears after typing", t.label_pixels("a") == altgr, True)
        t.click("altgr")
        check("Unlocking AltGr restores the labels", t.label_pixels("a") == plain, True)
        commits = t.commits
        fingers(t, ("down", 1, "altgr"), ("down", 2, "e"), ("up", 2))
        t.settle(commits)
        check("A finger holding AltGr keeps the labels", t.label_pixels("a") == altgr, True)
        commits = t.commits
        fingers(t, ("up", 1))
        t.settle(commits)
        check("Lifting the finger restores the labels", t.label_pixels("a") == plain, True)

    # Slot numbers are zero based. The dictionary puts "I'll" in slot 0 and "don't" in
    # slot 1 after typing letter by letter.
    with app() as t:
        t.focus()
        t.type("don")
        t.click("t")
        t.events.clear()
        t.click(1)
        check(
            "Correct dont with the final t still pending",
            t.events,
            [("delete", -4, 4), ("text", "don't ")],
        )

    corrected = [("delete", -3, 3), ("text", "I'll ")]
    for batch in (False, True):
        with app() as t:
            t.focus()
            t.type("i")
            t.type("ll", pre="i", echo=not batch)
            if batch:
                t.report("ill")
            t.events.clear()
            t.click(0)
            check(
                "Correct ill with " + ("one report for both Ls" if batch else "separate reports"),
                t.events,
                corrected,
            )

    for case in ("normal", "move after report", "move in report", "move in split report"):
        with app() as t:
            t.focus("keep ")
            t.type("ill", pre="keep ")
            t.events.clear()
            t.click(0)
            if t.events != corrected:
                raise RuntimeError(f"Expected a correction in slot 0. Received {t.events!r}")
            t.events.clear()
            if case in ("normal", "move after report"):
                t.report("keep I'll ")
            if case == "move in split report":
                t.report("keep ")
            if case != "normal":
                t.report("keep I'll ", 4)
            t.click(".")
            expected = [("text", ".")]
            if case == "normal":
                expected.insert(0, ("delete", -1, 1))
            check("Period after correction, " + case, t.events, expected)

    for case in ("selection", "matching suffix at old word", "normal completion"):
        with app() as t:
            t.focus("local ")
            t.type("he", pre="local ")
            t.click("l")
            if case == "selection":
                t.report("local hel", 9, 6)
            elif case == "matching suffix at old word":
                t.report("local hel", 5)
            else:
                t.report("local hel")
            t.events.clear()
            t.click(0)
            check(
                "Completion, " + case,
                t.events,
                [("text", "lo ")] if case == "normal completion" else [],
            )

    for name, reported, purpose, enabled, expected in [
        ("No field text", 0, 0, True, []),
        ("Only the first letter reported", 1, 0, True, []),
        ("Entire word reported", 6, 0, True, ["hello 1"]),
        ("Password purpose with dummy text", 6, 8, True, []),
        ("Learning switched off in config", 6, 0, False, []),
    ]:
        with app(config="learning = " + str(enabled).lower() + "\n") as t:
            t.focus(purpose=purpose)
            t.type("hello "[:reported])
            t.type("hello "[reported:], echo=False)
            check(name, history(t), expected)

    with app() as t:
        t.focus()
        t.type("h")
        t.type("ello ", echo=False)
        t.report("hello ")
        check("A late full report learns once", history(t), ["hello 1"])

    # A Backspace, a new character and a click can all reach us in one report.
    # The earlier word "still" also ends in "ill". A stale click would replace it.
    for scenario in ("combined move", "separate move", "no move"):
        with app() as t:
            t.focus("still ")
            t.type("ilx", pre="still ")
            t.click("bk")
            if scenario == "separate move":
                t.report("still il")
            t.click("l")
            t.report("still ill", 9 if scenario == "no move" else 5)
            t.events.clear()
            t.click(0)
            check(
                "Correction after Backspace, " + scenario,
                t.events,
                corrected if scenario == "no move" else [],
            )

    # A shortcut does not always produce a surrounding-text report.
    for moved in [True, False]:
        with app() as t:
            t.focus("local ")
            t.click("ctrl", right=True)
            t.click("c")
            t.click("l")
            t.report("local l", 5 if moved else 7)
            t.events.clear()
            t.click(0)
            check(
                "After Ctrl+C, " + ("cursor moved" if moved else "same cursor"),
                t.events,
                [] if moved else [("text", "ike ")],
            )

    # Keep the pointer or finger down past the 400 ms repeat delay. A new
    # input-method context belongs to a different field. Backspace emits
    # key pairs and plain text is committed through the synthetic context.
    with app() as t:
        t.focus("test")
        hold(t, "bk")
        t.run(0.9)
        release(t)
        check("Backspace repeats in the original field", t.events.count(("key", 14, 1)) > 1, True)

    for key, expected in [
        ("bk", [("key", 14, 1), ("key", 14, 0)]),
        ("enter", [("key", 28, 1), ("key", 28, 0)]),
        ("x", [("text", "x")]),
    ]:
        for touch in [False, True]:
            with app() as t:
                t.focus("test")
                hold(t, key, touch)
                first = t.events[:]
                t.events.clear()
                refocus(t)
                t.run(0.46)
                release(t, touch)
                source = "touch" if touch else "mouse"
                check(f"Held {key} across fields, {source}", (first, t.events), (expected, []))

    # Tab is the exception: moving from field to field is what it does.
    for touch in [False, True]:
        with app() as t:
            t.focus("test")
            hold(t, "tab", touch)
            went_on = []
            for _ in range(2):
                t.events.clear()
                refocus(t)
                t.run(0.8)
                went_on.append(("key", 15, 1) in t.events)
            release(t, touch)
            t.events.clear()
            t.run(0.6)
            source = "touch" if touch else "mouse"
            check(f"Held tab goes on from field to field, {source}", (went_on, t.events), ([True, True], []))

    # Firefox on Fedora, as recorded there: one key behind, and halfway
    # through a replacement the same text with the cursor before the part
    # that goes. The word after the period must not lose its first letter.
    with app() as t:
        t.focus()
        t.type_late("hel")
        t.click(0)
        t.report("hel")
        t.events.clear()
        t.click(".")
        check("Late reports: period after a suggestion", t.events, [("delete", -1, 1), ("text", ".")])
        t.report("hello ")
        t.click(" ")
        t.report("hello ", 5)
        t.type_late("kno", pre="hello. ")
        t.events.clear()
        t.click(0)
        check("Late reports: suggestion for the word after the period", t.events, [("text", "w ")])

    with app() as t:
        t.focus()
        t.type_late("still ilx")
        t.click("bk")
        t.click("l")
        t.report("still ilx")
        t.events.clear()
        t.click(0)
        check("Late reports: correction after a Backspace", t.events, corrected)

    # Firefox 162, as recorded: the text from before the last letter, and the
    # cursor from after it. At the end of a text that only looks late, but with
    # text behind the cursor it looks like a click one letter further on. A
    # real click brings the text up to date.
    for right in (" cd ef", "\n", "é cd", "\n" + "An example sentence. " * 300):
        for clicked in (False, True):
            with app() as t:
                left = "ab "
                t.focus((left + right)[:3900], 3)
                for key, new in [*zip("hel", "hel"), (0, "lo "), *zip("kno", "kno")]:
                    old = left + right
                    t.click(key)
                    left += new
                    t.report(old[:3900], len(old[: len(left)].encode()))
                if clicked:
                    t.report((left + right)[:3900], 5)
                t.events.clear()
                t.click(0)
                check(
                    f"Cursor ahead of the text, before {right[:8]!r}" + (", then a click" if clicked else ""),
                    t.events,
                    [] if clicked else [("text", "w ")],
                )

    # A report from a different line can be temporary. During that gap,
    # the old slots must not type at the new position or delete there.
    def delayed(t, keys):
        left, right = "ab ", " next"
        t.focus(left + right, len(left))
        for key in keys:
            t.click(key)
            t.report(left + right, len(left) + 1)
            left += key
        return left, right

    for prefix, result in (("il", corrected), ("he", [("text", "lo ")])):
        for mode in ("different line", "repeat", "caught up", "normal"):
            with app() as t:
                left, right = delayed(t, prefix)
                t.click("l")
                if mode != "normal":
                    t.report("Please send today", 11)
                    if mode == "repeat":
                        t.report("Please send today", 11)
                confirmed = mode in ("caught up", "normal")
                if confirmed:
                    t.report(left + "l" + right, len(left) + 1)
                t.events.clear()
                t.click(0)
                check(f"Delayed {prefix}l, {mode}", t.events, result if confirmed else [])

    for key in (0, "."):
        for confirmed in (False, True):
            with app() as t:
                left, right = delayed(t, "hel")
                t.click(0)
                t.report("Please send today", 11)
                if confirmed:
                    t.report(left + "lo " + right, len(left) + 3)
                t.events.clear()
                t.click(key)
                if key == ".":
                    expected = ([("delete", -1, 1)] if confirmed else []) + [("text", ".")]
                else:
                    expected = [("text", "to ")] if confirmed else []
                check(f"After hello, key {key}, line confirmed {confirmed}", t.events, expected)

    # A short cursor offset does not prove that the reported line follows
    # ours. A whole batch of separate keys can still be waiting for a reply.
    for word, result in (("ill", corrected), ("hel", [("text", "lo ")])):
        for mode in ("unrelated", "repeated", "confirmed"):
            with app() as t:
                t.focus("ab )", 3)
                t.click("i")
                t.report("ab )", 4)
                t.type("s " + word, echo=False)
                t.report("Max is here", 3)
                if mode == "repeated":
                    t.report("Max is here", 3)
                if mode == "confirmed":
                    t.report("ab is " + word + ")", 9)
                t.events.clear()
                t.click(0)
                check(f"Five delayed keys, {word}, {mode}", t.events, result if mode == "confirmed" else [])

    for key in (0, "."):
        with app() as t:
            firefox_left = "ab "
            t.focus("ab )", 3)
            for letter in "ill":
                t.click(letter)
                t.report(firefox_left + ")", len(firefox_left) + 1)
                firefox_left += letter
            t.click(0)
            t.report("Max is here", 3)
            t.events.clear()
            t.click(key)
            check(f"Unconfirmed correction on another line, {key}", t.events, [("text", ".")] if key == "." else [])

    # Both edges move and each of the first two reports is a character
    # behind. The last one may combine the last edit with a real click.
    for moved in (False, True):
        with app() as t:
            left = "An example sentence. " * 110 + "still "
            right = " Another sentence follows." * 100
            t.focus(left[-2000:] + right[:2000], 2000)
            for i, letter in enumerate("ill"):
                t.click(letter)
                if not moved or i < 2:
                    t.report((left + "ill"[:i])[-1999:] + right[:2001], 2000)
            if moved:
                text = left + "ill" + right
                pos = len(left) - 1
                t.report(text[pos - 2000 : pos + 2000], 2000)
            t.events.clear()
            t.click(0)
            check(f"Delayed text in a moving window, clicked {moved}", t.events, [] if moved else corrected)

    # LibreOffice Writer leaves out the spaces at the end of a paragraph. The
    # word typed after them must not lose its first letter ("bk" is Backspace).
    for keys in [["k", "n", "o"], ["w", "bk", "k", "n", "o"]]:
        with app() as t:
            t.focus()
            t.type("hel")
            t.click(0)
            t.report("hello")
            text = "hello "
            for key in keys:
                t.click(key)
                text = text[:-1] if key == "bk" else text + key
                t.report(text.rstrip(" "))
            t.events.clear()
            t.click(0)
            check("Spaces left out of the reports, then " + " ".join(keys), t.events, [("text", "w ")])

    # A text field in Firefox 162, as recorded. After each edit it reports the
    # old text, only the cursor's line, with the cursor behind the new text. It
    # encodes each side of its UTF-16 cursor separately, so a cursor inside an
    # emoji turns both halves into U+FFFD. A cursor past the end of the old
    # text gets us the last report again, and GTK the new text.
    class Firefox:
        def __init__(self, t, left, right):
            self.t, self.left, self.right = t, left, right
            self.gtk = self.line(left + right)
            t.focus(*self.gtk)

        def line(self, text):
            units = text.encode("utf-16-le")
            n = len(self.left.encode("utf-16-le"))
            if n > len(units):
                return None
            pre, post = (part.decode("utf-16-le", "replace") for part in (units[:n], units[n:]))
            pre = pre[pre.rfind("\n", 0, max(len(pre) - 1, 0)) + 1 :]
            return pre + post.split("\n")[0], len(pre.encode())

        def click(self, key, text):
            old = self.left + self.right
            self.t.click(key)
            self.left += text
            line = self.line(old)
            self.t.report(*(line or self.gtk))
            self.gtk = line or self.line(self.left + self.right)

        def type(self, word):
            for letter in word:
                self.click(letter, letter)

        # What a click on `key` does, with the number of characters that GTK
        # makes of the bytes to delete. It counts each byte of a half one.
        def result(self, key):
            self.t.events.clear()
            self.t.click(key)
            text, pos = self.gtk
            before = text.encode()[:pos]
            return [
                ("delete", len(before[e[1] :].decode(errors="surrogateescape"))) if e[0] == "delete" else e
                for e in self.t.events
            ]

    for right in ("🙂", "🧑‍💻 next", "𐐀 next"):
        for word in ("ill", "hel"):
            for moved in (False, True):
                with app() as t:
                    firefox = Firefox(t, "ab ", right)
                    firefox.type(word)
                    if moved:
                        t.report(firefox.left + right, 2)
                    expected = [("delete", 3), ("text", "I'll ")] if word == "ill" else [("text", "lo ")]
                    check(f"{word} before {right!r}, click {moved}", firefox.result(0), [] if moved else expected)

    for left, right in (("ab ", "”"), ("ab ", "é cd"), ("ab ", "”\nnext"), ("ab “", ""), ("ab é", "\nnext")):
        with app() as t:
            firefox = Firefox(t, left, right)
            firefox.type("ill")
            check(f"Correction between {left!r} and {right!r}", firefox.result(0), [("delete", 3), ("text", "I'll ")])

    # A suggestion above other text takes the cursor past the line end in the
    # old text, so Firefox reports the next line. That is no reason to hide
    # the suggestions, or to keep the space before a period. Nor is a report
    # that comes again, with half an emoji in it.
    for right in ("\nnext", "\n\nnext", ")\nnext", "”\nnext", "🙂", "🙂 next"):
        for key, expected in ((".", [("delete", 1), ("text", ".")]), (0, [("text", "to ")])):
            with app() as t:
                firefox = Firefox(t, "ab ", right)
                firefox.type("hel")
                firefox.click(0, "lo ")
                check(f"After a suggestion before {right!r}, {key}", firefox.result(key), expected)

    # Firefox 162 can still show the old word twice after the correction,
    # advancing its cursor by the full length of "I'll " on the second report.
    # A real cursor move, a selection or a different offset ends the chain.
    for right, ahead in ((" next", 11), ("🙂 next", 13)):
        for mode in ("same word", "short", "click", "selection"):
            for key in (0, "."):
                with app() as t:
                    firefox = Firefox(t, "ab ", right)
                    firefox.type("ill")
                    t.click(0)
                    old = "ab ill" + right
                    t.report(old, 6)
                    t.report(old, ahead - 1 if mode == "short" else ahead, 6 if mode == "selection" else None)
                    if mode == "click":
                        t.report("ab I'll " + right, 2)
                    t.events.clear()
                    t.click(key)
                    if key == ".":
                        expected = ([("delete", -1, 1)] if mode == "same word" else []) + [("text", ".")]
                    else:
                        expected = [("text", "be ")] if mode == "same word" else []
                    check(f"After a correction before {right!r}, {mode}, {key}", t.events, expected)

    # After both of Firefox's reports about a correction, a click on another
    # line shows only that line. The old suggestions don't belong there. The
    # second report: the cursor further on, the first again (which KWin's
    # repeats hide, so only a click further into the line shows), or the
    # line below.
    for right, second, clicked in ((" next", ("ab ill next", 11), 1), ("", ("ab ill", 6), 6), ("", ("Next line", 4), 1)):
        for key in (0, "."):
            with app() as t:
                firefox = Firefox(t, "ab ", right)
                firefox.type("ill")
                t.click(0)
                t.report("ab ill" + right, 6)
                t.report(*second)
                t.report("Max is here", clicked)
                t.events.clear()
                t.click(key)
                expected = [("text", ".")] if key == "." else []
                check(f"A click on another line after a correction, {second[0]!r}, {key}", t.events, expected)

    # KWin may deliver only the two old-word reports before a click.
    # Another line can start the same way or contain either word. Never
    # take the character at the new cursor for the automatic space.
    for left, right, other, clicked in (
        ("", " next", "I feel ill today", 10),
        ("- ", " next", "- ill today", 5),
        ("- ", " next", "- ill next week", 5),
        ("- ", " next", "- ill next", 5),
        ("- ", " next", "- ill next", 2),
        ("- ", " next", "- ill next", 10),
        ("- ", " next", None, None),
        ("- ", " next", "-  next", 2),
        ("ab ", " next", "Max I'll go", 9),
        ("ab ", "", "Max is here", 1),
        ("ab ", "", "ill here", 3),
        ("ab ", "", "Max is here", 4),
        ("ab ", ")", "Max is here", 1),
    ):
        for key in (0, "."):
            with app() as t:
                firefox = Firefox(t, left, right)
                firefox.type("ill")
                t.events.clear()
                t.click(0)
                assert t.events == [("delete", -3, 3), ("text", "I'll ")]
                old = left + "ill" + right
                end = len(left) + 3
                ahead = end + 5 if len(right) >= 5 else end
                for line, pos in ((old, end), (old, ahead), (other, clicked)):
                    if line is None:
                        break  # Control without a click.
                    # Two copies with content_type follow the first report.
                    for copy in range(3):
                        t.send(t.ctx, 0, line, pos, pos)
                        if copy:
                            t.send(t.ctx, 2, 0, 0)
                        t.send(t.ctx, 4, 9)
                    t.run(0.045)
                t.events.clear()
                t.click(key)
                expected = [("text", ".")] if key == "." else []
                if other is None:
                    expected = [("delete", -1, 1), ("text", ".")] if key == "." else [("text", "be ")]
                check(f"After correction before {right!r}, target {other!r} at {clicked}, key {key}", t.events, expected)

    # A client can trim the start of the surrounding text it sends.
    # The two cursor positions both end in "ill" in the new window.
    for backspace in [False, True]:
        for pos in [5, 9]:
            with app() as t:
                t.focus("prefix still ")
                t.type("ilx" if backspace else "il", pre="prefix still ")
                if backspace:
                    t.click("bk")
                t.click("l")
                t.report("still ill", pos)
                t.events.clear()
                t.click(0)
                how = "Backspace and L" if backspace else "L"
                check(f"Clipped report: {how}, cursor {pos}", t.events, [] if pos == 5 else corrected)

    # A client can also remove or add text on the other side.
    for tail in ["", " later on"]:
        for pos in [5, 9]:
            with app() as t:
                t.focus("still  later", 6)
                t.click("i")
                t.report("still i later", 7)
                t.click("l")
                t.report("still il later", 8)
                t.click("l")
                t.report("still ill" + tail, pos)
                t.events.clear()
                t.click(0)
                change = "expanded" if tail else "clipped"
                check(f"Right edge {change}, cursor {pos}", t.events, [] if pos == 5 else corrected)

    # Some clients retain the input-method object across resets. Signal a
    # change to a different field purpose on that same object (dummy data).
    for key in ("bk", "x", "enter", "shift", "tab"):
        with app() as t:
            t.focus("test")
            hold(t, key)
            t.events.clear()
            t.send(t.ctx, 1)  # reset
            t.send(t.ctx, 2, 0, 8)  # content type
            t.report("")
            t.run(0.6)
            release(t)
            if key == "tab":
                check("Tab still repeats across a reset", ("key", 15, 1) in t.events, True)
            elif key == "shift":
                t.click("a")
                check("Reset cancels a pending Shift hold", t.events, [("text", "a")])
            else:
                check(f"Reset and new field purpose while holding {key}", t.events, [])

    # A cursor report in the same field must not break Backspace repeat.
    with app() as t:
        t.focus("test")
        hold(t, "bk")
        t.events.clear()
        t.report("tes")
        t.run(0.6)
        release(t)
        check("Same field after a deletion", ("key", 14, 1) in t.events, True)

    # Typing with two thumbs: each lands before the other lifts.
    with app() as t:
        t.focus()
        fingers(t, ("down", 1, "w"), ("down", 2, "o"), ("up", 1), ("down", 1, "r"), ("up", 2), ("down", 2, "l"))
        fingers(t, ("down", 3, "d"), ("up", 1), ("up", 3), ("up", 2))
        check("Overlapping fingers", t.events, [("text", c) for c in "world"])

    # A finger rests on a modifier while another types: on until it lifts,
    # whether or not the long press that arms it came first.
    for wait in (0, 0.8):
        with app() as t:
            t.focus()
            fingers(t, ("down", 1, "shift"))
            t.run(wait)
            fingers(t, ("down", 2, "a"), ("up", 2), ("down", 2, "b"), ("up", 2), ("up", 1), ("down", 1, "c"), ("up", 1))
            check(f"Letters while a finger holds Shift, after {wait} s", t.events, [("text", c) for c in "ABc"])

    with app() as t:
        t.focus("test")
        fingers(t, ("down", 1, "ctrl"), ("down", 2, "c"), ("up", 1))
        t.events.clear()
        t.run(0.6)
        fingers(t, ("up", 2))
        check("Ctrl lifts first: no stream of plain letters", t.events, [])

    # Shift on by itself (a long press) is still on after another finger typed.
    with app() as t:
        t.focus()
        t.click("shift", hold=0.8)
        t.click("shift", hold=0.8)
        fingers(t, ("down", 1, "shift"), ("down", 2, "a"), ("up", 2), ("up", 1), ("down", 1, "b"), ("up", 1))
        check("A locked Shift stays locked", t.events, [("text", "A"), ("text", "B")])

    # A lone tap on a modifier is still a tap on that key.
    with app() as t:
        t.focus()
        fingers(t, ("down", 1, "shift"), ("up", 1), ("down", 1, "a"), ("up", 1))
        check("A finger taps Shift", t.events, [("key", 42, 1), ("key", 42, 0), ("text", "a")])

    with app() as t:
        t.focus("test")
        hold(t, "bk", touch=True)
        fingers(t, ("down", 3, "x"), ("up", 3))
        t.events.clear()
        t.run(0.6)
        release(t, touch=True)
        check("Another finger stops a held Backspace", t.events, [])

    # A thumb that slips onto ×, the border or a gap must not hide or move the
    # keyboard while another one types. The first finger's key goes on.
    for name, place_at in [("x", "hide"), ("border", (512, 512))]:
        with app() as t:
            t.focus()
            margin = t.margin
            hold(t, "e", touch=True)
            fingers(t, ("down", 3, place_at))
            t.send("wl_touch", 2, 60, 3, 512, 512 + 50 * 256)
            t.send("wl_touch", 3)
            t.events.clear()
            t.run(0.6)
            release(t, touch=True)
            fingers(t, ("up", 3), ("down", 1, "a"), ("up", 1))
            check(f"A second finger on the {name}", (t.margin, t.events[:1], t.events[-1:]), (margin, [("text", "e")], [("text", "a")]))

    # A finger that drags the keyboard has it to itself.
    with app(config="x = 400\ny = 400\nwidth = 800\nheight = 300\n", screen=(1280, 800)) as t:
        t.focus()
        fingers(t, ("down", 1, (512, 512)), ("down", 2, "a"), ("up", 2))
        t.send("wl_touch", 2, 60, 1, 512, 512 - 50 * 256)
        t.send("wl_touch", 3)
        fingers(t, ("up", 1))
        t.run(0.2)
        check("A second finger during a drag", (t.margin, t.events), ((350, 0, 0, 400), []))

    # The last finger to press a key can lift first. The older finger
    # is still on the screen, even if it no longer repeats a key.
    def hidden(t):
        return "start_visible = false" in (t.home / ".config/pointkeys/config").read_text()

    place = "x = 400\ny = 400\nwidth = 800\nheight = 300\n"
    for first in ("shift", "x"):
        for target in ("hide", "border", "grip", "resize"):
            with app(config=place, screen=(1280, 800)) as t:
                t.focus()
                initial = (t.margin, t.size, False)
                fingers(t, ("down", 1, first), ("down", 2, "a"), ("up", 2))
                x, y = (512, 512) if target == "border" else t.pos(target)
                fingers(t, ("down", 2, (x, y)))
                t.send("wl_touch", 2, 80, 2, x + 40 * 256, y + 35 * 256)
                t.send("wl_touch", 3)
                fingers(t, ("up", 2), ("up", 1))
                t.run(0.2)
                check(f"{target} protected after handoff from {first}", (t.margin, t.size, hidden(t)), initial)

    with app() as t:
        t.focus()
        fingers(t, ("down", 1, "x"), ("down", 2, "y"), ("up", 2), ("up", 1))
        fingers(t, ("down", 1, "hide"), ("up", 1))
        t.run(0.2)
        check("Hide works after both fingers lift", hidden(t), True)

    # A compositor can cancel a gesture instead of sending touch.up.
    # Test both sides of the long-press timer and a pre-existing lock.
    for wait in (0, 0.7):
        with app() as t:
            t.focus()
            fingers(t, ("down", 1, "ctrl"))
            t.run(wait)
            t.send("wl_touch", 4)
            t.run(0.1)
            t.click("v", touch=True)
            check(f"Canceled Ctrl after {wait} s", t.events, [("text", "v")])

    with app() as t:
        t.focus()
        t.click("shift", touch=True, hold=0.7)
        t.click("shift", touch=True, hold=0.7)
        fingers(t, ("down", 1, "shift"))
        t.run(0.7)
        t.send("wl_touch", 4)
        t.run(0.1)
        t.click("a", touch=True)
        t.click("b", touch=True)
        check("Canceled unlock preserves locked Shift", t.events, [("text", "A"), ("text", "B")])

    with app() as t:
        t.focus()
        fingers(t, ("down", 1, "ctrl"), ("down", 2, "a"), ("up", 2))
        t.send("wl_touch", 4)
        t.run(0.1)
        t.events.clear()
        t.click("v", touch=True)
        check("Cancel releases a held Ctrl after a chord", t.events, [("text", "v")])
        t.click("hide", touch=True)
        check("Cancel clears contact protection", hidden(t), True)

    # If the modifier was already armed, holding it with a finger must
    # still affect the second key. Releasing it must end the shortcut.
    for armed in (False, True):
        with app() as t:
            t.focus()
            if armed:
                t.click("ctrl", touch=True, hold=0.7)
            fingers(t, ("down", 1, "ctrl"), ("down", 2, "a"), ("up", 2))
            fingers(t, ("down", 2, "c"), ("up", 2), ("up", 1))
            t.click("b", touch=True)
            select = [("key", 29, 1), ("key", 30, 1), ("key", 30, 0), ("key", 29, 0)]
            check(f"Ctrl+A then Ctrl+C, pre-armed {armed}", t.events, select + shortcut + [("text", "b")])

    # Package a new key down and the previous key up in one touch frame.
    with app() as t:
        t.focus()
        word = "hello world"
        for i, letter in enumerate(word):
            finger = i % 2 + 1
            x, y = t.pos(letter)
            t.send("wl_touch", 0, 51, 100 + i * 80, t.ids["wl_surface"], finger, x, y)
            if i:
                t.send("wl_touch", 1, 52, 120 + i * 80, 3 - finger)
            t.send("wl_touch", 3)
            t.run(0.04)
        fingers(t, ("up", finger))
        t.run(0.2)
        check("Thumbs overlap within one frame", t.events, [("text", c) for c in word])

    # Both edges of the reported text can change. Keep the cursor at
    # byte 2000 in each 4000-byte window, even when it moves in the document.
    for move in (False, True):
        for backspace in (False, True):
            with app() as t:
                left = "An example sentence. " * 110 + "still "
                right = " Another sentence follows." * 100
                t.focus(left[-2000:] + right[:2000], 2000)
                typed = "ilx" if backspace else "il"
                for i, ch in enumerate(typed, 1):
                    t.click(ch)
                    t.report((left + typed[:i])[-2000:] + right[:2000], 2000)
                if backspace:
                    t.click("bk")
                t.click("l")
                text = left + "ill" + right
                p = len(left) + (-1 if move else 3)
                t.report(text[p - 2000:p + 2000], 2000)
                t.events.clear()
                t.click(0)
                check(f"Sliding text, moved {move}, Backspace {backspace}", t.events, [] if move else corrected)

    # A smaller screen pushes the keyboard up by 50 pixels, one row of keys.
    # The mouse rests, so no new position comes, but "s" is under it now.
    place = "x = 400\ny = 400\nwidth = 800\nheight = 300\n"
    with app(config=place, screen=(1280, 800)) as t:
        t.focus()
        t.click("w")
        t.report("w")
        t.events.clear()
        t.resize_screen(1280, 650)
        t.run(0.3)
        moved_to = t.margin
        t.press_again()
        check("Keyboard moves under a resting mouse", (moved_to, t.events), ((350, 0, 0, 400), [("text", "s")]))

    # A drag can also change which key lies under a stationary mouse.
    # Exercise both sources of absolute motion, with and without a fresh
    # pointer position before the click.
    for finger in [True, False]:
        for motion in [False, True]:
            with app(config=place, screen=(1280, 800)) as t:
                t.focus()
                t.click("w")
                t.report("w")
                t.events.clear()
                x, y = t.pos("w")
                if finger:
                    # Grab the top border at (2, 2) and drag it up a row.
                    t.send("wl_touch", 0, 51, 53, t.ids["wl_surface"], 2, 512, 512)
                    t.send("wl_touch", 3)
                    t.send("wl_touch", 2, 60, 2, 512, 512 - 50 * 256)
                    t.send("wl_touch", 3)
                    t.send("wl_touch", 1, 52, 70, 2)
                    t.send("wl_touch", 3)
                    y += 50 * 256
                    source, top, letter = "Finger", 350, "s"
                else:
                    # The middle button drags W down with the pointer.
                    t.send("wl_pointer", 3, 31, 31, 274, 1)
                    t.send("wl_pointer", 5)
                    t.point(x, y + 50 * 256)
                    t.send("wl_pointer", 3, 32, 36, 274, 0)
                    t.send("wl_pointer", 5)
                    source, top, letter = "Middle button", 450, "w"
                t.run(0.2)
                if motion:
                    t.point(x + 256, y)
                t.press_again()
                check(
                    f"{source} drag, new mouse position {motion}",
                    (t.margin, t.events),
                    ((top, 0, 0, 400), [("text", letter)]),
                )

    # Started from the application menu after Quit. Play KWin's part:
    # listen once PointKeys has set the restart marker and restored the
    # selected desktop file. With no handoff the process has no display.
    marker = ".pointkeys-restarting"
    program = Path(binary).resolve(strict=True)
    for case, option, im, enabled, desktop, kwin_starts, expected in (
        ("from the application menu", "--show", "ours", "true", "KDE", True, ([marker, "ours"], ["show"], 0)),
        ("a shortcut for --toggle", "--toggle", "ours", "true", "KDE", True, ([marker, "ours"], ["show"], 0)),
        ("no option", None, "ours", "true", "KDE", True, ([marker, "ours"], [], 0)),
        ("after env in Exec", "--show", "edited", "true", "KDE", True, ([marker, "edited"], ["show"], 0)),
        ("KWin doesn't start it", "--show", "ours", "true", "KDE", False, ([marker, "ours"], [], 1)),
        ("another keyboard", "--show", "other", "true", "KDE", True, ([], [], 1)),
        ("another copy of PointKeys", "--show", "package", "true", "KDE", True, ([], [], 1)),
        ("no keyboard chosen", "--show", "", "true", "KDE", True, ([], [], 1)),
        ("the virtual keyboard turned off", "--show", "ours", "false", "KDE", True, ([], [], 1)),
        ("that switch never set", "--show", "ours", "", "KDE", True, ([marker, "ours"], ["show"], 0)),
        ("another desktop", "--show", "ours", "true", "sway", True, ([], [], 1)),
    ):
        with tempfile.TemporaryDirectory(prefix="pk-test-") as home:
            home = Path(home)
            (home / "ours.desktop").write_text(f"[Desktop Entry]\nExec={program} --show\n")
            (home / "edited.desktop").write_text(f'[Desktop Entry]\nExec=env A=1 "{program}" --show\n')
            (home / "other.desktop").write_text("[Desktop Entry]\nExec=/usr/bin/maliit-keyboard\n")
            (home / "package.desktop").write_text("[Desktop Entry]\nExec=/bin/sh --show\n")
            (home / "InputMethod").write_text(str(home / f"{im}.desktop") if im else "")
            (home / "VirtualKeyboardEnabled").write_text(enabled)
            (home / "writes").write_text("")
            # The last argument is the key to read, or the value to write.
            for tool, action in (
                ("kreadconfig6", 'cat "$HOME/$last"'),
                ("kwriteconfig6", 'printf "%s\\n" "$last" >> "$HOME/writes"; printf %s "$last" > "$HOME/InputMethod"'),
            ):
                (home / tool).write_text(f"#!/bin/sh\nfor last; do :; done\n{action}\n")
                (home / tool).chmod(0o755)
            env = {
                "PATH": f"{home}:/usr/bin:/bin",
                "HOME": str(home),
                "XDG_RUNTIME_DIR": str(home),
                "XDG_CURRENT_DESKTOP": desktop,
                "WAYLAND_DISPLAY": "no-display",
            }
            command = [str(program)] + ([option] if option else [])
            process = subprocess.Popen(command, env=env, cwd=home, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            writes = lambda: [Path(line).stem for line in (home / "writes").read_text().split("\n")[:-1]]
            received = []
            deadline = time.monotonic() + 15
            with socket.socket(socket.AF_UNIX) as kwins_copy:
                kwins_copy.settimeout(0.02)
                listening = False
                while process.poll() is None and time.monotonic() < deadline:
                    if kwin_starts and not listening and len(writes()) == 2:
                        kwins_copy.bind(str(home / "pointkeys.sock"))
                        kwins_copy.listen()
                        listening = True
                    if not listening:
                        time.sleep(0.02)
                        continue
                    try:
                        with kwins_copy.accept()[0] as asked:
                            asked.settimeout(1)
                            received += asked.recv(64).decode().split()
                    except OSError:
                        pass
            if process.poll() is None:
                process.kill()
            check(f"Started by hand, {case}", (writes(), received, process.wait()), expected)

    def opacity(t):
        config = (t.home / ".config/pointkeys/config").read_text()
        return next((line.split(" = ")[1] for line in config.splitlines() if line.startswith("key_opacity")), None)

    # Until 0.5.11 the saved opacity was the panel's, and the keys were solid.
    for config, expected in (
        ("", (255, 224)),
        ("opacity = 0.88\n", (255, 224)),
        ("opacity = 1\n", (255, 224)),
        ("opacity = 0.66\n", (191, 168)),
        ("opacity = 0.3\n", (127, 112)),
    ):
        with app(config=config) as t:
            check(f"Key and panel alpha with {config.strip() or 'no setting'}", (t.alpha("w"), t.panel_alpha()), expected)

    # Scrolling over the move grip changes the opacity of the panel and keys.
    for seat in (7, 8, 9):
        with app(seat=seat, config="key_opacity = 0.9\n") as t:
            t.scroll("w", 2)
            check(f"Scroll over a key, seat {seat}", (opacity(t), t.alpha("w"), t.panel_alpha()), ("0.9", 229, 201))
            t.scroll("grip", 2)
            check(f"Scroll down over the grip, seat {seat}", (opacity(t), t.alpha("w"), t.panel_alpha()), ("0.8", 204, 179))
            t.scroll("grip", -1)
            check(f"Scroll up over the grip, seat {seat}", (opacity(t), t.alpha("w"), t.panel_alpha()), ("0.85", 216, 190))
            if seat >= 8:
                for _ in range(8):
                    t.scroll("grip", 1 / 8)
                check(f"High-resolution wheel, seat {seat}", opacity(t), "0.8")
            if seat >= 9:
                t.scroll("grip", 1, natural=True)
                check("Natural scrolling follows the wheel", opacity(t), "0.85")
            t.scroll("grip", 40)
            check(f"Lowest opacity, seat {seat}", (opacity(t), t.alpha("w"), t.panel_alpha()), ("0.5", 127, 112))
            t.scroll("grip", -40)
            check(f"Highest opacity, seat {seat}", (opacity(t), t.alpha("w"), t.panel_alpha()), ("1", 255, 224))
            check(f"Scrolling types nothing, seat {seat}", t.events, [])

    # KWin doesn't report the scale of a new surface that is at 100%. So one
    # shown at 200% and hidden before the change starts over at 100%.
    with app(screen=(1920, 1080)) as t:
        t.send("wl_output", 3, 2)
        t.send("wl_output", 2)
        t.send("wl_surface", 0, t.ids["wl_output"])
        t.run(0.2)
        check("Drawn at 200%", t.image[:2], (t.size[0] * 2, t.size[1] * 2))
        t.click("hide")
        t.send("wl_output", 3, 1)
        t.send("wl_output", 2)
        t.run(0.2)
        t.image = None
        environment = {"PATH": "/usr/bin:/bin", "HOME": str(t.home), "XDG_RUNTIME_DIR": str(t.home)}
        subprocess.run([str(binary), "--show"], env=environment, timeout=10, check=True)
        t.run(0.3)
        check("Shown again at 100%", t.image and t.image[:2], tuple(t.size))

    version = subprocess.run([str(binary), "--version"], capture_output=True, text=True, timeout=10, check=False)
    check("--version", (version.returncode, version.stdout[:10]), (0, "pointkeys "))

    print(f"\n{total - len(failures)} passed, {len(failures)} failed")
    return int(bool(failures))


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    repo = Path(__file__).resolve().parent.parent
    parser.add_argument("binary", type=Path, nargs="?", default=repo / "target/release/pointkeys")
    parser.add_argument("--data", type=Path, default=repo / "data", help="folder with words.txt and next.txt")
    args = parser.parse_args()
    if sys.platform != "linux" or sys.byteorder != "little":
        parser.error("This needs little-endian Linux.")
    binary = args.binary.expanduser().resolve()
    if not os.access(binary, os.X_OK) or not binary.is_file():
        parser.error(f"{binary} is not a program. Build it first: cargo build --release")
    print("Testing", binary, flush=True)
    return run_checks(binary, args.data.expanduser())


if __name__ == "__main__":
    sys.exit(main())
