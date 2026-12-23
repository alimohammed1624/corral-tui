"""Fidelity checks on a private X display, PTYs, tmux and disposable servers.

Run from the repository root after cargo build. No default sockets are used.
"""

import argparse
import fcntl
import os
import random
import select
import shlex
import signal
import struct
import subprocess
import termios
import time
import tty
from pathlib import Path

from corral_servers import hc_doc, paste, prefix, private, seed, until
from harness import Terminal, contains_color

HERE = Path(__file__).resolve()
ROOT = HERE.parents[2]
GLYPHS = "👩‍💻A 👨‍👩‍👧‍👦B 🇩🇪C ❤️D 👋🏿E 1️⃣F"
RED = "#ef325b"


def fixture(name):
    if name == "glyphs":
        print("\033[2J\033[H" + GLYPHS)
        print("\033[1;2mBOTH\033[221mFAINT\033[1;222mBOLD\033[22mNORMAL")
        print("\033[58:2::255:30:50;4:2mDOUBLE \033[4:3mCURLY \033[4:4mDOTTED \033[4:5mDASHED\033[0m")
        return
    old = termios.tcgetattr(0)
    try:
        tty.setraw(0)
        if name == "random":
            os.write(1, random.Random(70).randbytes(25000) + b"\x18\033\\\033c\033[2J\033[HCLEARED\r\n")
            # Random input can contain terminal queries. Consume their replies
            # while this fixture owns the PTY instead of passing them to Bash.
            time.sleep(0.15)
            termios.tcflush(0, termios.TCIFLUSH)
        elif name == "size":
            dimensions = struct.unpack("HHHH", fcntl.ioctl(0, termios.TIOCGWINSZ, bytes(8)))
            os.write(1, b"\033[2J\033[H\033[14t\033[16t\033[18t\033[6n")
            data = b""
            while select.select([0], [], [], 0.25)[0]:
                data += os.read(0, 1024)
            os.write(1, f"PIXELS {dimensions}\r\nQUERIES {data!r}\r\n".encode())
        elif name == "cursor":
            os.write(1, b"\033[2J\033[H")
            for index, opts in enumerate(["c=4,r=3", "c=84,r=2", "c=90,r=1", "c=4,r=2,C=1"]):
                row = 4 * index + 1
                os.write(1, f"\033[{row};1H\033_Ga=T,q=2,f=24,s=1,v=1,{opts};/wAA\033\\\033[6n".encode())
                data = os.read(0, 100) if select.select([0], [], [], 0.75)[0] else b""
                os.write(1, f"CPR{index}={data!r}".encode())
            os.write(1, b"\r\n")
        elif name == "events":
            os.write(1, b"\033[2J\033[H\033[>3u\033[?1002h\033[?1006hEVENTS-READY\r\n")
            while True:
                data = os.read(0, 4096)
                os.write(1, data.replace(b"\033", b"ESC") + b"\r\n")
                if b"q" in data:
                    break
    finally:
        os.write(1, b"\033[<u\033[?1002l\033[?1006l")
        termios.tcsetattr(0, termios.TCSANOW, old)


def shot(t, name):
    time.sleep(0.13)
    path = OUT / (name + ".png")
    t.screenshot(path)
    path.with_suffix(".txt").write_text(t.screen())
    print(name, flush=True)
    return path


def invoke(t, name):
    paste(t, f"python3 {shlex.quote(str(HERE))} --fixture {name}")


def check_borders(t):
    rows = t.screen().splitlines()
    end = next(i for i, row in enumerate(rows) if row[24:25] == "└")
    for row in rows[2:end]:
        assert row[24] == "│" and row[-1] == "│", row
    assert not any(row[25:-1].strip() for row in rows[4:end])


