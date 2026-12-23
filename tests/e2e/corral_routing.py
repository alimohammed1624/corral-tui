"""Exercise routing across private servers and gated connections, including simultaneous work."""

import argparse
import select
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
def proxy(s, tag):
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
                    upstream.connect(str(s.core if tag == "H" else s.rex))
                    while True:
                        for src in select.select([client, upstream], [], [])[0]:
                            data = src.recv(65536)
                            if not data:
                                return
                            if src is client:
                                gate.wait()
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


def launch(s, *args):
    return Terminal(
        [*s.env, f"HC_SOCKET={s.core}", f"REX_SERVER={s.uri}", BINARY, "--log", *args],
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
            t.wait_for("HISTORYEND")
        finally:
            gate.set()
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
        until(lambda: result.read_bytes() == b"\x1b[200~", "opening marker")
        cut()
        until(lambda: s.log().count("Connected") > count, "reconnect", timeout=15)
        t.wait_for("READYRAW")
        raw(t, "TAIL\x1b[201~AFTER")
        until(lambda: result.read_bytes().endswith(b"AFTER"), "typed after reconnect")
        assert result.read_bytes() == b"\x1b[200~\x1b[201~AFTER", result.read_bytes()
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


def sink(s, t):
    program = s.root / "sink.py"
    program.write_text(r"""import tty,os
tty.setraw(0)
with open(__file__+".bin","wb",buffering=0) as f:
    os.write(1,b"\033[2J\033[H\033[?1002h\033[?1006hSINK-READY")
    while chunk:=os.read(0,8192): f.write(chunk)
""")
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
            for fn in [race, interruption, stall, theme, divider, failed, pressure, drag_reconnect]
            for tag in ("H" if fn in (divider, failed) else "HR")
        ]
        futures.extend(pool.submit(commands, tag, ms) for ms in (0, 50, 200) for tag in "HR")
        for f in futures:
            if e := f.exception():
                print("FAIL", repr(e), flush=True)
        for f in futures:
            f.result()
