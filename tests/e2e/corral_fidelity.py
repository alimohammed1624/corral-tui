"""Fidelity checks on a private X display, PTYs, tmux and disposable servers.

Run from the repository root after cargo build. No default sockets are used.
"""

import argparse
import concurrent.futures
import fcntl
import os
import random
import re
import resource
import select
import shlex
import signal
import struct
import subprocess
import termios
import time
import tty
from pathlib import Path

from corral_servers import hc_doc, paste, prefix, private, seed, switch, until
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
        if name == "vt":
            os.write(
                1,
                b"\033c\033]8;;https://example.invalid/test\033\\linked\033]8;;\033\\ plain\033[?5h\033[?25l REVERSED",
            )
            os.read(0, 128)
            os.write(1, b"\033[?5l\033[31;7mRED\033[!pafter-soft\r\n")
            queries = ["4;1", "4;21", "4;255", "10", "11", "12"]
            for q in queries:
                os.write(1, f"\033]{q};?\033\\".encode())
                reply = b""
                while not reply.endswith(b"\033\\") and select.select([0], [], [], 1)[0]:
                    reply += os.read(0, 4096)
                os.write(1, repr(reply).encode() + b"\r\n")
            os.write(1, b"QUERIED")
            os.read(0, 128)
        elif name == "random":
            data = random.Random(70).randbytes(25000)

            def barrier(output, marker):
                # This prefix leaves a standalone Hangul jamo near the right
                # edge. Force a real intermediate frame before clearing. The
                # handshake also drains terminal replies while we own the PTY.
                os.write(1, output + b"\x18\033\\\033[1;1H" + marker)
                received = bytearray()
                while not received.endswith(b"NEXT"):
                    received.extend(os.read(0, 4096))
                    del received[:-4]

            reset = b"\033c\033[2J\033[H"
            barrier(reset + data[:12288], b"BEFORE-CLEAR")
            barrier(reset, b"FIRST-CLEAR")
            # Keep the single-write case, including arbitrary PTY splits.
            barrier(data + b"\x18\033\\" + reset, b"CLEARED")
            os.write(1, b"\r\n")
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
            recent = b""
            while True:
                data = os.read(0, 4096)
                os.write(1, data.replace(b"\033", b"ESC") + b"\r\n")
                # Keep ownership of the PTY through the release. Otherwise
                # Bash can receive half of the test keystroke under load.
                recent = (recent + data)[-128:]
                if re.search(rb"\x1b\[113;\d+:3u", recent):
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


def check_borders(t, marker, tmux):
    screen = t.screen()
    rows = screen.splitlines()
    end = next(i for i, row in enumerate(rows) if row[24:25] == "└")
    assert end == t.rows - 2 - int(tmux), screen
    for i, row in enumerate(rows[2:end], 2):
        assert len(row) == t.cols and row[24] == "│" and row[-1] == "│", (i, row)
        assert row[25:-1].rstrip() == (marker if i == 2 else ""), (i, row)
    return screen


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
    for marker in ("BEFORE-CLEAR", "FIRST-CLEAR", "CLEARED"):
        t.wait_for(marker)
        if marker != "BEFORE-CLEAR":
            name = ("tmux-" if tmux else "") + ("clear" if marker == "CLEARED" else "first-clear")
            t.screenshot(OUT / (name + ".png"))
            (OUT / (name + ".txt")).write_text(check_borders(t, marker, tmux))
            print(name, flush=True)
        t._remote("send-text", "--bracketed-paste=disable", "--", "NEXT")
    t.wait_for("@demo")
    t.key("ctrl+u")


