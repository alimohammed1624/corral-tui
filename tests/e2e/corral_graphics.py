"""Real Kitty pixel checks. Run python3 tests/e2e/corral_graphics.py --binary PATH --out DIR.

Uses only the demo backend and disposable Kitty and tmux instances. The fixture
also runs directly in Kitty to provide a reference for offsets and cropping.
"""

import argparse
import base64
import concurrent.futures
import os
import shlex
import signal
import struct
import subprocess
import sys
import termios
import time
import tty
from pathlib import Path

from graphics import COLORS, ESC, delete, emit, move, show, transmit
from harness import Terminal, color_bbox

ROOT = Path(__file__).resolve().parents[2]
W, H = 10, 19  # harness DejaVu Sans Mono; checked against Kitty before measuring


def clear():
    sys.stdout.write(f"{ESC}[r{ESC}[2J{ESC}[3J{ESC}[H")


def place(image, col, row, opts="c=8,r=4,C=1"):
    move(col, row)
    emit(f"a=p,i={image},q=2,{opts}")


def fixture():
    """One keystroke per deterministic transition, with no readline redraws."""
    old = termios.tcgetattr(0)
    try:
        tty.setraw(0)
        key = "g"
        while key and key != "q":
            cols, rows = os.get_terminal_size()
            if key == "g":
                show()
                sys.stdout.write(f"{ESC}[3J")
            elif key == "s":
                move(1, rows)
                sys.stdout.write("\r\n" * 5)
            elif key == "b":
                clear()
                transmit(41, COLORS[0])
                place(41, cols - 3, rows - 1)
            elif key == "f":
                clear()
                move(1, rows)
                sys.stdout.write("\r\n" * 2)
                transmit(41, COLORS[0])
                place(41, 4, rows - 3)
            elif key == "m":
                clear()
                for i, color in enumerate(COLORS):
                    transmit(41 + i, color)
                place(41, 4, 5)
                place(42, 20, 2)  # crosses the upper margin, stays fixed
                place(43, 36, 15)  # entirely outside
                sys.stdout.write(f"{ESC}[5;12r")
                move(1, 12)
                sys.stdout.write("\n\n")
            elif key == "r":
                move(1, 5)
                sys.stdout.write(f"{ESC}M")
            elif key == "a":
                sys.stdout.write(f"{ESC}[?1049h")
            elif key == "e":
                sys.stdout.write(f"{ESC}[?1049l")
            elif key == "d":
                delete()
            elif key == "c":
                clear()
            elif key == "p":
                clear()
                # Multi-colour source makes use of x/y/w/h observable.
                raw = b"".join(
                    bytes.fromhex(COLORS[0 if 20 <= x < 60 and 19 <= y < 57 else 1])
                    for y in range(76)
                    for x in range(80)
                )
                for start in range(0, len(raw), 3072):
                    params = "a=t,i=41,f=24,s=80,v=76," if not start else ""
                    emit(
                        f"{params}q=2,m={int(start + 3072 < len(raw))}",
                        base64.b64encode(raw[start : start + 3072]).decode(),
                    )
                place(41, 4, 4, "p=1,x=20,y=19,w=40,h=38,c=4,r=2,X=3,Y=4,C=1")
                sys.stdout.write("fixed")
                transmit(42, COLORS[1])
                place(42, 4, 10, "p=2,w=25,h=15,X=3,Y=4")
                sys.stdout.write("moved")
                transmit(43, COLORS[2])
                place(43, 4, 15, "p=3,c=8,r=4,z=9,C=1")
                place(42, 4, 15, "p=4,c=8,r=4,z=2,C=1")
            elif key == "z":
                emit("a=d,d=Z,z=9,q=2")
            elif key == "i":
                emit("a=d,d=i,i=42,p=4,q=2")
            elif key == "x":
                emit("a=d,d=x,x=5,q=2")
            elif key == "u":
                clear()
                for image, col in [(41, 4), (42, 20), (43, 36)]:
                    transmit(image, COLORS[image - 41])
                    place(image, col, 4, "c=8,r=4,C=1,z=1")
            elif key == "1":
                move(4, 4)
                emit("a=d,d=c,q=2")
            elif key == "2":
                emit("a=d,d=Q,x=21,y=5,z=1,q=2")
            elif key == "3":
                emit("a=d,d=y,y=5,q=2")
            elif key == "4":
                emit("a=d,d=R,x=41,y=42,q=2")
            elif key == "5":
                emit("a=d,d=A,q=2")
            sys.stdout.flush()
            key = sys.stdin.read(1)
    finally:
        sys.stdout.write(f"{ESC}[?25h\r\n")
        sys.stdout.flush()
        termios.tcsetattr(0, termios.TCSANOW, old)


def cells(x, y, width=8, height=4):
    return (x * W, y * H, (x + width) * W, (y + height) * H)


def expected(lefts, y=5, height=4):
    return [[cells(x + 3 + 16 * i, y, 8, height) for x in lefts] for i in range(3)]


