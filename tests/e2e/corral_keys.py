"""Compare raw input in private Kitty windows directly and via corral --demo."""

import argparse
import concurrent.futures
import os
import re
import shlex
import subprocess
import time
import tty
from pathlib import Path

from harness import Terminal

HERE = Path(__file__).resolve()
# Capture release-reporting modes first. Otherwise enabling releases
# between the F10 press and release can create a stray event in the next batch.
FLAGS = (31, 15, 3, 8, 5, 1, 0, "app")
# X keycodes avoid xdotool adding extraneous modifiers for aliases like F1 or KP_5.
KEYS = {
    "us": """
        a shift+a alt+a ctrl+a ctrl+shift+d alt+shift+d ctrl+alt+shift+d ctrl+alt+d super+a
        super+shift+a super+ctrl+a 1 shift+1 ctrl+1 ctrl+2 ctrl+3 ctrl+4 ctrl+5 ctrl+6 ctrl+7 ctrl+8
        ctrl+9 ctrl+0 ctrl+semicolon ctrl+period ctrl+slash ctrl+minus alt+shift+1 ctrl+bracketleft
        ctrl+shift+space ctrl+shift+minus alt+shift+slash ctrl+shift+bracketleft alt+shift+semicolon
        ctrl+alt+slash Return shift+Return ctrl+Return alt+Return Tab shift+Tab ctrl+Tab BackSpace
        ctrl+BackSpace alt+BackSpace alt+shift+BackSpace ctrl+shift+BackSpace Escape shift+Escape
        space ctrl+space shift+space Up shift+Up ctrl+Up alt+Left ctrl+shift+Left Home End Prior
        Insert Delete 67 shift+67 69 71 ctrl+71 96 191 84 104 86 83 Shift_L Control_L Menu Caps_Lock
        a shift+a alt+a ctrl+a Up Caps_Lock 77 84 104 86 83 Up ctrl+a 77
    """,
    "ru": """
        Cyrillic_ef shift+Cyrillic_ef ctrl+Cyrillic_es ctrl+shift+Cyrillic_es alt+Cyrillic_ef
        alt+shift+Cyrillic_ef shift+3 shift+61 Cyrillic_be Caps_Lock Cyrillic_ef shift+Cyrillic_ef
        ctrl+Cyrillic_es Caps_Lock
    """,
    "de": """
        y z shift+z ctrl+z shift+7 ISO_Level3_Shift+q dead_acute,e adiaeresis ctrl+adiaeresis
        alt+adiaeresis shift+adiaeresis
    """,
}

CORPUS = (
    "हिन्दी क्षि",
    "தமிழ் கி க்ஷ",
    "తెలుగు ಕನ್ನಡ",
    "नमस्ते दुनिया",
    "ကျေးဇူးတင်ပါတယ်",
    "हिन्दुस्तान नमस्ते",
    "ગુજરાતી ક્ષિ",
    "বাংলা ক্ষি",
    "الْعَرَبِيَّة لا",
    "ภาษาไทย น้ำ",
    "한글",
    "Z͑̔áçô",
    "👩‍💻👨‍👩‍👧‍👦🇩🇪❤️👋🏿1️⃣",
    "·Ω─○±ø",
    "🇦",
    "☀️♥︎",
    "😀︎",
)
MICE = {"legacy": "", "utf8": "\033[?1005h", "sgr": "\033[?1006h"}


def capture(dest, name, setup, end=b"END-TEST"):
    os.write(1, (setup + "\033[2J\033[HREADY-" + str(name) + "-").encode())
    data = bytearray()
    while not data.endswith(end):
        data.extend(os.read(0, 65536))
    # The driver tears down the whole PTY as soon as this file exists.
    # Publish only after close, including for an intentionally empty capture.
    tmp = dest / f".{name}.tmp"
    tmp.write_bytes(data[: -len(end)])
    tmp.replace(dest / str(name))


