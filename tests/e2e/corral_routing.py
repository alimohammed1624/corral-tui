"""Exercise routing across private servers and gated connections, including simultaneous work."""

import argparse
import json
import mmap
import os
import resource
import select
import signal
import socket
import socketserver
import threading
import time
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path

import corral_servers as fixtures
from corral_servers import (
    backend,
    hc_doc,
    latency,
    paste,
    paused,
    prefix,
    private,
    seed,
    server_screen,
    switch,
    until,
)
from harness import Terminal

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]


def raw(t, data):
    t._remote("send-text", "--bracketed-paste=disable", "--", data)


@contextmanager
def proxy(s, tag, target=None, hold_replies=None):
    """No wire decoding. Pause only this client's outbound traffic or cut it entirely."""
    path = s.root / "gate.sock"
    gate = threading.Event()
    gate.set()
    sockets = set()
    lock = threading.Lock()

    class Relay(socketserver.ThreadingUnixStreamServer):
        daemon_threads = True

    class Handler(socketserver.BaseRequestHandler):
        def handle(self):
            client = self.request
            with lock:
                sockets.add(client)
            try:
                with socket.socket(socket.AF_UNIX) as upstream:
                    upstream.connect(str(target or (s.core if tag == "H" else s.rex)))
                    while True:
                        for src in select.select([client, upstream], [], [])[0]:
                            data = src.recv(65536)
                            if not data:
                                return
                            if src is client:
                                gate.wait()
                            elif hold_replies is not None and hold_replies():
                                # Simulate an opening whose reply never made it back.
                                continue
                            (upstream if src is client else client).sendall(data)
            except OSError:
                pass
            finally:
                with lock:
                    sockets.remove(client)

    def cut():
        with lock:
            for sock in sockets:
                try:
                    sock.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

    with Relay(str(path), Handler) as relay:
        thread = threading.Thread(target=relay.serve_forever, args=(0.05,))
        thread.start()
        try:
            yield ("--backend", backend(tag), "--socket", f"{backend(tag)}={path}"), gate, cut
        finally:
            gate.set()
            relay.shutdown()
            thread.join()
            cut()
            path.unlink(missing_ok=True)


def launch(s, *args):
    return Terminal(
        [
            *s.env,
            "CORRAL_NO_UPDATE_CHECK=1",
            f"HC_SOCKET={s.core}",
            f"REX_SERVER={s.uri}",
            BINARY,
            "--log",
            *args,
        ],
        cols=126,
        rows=32,
        timeout=12,
    )


def terminals(s, tag):
    if tag == "H":

        def leaf(node):
            while "children" in node:
                node = node["children"][0]
            return node["content"]["terminal"]

        return [leaf(tab["root"]) for tab in hc_doc(s)["spaces"][0]["tabs"]]
    return [
        w["layers"][0]["blocks"][0]["block_id"]
        for w in s.api("session.view", session_id=s.sid)["windows"]
    ]


def update(s, change):
    record = s.hc("doc.get", name="herdr-app")
    change(record["value"])
    s.hc("doc.set", name="herdr-app", **record)


def race(s, tag):
    with proxy(s, tag) as (opts, gate, _), launch(s, *opts) as t:
        t.wait_for("HISTORYEND")
        gate.clear()
        try:
            raw(
                t,
                "\x02c\x1b[200~echo FIRST-%s | sed s/%s/OK/\x1b[201~\r\x02cecho SECOND-%s | sed s/%s/OK/\r",
            )
            t.wait_for("Creating pane")
            if tag == "H":
                guest = {
                    "id": "guest",
                    "name": "OTHER",
                    "root": {"id": "other", "type": "block", "content": {"terminal": "t3"}},
                }
                update(s, lambda d: d["spaces"][0]["tabs"].append(guest))
            else:
                s.api(
                    "session.new_window",
                    session_id=s.sid,
                    window_label="OTHER",
                    focus=False,
                    layout={"block": {"flavor": "com.superlogical.terminal.shell"}},
                )
        finally:
            gate.set()
        t.wait_for("SECOND-OK")
        ids = terminals(s, tag)
        assert len(ids) == 5, ids

        def content(i):
            return "\n".join(server_screen(s, tag, ids[i])["screen"])

        until(lambda: "FIRST-OK" in content(3), "first pending tab")
        assert "SECOND-OK" in content(4)
        for i in [0, 2]:
            assert "FIRST-" not in content(i) and "SECOND-" not in content(i)
        t.screenshot(OUT / f"{tag}-creation.png")
        gate.clear()
        try:
            raw(t, "\x02cecho PENDING-%s | sed s/%s/OK/\r\x021echo ORIGINAL-%s | sed s/%s/OK/\r")
        finally:
            gate.set()
        t.wait_for("HISTORYEND")
        t.wait_for("ORIGINAL-OK")
        ids = until(lambda: a if len(a := terminals(s, tag)) == 6 else None, "new tab")
        until(lambda: "PENDING-OK" in content(5), "input held despite navigation")
        assert "PENDING-" not in content(0) and "ORIGINAL-" not in content(5)
        assert "ORIGINAL-OK" in t.screen()


def failed(s, tag):
    with proxy(s, tag) as (opts, gate, _), launch(s, *opts) as t:
        t.wait_for("HISTORYEND")
        gate.clear()
        try:
            raw(t, "\x02cecho MUSTNOTRUN\r")
            t.wait_for("Creating pane")
            update(s, lambda doc: doc["spaces"].clear())
        finally:
            gate.set()
        t.wait_for("Creation failed")
        t.wait_for("input not sent")
        assert not hc_doc(s)["spaces"]
        for addr in ["t1", "t2", "t3"]:
            assert "MUSTNOTRUN" not in s.hc("terminal.read", terminal=addr)["text"]
        t.screenshot(OUT / "H-create-failed.png")


