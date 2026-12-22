"""Smoke-test harness.py without corral. Optionally keep snapshots in a directory."""
import argparse
import os
from pathlib import Path
import select
import signal
import sys
import tempfile
import tty

from graphics import COLORS
from harness import Terminal, color_bbox, contains_color

HERE = Path(__file__).resolve().parent


def probe():
    """Show received terminal input, including SGR button and motion sequences."""
    tty.setcbreak(0)

    def size(*_):
        cols, rows = os.get_terminal_size()
        os.write(1, f"\nsize {cols}x{rows}\n".encode())

    signal.signal(signal.SIGWINCH, size)
    os.write(1, b"\x1b[?1049h\x1b[?1002h\x1b[?1006h")
    size()
    while select.select([0], [], [], 30)[0]:
        data = os.read(0, 256)
        if not data:
            return
        os.write(1, data.replace(b"\x1b", b"\nESC").replace(b"\x02", b"^B"))


def snapshot(t, directory, name):
    t.settle()
    (directory / f"{name}.txt").write_text(t.screen())
    (directory / f"{name}.ansi").write_text(t.screen(ansi=True))
    return t.screenshot(directory / f"{name}.png")


def check(directory):
    env = {"PS1": "ready> ", "MARK": "typed-ok", "FIXTURE": str(HERE / "text.py")}
    with Terminal(["sh", "-i"], env=env) as t:
        print("Private session", t.env["DISPLAY"], t.env["HOME"], flush=True)
        t.wait_for("ready>")
        t.type('echo "$MARK"')
        t.key("enter")
        t.wait_for("\ntyped-ok\n")
        t.type('python3 "$FIXTURE"')
        t.key("enter")
        t.wait_for("╰─")
        snapshot(t, directory, "shell")
        plain = t.screen()
        assert all(fragment in plain for fragment in ("東京", "🚀", "e\u0301", "╭─"))
        assert "\x1b[" not in plain and "\x1b[" in t.screen(ansi=True)
    assert not Path(t.env["HOME"]).exists()
    print("PASS shell, environment, Unicode and ANSI")

    with Terminal(["vim", "-Nu", "NONE", "-n", "-i", "NONE"]) as t:
        t.wait_for("VIM")
        t.key("i")
        t.type("Full-screen input")
        t.key("esc")
        t.wait_for("Full-screen input")
        snapshot(t, directory, "vim")
    print("PASS Vim")

    with Terminal([sys.executable, HERE / "selftest.py", "--probe"]) as t:
        t.wait_for("size 80x24")
        w, h = t.cell
        t.key("ctrl+b", "c")
        t.wait_for("^Bc")
        t.click(4*w + 1, 2*h + 1)
        t.wait_for("ESC[<0;5;3M")
        t.wait_for("ESC[<0;5;3m")
        t.drag(w + 1, h + 1, 8*w + 1, 5*h + 1)
        t.wait_for("ESC[<32;9;6M")
        t.wheel(2*w + 1, h + 1, -1)
        t.wait_for("ESC[<65;3;2M")
        t.resize(92, 28)
        t.wait_for("size 92x28")
        snapshot(t, directory, "input")
    print("PASS chord, SGR click, drag, wheel and SIGWINCH")

    with Terminal([sys.executable, HERE / "graphics.py"]) as t:
        t.wait_for("Images ready")
        path = snapshot(t, directory, "images")
        w, h = t.cell
        for i, color in enumerate(COLORS):
            x, y = (3 + 16*i)*w, 3*h
            bbox = color_bbox(path, color, tolerance=2)
            assert bbox == (x, y, x + 8*w, y + 4*h), (color, bbox, t.cell)
            assert contains_color(path, color, (x+5, y+5, x+6, y+6), tolerance=2)
        t.key("d")
        t.wait_for("Images deleted")
        path = snapshot(t, directory, "deleted")
        for color in COLORS:
            assert not contains_color(path, color, tolerance=2), color
    print("PASS PNG, chunked RGBA, Unicode placeholder, geometry and deletion")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--probe", action="store_true", help=argparse.SUPPRESS)
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if args.probe:
        probe()
    elif args.out:
        args.out.mkdir(parents=True, exist_ok=True)
        check(args.out)
    else:
        with tempfile.TemporaryDirectory() as tmp:
            check(Path(tmp))