def wait_image(t, path):
    # Text can be ready before Kitty has presented the decoded texture.
    deadline = time.monotonic() + 3
    while not contains_color(path, RED, tolerance=3):
        assert time.monotonic() < deadline, path
        time.sleep(0.08)
        t.screenshot(path)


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
    wait_image(t, path)
    prefix(t, "n")
    t.wait_for("ALTERNATE" if tag != "demo" else "@demo")
    time.sleep(0.15)
    assert not contains_color(shot(t, tag + "-away"), RED, tolerance=3)
    prefix(t, "p")
    t.wait_for("│STREAM-0" if "stream" in path.stem else "│ICAT-0")
    wait_image(t, shot(t, tag + "-cached"))
    paste(t, "seq 1 5; echo SCROLLED")
    t.wait_for("│SCROLLED")
    wait_image(t, shot(t, tag + "-scroll"))


def demo():
    with Terminal([BINARY, "--demo"], cols=110, rows=32) as t:
        t.wait_for("@demo")
        text(t)
        image(t, "demo")
        paste(t, "clear; read -rsp SECRET-READY secret; echo PASSWORD-$secret")
        t.wait_for("│SECRET-READY")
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
        t.wait_for("@demo")
        paste(t, "seq 1 1000 | less")
        t.wait_for("│1 ")
        t.wheel(480, 140, -3)
        t.wait_for("│10 ")
        shot(t, "less")
        t.key("q")
        t.wait_for("@demo")
        paste(t, "MANPAGER=less man man")
        t.wait_for("MAN(1)")
        first = t.screen()
        t.wheel(480, 140, -3)
        until(lambda: first != t.screen(), "man scroll")
        shot(t, "man")
        t.key("q")
        t.wait_for("@demo")
        for i in range(3, 10):
            prefix(t, "c")
            t.wait_for(f"{i} shell")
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
                    row = next(i for i, row in enumerate(t.screen().splitlines()) if "   (empty) Empty" in row)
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
    for sig in [
        None,
        signal.SIGQUIT,
        signal.SIGTERM,
        signal.SIGHUP,
        signal.SIGINT,
        signal.SIGUSR1,
        signal.SIGUSR2,
        signal.SIGTSTP,
    ]:
        cmd = f"""before=$(stty -g); echo "$before" > "$HOME/settings"; echo $$ > "$HOME/parent"; {shlex.quote(str(BINARY))} --demo;
        echo STATUS-$?-; test "$(stty -g)" = "$before" && echo RESTORED; read -r line; echo "LINE=$line"; sleep 10"""
        with Terminal(["sh", "-c", cmd]) as t:
            t.wait_for("@demo")
            if sig:
                parent = int((Path(t.env["HOME"]) / "parent").read_text())
                pid = int(Path(f"/proc/{parent}/task/{parent}/children").read_text().split()[0])
                assert Path(f"/proc/{pid}/exe").resolve() == BINARY
                os.kill(pid, sig)
                if sig == signal.SIGTSTP:
                    try:
                        until(
                            lambda pid=pid: (
                                Path(f"/proc/{pid}/status")
                                .read_text()
                                .split("State:")[1]
                                .strip()
                                .startswith("T")
                            ),
                            "suspended",
                        )
                        fd = os.open(f"/proc/{pid}/fd/0", os.O_RDONLY | os.O_NOCTTY)
                        try:
                            state = subprocess.check_output(["stty", "-g"], stdin=fd, text=True)
                        finally:
                            os.close(fd)
                        assert state == (Path(t.env["HOME"]) / "settings").read_text()
                        shot(t, "suspended")
                    finally:
                        os.kill(pid, signal.SIGCONT)
                    t.wait_for("@demo")
                    paste(t, "echo RESUME-$((1+2))")
                    t.wait_for("RESUME-3")
                    shot(t, "resumed")
                    prefix(t, "d")
            else:
                prefix(t, "d")
            t.wait_for("RESTORED")
            status = 128 + sig if sig and sig != signal.SIGTSTP else 0
            t.wait_for(f"STATUS-{status}-")
            t.type("sentinel")
            t.key("enter")
            t.wait_for("LINE=sentinel")
            assert ":3u" not in t.screen()
            shot(t, "exit-" + (sig.name if sig else "detach"))