def interruption(s, tag):
    probe = s.root / "probe.py"
    result = s.root / "bytes"
    probe.write_text(r"""import os,sys,tty
tty.setraw(0)
with open(sys.argv[1],"ab",buffering=0) as out:
    os.write(1,b"\x1b[?2004hREADYRAW\r\n")
    while data:=os.read(0,4096):
        out.write(data)
""")
    with proxy(s, tag) as (opts, _, cut), launch(s, *opts) as t:
        t.wait_for("HISTORYEND")
        paste(t, f"exec python3 {probe} {result}")
        t.wait_for("READYRAW")
        count = s.log().count("Connected")
        raw(t, "\x1b[200~HEAD")
        if tag == "R":
            raw(t, "x" * 32768)
            t.wait_for("Collecting paste")
            assert result.read_bytes() == b""
        else:
            until(lambda: result.read_bytes() == b"\x1b[200~", "opening marker")
            # Observing a later write proves the opening RPC completed.
            raw(t, "x" * 32768)
            until(lambda: result.stat().st_size > 6, "acknowledged opening")
        cut()
        until(lambda count=count: s.log().count("Connected") > count, "reconnect", timeout=15)
        t.wait_for("READYRAW")
        raw(t, "TAIL\x1b[201~AFTER")
        until(lambda: result.read_bytes().endswith(b"AFTER"), "typed after reconnect")
        data = result.read_bytes()
        if tag == "R":
            assert data == b"AFTER", data[-80:]
            raw(t, "\x1b[200~")
            for _ in range(32):
                raw(t, "x" * 32768)
            raw(t, "\x1b[201~NEXT")
            t.wait_for("Paste exceeds Rex limit")
            until(lambda: result.read_bytes().endswith(b"NEXT"), "typing after oversized paste")
            assert result.read_bytes() == b"AFTERNEXT"
            return
        assert (
            data.startswith(b"\x1b[200~HEAD")
            and data.endswith(b"\x1b[201~AFTER")
            and b"TAIL" not in data
        ), data[-80:]
        t.screenshot(OUT / f"{tag}-repaired.png")


def stall(s, tag):
    other = "H" if tag == "R" else "R"
    with launch(s) as t:
        t.wait_for("Hseed")
        t.wait_for("Rseed")
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        with paused(s, tag):
            raw(t, "\x02nA\x02w")
            t.wait_for("Switch", timeout=3)
            t.key("down")
            raw(t, f"\x1b[200~{other}seed\x1b[201~\r")
            paste(t, "echo ACTIVE-%s | sed s/%s/OK/")
            t.wait_for("ACTIVE-OK", timeout=3)
            assert "ACTIVE-OK" in "\n".join(server_screen(s, other)["screen"])
            t.screenshot(OUT / f"{tag}-stalled.png")
        switch(t, tag + "seed")
        prefix(t, "n")
        t.wait_for("ALTERNATE")
        t.wait_for("ALTERNATEA")


def sink(s, t, bracketed=False):
    program = s.root / "sink.py"
    program.write_text(r"""import tty,os
tty.setraw(0)
with open(__file__+".bin","wb",buffering=0) as f:
    os.write(1,b"\033[2J\033[H\033[?1002h\033[?1006hSINK-READY")
    while chunk:=os.read(0,8192): f.write(chunk)
""")
    if bracketed:
        program.write_text(program.read_text().replace("SINK-READY", r"\033[?2004hSINK-READY"))
    paste(t, f"exec python3 {program}")
    t.wait_for("│SINK-READY")
    return Path(str(program) + ".bin")


def pressure(s, tag):
    other = "H" if tag == "R" else "R"
    with launch(s) as t:
        t.wait_for("Rseed")
        t.wait_for("Hseed")
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        result = sink(s, t)
        with paused(s, tag):
            start = time.monotonic()
            raw(
                t,
                "\x1b[<0;35;6M"
                + "".join(f"\x1b[<32;{35 + i % 25};6M" for i in range(620))
                + "\x1b[<0;46;6m\x02w",
            )
            t.wait_for("Switch", timeout=2)
            raw(t, f"{other}seed\r")
            paste(t, "echo HEALTHY-%s | sed s/%s/OK/")
            t.wait_for("HEALTHY-OK", timeout=3)
            elapsed = time.monotonic() - start
            assert elapsed < 3, elapsed
            assert "HEALTHY-OK" in "\n".join(server_screen(s, other)["screen"])
            t.screenshot(OUT / f"{tag}-pressure.png")
        until(lambda: result.read_bytes().endswith(b"m"), "release after pressure")
        data = result.read_bytes()
        assert data.startswith(b"\x1b[<0;10;4M") and data.endswith(b"\x1b[<32;29;4M\x1b[<0;21;4m"), data[
            -80:
        ]
        assert data.count(b"m") == 1
        print(tag, "620 drags, healthy echo", round(elapsed, 3), "s", flush=True)


def drag_reconnect(s, tag):
    with proxy(s, tag) as (opts, _, cut), launch(s, *opts) as t:
        t.wait_for("HISTORYEND")
        result = sink(s, t)
        count = s.log().count("Connected")
        raw(t, "\x1b[<0;35;6M\x1b[<32;41;6M")
        until(lambda: result.read_bytes().endswith(b"16;4M"), "drag in progress")
        cut()
        until(lambda: s.log().count("Connected") > count, "reconnected", timeout=15)
        t.wait_for("SINK-READY")
        until(lambda: result.read_bytes().endswith(b"16;4m"), "matching release")
        raw(t, "\x1b[<0;41;6mEND")
        until(lambda: result.read_bytes().endswith(b"END"), "typed")
        assert result.read_bytes() == b"\x1b[<0;10;4M\x1b[<32;16;4M\x1b[<0;16;4mEND", result.read_bytes()


