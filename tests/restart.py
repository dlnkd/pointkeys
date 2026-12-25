#!/usr/bin/env python3
"""Exercise restart and recovery with a private HOME and no real Wayland session.

    python3 tests/restart.py [path/to/pointkeys] [--kconfig]

The default uses small command doubles. With --kconfig they wrap KDE's own
tools, still inside a temporary profile. tests/smoke.py checks socket delivery.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import tempfile
import time

MARK = "/.pointkeys-restarting"
OPTS = ["--file", "kwinrc", "--group", "Wayland", "--key"]
READ = r'''
if [ "$last" = VirtualKeyboardEnabled ] && [ "$CASE" = read-error ]; then exit 1; fi
if [ "$CASE" = transient-read ] && [ -f "$HOME/marker" ] && [ ! -f "$HOME/tried" ]; then
    touch "$HOME/tried"
    exit 1
fi
if [ -n "$READ" ]; then exec "$READ" "$@"; fi
cat "$HOME/$last"
'''
WRITE = r'''
printf '%s\n' "$last" >> "$HOME/writes"
case "$last" in
    */.pointkeys-restarting)
        printf '%s' "$PPID" > "$HOME/helper"
        if [ "$CASE" = reject ]; then exit 1; fi
        touch "$HOME/marker"
        ;;
    *)
        if [ ! -f "$HOME/tried" ]; then
            touch "$HOME/tried"
            if [ "$CASE" = retry ]; then exit 1; fi
            if [ "$CASE" = silent ]; then exit 0; fi
        fi
        if [ "$CASE" = permanent ]; then exit 1; fi
        ;;
esac
if [ -n "$WRITE" ]; then
    "$WRITE" "$@" || exit 1
else
    printf '%s' "$last" > "$HOME/setting.$$"
    mv "$HOME/setting.$$" "$HOME/InputMethod"
fi
if [ "$CASE" = late-error ]; then exit 1; fi
'''


def eventually(condition, label, seconds=3):
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if condition():
            return
        time.sleep(0.01)
    raise AssertionError(f"timed out waiting for {label}")


def run(case, binary, read, write):
    with tempfile.TemporaryDirectory(prefix="pointkeys-test-") as temp:
        home = Path(temp)
        env = dict(HOME=temp, XDG_CONFIG_HOME=temp, XDG_CONFIG_DIRS=temp, XDG_RUNTIME_DIR=temp,
                   PATH=f"{temp}:/usr/bin:/bin", XDG_CURRENT_DESKTOP="KDE", WAYLAND_DISPLAY="no-display",
                   DBUS_SESSION_BUS_ADDRESS=f"unix:path={temp}/no-bus", QT_QPA_PLATFORM="offscreen",
                   LANG="C.UTF-8", CASE=case, READ=read or "", WRITE=write or "")
        for tool, body in (("kreadconfig6", READ), ("kwriteconfig6", WRITE)):
            path = home / tool
            path.write_text("#!/bin/sh\nset -e\nfor last; do :; done\n" + body)
            path.chmod(0o700)

        def set_key(value, key="InputMethod"):
            if write:
                subprocess.run([write, *OPTS, key, value], env=env, cwd=temp, check=True, timeout=3)
            else:
                (home / key).write_text(value)

        def selection():
            if read:
                return subprocess.check_output([read, *OPTS, "InputMethod"], env=env,
                                               cwd=temp, text=True, timeout=3).rstrip("\n")
            return (home / "InputMethod").read_text()

        def launch():
            return subprocess.Popen([binary, "--show"], cwd=temp, env=env, start_new_session=True,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

        original = str(home / "keyboard with spaces.desktop")
        other = str(home / "other.desktop")
        Path(other).write_text("[Desktop Entry]\nExec=/bin/false\n")
        commands = {
            "argument": f'/bin/false "{binary}"',
            "action": f'/bin/false\n[Desktop Action Show]\nExec="{binary}"',
            "env": f'env A=1 "{binary}" --show',
        }
        command = commands.get(case, f'"{binary}" --show')
        Path(original).write_text(f"[Desktop Entry]\nType=Application\nExec={command}\n")
        marker = original + MARK
        set_key("false" if case == "disabled" else "true", "VirtualKeyboardEnabled")
        set_key(marker if case == "pending" else original)
        log = home / "writes"
        log.touch()
        expected = original
        writes = [marker, original]
        processes = [launch()]
        first = processes[0]
        try:
            if case in ("action", "argument", "disabled", "read-error"):
                writes = []
            elif case == "reject":
                writes = [marker]
            elif case == "pending":
                writes = [original]
            elif case in ("retry", "silent", "permanent"):
                writes.append(original)
                if case == "permanent":
                    expected = marker
            else:
                eventually(lambda: selection() == marker, "restart marker")
                if case in ("changed", "none"):
                    expected = other if case == "changed" else ""
                    set_key(expected)
                    writes = [marker]
                elif case == "terminal":
                    os.killpg(first.pid, signal.SIGTERM)
                elif case == "launcher":
                    first.kill()
                elif case == "helper":
                    helper = int((home / "helper").read_text())
                    # Our helper is always the launcher's direct child.
                    status = Path(f"/proc/{helper}/status").read_text().splitlines()
                    if not any(line.split() == ["PPid:", str(first.pid)] for line in status):
                        raise AssertionError("unexpected helper PID")
                    os.kill(helper, signal.SIGKILL)
                elif case == "parallel":
                    processes.append(launch())
            for process in processes:
                status = process.wait(timeout=10)
                # No display here. Only interrupted launchers may exit by signal.
                want = {"launcher": -signal.SIGKILL, "terminal": -signal.SIGTERM}.get(case, 1)
                if status != want:
                    raise AssertionError(f"exit {status} != {want}")
            if case in ("launcher", "terminal"):
                eventually(lambda: selection() == expected, "detached restore")
            actual = selection(), log.read_text().splitlines()
            if actual != (expected, writes):
                raise AssertionError(f"selection and writes {actual!r} != {(expected, writes)!r}")
            return case
        finally:
            for process in processes:
                if process.poll() is None:
                    process.kill()
                    process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    default = Path(__file__).resolve().parents[1] / "target/release/pointkeys"
    parser.add_argument("binary", type=Path, nargs="?", default=default)
    parser.add_argument("--kconfig", action="store_true", help="use kreadconfig6 and kwriteconfig6")
    args = parser.parse_args()
    binary = args.binary.expanduser().resolve(strict=True)
    read = write = None
    if args.kconfig:
        read, write = shutil.which("kreadconfig6"), shutil.which("kwriteconfig6")
        if not read or not write:
            parser.error("--kconfig requires kreadconfig6 and kwriteconfig6")
    cases = ("normal", "env", "argument", "action", "disabled", "read-error", "reject", "late-error",
             "transient-read", "retry", "silent", "permanent", "changed", "none", "terminal", "launcher",
             "helper", "parallel", "pending")
    with ThreadPoolExecutor(max_workers=5) as pool:
        results = {case: pool.submit(run, case, binary, read, write) for case in cases}
        failed = 0
        for case, result in results.items():
            try:
                result.result()
                print("PASS", case, flush=True)
            except Exception as error:
                failed += 1
                print("FAIL", case, error, flush=True)
    print(f"{len(cases) - failed} passed, {failed} failed")
    return int(bool(failed))


if __name__ == "__main__":
    sys.exit(main())