def exit_bytes():
    # The shell's very next reader records *bytes*, including any report
    # queued before wait(2) returned. Never flush at a termios transition.
    reader = r"""
import os, sys, termios, tty
from pathlib import Path
tty.setraw(0, termios.TCSANOW)
os.write(1, ("RETURN-" + sys.argv[1] + "-").encode())
data = b""
while not data.endswith(b"END"):
    data += os.read(0, 4096)
Path(sys.argv[2]).write_bytes(data)
"""
    command = f"""before=$(stty -g)
for i in $(seq 0 9); do
  {shlex.quote(str(BINARY))} --demo --log < /dev/tty &
  pid=$!
  echo "$pid" > "$HOME/pid-$i"
  wait "$pid"
  echo "$?" > "$HOME/status-$i"
  test "$(stty -g)" = "$before" || exit 1
  python3 -c {shlex.quote(reader)} "$i" "$HOME/received-$i"
  stty "$before"
done
sleep 10"""

    def batch(worker):
        with Terminal(["sh", "-c", command]) as t:
            home = Path(t.env["HOME"])
            # Vary release timing before and after the mode reset. Disable
            # autorepeat so a long hold cannot generate actual shell input.
            t._run("xset", "r", "off")
            for i in range(10):
                t.wait_for("@demo")
                pid = int((home / f"pid-{i}").read_text())
                assert Path(f"/proc/{pid}/exe").resolve() == BINARY
                action = ("d", "numbers", "term", "usr", "error")[(i + worker) % 5]
                if action == "error":
                    # Trigger a real write(2) error on the reconnect log.
                    resource.prlimit(pid, resource.RLIMIT_FSIZE, (1, 1))
                if action == "numbers":
                    prefix(t, "q")
                    t.wait_for("Select pane")
                    t.key("Escape")
                    action = "d"
                if action in ("d", "error"):
                    t.key("ctrl+b")
                key = {"error": "shift+r", "term": "a", "usr": "a"}.get(action, action)
                t._x("keydown", key)
                try:
                    if action in ("term", "usr"):
                        # A press that kitty delivers after Corral has gone is
                        # ordinary shell input, so signal only once it echoed.
                        until(lambda: "$ a" in t.screen(), "held key echo")
                        os.kill(pid, signal.SIGTERM if action == "term" else signal.SIGUSR1)
                    time.sleep((0, 0.01, 0.055, 0.17, 0.33)[worker])
                finally:
                    t._x("keyup", key)
                if action == "error":
                    # A failed log must leave the TUI running. Verify fresh
                    # input reaches the PTY, then detach explicitly.
                    paste(t, "echo ALIVE-$((5+3))")
                    t.wait_for("ALIVE-8")
                    prefix(t, "d")
                t.wait_for(f"RETURN-{i}-")
                t._remote("send-text", "--bracketed-paste=disable", "--", "END")
                result = home / f"received-{i}"
                until(lambda result=result: result.exists() and result.stat().st_size, "shell bytes")
                data = result.read_bytes()
                assert data == b"END", (worker, i, action, data)
                expected = {"term": 128 + signal.SIGTERM, "usr": 128 + signal.SIGUSR1}.get(action, 0)
                assert int((home / f"status-{i}").read_text()) == expected, action

    with concurrent.futures.ThreadPoolExecutor(5) as pool:
        list(pool.map(batch, range(5)))
    print("50 exits, exact shell bytes and terminal settings", flush=True)


def tmux():
    base = ["tmux", "-L", f"corral-core-{os.getpid()}", "-f", "/dev/null"]
    with Terminal([*base, "new-session", str(BINARY), "--demo"], cols=110, rows=32) as t:
        try:
            t.wait_for("@demo")
            t._run(*base, "set-option", "-g", "prefix", "C-a")
            text(t, True)
        finally:
            subprocess.run([*base, "kill-server"], env=t.env, capture_output=True, check=False)