def commands(tag, ms):
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        with launch(s, "--backend", backend(tag), "--socket", f"{backend(tag)}={sockets[tag]}") as t:
            t.wait_for("HISTORYEND", timeout=20)
            original = terminals(s, tag)
            raw(t, "\x02c\x02,build\x1b[200~-job\x1b[201~\recho A-$((1+2))\r\x02%echo B-$((2+3))\r")
            t.wait_for("B-5", timeout=25)
            t.wait_for("A-3")
            t.wait_for("build-job")
            ids = terminals(s, tag)
            assert ids[:2] == original and len(ids) == 3, ids
            assert "A-3" in server_screen(s, tag, ids[2])["screen"]
            assert "A-3" not in server_screen(s, tag, ids[0])["screen"]
            t.screenshot(OUT / f"{tag}-commands-{ms}.png")
            raw(t, "\x02c\x02&")
            t.wait_for("Close tab?", timeout=20)
            assert len(terminals(s, tag)) == 4
            t.key("y")
            if ms == 200:
                t.wait_for("Closing")
            until(lambda: terminals(s, tag) == ids, "only new tab closed", timeout=15)
            print(tag, ms, "ms command burst passed", flush=True)


def divider(s, tag):
    addr = s.hc("terminal.run", argv=["/bin/sh"])["address"]

    def stack(doc):
        children = [
            {"id": i, "type": "block", "content": {"terminal": a}} for i, a in [("l", "t3"), ("r", addr)]
        ]
        doc["spaces"][0]["tabs"][0]["root"]["children"].append(
            {"id": "stack", "type": "stack", "active": "r", "children": children}
        )

    update(s, stack)
    with launch(s, "--backend", backend(tag)) as t:
        t.wait_for("HISTORYEND")

        def edge():
            return t.screen().splitlines()[1].index("┐┌") + 1

        x = edge()
        w, h = t.cell
        t.drag(x * w, 7 * h, (x + 11) * w, 7 * h)
        until(lambda: edge() > x + 5, "independent divider next to stack")
        t.screenshot(OUT / "H-stacked.png")


def theme(s, tag):
    light = tag == "H"
    script = r'printf "\033]10;#111111\007\033]11;#ffffff\007";exec "$@"' if light else 'exec "$@"'
    base = launch(s, "--backend", backend(tag))
    with Terminal(["sh", "-c", script, "sh", *base.command], cols=106, rows=28) as t:
        t.wait_for("HISTORYEND")
        label = "light" if light else "dark"
        t.screenshot(OUT / f"{label}.png")
        prefix(t, "w")
        t.wait_for("Switch")
        t.screenshot(OUT / f"{label}-switch.png")
        t.key("esc")
        prefix(t, "comma")
        t.wait_for("Rename")
        raw(t, "\x1b[200~" + "東" * 70 + "\x1b[201~ABC")
        t.wait_for("ABC▏")
        t.key("enter")

        def name():
            if tag == "H":
                return hc_doc(s)["spaces"][0]["tabs"][0]["name"]
            return s.api("session.view", session_id=s.sid)["windows"][0]["label"]

        until(lambda: name() == "東" * 70 + "ABC", "mixed paste and key rename")


def wrapped(s, *opts):
    command = launch(s, *opts).command
    script = 'before=$(stty -g); echo $$ > "$HOME/parent"; "$@"; test "$before" = "$(stty -g)" && echo EXITDONE; sleep 10'
    return Terminal(["sh", "-c", script, "sh", *command], cols=126, rows=32, timeout=20)


def detached(t):
    t.wait_for("EXITDONE", timeout=35)
    assert "corral:" not in t.screen(), t.screen()


def check_file(file, value):
    until(lambda: file.exists() and file.stat().st_size, str(file), timeout=25)
    assert file.read_text().strip() == value, (file.name, file.read_text(), value)