NONE = [[], [], []]


def check(t, out, name, boxes):
    """Check every solid pixel AND the total count to catch any stray copies."""
    assert t.cell == (W, H), t.cell
    path = out / (name + ".png")
    deadline = time.monotonic() + 4
    t.settle(quiet=0.12)
    while True:
        t.screenshot(path)
        stride = struct.unpack(">I", path.read_bytes()[16:20])[0]
        pixels = subprocess.check_output(["convert", path, "-depth", "8", "rgb:-"])
        problems = []
        for hex_color, rects in zip(COLORS, boxes):
            color = bytes.fromhex(hex_color)
            total = sum((r - l) * (b - a) for l, a, r, b in rects)
            # All fixture colors are distinct, including channel rotations.
            count = pixels.count(color)
            if count != total or any(
                pixels[3 * (y * stride + l) : 3 * (y * stride + r)] != color * (r - l)
                for l, a, r, b in rects
                for y in range(a, b)
            ):
                problems.append((hex_color, count, total, rects))
        if not problems:
            print(name, flush=True)
            return
        if time.monotonic() > deadline:
            (out / (name + ".txt")).write_text(t.screen())
            actual = [color_bbox(path, c, tolerance=2) for c in COLORS]
            raise AssertionError(f"{name} {problems}, actual bounds {actual}, {path}")
        time.sleep(0.08)


def prefix(t, key):
    t.key("ctrl+b")
    t.type(key)


def launch():
    return "python3 tests/e2e/corral_graphics.py --fixture\n"