def terminal_modes():
    for direct in (True, False):
        command = ["python3", HERE, "--fixture", "vt"] if direct else [BINARY, "--demo"]
        tag = "direct" if direct else "corral"
        with Terminal(command, cols=110, rows=28) as t:
            if not direct:
                t.wait_for("@demo")
                invoke(t, "vt")
            t.wait_for("REVERSED")
            ansi = t.screen(True)
            link = "\033]8;;https://example.invalid/test\033\\"
            assert link in ansi and "linked\033]8;;\033\\ plain" in ansi, repr(ansi)
            shot(t, tag + "-reverse")
            # Global reverse video and local per-cell reverse look the same.
            x, y = (330, 80) if not direct else (80, 40)
            assert contains_color(
                OUT / (tag + "-reverse.png"), "#dddddd", (x, y, x + 10, y + 10), tolerance=3
            )
            t.key("space")
            t.wait_for("QUERIED")
            ansi = t.screen(True)
            assert "RED\033[27;39mafter-soft" in ansi, repr(ansi)
            replies = re.findall(r"rgb:[a-f0-9/]+", t.screen())
            assert len(replies) == 6, replies
            if direct:
                expected = replies
            else:
                assert expected == replies, (expected, replies)
            shot(t, tag + "-colors")
            t.key("space")


def delays():
    with private() as s:
        seed(s)
        cmd = s.corral()
        cmd[cmd.index("--log") - 1] = BINARY
        with Terminal(cmd, cols=106, rows=28) as t:
            t.wait_for("Rseed")
            t.wait_for("Hseed")
            switch(t, "Hseed")
            t.wait_for("Hseed / History")
            for shrink in (False, True):
                if shrink:
                    prefix(t, "shift+x")
                    t.wait_for("Close session?")
                t.resize(20, 4)
                t.wait_for("Too small")
                if not shrink:
                    prefix(t, "shift+x")
                t.key("y")
                shot(t, "hidden-" + str(shrink))
                t.resize(106, 28)
                t.wait_for("Close session?")
                t.key("esc")
                assert hc_doc(s)["spaces"][0]["id"] == "work"
            switch(t, "Rseed")
            t.wait_for("Rseed /")
            s.child.send_signal(signal.SIGSTOP)
            try:
                prefix(t, "shift+5")
                switch(t, "Hseed")
                t.wait_for("Hseed / History")
                t.type("echo selected")
                t.wait_for("$ echo selected")
            finally:
                s.child.send_signal(signal.SIGCONT)
            until(
                lambda: (
                    len(s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["blocks"])
                    == 2
                ),
                "late split",
            )
            time.sleep(0.5)
            t.type("-target")
            t.key("enter")
            t.wait_for("│selected-target")
            shot(t, "late-split")
            prefix(t, "w")
            t.wait_for("Switch")
            t.type("History")
            t.wait_for("› History")
            s.stop_rex()
            until(lambda: "Disconnected" in s.log(), "private Rex stopped")
            t.wait_for("› History")
            shot(t, "switch-disconnect")
            assert "Cancelled" not in t.screen() and "herdr-core / Hseed" in t.screen()
            t.key("enter")
            t.wait_for("Hseed / History")