def ordered(tag, ms):
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        opts = ("--backend", backend(tag), "--socket", f"{backend(tag)}={sockets[tag]}")
        with wrapped(s, *opts) as t:
            t.wait_for("corral")
            raw(t, "echo ")
            t.wait_for("HISTORYEND")
            raw(t, f"echo SUFFIX > {s.root}/start\r")
            check_file(s.root / "start", "echo SUFFIX")
            raw(t, "X=left\r\x02%X=middle; echo MIDDLE\r")
            t.wait_for("│MIDDLE")

            # Keep the mouse down while navigating. Moving it later may
            # not resize the now-hidden split.
            def divider_x():
                return t.screen().splitlines()[1].index("┐┌") + 1

            x = divider_x()
            raw(t, f"\x1b[<0;{x + 1};6M\x02n")
            t.wait_for("ALTERNATE")
            raw(t, f"\x1b[<32;{x + 16};6M\x1b[<0;{x + 16};6m\x02p")
            t.wait_for("│MIDDLE")
            assert divider_x() == x
            raw(t, "\x02z")
            t.wait_for("ZOOM")
            raw(t, "\x022")
            t.wait_for("ALTERNATE")
            assert "ZOOM" not in t.screen()
            raw(t, "\x021")
            t.wait_for("ZOOM")
            raw(t, f"\x02\x1b[Decho $X > {s.root}/arrow\r")
            check_file(s.root / "arrow", "left")
            # The shell can publish its result before Kitty paints the frame.
            t._wait(lambda _: "ZOOM" not in t.screen() and "┐┌" in t.screen(), "show both panes", 4)

            def read(name):
                return f"echo $X > {s.root}/{name}\r"

            # The whole sequence is one write, with no wait for any of the
            # intermediate server layouts to be painted.
            raw(
                t,
                "\x02\x1b[C\x02%X=right\r\x02\x1b[D"
                + read("left")
                + "\x02o"
                + read("next")
                + "\x02O"
                + read("previous")
                + '\x02"X=bottom\r\x02\x1b[A'
                + read("up")
                + "\x02\x1b[B"
                + read("down")
                + "\x02z"
                + read("zoom"),
            )
            for name, value in [
                ("left", "middle"),
                ("next", "right"),
                ("previous", "middle"),
                ("up", "middle"),
                ("down", "bottom"),
                ("zoom", "bottom"),
            ]:
                check_file(s.root / name, value)
            t.wait_for("ZOOM")
            t.screenshot(OUT / f"{tag}-navigation-{ms}.png")
            raw(
                t,
                "\x02cX=new\r\x02p\rX=second\r"
                + read("prevtab")
                + "\x02n"
                + read("nexttab")
                + "\x022"
                + read("number")
                + "\x02cX=last\r"
                + read("detach")
                + "\x02d",
            )
            detached(t)
            for name, value in [
                ("prevtab", "second"),
                ("nexttab", "new"),
                ("number", "second"),
                ("detach", "last"),
            ]:
                check_file(s.root / name, value)
        print(tag, ms, "ordered startup, splits, navigation, zoom and detach passed", flush=True)


def finish(tag, ms):
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        opts = ("--backend", backend(tag), "--socket", f"{backend(tag)}={sockets[tag]}")
        with wrapped(s, *opts) as t:
            t.wait_for("HISTORYEND")
            paste(t, "exec bash --norc -i")
            t.wait_for("bash-")
            raw(t, f"\x1b[200~echo PASTED > {s.root}/paste\x1b[201~\r\x02d")
            detached(t)
            check_file(s.root / "paste", "PASTED")
        with wrapped(s, *opts) as t:
            t.wait_for("bash-")
            raw(t, f"echo NEXT > {s.root}/next\r")
            check_file(s.root / "next", "NEXT")
            probe = s.root / "busy.py"
            probe.write_text(r"""import os,select,tty
tty.setraw(0)
with open(__file__+".bin","wb",buffering=0) as f:
    os.write(1,b"\033[2J\033[H\033[?1002h\033[?1006h\033[?2004h\033[>3u")
    while True:
        if select.select([0],[],[],.02)[0]: f.write(os.read(0,8192))
        os.write(1,b"\033[HBUSY"+b"+"*256)
""")
            paste(t, f"exec python3 {probe}")
            t.wait_for("│BUSY")
            result = s.root / "busy.py.bin"
            raw(t, "\x1b[97;;97u\x1b[<0;35;6M\x1b[<32;40;7M")
            until(lambda: b"15;5M" in result.read_bytes(), "held key and drag")
            raw(t, "\x1b[200~hello\x1b[201~\r\x02d")
            detached(t)
            until(lambda: result.read_bytes().endswith(b"3u"), "held key release")
            data = result.read_bytes()
            assert (
                data == b"a\x1b[<0;10;4M\x1b[<32;15;5M\x1b[200~hello\x1b[201~\r\x1b[<0;15;5m\x1b[97;1:3u"
            ), data
        print(tag, ms, "detach with paste, busy shell and releases passed", flush=True)


def uncertain(tag, ms):
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        if tag == "H":
            # Only kept terminals need an incarnation check before writing.
            # Suppress that reply to exercise an uncertain preflight, while
            # the Rex case drops the ACK after the opening was delivered.
            terminal = s.hc(
                "terminal.run",
                argv=["/bin/sh", "-c", "echo HISTORYEND; exec /bin/sh"],
                keep=True,
                size={"cols": 80, "rows": 24},
            )
            doc = s.hc("doc.get", name="herdr-app")
            root = doc["value"]["spaces"][0]["tabs"][0]["root"]
            root["children"][0]["content"]["terminal"] = terminal["address"]
            s.hc("doc.set", name="herdr-app", **doc)
        replies = threading.Event()

        def suppress():
            if not replies.is_set():
                return False
            if tag == "H":
                return True  # block preflight, before the write
            # Delay inbound traffic briefly so that the sink can observe the
            # RPC's effect. Lose the ACK, even with zero added link delay.
            time.sleep(0.08)
            return result.read_bytes().endswith(b"\x1b[201~")

        with proxy(s, tag, sockets[tag], suppress) as (opts, _, cut), launch(s, *opts) as t:
            t.wait_for("HISTORYEND")
            result = sink(s, t, True)
            if tag == "R":
                # Drop the ACK for a native paste that reached the PTY. A
                # reconnect must neither replay it nor issue an extra close.
                count = s.log().count("Connected")
                replies.set()
                data = b"\x1b[200~HEAD-TAIL\x1b[201~"
                raw(t, data.decode())
                until(lambda: result.read_bytes() == data, "native paste")
                cut()
                replies.clear()
                until(lambda: s.log().count("Connected") > count, "reconnect", timeout=15)
                t.wait_for("SINK-READY")
                raw(t, "AFTER")
                until(lambda: result.read_bytes() == data + b"AFTER", "no native paste replay")
                assert "Paste may be unfinished" not in t.screen()
                print(tag, ms, "native paste delivered exactly once", flush=True)
                return
            # XKB keycodes for AltGr+] and ! on each private X display.
            layout, close, resume = ("fr", "ISO_Level3_Shift+20", "61")
            t._run("setxkbmap", "-layout", layout)
            expected = b""
            for key in (close, resume):
                count = s.log().count("Connected")
                replies.set()
                raw(t, "\x1b[200~HEAD")
                time.sleep(0.45)
                assert result.read_bytes() == expected, result.read_bytes()
                cut()
                replies.clear()
                until(lambda count=count: s.log().count("Connected") > count, "reconnect", timeout=15)
                t.wait_for("SINK-READY")
                t.wait_for("Paste may be unfinished")
                raw(t, "TAIL\x1b[201~DROPME\x02?")
                t.wait_for("Close unfinished paste")
                t.screenshot(OUT / f"{layout}-interrupted-{ms}.png")
                t.key("Escape", "ctrl+b", key)
                # X11 key events and Kitty remote control use independent
                # queues. Observe the chosen action before injecting AFTER.
                if key == close:
                    expected += b"\x1b[201~"
                    until(lambda expected=expected: result.read_bytes() == expected, "paste close")
                else:
                    t.wait_for("Resuming without a closing paste marker")
                raw(t, "AFTER")
                expected += b"AFTER"
                until(lambda expected=expected: result.read_bytes() == expected, f"{layout} {key}")
        print(tag, ms, layout, "explicit interrupted paste choices passed", flush=True)


