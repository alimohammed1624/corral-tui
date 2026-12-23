"""Real Kitty pixel checks. Run python3 tests/e2e/corral_graphics.py --binary PATH --out DIR.

Uses isolated Kitty and tmux instances and, when available, private servers.
The fixture also runs directly in Kitty as a reference for offsets and cropping.
"""

import argparse
import base64
import concurrent.futures
import os
import shlex
import shutil
import signal
import subprocess
import sys
import termios
import time
import tty
from pathlib import Path

from graphics import COLORS, ESC, delete, emit, move, png, show, transmit
from harness import Terminal, wait_for_pixels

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
            elif key == "l":
                clear()
                show()
                move(1, 1)
                sys.stdout.write("A" * 85)
                move(1, 4)
                sys.stdout.write("PIN")
                move(1, 11)
            elif key == "k":
                clear()
                for i, (col, row) in enumerate([(4, 1), (24, 14), (7, 14)]):
                    transmit(41 + i, COLORS[i])
                    place(41 + i, col, row)
            elif key == "j":
                clear()
                data = base64.b64encode(png(1024, 1024, bytes.fromhex(COLORS[0] + "ff"))).decode()
                for offset in range(0, len(data), 4096):
                    params = "a=T,f=100,c=8,r=4,C=1," if offset == 0 else ""
                    emit(f"{params}q=2,m={int(offset + 4096 < len(data))}", data[offset : offset + 4096])
                move(1, 8)
                sys.stdout.write("budget")
            elif key == "h":
                sys.stdout.write("row\r\n" * 5200)
                sys.stdout.write(f"{ESC}[2J{ESC}[H")
                transmit(44, COLORS[0])
                place(44, 4, 10)
                move(16, 10)
                sys.stdout.write("AT-IMAGE")
                move(1, rows)
                sys.stdout.write("BOTTOM")
            elif key == "w":
                move(1, rows)
                sys.stdout.write("x" * (cols * 5) + "END")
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
    assert t.cell == (W, H), t.cell
    assert len(boxes) == len(COLORS)
    return wait_for_pixels(t, out / (name + ".png"), dict(zip(COLORS, boxes)))


def server_images(t, out, name, boxes):
    path = check(t, out, name, boxes)
    path.with_suffix(".txt").write_text(t.screen())


