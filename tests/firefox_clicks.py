#!/usr/bin/env python3
"""Check post-correction pointer exits on the private display in smoke.py.

Run with python3 tests/firefox_clicks.py [binary] [--data DIR].
No installation, browser, or live session is needed. All strings here are ASCII.
"""

import argparse
from pathlib import Path

from smoke import Display


def report(t, line, pos, copies=3):
    """KWin can repeat an update with two content-type notifications."""
    for copy in range(copies):
        t.send(t.ctx, 0, line, pos, pos)
        if copy:
            t.send(t.ctx, 2, 0, 0)
        t.send(t.ctx, 4, 9)
    t.run(0.045)


def leave(t):
    # wl_pointer.leave refers to the panel, not the text input context.
    # Returning to the panel will generate a fresh enter in Display.point.
    if not t.entered:
        raise RuntimeError("No pointer on the panel")
    t.send("wl_pointer", 1, 55, t.ids["wl_surface"])
    t.send("wl_pointer", 5)
    t.entered = False
    t.run(0.06)


def type_word(t, left, right, word):
    t.focus(left + right, len(left))
    for letter in word:
        t.click(letter)
        report(t, left + right, len(left) + 1)
        left += letter


def correction(t, left, right):
    type_word(t, left, right, "ill")
    t.events.clear()
    t.click(0)
    if t.events != [("delete", -3, 3), ("text", "I'll ")]:
        raise RuntimeError(f"Correction itself failed: {t.events!r}")
    t.events.clear()


def run(binary, data):
    passed = failed = 0

    def check(label, got, want):
        nonlocal passed, failed
        if got == want:
            passed += 1
            print("PASS ", label, flush=True)
        else:
            failed += 1
            print(f"FAIL  {label}: got {got!r}, expected {want!r}", flush=True)

    # Cases from the VM retest. The click may add no information at all,
    # repeat the old cursor, confirm our exact edit, or resemble a line wrap.
    # Exercise the exit before, between and after the editor's updates.
    rows = [
        ("13 silent", "- ", " next", None, 2),
        ("13 repeated", "- ", " next", ("- ill next", 10), 2),
        ("13 early exit", "- ", " next", ("- ill next", 10), 0),
        ("14 confirmation", "ab ", " next", ("ab I'll  next", 8), 2),
        ("14 late echo", "ab ", " next", ("ab I'll  next", 8), 1),
        ("14 already confirmed", "ab ", " next", ("ab I'll  next", 8), 3),
        ("15 next line", "ab ", ")", ("ill here", 3), 1),
        ("15 already confirmed", "ab ", ")", ("ill here", 3), 3),
    ]
    for label, left, right, clicked, after in rows:
        for key in (".", 0):
            with Display(binary, data, config="learning = false\n") as t:
                correction(t, left, right)
                old = left + "ill" + right
                end = len(left) + 3
                replies = [(old, end), (old, end + 5 if len(right) >= 5 else end)]
                if after == 3:
                    replies.append((left + "I'll " + right, len(left) + 5))
                for line, pos in replies[:after]:
                    report(t, line, pos)
                leave(t)
                for line, pos in replies[after:]:
                    report(t, line, pos)
                if clicked:
                    report(t, *clicked)
                t.click(key)
                check(f"Case {label}, key {key}", t.events, [("text", ".")] if key == "." else [])

    # A pointer that stays on the panel keeps the automatic space and
    # next-word slot, even if a complete confirmation arrives.
    for confirmed in (False, True):
        for key in (".", 0):
            with Display(binary, data, config="learning = false\n") as t:
                correction(t, "ab ", " next")
                for pos in (6, 11):
                    report(t, "ab ill next", pos)
                if confirmed:
                    report(t, "ab I'll  next", 8)
                t.click(key)
                want = [("delete", -1, 1), ("text", ".")] if key == "." else [("text", "be ")]
                check(f"16 no click, confirmed {confirmed}, key {key}", t.events, want)

    for before, key, expected in [
        (True, 0, [("text", "lo ")]),
        (False, 0, [("text", "to ")]),
        (False, ".", [("delete", -1, 1), ("text", ".")]),
    ]:
        with Display(binary, data, config="learning = false\n") as t:
            type_word(t, "ab ", " next", "hel")
            if not before:
                t.click(0)
                report(t, "ab hello  next", 9)
            leave(t)
            t.events.clear()
            t.click(key)
            check(f"Ordinary completion, exit before acceptance {before}, key {key}", t.events, expected)

    print(f"{passed} passed, {failed} failed")
    return int(failed != 0)


if __name__ == "__main__":
    repo = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path, nargs="?", default=repo / "target/release/pointkeys")
    parser.add_argument("--data", type=Path, default=repo / "data")
    args = parser.parse_args()
    raise SystemExit(run(args.binary.resolve(strict=True), args.data.resolve(strict=True)))