def force(s, tag):
    with proxy(s, tag) as (opts, gate, _), wrapped(s, *opts) as t:
        t.wait_for("HISTORYEND")
        gate.clear()
        try:
            raw(t, "\x02cecho BLOCKED\r\x02d")
            t.wait_for("Sending")
            raw(t, "\x02d")
            t.wait_for("EXITDONE", timeout=2)
            assert t.screen().count("corral:") == 1, t.screen()
        finally:
            gate.set()


def parallel_detach(s, tag):
    other = "H" if tag == "R" else "R"
    with proxy(s, tag) as (opts, gate, _), wrapped(s, *opts[2:]) as t:
        t.wait_for("Hseed")
        t.wait_for("Rseed")
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        raw(t, "\x02%echo SPLITDONE\r")
        t.wait_for("│SPLITDONE")
        raw(t, "\x02z")
        t.wait_for("ZOOM")
        gate.clear()
        try:
            raw(t, "\x02cecho STALLED\r")
            t.wait_for("Creating pane")
            switch(t, other + "seed")
            t.wait_for("HISTORYEND")
            assert "ZOOM" not in t.screen()
            start = time.monotonic()
            raw(t, f"\x02cecho HEALTHY > {s.root}/sent\r\x02d")
            t.wait_for("Sending")
            check_file(s.root / "sent", "HEALTHY")
            t.wait_for("EXITDONE", timeout=8)
            assert time.monotonic() - start < 8
            assert t.screen().count("corral:") == 1, t.screen()
        finally:
            gate.set()


def last_session(action, visited):
    # Start without seed's unplaced terminals so the final session really
    # is the last item on this server.
    with private() as s, wrapped(s, "--backend", "rex", "--backend", "herdr-core") as t:
        t.wait_for("No sessions")
        if visited:
            switch(t, "rex")
            raw(t, "\x02Cecho REMEMBER-$((7+7))\r")
            t.wait_for("REMEMBER-14")
        switch(t, "herdr-core")
        t.wait_for("No sessions")
        raw(t, "\x02Cecho ACTIVE-$((6+6))\r")
        t.wait_for("ACTIVE-12")
        raw(t, "\x02$api\r")
        t.wait_for("api / ")
        if action == "exit":
            raw(t, "exit\r")
        else:
            raw(t, "\x02" + action)
            t.wait_for("This also closes the session api")
            t.screenshot(OUT / f"session-close-{action}-{visited}.png")
            raw(t, "y")
        t.wait_for("REMEMBER-14" if visited else "No sessions")
        assert "EXITDONE" not in t.screen()
        raw(t, "\x02d")
        detached(t)
        print("Last session", action, "cross-server" if visited else "empty", "passed", flush=True)


def incomplete_native_paste(s, tag):
    with wrapped(s, "--backend", backend(tag)) as t:
        t.wait_for("HISTORYEND")
        result = sink(s, t, bracketed=True)
        raw(t, "\x1b[200~half")
        t.wait_for("Collecting paste")
        parent = int((Path(t.env["HOME"]) / "parent").read_text())
        pid = int(Path(f"/proc/{parent}/task/{parent}/children").read_text().split()[0])
        assert Path(f"/proc/{pid}/exe").resolve() == BINARY
        os.kill(pid, signal.SIGTERM)
        t.wait_for("EXITDONE")
        t.wait_for("incomplete paste was not sent")
        assert not result.read_bytes()


def interrupt_detach(s, tag):
    with proxy(s, tag) as (opts, gate, _), wrapped(s, *opts) as t:
        t.wait_for("HISTORYEND")
        gate.clear()
        try:
            raw(t, "\x02cecho QUEUED\r\x02d")
            t.wait_for("Sending")
            parent = int((Path(t.env["HOME"]) / "parent").read_text())
            pid = int(Path(f"/proc/{parent}/task/{parent}/children").read_text().split()[0])
            assert Path(f"/proc/{pid}/exe").resolve() == BINARY
            os.kill(pid, signal.SIGTERM)
            t.wait_for("EXITDONE", timeout=2)
            assert t.screen().count("corral:") == 1, t.screen()
        finally:
            gate.set()