def fixture(dest):
    tty.setraw(0)
    if dest.name == "routing":
        capture(dest, "legacy", "")
    elif dest.name == "held":
        capture(dest, "enhanced", "\033[=3u")
    elif dest.name == "actions":
        capture(dest, "keys", "\033[=3u")
        capture(dest, "paste", "\033[=0u\033[?2004h")
    elif dest.name.startswith("other"):
        os.write(1, b"\033[2J\033[H")
        if dest.name == "other-direct":
            # Match Kitty's rendering path in Corral. The layered and
            # text-only shaders round antialiasing slightly differently.
            # Keep an independent unlayered capture below, too.
            os.write(1, b"\033_Ga=T,i=1,s=1,v=1,f=32,C=1,q=2;AAAAAA==\033\\")
        cprs = []
        for line in CORPUS:
            os.write(1, (line + "|\033[6n").encode())
            answer = bytearray()
            while not answer.endswith(b"R"):
                answer.extend(os.read(0, 256))
            cprs.append(bytes(answer))
            os.write(1, b"\r\n")
        (dest / "cprs").write_bytes(b"\n".join(cprs))
        os.write(1, b"CORPUS-END")
        os.read(0, 256)
        for name, mode in MICE.items():
            capture(dest, name, "\033[?1005l\033[?1006l\033[?1002h" + mode, b"\033[21~")
    else:
        # Round-trip a physical key after the XKB map change. X11 accepts
        # setxkbmap before Kitty has dispatched the notification. Starting a
        # modifier-heavy burst at that point can shift even direct Kitty's
        # first unmodified "a". F8 is consumed here, outside the key matrix.
        capture(dest, "layout", "\033[=3u", b"\033[19~")
        capture(dest, "release", "", b"\033[19;1:3~")
        for f in FLAGS:
            setup = "\033[?1h\033=" if f == "app" else ""
            # F10 is submitted through the same X input queue as every
            # preceding press and release. A remote write can overtake them.
            end = b"\033[21~" + (b"\033[21;1:3~" if f in (3, 15, 31) else b"")
            capture(dest, f, f"\033[={0 if f == 'app' else f}u{setup}", end)
    time.sleep(10)


def launch(t, cmd):
    t.wait_for("@demo")
    # A physical Return can be released after the fixture enabled flag 2.
    # Submit the shell command as one write before starting the key matrix.
    t._remote(
        "send-text", "--bracketed-paste=disable", "--", "\033[200~" + shlex.join(cmd) + "\033[201~\r"
    )


def run(layout, inside):
    dest = OUT / (layout + ("-pane" if inside else "-direct"))
    dest.mkdir(exist_ok=True)
    # A reused evidence directory must not satisfy a new completion check.
    (dest / ("sgr" if layout == "other" else "app")).unlink(missing_ok=True)
    cmd = ["python3", str(HERE), "--fixture", str(dest)]
    with Terminal([BINARY, "--demo"] if inside else cmd, cols=100, rows=26) as t:

        def send(text):
            t._remote(
                "send-text",
                "--bracketed-paste=enable" if inside else "--bracketed-paste=disable",
                "--",
                text,
            )

        if inside:
            launch(t, cmd)
        if layout.startswith("other"):
            t.wait_for("CORPUS-END")
            t.settle()
            png = t.screenshot(dest / "text.png")
            w, h = t.cell
            region = f"{40 * w}x{len(CORPUS) * h}+{25 * w if inside else 0}+{2 * h if inside else 0}"
            (dest / "text.rgb").write_bytes(
                t._run("convert", png, "-crop", region, "+repage", "-depth", 8, "rgb:-")
            )
            (dest / "text").write_text(t.screen())
            if layout == "other-plain":
                return
            if inside:
                t.key("ctrl+b", "b")
            t.resize(250, 26)
            send("NEXT")
            w, h = t.cell

            def point(x, y):
                return (x - 1 + int(inside)) * w + w // 2, (y - 1 + 2 * int(inside)) * h + h // 2

            for name in MICE:
                t.wait_for(f"READY-{name}-")
                t.click(*point(7, 3))
                t.drag(*point(3, 5), *point(99, 2))
                t._x("keydown", "Control_L")
                t.click(*point(11, 8))
                t._x("keyup", "Control_L")
                t.wheel(*point(24, 6), 1)
                t.wheel(*point(24, 6), -1)
                t.click(*point(178, 7), 3)
                t.click(*point(223, 4))
                t.click(*point(242, 4))
                t.key("76")
            t._wait(lambda _: (dest / "sgr").exists(), "fixture finished", 4)
            return
        t.wait_for("READY-layout-")
        t._run("setxkbmap", "-layout", layout)
        if layout == "us":
            # Fixed keycode avoids transient XKB remaps for F13.
            t._run("xmodmap", "-e", "keycode 191 = F13")
        # Dispatch release only once the program has observed the press.
        # Don't let X autorepeat introduce extra F8s on a busy display.
        t._run("xset", "-r", "74")
        t._x("keydown", "74")
        try:
            t.wait_for("READY-release-")
        finally:
            t._x("keyup", "74")
        for f in FLAGS:
            try:
                t.wait_for(f"READY-{f}-")
            except TimeoutError:
                print(layout, inside, f, t.screen())
                raise
            t._x("key", "--delay", 10, *[x for k in KEYS[layout].split() for x in (*k.split(","), "75")])
            t.key("76")
        t._wait(lambda _: (dest / "app").exists(), "fixture finished", 4)