def run(binary, out):
    left, right = 25, 78
    # Keep the outer shell open after detach so stale graphics are observable.
    cmd = ["sh", "-c", f"{shlex.quote(str(binary))} --demo; echo CORRAL_EXITED; exec sleep 60"]
    with Terminal(cmd, cols=130, rows=32) as t:
        t.wait_for("@demo")
        prefix(t, "%")
        t.wait_for("2  bash")
        t.type("python3 tests/e2e/graphics.py show\n")
        t.wait_for("Images ready")
        check(t, out, "right", expected([right]))
        assert "idle bash" not in t.screen()
        prefix(t, "o")
        t.type("python3 tests/e2e/graphics.py show\n")
        check(t, out, "both", expected([left, right]))
        prefix(t, "?")
        t.wait_for("Help")
        check(t, out, "help", NONE)
        t.key("esc")
        check(t, out, "restored", expected([left, right]))
        prefix(t, "z")
        check(t, out, "zoom", expected([left]))
        prefix(t, "z")
        check(t, out, "unzoom", expected([left, right]))
        prefix(t, "c")
        check(t, out, "tab-away", NONE)
        prefix(t, "p")
        check(t, out, "tab-return", expected([left, right]))
        for n in range(5):
            prefix(t, "n")
            t.wait_for("2 shell")
            t._wait(lambda _: "Images ready" not in t.screen(), "tab hidden", 4)
            prefix(t, "p")
            t.wait_for("Images ready")
            check(t, out, f"cache-return-{n}", expected([left, right]))
        t.type("python3 tests/e2e/graphics.py delete\n")
        t.wait_for("Images deleted")
        check(t, out, "delete-left", expected([right]))
        t.type(launch())
        check(t, out, "left", expected([left, right]))
        t.type("s")
        top = expected([left], 2, 2)
        check(t, out, "scroll", [[*a, *b] for a, b in zip(top, expected([right]))])
        prefix(t, "[")
        t.key("home")
        check(t, out, "copy", expected([left, right]))
        t.key("q")
        check(t, out, "copy-exit", [[*a, *b] for a, b in zip(top, expected([right]))])
        t.type("g")
        check(t, out, "redrawn", expected([left, right]))
        t.type("a")
        check(t, out, "alternate", expected([right]))
        t.type("e")
        check(t, out, "primary", expected([left, right]))
        t.type("b")
        clip = expected([right])
        clip[0].append(cells(left + 51 - 4, 2 + 28 - 2, 4, 2))
        check(t, out, "bottom-right-clip", clip)
        t.type("f")
        lower = expected([right])
        lower[0].append(cells(left + 3, 26))
        check(t, out, "at-bottom", lower)
        t.wheel(30 * W, 12 * H, 1)
        lower[0][-1] = cells(left + 3, 28, 8, 2)
        check(t, out, "wheel-bottom-clip", lower)
        t.wheel(30 * W, 12 * H, -1)
        t.type("g")
        check(t, out, "before-drag", expected([left, right]))
        t.drag(77 * W + 3, 12 * H, 82 * W + 3, 12 * H)
        check(t, out, "drag", expected([left, 82]))
        t.resize(144, 32)
        check(t, out, "resize", expected([left, 25 + 120 * 547 // 1000]))
        t.resize(130, 32)
        check(t, out, "resize-back", expected([left, 82]))
        t.type("c")
        check(t, out, "clear", expected([82]))
        t.type("g")
        check(t, out, "before-close", expected([left, 82]))
        prefix(t, "x")
        check(t, out, "confirm", NONE)
        t.key("y")
        check(t, out, "closed", expected([left]))
        prefix(t, "d")
        t.wait_for("CORRAL_EXITED")
        check(t, out, "exited", NONE)


def controls(binary, out):
    # Compare the same source-crop and cursor fixture with and without Corral.
    for direct in [True, False]:
        cmd = ["python3", "tests/e2e/corral_graphics.py", "--fixture"] if direct else [binary, "--demo"]
        with Terminal(cmd, cols=110, rows=32) as t:
            if not direct:
                t.wait_for("@demo")
                t.type(launch())
                t.wait_for("Images ready")
            else:
                t.settle()
            origin = 0 if direct else 25
            top = 0 if direct else 2

            def at(x, y, w, h, origin=origin, top=top):
                return (x + origin * W, y + top * H, x + origin * W + w, y + top * H + h)

            red = at(33, 61, 37, 34)
            green = at(33, 175, 25, 15)
            blue = at(30, 266, 80, 76)
            t.key("p")
            t.wait_for("moved")
            check(t, out, "reference" if direct else "placement", [[red], [green], [blue]])
            lines = t.screen().splitlines()
            assert lines[top + 3][origin + 3 :].startswith("fixed")
            assert lines[top + 9][origin + 6 :].startswith("moved")
            if direct:
                continue
            t.key("z")
            check(t, out, "delete-z", [[red], [green, blue], []])
            t.key("i")
            check(t, out, "delete-placement", [[red], [green], []])
            t.key("x")
            check(t, out, "delete-column", NONE)
            t.key("m")
            check(t, out, "margins", [[cells(28, 6, 8, 2)], [cells(44, 3)], [cells(60, 16)]])
            t.key("r")
            check(t, out, "reverse-index", [[cells(28, 7, 8, 2)], [cells(44, 3)], [cells(60, 16)]])
            t.key("u")
            full = expected([25])
            check(t, out, "deletion-source", full)
            t.key("1")
            check(t, out, "delete-cursor", [[], full[1], full[2]])
            t.key("2")
            check(t, out, "delete-cell-z", [[], [], full[2]])
            t.key("3")
            check(t, out, "delete-row", NONE)
            t.key("u", "4")
            check(t, out, "delete-range", [[], [], full[2]])
            t.key("5")
            check(t, out, "delete-all", NONE)
            t.resize(125, 37)
            t.settle()
            t.key("b")
            check(t, out, "resized-corner", [[cells(120, 33, 4, 2)], [], []])


def delayed(binary, out):
    # Pause only this harness's own Kitty process. Its PTY buffers the real
    # capability query until we resume it, well beyond the former 160ms limit.
    cmd = [
        "sh",
        "-c",
        'echo Waiting; while [ ! -e "$HOME/go" ]; do sleep .02; done; exec "$1" --demo',
        "sh",
        binary,
    ]
    with Terminal(cmd, cols=100, rows=30) as t:
        t.wait_for("Waiting")
        pid = int(t._x("getwindowpid", t.window))
        children = Path(f"/proc/{t.server.pid}/task/{t.server.pid}/children")
        if str(pid) not in children.read_text().split():
            raise RuntimeError("Window does not belong to the private harness")
        os.kill(pid, signal.SIGSTOP)
        try:
            (Path(t.env["HOME"]) / "go").touch()
            time.sleep(0.5)
        finally:
            os.kill(pid, signal.SIGCONT)
        t.wait_for("@demo")
        t.type("python3 tests/e2e/graphics.py show\n")
        t.wait_for("Images ready")
        check(t, out, "slow-probe", expected([25]))


def fallback(binary, out):
    socket = "corral-core-" + str(os.getpid())
    base = ["tmux", "-L", socket, "-f", "/dev/null"]
    cmd = base + ["new-session", "-s", "graphics", str(binary), "--demo"]
    with Terminal(cmd, cols=120, rows=32) as t:
        try:
            t.wait_for("@demo")
            t.type("python3 tests/e2e/graphics.py show\n")
            t.wait_for("Images ready")
            check(t, out, "tmux", NONE)
            screen = t.screen()
            assert screen.count("[image]") == 3 and not any(
                c in screen for c in ["▧", "\U0010eeee", "_Gi=", "Ga=q"]
            ), screen
        finally:
            subprocess.run([*base, "kill-server"], env=t.env, check=False, capture_output=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", action="store_true")
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")) / "debug/corral",
    )
    parser.add_argument("--out", type=Path, default=Path(__file__).parent / "artifacts/corral-graphics")
    args = parser.parse_args()
    if args.fixture:
        fixture()
    else:
        args.out.mkdir(parents=True, exist_ok=True)
        binary = args.binary.resolve()
        out = args.out.resolve()
        os.chdir(ROOT)
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            jobs = [pool.submit(check, binary, out) for check in (run, controls, delayed, fallback)]
            for job in jobs:
                job.result()