def ownership(s, tag):
    def label(n, value=None):
        if tag == "H":
            if value is None:
                return hc_doc(s)["spaces"][0]["tabs"][n]["name"]
            update(s, lambda d: d["spaces"][0]["tabs"][n].update(name=value))
        else:
            window = s.api("session.view", session_id=s.sid)["windows"][n]
            if value is None:
                return window.get("label")
            s.api(
                "session.set_window_label", session_id=s.sid, window_id=window["window_id"], label=value
            )

    label(1, "deployxyz")
    with launch(s, "--backend", backend(tag)) as t:
        t.wait_for("HISTORYEND")
        raw(t, "\x02wdeployxyz")
        t.wait_for("› deployxyz")
        label(1, "away")
        t.wait_for("No matches")
        raw(t, "\r\x1b[200~echo LEAK-$((21+4))\x1b[201~\r")
        t.wait_for("› deployxyzecho")
        assert not any("LEAK" in line for line in server_screen(s, tag)["screen"])
        t.key("esc")
        raw(t, "\x02t")
        t.wait_for("Rename")
        label(0, "Externally")
        t.wait_for("changed elsewhere")
        t.key("enter")
        t.wait_for("kept the newer name")
        assert label(0) == "Externally"
        if tag == "H":
            label(0, "X" * 215)
            t.wait_for("X" * 20)
            raw(t, "\x02t\r")
            t.settle()
            assert label(0) == "X" * 215
        else:
            text = "é" * 127
            raw(t, "\x02t\x1b[200~" + text + "👩‍💻extra\x1b[201~")
            t.wait_for("128 character limit")
            t.key("enter")
            until(lambda: label(0) == text, "trim at complete cluster")
        raw(t, "\x02t\x1b[200~New\nName\x1b[201~\r")
        until(lambda: label(0) == "New Name", "newlines in names")
        raw(t, "\x02wtab 2\rHELLO")
        t.wait_for("ALTERNATE")
        t.wait_for("HELLO")
        raw(t, "\x021")
        t.wait_for("HISTORYEND")
        # A different client removes the destination between two chunks.
        raw(t, "first")
        t.wait_for("│$ first")
        raw(t, "\x02")
        t.wait_for("PREFIX")
        if tag == "H":
            update(s, lambda d: d["spaces"][0]["tabs"].pop(0))
        else:
            s.api("block.close", session_id=s.sid, block_id=s.bid)
        t.wait_for("Focus changed")
        raw(t, "vwrong\x1b[200~PASTED\x1b[201~\r")
        t.wait_for("discarded paste and typed input · Return to resume")
        t.wait_for("ALTERNATE")
        assert "wrong" not in t.screen() and "PASTED" not in t.screen()
        time.sleep(.2)
        raw(t, "\rnext")
        t.wait_for("HELLOnext")
        t.screenshot(OUT / f"{tag}-ownership.png")


def long_session(s, tag):
    name = "首" + "界" * 508 + "尾"
    with launch(s, "--backend", backend(tag)) as t:
        t.wait_for("HISTORYEND")
        raw(t, "\x02S")
        t.wait_for("Rename")
        raw(t, f"\x1b[200~{name}\x1b[201~\r")
        until(lambda: hc_doc(s)["spaces"][0]["name"] == name, "full session name saved")
        t.wait_for("首界")
        raw(t, "\x02X")
        t.wait_for("Close session?")
        t.wait_for("界尾")
        assert "y  Close" in t.screen() and "Cancel" in t.screen()
        t.screenshot(OUT / "H-long-session.png")
        t.key("y")
        until(lambda: not hc_doc(s)["spaces"], "closed long session")


def post_close(tag, ms):
    """Type through the RPC. The replacement must get every byte, in order."""
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        if tag == "H":
            protected = dict(type="block", id="hid", content=dict(terminal="t3"))
            update(s, lambda d: d["spaces"][0]["tabs"][0]["root"]["children"].append(
                dict(type="carousel", id="zz", children=[protected])))
        opts = ("--backend", backend(tag), "--socket", f"{backend(tag)}={sockets[tag]}")
        with launch(s, *opts) as t:
            t.wait_for("HISTORYEND", timeout=20)
            received = sink(s, t)
            expected = b""
            for delay in (5, 60, 120):
                def type_keys(text):
                    t._x("type", "--delay", delay, "--", text)

                raw(t, "\x02[/tt")
                t.wait_for("tt▏")
                t.key("ctrl+b")
                type_keys("arge")
                t.wait_for("targe▏t")
                t.key("enter", "esc")
                for create, close in (("%", "x"), ("c", "&"), ("C", "X")):
                    raw(t, f"\x02{create}echo TEMP-$((71+2))\r")
                    t.wait_for("│TEMP-73", timeout=20)
                    raw(t, "\x02" + close)
                    t.wait_for("Close ")
                    if create == "%":
                        type_keys("yecho rm-danger one two")
                        t.key("enter")
                        expected += b"echo rm-danger one two\r"
                    else:
                        raw(t, "yfirst\x1b[200~second\x1b[201~third\r")
                        expected += b"firstsecondthird\r"
                    t.wait_for("SINK-READY", timeout=20)
                    until(lambda: received.read_bytes().endswith(b"\r")
                          and len(received.read_bytes()) >= len(expected), "whole line after close", 15)
                    assert received.read_bytes() == expected, (tag, ms, delay, create, received.read_bytes())
                print(tag, ms, "ms RTT", delay, "ms keys, search and close passed", flush=True)
            if tag == "H":
                switch(t, "Unplaced")
                t.wait_for("Unplaced /")
                for delay in (5, 60, 120):
                    raw(t, "\x02x")
                    t.wait_for("Cannot close")
                    type_keys("yrefused")
                    t.key("enter")
                    t.wait_for("Unplaced /")
                paste(t, "echo SAFE-$((42+1))")
                t.wait_for("│SAFE-43")
                assert "refused" not in s.hc("terminal.read", terminal="t3")["text"]
            else:
                t.resize(14, 7)
                until(lambda: fixtures.server_grid(s, tag) == (12, 3), "small grid")
                t.resize(11, 4)
                t.wait_for("Too small")
                t.resize(126, 32)
                until(lambda: fixtures.server_grid(s, tag) == (100, 28), "recovered before typing")
            t.screenshot(OUT / f"{tag}-close-{ms}.png")