def actions():
    dest = OUT / "actions"
    dest.mkdir(exist_ok=True)
    (dest / "paste").unlink(missing_ok=True)
    with Terminal([BINARY, "--demo"], cols=100, rows=26) as t:

        def raw(s):
            t._remote("send-text", "--bracketed-paste=disable", "--", s)

        def hold(key):
            t._x("keydown", key, "sleep", ".96", "keyup", key)

        launch(t, ["python3", str(HERE), "--fixture", str(dest)])
        t.wait_for("READY-keys-")
        t._run("setxkbmap", "-layout", "ru")
        t.key("ctrl+Cyrillic_i", "shift+16")
        t.wait_for("Help")
        t.key("Escape")
        t.key("ctrl+Cyrillic_i", "Cyrillic_che")
        t.wait_for("Close pane?")
        t._run("setxkbmap", "-layout", "us")
        t.key("ctrl+y", "shift+y", "Return", "a", "b")
        time.sleep(0.1)
        assert "Close pane?" in t.screen()
        t.screenshot(dest / "confirm.png")
        hold("n")
        t.key("ctrl+b", "w")
        t.wait_for("Switch")
        hold("Return")
        t.key("ctrl+b", "c")
        t.wait_for("2 shell")
        t.key("ctrl+b", "x")
        t.wait_for("Close pane?")
        hold("y")
        t.wait_for("READY-keys-")
        raw("END-TEST")
        t.wait_for("READY-paste-")
        leaked = (dest / "keys").read_bytes()
        assert not leaked, leaked
        chunk = "ab😀क्षिф" * 2048
        raw("\033[20")
        raw("0~")
        for _ in range(64):
            raw(chunk)
        raw("\033[201")
        raw("~END-TEST")
        t._wait(lambda _: (dest / "paste").exists(), "streamed paste", 6)
        expected = ("\033[200~" + chunk * 64 + "\033[201~").encode()
        received = (dest / "paste").read_bytes()
        assert received == expected, (len(expected), len(received))
        print(f"held keys stayed in overlays, {len(received)} paste bytes preserved")


def repeat_navigation():
    with Terminal([BINARY, "--demo"], cols=106, rows=28) as t:
        t.wait_for("@demo")
        t.type("clear; seq 140\n")
        t.wait_for("│140 ")
        t.key("ctrl+b", "bracketleft")
        t.wait_for("COPY")
        t.key("g")
        t._x("keydown", "Down", "sleep", "1.45", "keyup", "Down")
        t.key("y")
        t.wait_for("Copied via OSC")
        assert int(t._run("xclip", "-selection", "clipboard", "-o", timeout=2)) > 2
        t.key("ctrl+b", "comma")
        t.wait_for("Rename")
        t.type("abcdefghijklmn")
        t._x("keydown", "BackSpace", "sleep", "1.45", "keyup", "BackSpace")
        t.wait_for("› ▏")
        t.screenshot(OUT / "repeated-edit.png")
        t.key("esc")
        t.resize(50, 9)
        t.key("ctrl+b", "shift+slash")
        t.wait_for("Help")
        t.key("end")
        t.wait_for("Esc to return")
        t.screenshot(OUT / "help-end.png")
        t.key("home")
        t.wait_for("Detach")
        t.wheel(120, 65, -3)
        t._wait(lambda _: "Detach" not in t.screen(), "help wheel", 4)