def copy_mode():
    with Terminal([BINARY, "--demo"], cols=106, rows=28) as t:
        t.wait_for("@demo")
        home = Path(t.env["HOME"])
        paste(
            t,
            "clear; seq -f 'row%03g' 1 75; while [ ! -f ~/go ]; do sleep .05; done; seq 76 81; touch ~/sent",
        )
        t.wait_for("│row075")
        prefix(t, "bracketleft")
        t.wait_for("COPY")
        t.key("g", "down", "shift+v", "down", "down")
        t.wait_for("│row002")
        (home / "go").touch()
        until((home / "sent").exists, "new output")
        t.wait_for("│row002")
        shot(t, "copy-live")

        def clipboard():
            return t._run("xclip", "-selection", "clipboard", "-o", timeout=2).decode()

        t.key("y")
        t.wait_for("Copied via OSC")
        assert clipboard() == "row002\nrow003\nrow004"
        prefix(t, "bracketleft")
        t.wait_for("COPY")
        t.key("Prior")
        t.wait_for("│row050")
        last = t.screen().splitlines()[-3][25:-1].strip()
        assert last.startswith("row")
        t.resize(90, 12)
        t.wait_for("│" + last)
        shot(t, "copy-small")
        t.key("y")
        t.wait_for("Copied via OSC")
        assert clipboard() == last
        t.resize(106, 28)
        t.settle()
        paste(t, """python3 -c 'print("A"*80+"B"*80+"C"*80);print("stop")'""")
        t.wait_for("BBBBBBBBBBBB")
        prefix(t, "bracketleft")
        t.wait_for("COPY")
        t.key("up", "up", "up", "shift+v")
        t.resize(155, 28)
        t.settle()
        t.wheel(570, 200, -1)
        t.key("y")
        t.wait_for("Copied via OSC")
        last = "A" * 80 + "B" * 80 + "C" * 80
        assert clipboard() == last
        paste(t, "echo WAITING; while [ ! -e ~/evict ]; do sleep .05; done; seq 1 5200; touch ~/evicted")
        t.wait_for("│WAITING")
        prefix(t, "bracketleft")
        t.wait_for("COPY")
        t.key("g", "shift+v", "down")
        t.wait_for("│row001")
        (home / "evict").touch()
        until((home / "evicted").exists, "live history eviction")
        t.wait_for("paused")
        t.wait_for("│row001")
        t.key("y")
        t.wait_for("│5200")
        shot(t, "copy-evicted")
        assert clipboard() == "row001\nrow002"