def remote_removal(tag, ms):
    """Keep typing through a peer's edit. Observe every byte at the fallback."""
    with private() as s, latency(s, ms) as sockets:
        seed(s)
        opts = ("--backend", backend(tag), "--socket", f"{backend(tag)}={sockets[tag]}")
        with launch(s, *opts) as t:
            t.wait_for("HISTORYEND", timeout=20)
            received = sink(s, t, bracketed=True)
            expected = b""
            for action, key in (("pane", "%"), ("tab", "c"), ("session", "C")):
                raw(t, f"\x02{key}echo FROM-$((23+4))\r")
                t.wait_for("│FROM-27", timeout=20)
                if tag == "H" and action == "pane":
                    addr = next(p["address"] for p in s.hc("terminal.list")["terminals"]
                                if p["address"] not in ("t1", "t2", "t3"))
                if tag == "R" and action != "session":
                    windows = s.api("session.view", session_id=s.sid)["windows"]
                # A stream of physical keys straddles the loss of focus.
                stop = threading.Event()

                def type_until_stopped():
                    while not stop.is_set():
                        t.type("abcdefgh")

                with ThreadPoolExecutor(1) as pool:
                    typing = pool.submit(type_until_stopped)
                    try:
                        t.wait_for("abcdefgh")
                        if tag == "H":
                            if action == "pane":
                                s.hc("terminal.kill", terminal=addr)
                            elif action == "tab":
                                update(s, lambda d: d["spaces"][0]["tabs"].pop())
                            else:
                                update(s, lambda d: d["spaces"].pop())
                        elif action == "pane":
                            blocks = windows[0]["layers"][0]["blocks"]
                            other = next(b["block_id"] for b in blocks if b["block_id"] != s.bid)
                            s.api("block.close", session_id=s.sid, block_id=other)
                        elif action == "tab":
                            s.api("session.close_window", session_id=s.sid, window_id=windows[-1]["window_id"])
                        else:
                            sessions = s.api("session.list")["sessions"]
                            other = next(row["session_id"] for row in sessions if row["session_id"] != s.sid)
                            s.api("session.destroy", session_id=other)
                        t.wait_for("discarded typed input")
                    finally:
                        stop.set()
                        typing.result()
                t.wait_for("SINK-READY")
                raw(t, "Q")
                time.sleep(.32)
                raw(t, "\x1b[200~echo WRONG\r\x1b[201~\rmore\r")
                t.wait_for("discarded paste and typed input · Return to resume")
                time.sleep(4.2 if action == "pane" and ms == 0 else .55)
                assert "Return to resume" in t.screen()
                raw(t, "still blocked")
                t.screenshot(OUT / f"{tag}-{action}-guard-{ms}.png")
                time.sleep(.2)
                raw(t, "\rOK")
                expected += b"OK"
                until(lambda: len(received.read_bytes()) >= len(expected), "fresh input after Return")
                assert received.read_bytes() == expected, (tag, ms, action, received.read_bytes())
                until(lambda: "Return to resume" not in t.screen(), "guard dismissed")
                print(tag, ms, "ms remote", action, "passed", flush=True)

            # A verified program exit is the only timed exception.
            raw(t, "\x02cecho SELF-$((9+8))\r")
            t.wait_for("│SELF-17", timeout=20)
            raw(t, "exit\r")
            t.wait_for("SINK-READY")
            time.sleep(.35)
            raw(t, "fresh")
            until(lambda: received.read_bytes() == expected + b"fresh", "resumed after exit")


def limited_files():
    # Only the local test release server is permitted. The override is
    # debug-only, so restrict this test to the debug binary.
    from corral_update import Handler, ThreadingHTTPServer

    # A copied or renamed executable need not live in a Cargo profile directory.
    with BINARY.open("rb") as file, mmap.mmap(file.fileno(), 0, access=mmap.ACCESS_READ) as binary:
        if binary.find(b"CORRAL_TEST_UPDATE_PORT") < 0:
            print("SKIP limited_files requires a debug build with the loopback update override", flush=True)
            return
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server, private() as s:
        seed(s)
        server.requests = []
        server.version = "0.1.0"
        server.delay = 1.25
        server.redirect = False
        threading.Thread(target=server.serve_forever, daemon=True).start()
        try:
            command = launch(s, "--backend", "rex").command
            i = command.index(str(BINARY))
            command[i:i] = ["CORRAL_NO_UPDATE_CHECK=0", f"CORRAL_TEST_UPDATE_PORT={server.server_port}"]
            script = 'before=$(stty -g); "$@" < /dev/tty & pid=$!; echo "$pid" > "$HOME/pid"; wait "$pid" && test "$before" = "$(stty -g)" && echo EXITDONE; sleep 6'
            with Terminal(["sh", "-c", script, "sh", *command], cols=122, rows=36) as t:
                t.wait_for("HISTORYEND")
                until(lambda: server.requests, "local version check")
                pid = int((Path(t.env["HOME"]) / "pid").read_text())
                assert Path(f"/proc/{pid}/exe").resolve() == BINARY
                resource.prlimit(pid, resource.RLIMIT_FSIZE, (1, 1))
                time.sleep(1.6)
                raw(t, "\x02R")
                t.wait_for("HISTORYEND")
                paste(t, "echo STILL-$((17+8))")
                t.wait_for("STILL-25")
                raw(t, "\x02d")
                detached(t)
                assert not (s.root / "XDG_STATE_HOME/corral/position.json").exists()
        finally:
            server.shutdown()
    print("File size limit during cache, log and position writes passed", flush=True)