def text(t, tmux=False):
    invoke(t, "glyphs")
    t.wait_for("DASHED")
    shot(t, "tmux-glyphs" if tmux else "glyphs")
    if not tmux:
        assert GLYPHS in t.screen(), t.screen()
        ansi = t.screen(True)
        (OUT / "glyphs.ansi").write_text(ansi)
        # Kitty 0.48 serializes dotted and dashed as "4:" in get-text.
        # Check their actual strokes alongside the SGR for the other styles.
        assert contains_color(OUT / "glyphs.png", "#ff1e32", (380, 89, 440, 95), tolerance=4)
        assert contains_color(OUT / "glyphs.png", "#ff1e32", (450, 89, 510, 95), tolerance=4)
        for style in ("4:2", "4:3", "58:2:"):
            assert style in ansi, repr(ansi.splitlines()[4])
    prefix(t, "c")
    t.wait_for("2 shell")
    assert "DASHED" not in t.screen()
    prefix(t, "p")
    t.wait_for("DASHED")
    paste(t, "clear")
    until(lambda: "DASHED" not in t.screen(), "clear")
    invoke(t, "random")
    t.wait_for("CLEARED")
    shot(t, "tmux-clear" if tmux else "clear")
    check_borders(t)
    assert "│CLEARED" in t.screen()
    t.key("ctrl+u")


def image(t, tag):
    invoke(t, "size")
    t.wait_for("QUERIES")
    shot(t, tag + "-size")
    if tag == "demo":
        assert "PIXELS (28, 84, 840, 532)" in t.screen()
        assert r"\x1b[4;532;840t\x1b[6;19;10t\x1b[8;28;84t" in t.screen(), t.screen()
    invoke(t, "cursor")
    t.wait_for("CPR3=")
    shot(t, tag + "-cursor")
    rows = t.screen().splitlines()
    for index, (row, col) in enumerate([(3, 5), (7, 1), (10, 1), (13, 1)]):
        assert rows[1 + row][24 + col :].startswith(f"CPR{index}=b'\\x1b[{row};{col}R'"), rows[1 + row]
    paste(t, "clear; kitten icat docs/corral.png; echo ICAT-$?")
    t.wait_for("│ICAT-", 12)
    path = shot(t, tag + "-icat")
    if tag == "herdr-core" and "│ICAT-1" in t.screen():
        assert "reporting screen sizes in pixels" in t.screen()
        assert ", 0, 0)" in (OUT / (tag + "-size.txt")).read_text()
        print("herdr-core reported no PTY pixels. Testing explicit geometry and direct transfer.")
        paste(
            t,
            "clear; kitten icat --transfer-mode=stream --use-window-size=84,28,840,532 docs/corral.png; echo STREAM-$?",
        )
        t.wait_for("│STREAM-0")
        path = shot(t, tag + "-stream")
    assert contains_color(path, RED, tolerance=3), path
    prefix(t, "n")
    t.wait_for("ALTERNATE" if tag != "demo" else "@demo")
    time.sleep(0.15)
    assert not contains_color(shot(t, tag + "-away"), RED, tolerance=3)
    prefix(t, "p")
    t.wait_for("│STREAM-0" if "stream" in path.stem else "│ICAT-0")
    assert contains_color(shot(t, tag + "-cached"), RED, tolerance=3)
    paste(t, "seq 1 5; echo SCROLLED")
    t.wait_for("│SCROLLED")
    assert contains_color(shot(t, tag + "-scroll"), RED, tolerance=3)