def routing():
    dest = OUT / "routing"
    dest.mkdir(exist_ok=True)
    result = dest / "legacy"
    result.unlink(missing_ok=True)
    tmux = ["tmux", "-L", "corral-core-" + str(os.getpid()), "-f", "/dev/null"]
    with Terminal([*tmux, "new-session", "-s", "routing", BINARY, "--demo"], cols=110, rows=28) as t:
        try:
            t.wait_for("@demo")
            t._run(*tmux, "set-option", "-g", "prefix", "C-a")

            def send(data):
                t._run(*tmux, "send-keys", "-l", "--", data)

            send("\x02c\x1b[200~echo IN-NEW-%s | sed s/%s/OK/\x1b[201~\r")
            t.wait_for("2 shell")
            t.wait_for("IN-NEW-OK")
            send(shlex.join(["python3", str(HERE), "--fixture", str(dest)]) + "\r")
            t.wait_for("READY-legacy-")
            send("\x02p")
            t._wait(lambda _: "READY-legacy-" not in t.screen(), "first tab", 4)
            send("\x02nls -d /tmp\r\x02lls -d /tmp\r\x02oopen\r\x02?qquit\r\x02xnnnnna")
            # One independent request for each paste, exceeding the
            # 512-request backend queue without requiring a huge payload.
            escape_keys = "".join("\x1b" + ch + "iabc" for ch in "P]_^X[O")
            send(escape_keys)
            send("\x1b[200~x\x1b[201~" * 800 + "END-TEST")
            t._wait(lambda _: result.exists(), "legacy input arrived", 5)
            assert (
                result.read_bytes()
                == b"ls -d /tmp\rls -d /tmp\ropen\rquit\ra" + escape_keys.encode() + b"x" * 800
            ), result.read_bytes()
            t.screenshot(dest / "routing.png")
            print("tmux switch + legacy prefix, dismiss and repeat routing passed")
        finally:
            subprocess.run([*tmux, "kill-server"], env=t.env, capture_output=True, check=False)