def mouse_copy():
    with Terminal([BINARY, "--demo"], cols=106, rows=28) as t:
        t.wait_for("@demo")
        paste(t, r"clear; printf 'token: abc123 rest\nword 二é界 end\n'")
        t.wait_for("│token: abc123 rest")
        w, h = t.cell

        def point(x, y):
            return ((25 + x) * w + w // 2, (2 + y) * h + h // 2)

        def clipboard(want):
            def check():
                return t._run("xclip", "-selection", "clipboard", "-o", timeout=2).decode() == want

            t.wait_for("Copied via OSC")
            until(check, "clipboard " + want)

        t._x(
            "mousemove",
            "--window",
            t.window,
            *point(7, 0),
            "mousedown",
            1,
            "sleep",
            ".06",
            "mousemove",
            "--window",
            t.window,
            *point(12, 0),
        )
        try:
            t.wait_for("COPY")
            shot(t, "mouse-drag")
        finally:
            t._x("mouseup", 1)
        clipboard("abc123")
        t.drag(*point(9, 1), *point(6, 1))
        clipboard("二é界")
        t._x("mousemove", *point(2, 0), "click", "--repeat", 2, "--delay", 60, 1)
        clipboard("token")
        t._x("mousemove", *point(11, 1), "click", "--repeat", 3, "--delay", 60, 1)
        clipboard("word 二é界 end")
        shot(t, "mouse-copy")
        paste(t, r"clear; printf 'A   B\n%s\n' " + ("a" * 204))
        t.wait_for("│A   B")
        t.drag(*point(1, 0), *point(3, 0))
        clipboard("   ")
        t._x("mousemove", *point(8, 2), "click", "--repeat", 2, "--delay", 60, 1)
        clipboard("a" * 204)
        wrapped = "start " + ("b" * 202) + " end"
        paste(t, f"clear; printf '%s\\n' '{wrapped}'")
        t.wait_for("│start b")
        t._x("mousemove", *point(11, 2), "click", "--repeat", 3, "--delay", 60, 1)
        clipboard(wrapped)
        home = Path(t.env["HOME"])
        paste(
            t,
            r"clear; printf 'before_token  \n'; while [ ! -e ~/rewrite ]; do sleep .05; done; "
            r"printf '\033[Hafter__token\n'; touch ~/done",
        )
        t.wait_for("│before_token")
        t._x("mousemove", *point(0, 0), "mousedown", 1, "sleep", ".06", "mousemove", *point(32, 0))
        try:
            t.wait_for("paused")
            (home / "rewrite").touch()
            until((home / "done").exists, "overwrite during drag")
            t.settle()
            t.wait_for("│before_token")
            shot(t, "mouse-paused")
        finally:
            t._x("mouseup", 1)
        clipboard("before_token  ")
        t.wait_for("│after__token")

        paste(t, r"clear; seq -f 'edge%03g' 1 90")
        t.wait_for("│edge090")
        t._x("mousemove", *point(6, 22), "mousedown", 1, "sleep", ".06", "mousemove", *point(0, 0))
        try:
            t.wait_for("│edge050")
        finally:
            t._x("mouseup", 1)
        t.wait_for("Copied via OSC")
        until(
            lambda: b"edge050\n" in t._run("xclip", "-selection", "clipboard", "-o", timeout=2),
            "held drag reaches scrollback",
        )
        rows = t._run("xclip", "-selection", "clipboard", "-o", timeout=2).decode().splitlines()
        assert rows == [f"edge{i:03}" for i in range(int(rows[0][4:]), 91)], rows
        paste(t, r"clear; printf 'token: abc123 rest\n'")
        t.wait_for("│token: abc123 rest")
        paste(t, r"printf '\033[?1002h\033[?1006hMOUSE-READY'; sleep 30")
        t.wait_for("MOUSE-READY")
        # Shift can be reserved by the host terminal. Exercise the actual
        # SGR reports a forwarding terminal delivers to the application.
        t._remote(
            "send-text", "--bracketed-paste=disable", "--", "\x1b[<4;40;3M\x1b[<36;43;3M\x1b[<4;43;3m"
        )
        clipboard("rest")


def copy_reference():
    with concurrent.futures.ThreadPoolExecutor(4) as pool:
        counts = list(pool.map(copy_window, range(4)))
    print("Random copy reference, exact selections", sum(counts), flush=True)


def copy_window(window):
    # Physical row slices of immutable logical strings. Wide glyphs move
    # to the next row as a unit and padding has no text offset.
    rng = random.Random(583 + window)
    width = 39
    lines = [["A"] * (width - 1) + ["界"] + ["B"] * (width - 2) + ["🍡"] + ["C"] * 8]
    lines += [
        [
            rng.choice(("a", "界", "e\u0301", "Z", "🍡", "9", "q", "👩‍💻"))
            for _ in range(rng.randint(20, 120))
        ]
        for _ in range(14)
    ]
    rows = []
    for n, line in enumerate(lines):
        current = []
        used = 0
        for cluster in line:
            w = 2 if cluster in ("界", "🍡", "👩‍💻") else 1
            if used + w > width:
                rows.append((n, current))
                current = []
                used = 0
            current.append(cluster)
            used += w
        rows.append((n, current))

    def expected(a, ac, b, bc):
        (a, ac), (b, bc) = sorted(((a, ac), (b, bc)))
        result = ""
        for j in range(a, b + 1):
            if j > a and rows[j - 1][0] != rows[j][0]:
                result += "\n"
            result += "".join(rows[j][1][ac if j == a else 0 : bc + 1 if j == b else None])
        return result

    with Terminal([BINARY, "--demo"], cols=106, rows=26) as t:

        def raw(data):
            t._remote("send-text", "--bracketed-paste=disable", "--", data)

        t.wait_for("@demo")
        prefix(t, "shift+5")
        t.wait_for("2  bash")
        paste(t, "clear; seq -f 'RIGHT-%03g' 1 80")
        t.wait_for("RIGHT-080")
        prefix(t, "o")
        home = Path(t.env["HOME"])
        program = home / "rows.py"
        payload = "\033c\033[3J" + "\r\n".join("".join(line) for line in lines) + "\r\nMODEL-READY"
        program.write_text(f"""import os,tty,time
from pathlib import Path
tty.setraw(0)
assert os.get_terminal_size().columns=={width}
os.write(1,{payload.encode()!r})
for j in range(60):
    go=Path.home()/str(j)
    while not go.exists(): time.sleep(.01)
    os.write(1,("".join("\\r\\nnew%d"%i for i in range(3))).encode())
    go.unlink()
""")
        paste(t, "exec python3 ~/rows.py")
        t.wait_for("MODEL-READY")
        pairs = [(0, 0), (1, 1), (2, 0), (0, 1), (1, 0)]
        pairs += [tuple(rng.sample(range(len(rows)), 2)) for _ in range(15 - len(pairs))]
        w, h = t.cell
        for i, (a, b) in enumerate(pairs):
            if i in (4, 8):
                raw("\x02c")
                t.wait_for("2 shell" if i == 4 else "3 shell")
                raw("\x021")
                t.wait_for("│new2")
            move = ("j" if a < b else "k") * abs(b - a)
            if i % 4 == 2:
                ac, bc = (0, len(rows[b][1]) - 1) if a <= b else (len(rows[a][1]) - 1, 0)
                select = "V" + move
            else:
                ac, bc = rng.randrange(len(rows[a][1])), rng.randrange(len(rows[b][1]))
                select = "l" * ac + " " + move + "\x1b[H" + "l" * bc
            raw("\x02[g" + "j" * a + select)
            t.wait_for("COPY")
            if i % 2 == 0:
                t.wheel(w * 90, h * 8, 2)
            if i % 3 == 0:
                t.wheel(w * 32, h * 8, 1)
            go = home / str(i)
            go.touch()
            until(lambda go=go: not go.exists(), "live output during copy")
            if i != 0:
                t.resize(rng.choice((82, 135, 148)), rng.choice((19, 26, 30)))
                t.settle()
            if i in (0, 1, 8):
                shot(t, f"copy-reference-{window}-{i}")
            raw("y")
            t.wait_for("Copied via OSC")
            got = t._run("xclip", "-selection", "clipboard", "-o", timeout=2).decode()
            want = expected(a, ac, b, bc)
            if select.startswith("V"):
                lo, hi = sorted((rows[a][0], rows[b][0]))
                want = "\n".join("".join(line) for line in lines[lo : hi + 1])
            assert got == want, (window, i, a, ac, b, bc, got, want)
            t.resize(106, 26)
            t.settle()
        return len(pairs)


def flood():
    with Terminal([BINARY, "--demo"], cols=148, rows=39) as t:
        t.wait_for("@demo")
        prefix(t, "shift+5")
        t.wait_for("2  bash")
        paste(t, "PS1='prompt> '; clear")
        t.wait_for("│prompt>")
        prefix(t, "o")
        paste(
            t,
            "while [ ! -e ~/done ]; do seq -f 'compiler/test:%09g static type check done' 1 4000; done; echo STRESSOVER",
        )
        t.wait_for("│compiler/test:")
        prefix(t, "o")
        start = time.monotonic()
        t.key("b")
        t.wait_for("│prompt> b", timeout=4)
        print("Busy pane echo in seconds", round(time.monotonic() - start, 3), flush=True)
        (Path(t.env["HOME"]) / "done").touch()
        t.wait_for("│STRESSOVER")
        shot(t, "flood")


CHECKS = (
    demo,
    tmux,
    servers,
    exits,
    terminal_modes,
    delays,
    copy_mode,
    mouse_copy,
    copy_reference,
    flood,
    exit_bytes,
)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(os.getenv("CARGO_TARGET_DIR", ROOT / "target")) / "debug/corral",
    )
    parser.add_argument("--fixture")
    parser.add_argument("--out", type=Path, default=HERE.parent / "artifacts/corral-fidelity")
    parser.add_argument("--only", choices=[f.__name__ for f in CHECKS])
    args = parser.parse_args()
    if args.fixture:
        fixture(args.fixture)
    else:
        OUT = args.out.resolve()
        OUT.mkdir(parents=True, exist_ok=True)
        BINARY = args.binary.resolve()
        os.chdir(ROOT)
        with concurrent.futures.ThreadPoolExecutor(5) as pool:
            jobs = [pool.submit(f) for f in CHECKS if not args.only or args.only == f.__name__]
            for job in jobs:
                job.result()