def startup():
    with private() as s:
        with wrapped(s, "--backend", "rex") as t:
            t.wait_for("No sessions")
            t.wait_for("corral · rex")
            t.screenshot(OUT / "empty-sessions.png")
            raw(t, "\x02d")
            detached(t)
        seed(s)
        position = s.root / "XDG_STATE_HOME/corral/position.json"
        # Rex responds first. The configured first server still wins.
        with latency(s, 30) as sockets, wrapped(s, "--socket", f"herdr-core={sockets['H']}") as t:
            t.wait_for("HISTORYEND")
            assert "Hseed / History" in t.screen(), t.screen()
            switch(t, "Rseed tab 2")
            t.wait_for("ALTERNATE")
            raw(t, "\x02d")
            detached(t)
        assert position.stat().st_mode & 0o777 == 0o600
        saved = json.loads(position.read_text())
        assert saved["connection"] == "rex" and saved["kind"] == "rex"
        assert all(name not in position.read_text() for name in ["Hseed", "Rseed", "ALTERNATE"])
        # Distinguish the saved selection from Rex's own preference.
        s.api("session.focus_block", session_id=s.sid, block_id=s.bid)
        with wrapped(s) as t:
            t.wait_for("ALTERNATE")
            t.screenshot(OUT / "remember-rex.png")
            raw(t, "\x02d")
            detached(t)
        # A fast fallback must never replace the remembered position on
        # passive detach. Restore the late server only before interaction.
        for action in ["idle", "detach", "pressed"]:
            with proxy(s, "R") as (opts, gate, _):
                gate.clear()
                try:
                    with wrapped(s, "--backend", "herdr-core", *opts) as t:
                        t.wait_for("HISTORYEND")
                        if action == "pressed":
                            raw(t, "\x02?")
                            t.wait_for("Help")
                            raw(t, "\x1b")
                        if action != "detach":
                            gate.set()
                            t.wait_for("Rseed")
                            if action == "idle":
                                t.wait_for("ALTERNATE")
                            else:
                                t.settle()
                                assert "HISTORYEND" in t.screen()
                        raw(t, "\x02d")
                        detached(t)
                finally:
                    gate.set()
            assert json.loads(position.read_text()) == saved
        position.unlink()
        s.api("session.focus_block", session_id=s.sid, block_id=s.ralt)
        with wrapped(s, "--backend", "rex", "--backend", "herdr-core") as t:
            t.wait_for("ALTERNATE")
            raw(t, "\x02d")
            detached(t)
        # With no saved position, a slow server must never steal selection.
        position.unlink()
        with proxy(s, "R") as (opts, gate, _):
            gate.clear()
            with wrapped(s, "--backend", "herdr-core", *opts) as t:
                t.wait_for("HISTORYEND")
                gate.set()
                t.wait_for("Rseed")
                t.settle()
                assert "Hseed / History" in t.screen(), t.screen()
                raw(t, "\x02d")
                detached(t)
        print(
            "Configured order, saved position, server preference and late reconnect passed", flush=True
        )


def offline(s, tag):
    kind = backend(tag)
    with wrapped(s, "--backend", kind, "--socket", f"{kind}={s.root}/not-running") as t:
        t.wait_for("Disconnected")
        raw(t, "\x02d")
        t.wait_for("EXITDONE", timeout=2)
        assert "Sending" not in t.screen() and "corral:" not in t.screen(), t.screen()


def run(case):
    fn, tag = case
    with private() as s:
        seed(s)
        fn(s, tag)
    print(tag, fn.__name__, "passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=ROOT / "target/debug/corral")
    parser.add_argument("--out", type=Path, default=HERE / "artifacts/routing")
    args = parser.parse_args()
    BINARY = args.binary.resolve()
    OUT = args.out.resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    assert fixtures.HC and fixtures.REX and BINARY.is_file()
    with ThreadPoolExecutor(6) as pool:
        futures = [
            pool.submit(run, (fn, tag))
            for fn in [
                ownership,
                race,
                interruption,
                stall,
                theme,
                divider,
                failed,
                pressure,
                drag_reconnect,
                force,
                parallel_detach,
                interrupt_detach,
                offline,
            ]
            for tag in ("H" if fn in (divider, failed) else "HR")
        ]
        futures.extend(
            pool.submit(fn, tag, ms)
            for fn in (commands, ordered, finish, uncertain)
            for ms in (0, 50, 200)
            for tag in "HR"
        )
        futures.extend(pool.submit(post_close, tag, ms) for tag in "HR" for ms in (0, 100, 200))
        futures.extend(pool.submit(remote_removal, tag, ms) for tag in "HR" for ms in (0, 200))
        futures.extend(
            [
                pool.submit(startup),
                pool.submit(limited_files),
                pool.submit(run, (incomplete_native_paste, "R")),
                pool.submit(run, (long_session, "H")),
            ]
        )
        futures.extend(
            pool.submit(last_session, action, visited)
            for action in ("x", "&", "exit")
            for visited in (True, False)
        )
        for f in futures:
            if e := f.exception():
                print("FAIL", repr(e), flush=True)
        for f in futures:
            f.result()