def held():
    dest = OUT / "held"
    dest.mkdir(exist_ok=True)
    result = dest / "enhanced"
    result.unlink(missing_ok=True)
    with Terminal([BINARY, "--demo"], cols=100, rows=26) as t:
        launch(t, ["python3", str(HERE), "--fixture", str(dest)])
        t.wait_for("READY-enhanced-")
        # Keep the initial repeat interval longer than dispatch of the
        # separate Kitty remote-control command, even under CPU pressure.
        t._run("xset", "r", "rate", "1100", "20")
        t._x("keydown", "a")
        try:
            time.sleep(0.05)
            t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[98;5u\x1b[44u")
            t.wait_for("Rename")
            time.sleep(1.5)
        finally:
            t._x("keyup", "a")
        t.screenshot(dest / "held.png")
        t.key("Escape")

        def raw(s):
            t._remote("send-text", "--bracketed-paste=disable", "--", s)

        raw("\033[99;;99u\002c")
        t.wait_for("2 shell")
        t.wait_for("@demo")
        raw("\033[99;1:3u\002p")
        t.wait_for("READY-enhanced-")
        t._remote("send-text", "--bracketed-paste=disable", "--", "END-TEST")
        t._wait(lambda _: result.exists(), "held key release", 5)
        assert result.read_bytes() == b"a\x1b[97;1:3uc\x1b[99;1:3u", result.read_bytes()
        print("held keys released exactly once across Rename and tab switch")


def shortcuts():
    with Terminal([BINARY, "--demo"], cols=100, rows=26) as t:
        t.wait_for("@demo")
        t.key("Caps_Lock", "ctrl+b", "c")
        t.wait_for("2 shell")
        t.key("ctrl+b", "x")
        t.wait_for("Close pane?")
        t.screenshot(OUT / "caps-pane.png")
        t.key("n", "Caps_Lock")
        for layout, question in [("de", 20), ("es", 20), ("fr", 58)]:
            t._run("setxkbmap", "-layout", layout)
            t.key("ctrl+b", "shift+" + str(question))
            t.wait_for("Help")
            t.screenshot(OUT / f"help-{layout}.png")
            t.key("Escape")
        # The unshifted ampersand always means close tab, never tab 1.
        t.key("ctrl+b", "10")
        t.wait_for("Close tab?")
        t.key("n")
        for key, marker in [("10", "FIRST"), ("11", "SECOND")]:
            t.key("ctrl+b", "shift+" + key)
            t._remote("send-text", "--bracketed-paste=disable", "--", f"echo {marker}-$((2+3))\r")
            t.wait_for(marker + "-5")
            assert "Close tab?" not in t.screen()
        print("German, Spanish, French shortcuts and Caps Lock passed", flush=True)


def command_layout(layout, nested):
    """Exercise command resolution with physical X keycodes, including AltGr."""
    tmux = ["tmux", "-L", f"corral-core-{os.getpid()}", "-f", "/dev/null"]
    demo = ["sh", "-c", '"$@"; echo DETACHED; "$@"; echo QUITDONE; sleep 10', "sh", BINARY, "--demo"]
    command = [*tmux, "new-session", *demo] if nested else demo
    tag = layout + ("-tmux" if nested else "-kitty")
    with Terminal(command, cols=128, rows=34, env={"CORRAL_NO_UPDATE_CHECK": "1"}) as t:
        last = "start"
        try:
            t.wait_for("@demo")
            if nested:
                t._run(*tmux, "set-option", "-g", "prefix", "C-a")
            t._run("setxkbmap", "-layout", layout)
            keymap = {}
            for line in t._run("xmodmap", "-pke").decode().splitlines():
                code, syms = line.split("=", 1)
                levels = syms.split()
                for nth, prefix in [(0, ""), (1, "shift+"), (4, "108+"), (5, "108+shift+")]:
                    if nth < len(levels):
                        keymap.setdefault(levels[nth], prefix + code.split()[1])
            if layout == "ru":
                # Legacy terminals transmit Cyrillic letters without base key metadata.
                for first, row in [(24, "qwertyuiop"), (38, "asdfghjkl"), (52, "zxcvbnm")]:
                    for index, ch in enumerate(row):
                        keymap[ch] = str(first + index)
                        keymap[ch.upper()] = "shift+" + str(first + index)

            def command(name):
                nonlocal last
                last = name
                t.key("ctrl+" + keymap["b"], keymap.get(name, name))

            def dismiss():
                # Keep a standalone Escape separate from the next prefix in tmux.
                t.key("Escape")
                if nested:
                    time.sleep(0.09)

            def check(name, marker):
                command(name)
                t.wait_for(marker, timeout=3)
                if name in ("r", "w", "ampersand", "question") and layout == "fr":
                    t.screenshot(OUT / f"{tag}-{name}.png")
                dismiss()

            def focus(tab, pane):
                check("r", f"Rename tab {tab} · pane {pane}")

            for name, marker in [
                ("question", "Help"),
                ("F1", "Help"),
                ("w", "Switch"),
                ("s", "Switch"),
                ("f", "Switch"),
                ("comma", "Rename tab 1"),
                ("t", "Rename tab 1"),
                ("S", "Rename Demo / session"),
                ("T", "Close tab?"),
                ("x", "Close pane?"),
                ("X", "Close session?"),
                ("i", "COPY"),
                ("dollar", "Rename Demo / session"),
                ("ampersand", "Close tab?"),
                ("bracketleft", "COPY"),
                ("Prior", "COPY"),
            ]:
                if name in keymap:
                    check(name, marker)
                else:
                    assert layout == "ru" and name in ("dollar", "ampersand", "bracketleft"), (
                        layout,
                        name,
                    )
            command("b")
            t._wait(lambda _: "● Demo" not in t.screen(), "hide sidebar", 3)
            command("b")
            t.wait_for("● Demo")
            for i in range(2, 10):
                command("c")
                t.wait_for(f"{i} shell")
            for i in range(1, 10):
                command(str(i))
                focus(i, 1)
            command("0")
            t.wait_for("No tab 0")
            for name, tab in [("n", 1), ("n", 2), ("p", 1)]:
                command(name)
                focus(tab, 1)
            for name, pane in [
                ("percent", 2),
                ("Left", 1),
                ("Right", 2),
                ("h", 1),
                ("l", 2),
                ("quotedbl", 3),
                ("Up", 2),
                ("Down", 3),
                ("k", 2),
                ("j", 3),
                ("o", 1),
                ("O", 3),
                ("Tab", 1),
                ("shift+Tab", 3),
                ("minus", 4),
                ("v", 5),
                ("bar", 6),
            ]:
                if name == "bar" and name not in keymap:
                    continue
                command(name)
                focus(1, pane)
            if layout == "fr":
                check("w", "tab 1 · pane 5")
            command("z")
            t.wait_for("ZOOM")
            command("z")
            t._wait(lambda _: "ZOOM" not in t.screen(), "unzoom", 3)
            command("C")
            t.wait_for("local 2 / shell")
            command("R")
            t.wait_for("@demo")
            command("d")
            t.wait_for("@demo")
            # Wait for the first alternate screen to close before quitting the second client.
            t._wait(lambda _: "local 2" not in t.screen() and "@demo" in t.screen(), "second demo", 5)
            command("q")
            t.wait_for("Select pane")
            dismiss()
            t._wait(lambda _: "Select pane" not in t.screen(), "dismiss pane numbers", 3)
            command("d")
            t.wait_for("QUITDONE")
            print("Prefix commands", tag, "passed", flush=True)
        except Exception as error:
            t.screenshot(OUT / f"{tag}-failure.png")
            raise AssertionError((tag, last, t.screen())) from error
        finally:
            if nested:
                subprocess.run([*tmux, "kill-server"], env=t.env, capture_output=True, check=False)


def compare():
    diffs = []
    for layout, keys in KEYS.items():
        for f in FLAGS:

            def events(tag, layout=layout, f=f):
                raw = (OUT / (layout + "-" + tag) / str(f)).read_bytes()
                return re.split(rb"\x1b\[20(?:;\d+)?~(?:\x1b\[20;\d+:3~)?", raw)

            a, b = events("direct"), events("pane")
            if not len(a) == len(b) == len(keys.split()) + 1:
                diffs.append(f"{layout} {f} missing delim {len(a)} {len(b)}")
                continue
            if a[-1] or b[-1]:
                diffs.append(f"{layout} {f} trailing data {a[-1]!r} {b[-1]!r}")
            for k, u, v in zip(keys.split(), a, b):
                if u != v:
                    diffs.append(f"{layout} {f} {k} {u!r} != {v!r}")
    for name in ("cprs", *MICE):
        a, b = [(OUT / ("other-" + tag) / name).read_bytes() for tag in ("direct", "pane")]
        if a != b:
            diffs.append(f"{name} {a!r} != {b!r}")
    if (OUT / "other-pane/text.rgb").read_bytes() != (OUT / "other-direct/text.rgb").read_bytes():
        diffs.append("corpus pixels differ")
    plain = (OUT / "other-plain-direct/text.rgb").read_bytes()
    layered = (OUT / "other-direct/text.rgb").read_bytes()
    if len(plain) != len(layered) or any(abs(a - b) > 1 for a, b in zip(plain, layered)):
        diffs.append("Kitty's layered and plain text differ beyond 8-bit rounding")
    for tag in ("direct", "pane", "plain-direct"):
        visible = (OUT / ("other-" + tag) / "text").read_text()
        for line in CORPUS:
            if line + "|" not in visible:
                diffs.append(f"{tag} missing {line}")
    print("\n".join(diffs))
    print(
        sum(len(s.split()) for s in KEYS.values()) * len(FLAGS), "key cases,", len(diffs), "differences"
    )
    assert not diffs


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--binary",
        type=Path,
        default=Path(os.getenv("CARGO_TARGET_DIR", HERE.parents[2] / "target")) / "debug/corral",
    )
    parser.add_argument("--fixture", type=Path)
    parser.add_argument("--out", type=Path, default=HERE.parent / "artifacts/corral-keys")
    args = parser.parse_args()
    if args.fixture:
        fixture(args.fixture)
    else:
        OUT = args.out.resolve()
        OUT.mkdir(parents=True, exist_ok=True)
        BINARY = args.binary.resolve()
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            futures = [
                pool.submit(run, layout, inside)
                for layout in (*KEYS, "other")
                for inside in (False, True)
            ]
            futures.append(pool.submit(run, "other-plain", False))
            futures.extend(pool.submit(job) for job in (actions, routing, held, shortcuts))
            futures.append(pool.submit(repeat_navigation))
            futures.extend(
                pool.submit(command_layout, layout, nested)
                for layout in ("us", "gb", "de", "es", "fr", "ru")
                for nested in [False, True]
            )
            for job in futures:
                job.result()
        compare()