def server_sequence(binary, out, order, slow=False):
    from corral_servers import HERE, paste, private, seed, switch, until

    with private() as s:
        seed(s)
        cmd = s.corral()
        cmd[cmd.index("--log") - 1] = binary
        with Terminal(cmd, cols=114, rows=32, timeout=12) as t:
            t.wait_for("Hseed")
            t.wait_for("Rseed")
            for tag in order:
                switch(t, tag + "seed")
                t.wait_for("HISTORYEND")
                key = f"{order}-{tag}"
                # The first placement in a fresh Kitty may require shader
                # compilation. Exercise it separately, then clear and resize.
                paste(t, f"python3 {HERE / 'graphics.py'}")
                t.wait_for("Images ready")
                server_images(t, out, key + "-startup", expected([25]))
                t.key("d")
                t.wait_for("Images deleted")
                server_images(t, out, key + "-deleted", NONE)
                t.key("q")
                t.resize(120, 34)
                paste(t, "echo BEFORE-VIM")
                t.wait_for("│BEFORE-VIM")
                # Exit a real alternate-screen application before drawing.
                paste(
                    t, "TERM=xterm-256color vim -Nu NONE -n -i NONE -c 'call setline(1, \"VIM-READY\")'"
                )
                t.wait_for("│VIM-READY")
                t.type(":q!")
                t.key("enter")
                t.wait_for("│BEFORE-VIM")
                t.resize(114, 32)
                if slow:
                    pid = int(t._x("getwindowpid", t.window))
                    children = Path(f"/proc/{t.server.pid}/task/{t.server.pid}/children")
                    assert str(pid) in children.read_text().split()
                    paste(
                        t,
                        f"echo WAITS; while [ ! -e {s.root / tag} ]; do sleep .01; done; python3 {HERE / 'graphics.py'}",
                    )
                    t.wait_for("│WAITS")
                    os.kill(pid, signal.SIGSTOP)
                    try:
                        (s.root / tag).touch()
                        time.sleep(0.5)
                    finally:
                        os.kill(pid, signal.SIGCONT)
                else:
                    paste(t, f"python3 {HERE / 'graphics.py'}")
                t.wait_for("Images ready")
                server_images(t, out, key + "-graphics", expected([25]))
                prefix(t, "n")
                t.wait_for("ALTERNATE")
                server_images(t, out, key + "-hidden", NONE)
                prefix(t, "p")
                t.wait_for("Images ready")
                server_images(t, out, key + "-cached", expected([25]))
                t.key("q")
                n = s.log().count("Connected")
                t.key("ctrl+b", "shift+r")
                until(lambda n=n: s.log().count("Connected") > n, "reconnected")
                t.wait_for("Images ready")
                boxes = expected([25])[:2] + [[]] if tag == "R" else NONE
                server_images(t, out, key + "-reattach", boxes)
                paste(t, "echo RECONNECTED" + tag)
                t.wait_for("│RECONNECTED" + tag)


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
        t._wait(lambda _: t.screen().count("Images ready") == 2, "both image fixtures", 6)
        check(t, out, "both", expected([left, right]))
        prefix(t, "?")
        t.wait_for("Help")
        # Help spans [34, 96) x [6, 26). The virtual placement on
        # the left is clipped by its glyphs, leaving one visible row.
        check(t, out, "help", [[], [cells(97, 5)], [cells(60, 5, 8, 1), cells(113, 5)]])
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
        for n in range(30):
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
        t.type("k")

        def overlay(name, hidden=()):
            boxes = expected([right])
            for i, pos in enumerate([(28, 2), (48, 15), (31, 15)]):
                if i not in hidden:
                    boxes[i].append(cells(*pos))
            check(t, out, name, boxes)

        overlay("overlay-base")
        for key, title in [("w", "Switch"), (",", "Rename"), ("x", "Close")]:
            prefix(t, key)
            t.wait_for(title)
            overlay(title + "-open", (1, 2))
            if key == "w":
                t.type("shell")
                t.wait_for("shell▏")
                overlay("filtered", (1, 2))
            t.key("esc")
            overlay(title + "-closed")
        prefix(t, "q")
        t.wait_for("Select pane")
        overlay("numbers", (1,))
        t.key("esc")
        overlay("numbers-closed")
        prefix(t, "[")
        t.type("/xyz")
        t.wait_for("xyz")
        overlay("search")
        t.key("esc", "q")
        t.type("g")
        check(t, out, "after-overlays", expected([left, right]))
        t.type("s")
        top = expected([left], 2, 2)
        check(t, out, "scroll", [[*a, *b] for a, b in zip(top, expected([right]))])
        prefix(t, "[")
        t.key("g")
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
        t.wait_for("Close")
        check(t, out, "confirm", expected([left, 82]))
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
            for i in range(6):
                t.key("j")
                t.wait_for("budget")
                check(t, out, f"budget-{i}", [[cells(25, 2)], [], []])
                t.key("c")
                t._wait(lambda _: "budget" not in t.screen(), "cleared page", 5)
            t.key("h")
            t.wait_for("BOTTOM")
            check(t, out, "full-history", [[cells(28, 11)], [], []])
            t.key("w")
            t.wait_for("END")
            check(t, out, "wrapped-history", [[cells(28, 6)], [], []])
            assert "AT-IMAGE" in t.screen().splitlines()[6]
            t.resize(125, 37)
            t.settle()
            t.key("b")
            check(t, out, "resized-corner", [[cells(120, 33, 4, 2)], [], []])


def delayed(binary, out):
    # Pause only this harness's own Kitty process. Its PTY buffers the real
    # capability query until we resume it, beyond the startup probe deadline.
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
            time.sleep(2.6)
        finally:
            os.kill(pid, signal.SIGCONT)
        t.wait_for("@demo")
        t.type("python3 tests/e2e/graphics.py show\n")
        t.wait_for("Images ready")
        check(t, out, "slow-probe", expected([25]))