def demo():
    with Terminal([BINARY, "--demo"], cols=110, rows=32) as t:
        t.wait_for("@demo")
        text(t)
        image(t, "demo")
        paste(t, "clear; read -rs secret; echo PASSWORD-$secret")
        time.sleep(0.1)
        t.key("Caps_Lock", "c", "d", "e", "shift+f", "Caps_Lock", "Num_Lock", "KP_5", "Num_Lock")
        t._run("setxkbmap", "-layout", "de")
        t.key("ISO_Level3_Shift+q", "dead_acute", "e")
        t._run("setxkbmap", "-layout", "ru")
        t.key("shift+Cyrillic_ef", "Cyrillic_ef")
        t._run("setxkbmap", "-layout", "us")
        assert "CDE" not in t.screen()
        t.key("enter")
        t.wait_for("PASSWORD-CDEf5@éФф")
        shot(t, "keyboard")
        invoke(t, "events")
        t.wait_for("EVENTS-READY")
        t.key("ctrl+b", "ctrl+b")
        shot(t, "prefix")
        assert any(code in t.screen() for code in ("ESC[98;5u", "ESC[98;133u"))
        t.drag(420, 120, 50, 0)
        t.wait_for("ESC[<0;1;1m")
        t._x("mousemove", "--window", t.window, 440, 120, "mousedown", 1)
        prefix(t, "shift+slash")
        t.wait_for("Help")
        t._x("mouseup", 1)
        t.key("esc")
        t.wait_for("ESC[<0;20;5m")
        shot(t, "pointer")
        t.key("q")
        time.sleep(0.1)
        paste(t, "seq 1 1000 | less")
        t.wait_for("│1 ")
        t.wheel(480, 140, -3)
        t.wait_for("│10 ")
        shot(t, "less")
        t.key("q")
        paste(t, "MANPAGER=less man man")
        t.wait_for("MAN(1)")
        first = t.screen()
        t.wheel(480, 140, -3)
        until(lambda: first != t.screen(), "man scroll")
        shot(t, "man")
        t.key("q")
        for _ in range(7):
            prefix(t, "c")
            time.sleep(0.08)
        prefix(t, "5")
        t.resize(110, 9)
        t.wait_for("5  shell")
        previous = t.screen()
        t.wheel(70, 90, -1)
        until(lambda: previous != t.screen(), "sidebar wheel")
        assert "5  shell" in t.screen()
        shot(t, "sidebar")
        prefix(t, "d")


def prompt_typing(t, s):
    # Keep typing while a different client changes the tree. The shell name
    # also transitions from the initial fallback to the actual process name.
    prefix(t, "c")
    until(lambda: len(hc_doc(s)["spaces"][0]["tabs"]) == 3, "created shell")
    t.wait_for("3  shell")
    for remove in [False, True]:
        prefix(t, "comma")
        t.wait_for("Rename")
        with subprocess.Popen(
            ["xdotool", "type", "--delay", "45", "--", "typingcontinues"], env=t.env
        ) as typing:
            t.wait_for("typing")
            doc = s.hc("doc.get", name="herdr-app")
            tabs = doc["value"]["spaces"][0]["tabs"]
            if remove:
                tabs.pop()
            else:
                tabs[-1]["name"] = "other-client"
            s.hc("doc.set", name="herdr-app", **doc)
            typing.wait(timeout=3)
        if not remove:
            t.wait_for("typingcontinues")
            shot(t, "rename-continuous")
        else:
            t.wait_for("Cancelled")
            shot(t, "rename-vanished")
        t.key("esc")
        time.sleep(0.15)
        assert "tinues" not in t.screen()


