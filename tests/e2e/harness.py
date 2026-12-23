"""Drive a real kitty on its own X11 display. See README.md for examples."""
import argparse
import json
from pathlib import Path
import select
import struct
import subprocess
import sys
import time


class Terminal:
    def __init__(self, command, *, env=None, cols=80, rows=24, timeout=8):
        if not command or isinstance(command, str):
            raise ValueError("command must be a non-empty argument list")
        if min(cols, rows, timeout) <= 0:
            raise ValueError("size and timeout must be positive")
        self.command = list(map(str, command))
        self.extra = env or {}
        self.cols, self.rows, self.timeout = cols, rows, timeout

    def __enter__(self):
        self.server = subprocess.Popen(
            [sys.executable, "-I", Path(__file__).with_name("sandbox.py")],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, start_new_session=True)
        try:
            if not select.select([self.server.stdout], [], [], self.timeout)[0]:
                raise TimeoutError("starting private display")
            self.env = json.loads(self.server.stdout.readline())
            for key in self.extra:
                if ((key in self.env and key != "PATH") or
                        key.startswith(("XDG_", "WAYLAND_", "KITTY_"))):
                    raise ValueError(f"cannot override isolated variable {key}")
            self.address = "unix:" + self.env["HOME"] + "/control"
            options = ["linux_display_server=x11", "allow_remote_control=socket-only",
                       "shell_integration=disabled", "font_family=DejaVu Sans Mono",
                       "font_size=12", "cursor_blink_interval=0", "placement_strategy=top-left",
                       "remember_window_size=no", f"initial_window_width={self.cols}c",
                       f"initial_window_height={self.rows}c", "confirm_os_window_close=0"]
            args = ["kitty", "--config", "NONE", "--listen-on", self.address,
                    "--class", "CorralTest", "--position", "0x0"]
            for option in options:
                args.extend(["-o", option])
            args.extend(["--", *self.command])
            self.server.stdin.write((json.dumps([args, self.extra]) + "\n").encode())
            self.server.stdin.flush()
            self._ready()
            return self
        except BaseException:
            self.close()
            raise

    def close(self):
        self.server.stdin.close()
        self.server.stdout.close()
        if self.server.wait():
            raise RuntimeError("session supervisor failed")

    def __exit__(self, *_):
        self.close()

    def _run(self, *args, timeout=None):
        return subprocess.run(list(map(str, args)), env=self.env, capture_output=True,
                              check=True, timeout=self.timeout if timeout is None else timeout).stdout

    def _x(self, *args):
        return self._run("xdotool", *args).decode()

    def _remote(self, *args, timeout=None):
        return self._run("kitten", "@", "--to", self.address, *args, timeout=timeout).decode()

    def _ready(self):
        deadline = time.monotonic() + self.timeout
        while time.monotonic() < deadline:
            try:
                self.window = self._x("search", "--onlyvisible", "--class", "^CorralTest$").splitlines()[0]
                self._x("windowfocus", "--sync", self.window)
                self.screen()
                geometry = dict(line.split("=") for line in
                                self._x("getwindowgeometry", "--shell", self.window).splitlines())
                self.cell = (int(geometry["WIDTH"]) // self.cols, int(geometry["HEIGHT"]) // self.rows)
                return
            except (subprocess.CalledProcessError, IndexError):
                if self.server.poll() is not None:
                    raise RuntimeError("session supervisor exited")
                time.sleep(.05)
        raise TimeoutError("kitty startup: " + (Path(self.env["HOME"]) / "kitty.log").read_text())

    def type(self, text):
        self._x("type", "--delay", 8, "--", text)

    def key(self, *keys):
        aliases = {"enter": "Return", "esc": "Escape", "backspace": "BackSpace",
                   "tab": "Tab", "delete": "Delete", "up": "Up", "down": "Down",
                   "left": "Left", "right": "Right", "home": "Home", "end": "End"}
        self._x("key", "--delay", 30, *(aliases.get(k.lower(), k) for k in keys))

    def click(self, x, y, button=1):
        self._x("mousemove", "--window", self.window, x, y, "click", button)

    def drag(self, x, y, end_x, end_y, button=1):
        self._x("mousemove", "--window", self.window, x, y, "mousedown", button,
                "sleep", ".06", "mousemove", "--window", self.window, end_x, end_y,
                "sleep", ".06", "mouseup", button)

    def wheel(self, x, y, steps):
        if steps:
            self._x("mousemove", "--window", self.window, x, y,
                    "click", "--repeat", abs(steps), 4 if steps > 0 else 5)

    def resize(self, cols, rows):
        if (cols, rows) == (self.cols, self.rows):
            return
        w, h = self.cell
        if not (0 < cols*w <= 2560 and 0 < rows*h <= 1600):
            raise ValueError("requested grid outside private display")

        def grid_ready(left):
            # X11 acknowledges the resize before kitty updates the PTY.
            window = json.loads(self._remote("ls", timeout=left))[0]["tabs"][0]["windows"][0]
            return (window["columns"], window["lines"]) == (cols, rows)

        self._x("windowsize", "--sync", self.window, cols * w, rows * h)
        self._wait(grid_ready, f"waiting for {cols}x{rows} grid", self.timeout)
        self.cols, self.rows = cols, rows

    def screen(self, ansi=False, *, timeout=None):
        return self._remote("get-text", *(["--ansi"] if ansi else []), timeout=timeout)

    def _png(self, timeout=None):
        return self._run("import", "-window", self.window, "-strip", "png24:-", timeout=timeout)

    def screenshot(self, path):
        Path(path).write_bytes(self._png())
        return Path(path)

    def _wait(self, condition, description, timeout):
        deadline = time.monotonic() + (self.timeout if timeout is None else timeout)
        while (left := deadline - time.monotonic()) > 0:
            try:
                if condition(left):
                    return
            except subprocess.TimeoutExpired:
                break
            time.sleep(max(0, min(.04, deadline - time.monotonic())))
        raise TimeoutError(description)

    def wait_for(self, text, timeout=None):
        self._wait(lambda left: text in self.screen(timeout=left), f"waiting for {text!r}", timeout)

    def settle(self, quiet=.2, timeout=None):
        previous, since = None, None

        def stable(left):
            nonlocal previous, since
            frame = self._png(left)
            if frame != previous:
                previous, since = frame, time.monotonic()
            return time.monotonic() - since >= quiet

        self._wait(stable, "waiting for stable pixels", timeout)


def wait_for_pixels(terminal, path, expected, timeout=2):
    """Wait for solid RGB rectangles and no stray copies. Empty lists require absence.

    Observe the private X display without sending input or querying Kitty. On a
    cold software-rendered display the first image took up to 0.76 s under
    load. The two-second budget includes screenshot capture and conversion.
    """
    if not expected:
        raise ValueError("specify at least one colour")
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    start = time.monotonic()
    deadline = start + timeout
    matched = None
    problems = "no complete capture"
    while True:
        try:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError
            png = terminal._png(timeout=remaining)
            width, height = struct.unpack(">II", png[16:24])
            pixels = subprocess.check_output(["convert", "png:-", "-depth", "8", "rgb:-"],
                                             input=png, timeout=max(.001, deadline - time.monotonic()))
        except (subprocess.TimeoutExpired, TimeoutError) as exc:
            raise AssertionError(f"{path} exceeded {timeout}s, last sample: {problems}") from exc
        path.write_bytes(png)
        problems = []
        for label, boxes in expected.items():
            color = bytes.fromhex(label.removeprefix("#"))
            if len(color) != 3:
                raise ValueError("expected an RGB colour")
            # An RGB sequence spanning two adjacent pixels does not count.
            count = 0
            at = pixels.find(color)
            while at != -1:
                count += at % 3 == 0
                at = pixels.find(color, at + 1)
            area = sum((r-l)*(b-a) for l, a, r, b in boxes)
            if count != area or any(
                    not (0 <= l < r <= width and 0 <= a < b <= height)
                    or pixels[3*(y*width+l):3*(y*width+r)] != color*(r-l)
                    for l, a, r, b in boxes for y in range(a, b)):
                problems.append((label, count, area, boxes))
        now = time.monotonic()
        if now > deadline or matched is not None and problems:
            raise AssertionError(f"{path} after {now-start:.3f}s: {problems}")
        if not problems:
            if matched is None:
                matched = now
                print(f"{path.stem} pixels after {matched-start:.3f}s", flush=True)
            # When checking deletion, observe subsequent frames too. An
            # image that reappears is a failure even if it vanishes again.
            if all(expected.values()) or now - matched >= .22:
                return path


def _pixels(path, color, tolerance, region):
    png = Path(path).read_bytes()
    width, height = struct.unpack(">II", png[16:24])
    x0, y0, x1, y1 = region or (0, 0, width, height)
    if not (0 <= x0 <= x1 <= width and 0 <= y0 <= y1 <= height):
        raise ValueError("region outside screenshot")
    r, g, b = bytes.fromhex(color.removeprefix("#"))
    rgb = subprocess.run(["convert", "png:-", "-depth", "8", "rgb:-"],
                         input=png, capture_output=True, check=True, timeout=10).stdout
    for y in range(y0, y1):
        for x in range(x0, x1):
            i = (width * y + x) * 3
            if (abs(rgb[i] - r) <= tolerance and abs(rgb[i+1] - g) <= tolerance
                    and abs(rgb[i+2] - b) <= tolerance):
                yield x, y


def contains_color(path, color, region=None, tolerance=0):
    """Match #RRGGBB anywhere inside (left, top, right, bottom), end exclusive."""
    return next(_pixels(path, color, tolerance, region), None) is not None


def color_bbox(path, color, tolerance=0, region=None):
    """Return the half-open bounding box of matching pixels, or None."""
    left = top = float("inf")
    right = bottom = -1
    for x, y in _pixels(path, color, tolerance, region):
        left, top = min(left, x), min(top, y)
        right, bottom = max(right, x), max(bottom, y)
    return None if right < 0 else (left, top, right + 1, bottom + 1)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--size", default="80x24", metavar="COLSxROWS")
    p.add_argument("--timeout", type=float, default=8, help="seconds per operation")
    p.add_argument("--env", action="append", default=[], metavar="NAME=VALUE")
    p.add_argument("-a", "--action", action="append", default=[], metavar="OP[:ARGS]",
                   help="type, key, click, drag, wheel, resize, wait, settle, png, text or ansi")
    p.add_argument("command", nargs=argparse.REMAINDER)
    args = p.parse_args()
    cmd = args.command[1:] if args.command[:1] == ["--"] else args.command
    if not cmd:
        p.error("expected -- COMMAND [ARG ...]")
    cols, rows = map(int, args.size.split("x"))
    env = dict(pair.split("=", 1) for pair in args.env)
    with Terminal(cmd, env=env, cols=cols, rows=rows, timeout=args.timeout) as t:
        for action in args.action or ["settle", "text"]:
            op, _, value = action.partition(":")
            if op == "wait":
                t.wait_for(value)
            elif op == "type":
                t.type(value)
            elif op == "key":
                t.key(*value.split(","))
            elif op in ("click", "drag", "wheel", "resize"):
                getattr(t, op)(*map(int, value.split(",")))
            elif op == "settle":
                t.settle()
            elif op == "png":
                t.screenshot(value)
            elif op in ("text", "ansi"):
                data = t.screen(ansi=op == "ansi")
                if value:
                    Path(value).write_text(data)
                else:
                    sys.stdout.write(data)
            else:
                p.error(f"unknown action {op!r}")


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        sys.exit(130)