def reflow(binary, out, tag):
    """Two direct placements and a placeholder grid below an 85-cell line."""
    from corral_servers import HERE, paste, private, seed, server_grid, until

    with private() as s:
        seed(s)
        cmd = s.corral("--backend", "rex" if tag == "R" else "herdr-core")
        cmd[cmd.index("--log") - 1] = binary
        with Terminal(cmd, cols=120, rows=34, timeout=12) as t:
            t.wait_for("HISTORYEND")
            paste(t, f"python3 {HERE / 'corral_graphics.py'} --fixture")
            t.wait_for("Images ready")
            t.key("l")
            t.wait_for("│PIN")

            def frame(name, width, y, *, replay=False):
                until(lambda: server_grid(s, tag) == (width, t.rows - 4), name)
                boxes = expected([25], y)
                if replay:
                    # Neither server replays virtual image transfers.
                    boxes = boxes[:2] + [[]] if tag == "R" else NONE
                server_images(t, out, f"{tag}-reflow-{name}", boxes)
                assert "│PIN" in t.screen().splitlines()[y], (name, t.screen())

            frame("initial", 94, 5)
            prefix(t, "v")
            frame("split", 46, 6)
            prefix(t, "o")
            prefix(t, "z")
            frame("zoom", 94, 5)
            prefix(t, "z")
            frame("unzoom", 46, 6)
            prefix(t, "z")
            frame("wide", 94, 5)
            for name, cols, rows, y in [
                ("shrink", 72, 34, 6), ("grow", 120, 34, 5),
                ("combined", 72, 24, 6), ("height", 72, 34, 6),
                ("combined-back", 120, 30, 5),
            ]:
                t.resize(cols, rows)
                frame(name, cols - 26, y)

            t.key("a")
            check(t, out, f"{tag}-alternate", NONE)
            t.resize(72, 34)
            until(lambda: server_grid(s, tag) == (46, 30), "alternate resized")
            t.key("e")
            frame("parked", 46, 6)
            t.key("s", "s")
            check(t, out, f"{tag}-in-history", NONE)
            prefix(t, "[")
            t.key("g")
            frame("history", 46, 6)
            t.resize(120, 34)
            t.key("g")
            frame("history-wide", 94, 5)
            t.resize(72, 30)
            t.key("g")
            frame("history-narrow", 46, 6)
            t.key("q")
            check(t, out, f"{tag}-leave-history", NONE)
            before = s.log().count("Connected")
            t.key("ctrl+b", "shift+r")
            until(lambda: s.log().count("Connected") > before, "reconnected")
            t.wait_for(tag + "seed")
            prefix(t, "[")
            t.key("g")
            t.wait_for("│PIN")
            frame("replay", 46, 6, replay=True)


def rex_narrowed(binary, out):
    """A pin beyond the new margin lands on the last column in Rex's snapshot."""
    from corral_servers import paste, private, seed, server_grid, server_screen, until

    with private() as s:
        seed(s)
        image = s.root / "image.png"
        image.write_bytes(png(200, 120, bytes.fromhex(COLORS[0] + "ff")))
        cmd = s.corral("--backend", "rex")
        cmd[cmd.index("--log") - 1] = binary
        with Terminal(cmd, cols=120, rows=34, timeout=12) as t:
            t.wait_for("HISTORYEND")
            for key in ("-", "%", "%"):
                prefix(t, key)
                t.wait_for("▶ 2  shell")
                prefix(t, "q")
                t.key("1")
                t.wait_for("▶ 1  shell")
            prefix(t, "z")
            until(lambda: server_grid(s, "R") == (94, 30), "zoomed Rex grid")
            paste(t, f"printf '\\033[2J\\033[H'; kitten icat --transfer-mode=stream {image}; echo ICATDONE")
            t.wait_for("│ICATDONE")
            server_images(t, out, "R-icat-zoom", [[(620, 38, 820, 158)], [], []])
            prefix(t, "n")
            t.wait_for("ALTERNATE")
            prefix(t, "p")
            t.wait_for("│ICATDONE")
            prefix(t, "z")
            until(lambda: server_grid(s, "R") == (22, 14), "narrow Rex grid")
            for state in ("narrow", "replay"):
                if state == "replay":
                    before = s.log().count("Connected")
                    t.key("ctrl+b", "shift+r")
                    until(lambda: s.log().count("Connected") > before, "reconnected")
                t.wait_for("│ICATDONE")
                server_images(t, out, "R-icat-" + state, [[(460, 38, 470, 158)], [], []])
                _, y = server_screen(s, "R")["cursor"]
                rows = t.screen().splitlines()
                assert "│ICATDONE" in rows[2 + y - 1] and "│$ " in rows[2 + y], rows


def fallback(binary, out):
    socket = "corral-core-" + str(os.getpid())
    base = ["tmux", "-L", socket, "-f", "/dev/null"]
    for term in ("tmux-256color", "screen-256color"):
        # SSH forwards TERM but usually neither TMUX nor STY.
        cmd = base + ["new-session", "env", "-u", "TMUX", f"TERM={term}", str(binary), "--demo"]
        with Terminal(cmd, cols=120, rows=32) as t:
            t.wait_for("@demo")
            title = t._run(*base, "display-message", "-p", "#{pane_title}")
            assert b"Ga=q" not in title, title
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
            if all(shutil.which(tool) for tool in ("herdr-core", "rex")):
                jobs.extend(pool.submit(reflow, binary, out, tag) for tag in "HR")
                jobs.append(pool.submit(rex_narrowed, binary, out))
                jobs.extend(pool.submit(server_sequence, binary, out, order) for order in ("HR", "RH"))
            for job in jobs:
                job.result()