def servers():
    with private() as s:
        seed(s)
        for backend in ("rex", "herdr-core"):
            cmd = s.corral("--backend", backend)
            cmd[cmd.index("--log") - 1] = BINARY
            with Terminal(cmd, cols=110, rows=32) as t:
                t.wait_for("HISTORYEND")
                paste(t, f"cd {shlex.quote(str(ROOT))}")
                image(t, backend)
                prefix(t, "shift+7")
                t.wait_for("Close tab?")
                with Terminal(cmd, cols=110, rows=32) as other:
                    other.wait_for("SCROLLED")
                    prefix(other, "shift+5")
                    t.wait_for("Cancelled")
                    shot(t, backend + "-cancelled")
                    t.type("ycontinue")
                    t._remote("send-text", "--bracketed-paste=enable", "LEAK")
                    t.click(620, 160)
                    time.sleep(0.15)
                    assert "Cancelled" in t.screen()
                    t.key("esc")
                    time.sleep(0.15)
                    assert all(x not in t.screen() for x in ("LEAK", "ycontinue", "Cancelled"))
                    assert "SCROLLED" in t.screen()
                    if backend == "herdr-core":
                        assert len(hc_doc(s)["spaces"][0]["tabs"][0]["root"]["children"]) >= 2
                    else:
                        assert len(s.api("session.view", session_id=s.sid)["windows"]) == 2
                    prefix(other, "d")
                if backend == "herdr-core":
                    prompt_typing(t, s)
                    doc = s.hc("doc.get", name="herdr-app")
                    doc["value"]["spaces"].append({"id": "empty", "name": "Empty", "tabs": []})
                    s.hc("doc.set", name="herdr-app", **doc)
                    t.wait_for("Empty")
                    row = next(i for i, row in enumerate(t.screen().splitlines()) if "   Empty" in row)
                    t.click(60, row * 19 + 9)
                    t.wait_for("No terminal tabs")
                    shot(t, "empty")
                    doc = s.hc("doc.get", name="herdr-app")
                    good = doc["value"]
                    s.hc("doc.set", name="herdr-app", version=doc["version"], value={"spaces": 1})
                    t.wait_for("expected spaces array")
                    shot(t, "tree-warning")
                    s.hc(
                        "doc.set",
                        name="herdr-app",
                        version=s.hc("doc.get", name="herdr-app")["version"],
                        value=good,
                    )
                    until(lambda: "expected spaces array" not in t.screen(), "tree recovery")
                    t.key("esc", "q")
                    time.sleep(0.15)
                    assert "No terminal tabs" in t.screen()
                    assert "q to quit" not in t.screen()
                    prefix(t, "d")
                    until(
                        lambda: (
                            t.server.poll() is not None or not Path(t.env["HOME"], "control").exists()
                        ),
                        "empty quit",
                        3,
                    )
                else:
                    prefix(t, "d")


def exits():
    for sig in [None, signal.SIGQUIT, signal.SIGTERM, signal.SIGHUP, signal.SIGINT]:
        cmd = f"""before=$(stty -g); echo $$ > "$HOME/parent"; {shlex.quote(str(BINARY))} --demo;
        test "$(stty -g)" = "$before" && echo RESTORED; read -r line; echo "LINE=$line"; sleep 10"""
        with Terminal(["sh", "-c", cmd]) as t:
            t.wait_for("@demo")
            if sig:
                parent = int((Path(t.env["HOME"]) / "parent").read_text())
                pid = int(Path(f"/proc/{parent}/task/{parent}/children").read_text().split()[0])
                assert Path(f"/proc/{pid}/exe").resolve() == BINARY
                os.kill(pid, sig)
            else:
                prefix(t, "d")
            t.wait_for("RESTORED")
            t.type("sentinel")
            t.key("enter")
            t.wait_for("LINE=sentinel")
            assert ":3u" not in t.screen()
            shot(t, "exit-" + (sig.name if sig else "detach"))


def tmux():
    base = ["tmux", "-L", f"corral-core-{os.getpid()}", "-f", "/dev/null"]
    with Terminal([*base, "new-session", str(BINARY), "--demo"], cols=110, rows=32) as t:
        try:
            t.wait_for("@demo")
            t._run(*base, "set-option", "-g", "prefix", "C-a")
            text(t, True)
        finally:
            subprocess.run([*base, "kill-server"], env=t.env, capture_output=True, check=False)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")) / "debug/corral",
    )
    parser.add_argument("--fixture")
    parser.add_argument("--out", type=Path, default=HERE.parent / "artifacts/corral-fidelity")
    parser.add_argument("--only", choices=["demo", "tmux", "servers", "exits"])
    args = parser.parse_args()
    if args.fixture:
        fixture(args.fixture)
    else:
        OUT = args.out.resolve()
        OUT.mkdir(parents=True, exist_ok=True)
        BINARY = args.binary.resolve()
        os.chdir(ROOT)
        for check in (demo, tmux, servers, exits):
            if not args.only or args.only == check.__name__:
                check()
