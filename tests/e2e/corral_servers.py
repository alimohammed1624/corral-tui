"""Real kitty and two isolated servers. Build corral first, then run this file."""
import argparse
import asyncio
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import shutil
import socket
import struct
import subprocess
import tempfile
import time

from harness import Terminal, contains_color

HERE = Path(__file__).resolve().parent
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", HERE.parents[1] / "target"))
HC = shutil.which("herdr-core")
REX = shutil.which("rex")


def until(predicate, description, timeout=8):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = predicate()
        if result:
            return result
        time.sleep(.08)
    raise TimeoutError(description)


class Servers:
    def __init__(self, root):
        self.root = root
        env = dict(PATH="/usr/bin:/bin", LANG="C.UTF-8", SHELL="/bin/sh",
                   TERM="xterm-256color", HC_SESSION="private", REX_AUTOSTART="0",
                   CORRAL_NO_UPDATE_CHECK="1")
        for key in ("HOME", "XDG_CONFIG_HOME", "XDG_RUNTIME_DIR", "XDG_DATA_HOME",
                    "XDG_STATE_HOME", "XDG_CACHE_HOME", "REX_RUNTIME_DIR"):
            path = root / key
            path.mkdir(mode=0o700)
            env[key] = str(path)
        (root / "HOME/.zshrc").write_text('PS1="rex%# "\n')
        self.core = root / "XDG_RUNTIME_DIR/herdr-core/private.sock"
        self.rex = root / "REX_RUNTIME_DIR/server.sock"
        self.uri = "unix://" + str(self.rex)
        self.env = ["env", "-i", *(f"{k}={v}" for k, v in env.items())]
        self.child = None

    def command(self, *args):
        result = subprocess.run([*self.env, *args], cwd=self.root, capture_output=True,
                                text=True, timeout=12)
        assert result.returncode == 0, (args, result.stderr, result.stdout)
        return result.stdout

    def start_rex(self):
        self.child = subprocess.Popen(
            [*self.env, REX, "server", "run", "--listen", self.uri,
             "--state-dir", self.root / "XDG_STATE_HOME", "--restore=false"],
            cwd=self.root, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        until(self.rex.exists, "private Rex server")

    def stop_rex(self):
        if self.child:
            try:
                self.command(REX, "--autostart=false", "-S", self.uri, "server", "stop")
                self.child.wait(5)
            finally:
                if self.child.poll() is None:
                    self.child.kill()
                    self.child.wait()
                self.child = None

    def api(self, method, **params):
        return json.loads(self.command(REX, "--autostart=false", "-S", self.uri,
                                       "api", "call", method, json.dumps(params)))

    def hc(self, method, **params):
        with socket.socket(socket.AF_UNIX) as s:
            s.settimeout(5)
            s.connect(str(self.core))
            request = dict(jsonrpc="2.0", id=1, method=method, params=params)
            s.sendall((json.dumps(request) + "\n").encode())
            response = json.loads(s.makefile().readline())
            assert "error" not in response, response
            return response["result"]

    def corral(self, *args, state=None):
        extra = [f"XDG_STATE_HOME={self.root / state}"] if state else []
        return [*self.env, *extra, "HC_SOCKET=" + str(self.core), "REX_SERVER=" + self.uri,
                (TARGET / "debug/corral").resolve(), "--log", *args]

    def log(self):
        return (self.root / "XDG_STATE_HOME/corral/corral.log").read_text()


@contextmanager
def private():
    with tempfile.TemporaryDirectory(dir="/tmp", prefix="corral-servers-") as tmp:
        s = Servers(Path(tmp))
        s.command(HC, "server", "start")
        try:
            s.start_rex()
            yield s
        finally:
            try:
                s.stop_rex()
            finally:
                s.command(HC, "server", "stop")


@contextmanager
def latency(s, ms, *, ssh_port=None, on_reply=None):
    """Private Unix relays (including Rex data), or a loopback TCP SSH relay.
    Add ms/2 each way, pipelining bytes so a multi-packet message pays once.
    """
    ready = Future()

    async def pump(reader, writer, inspect=None):
        pending = asyncio.Queue(maxsize=64)

        async def receive():
            while True:
                try:
                    data = await reader.read(65536)
                except OSError:
                    data = b""
                if inspect and data:
                    await asyncio.to_thread(inspect, data)
                await pending.put((time.monotonic() + ms / 2000, data))
                if not data:
                    break

        task = asyncio.create_task(receive())
        try:
            while True:
                due, data = await pending.get()
                await asyncio.sleep(max(0, due - time.monotonic()))
                if not data:
                    writer.write_eof()
                    return
                writer.write(data)
                await writer.drain()
        finally:
            task.cancel()
            await asyncio.gather(task, return_exceptions=True)

    async def serve():
        stopped = asyncio.Event()
        listeners = []
        addresses = {}

        async def relay(reader, writer, target):
            server = None
            try:
                if isinstance(target, int):
                    remote, server = await asyncio.open_connection("127.0.0.1", target)
                else:
                    remote, server = await asyncio.open_unix_connection(target)
                async with asyncio.TaskGroup() as group:
                    group.create_task(pump(reader, server))
                    group.create_task(pump(remote, writer, on_reply))
            except* OSError:
                pass  # deliberately killed or absent server
            finally:
                writer.close()
                if server:
                    server.close()

        try:
            if ssh_port is None:
                for tag, target in (("H", s.core), ("R", s.rex)):
                    path = s.root / ("delay-" + tag)
                    listeners.append(await asyncio.start_unix_server(
                        lambda r, w, addr=target: relay(r, w, addr), path))
                    addresses[tag] = path
            else:
                listener = await asyncio.start_server(
                    lambda r, w: relay(r, w, ssh_port), "127.0.0.1", 0)
                listeners.append(listener)
                addresses["ssh"] = listener.sockets[0].getsockname()[1]
            ready.set_result((asyncio.get_running_loop(), stopped, addresses))
            await stopped.wait()
        except Exception as exc:
            if not ready.done():
                ready.set_exception(exc)
            raise
        finally:
            for listener in listeners:
                listener.close()
                await listener.wait_closed()

    with ThreadPoolExecutor(max_workers=1) as thread:
        background = thread.submit(asyncio.run, serve())
        loop, stop, addresses = ready.result(timeout=5)
        try:
            yield addresses
        finally:
            loop.call_soon_threadsafe(stop.set)
            background.result(timeout=5)
            if ssh_port is None:
                for path in addresses.values():
                    path.unlink(missing_ok=True)


def hc_doc(s):
    return s.hc("doc.get", name="herdr-app")["value"]


def seed(s):
    init = "seq 1 240; echo HISTORYEND; exec /bin/sh"
    other = "printf '\\033[?1049h\\033[3;5HALTERNATE'; read x; printf '\\033[?1049l'; exec /bin/sh"
    tabs = []
    for n, command in enumerate([init, other]):
        addr = s.hc("terminal.run", argv=["/bin/sh", "-c", command],
                    size=dict(cols=80, rows=24), labels={"herdr.seen": "0"})["address"]
        tabs.append(dict(id=f"tab{n}", name=["History", "Alt"][n],
                         root=dict(type="row", id=f"tab{n}", children=[
                             dict(type="block", id=f"pane{n}", content=dict(terminal=addr))])))
    s.hc("doc.set", name="herdr-app", version=0,
         value=dict(extra=42, spaces=[dict(id="work", name="Hseed", tabs=tabs)]))
    s.hc("terminal.run", argv=["/bin/sh"], size=dict(cols=65, rows=17))
    block = lambda cmd: dict(layout=dict(block=dict(flavor="com.superlogical.terminal.shell",
                                         options=dict(shell="none", command=["/bin/sh", "-c", cmd]))))
    reply = s.api("session.create", label="Rseed", initial_windows=[block(init), block(other)])
    s.sid = reply["session_id"]
    s.bid = reply["initial_windows"][0]["block_ids"][0]
    s.ralt = reply["initial_windows"][1]["block_ids"][0]
    s.api("session.focus_block", session_id=s.sid, block_id=s.bid)
    time.sleep(.25)


def prefix(t, key):
    t.key("ctrl+b", key)


def switch(t, query):
    prefix(t, "w")
    t.wait_for("Switch")
    t.type(query)
    t.key("enter")
    time.sleep(.2)


def size(s, block=None):
    return s.api("com.superlogical.terminal.size", session_id=s.sid, block_id=block or s.bid, args={})


def core_paint(s, addr, history=0):
    """Read an observer's initial VT paint without taking size or input ownership."""
    with socket.socket(socket.AF_UNIX) as c:
        c.settimeout(3)
        c.connect(str(s.core))
        with c.makefile("rb") as r:
            c.sendall(b'{"jsonrpc":"2.0","method":"hello","id":0,"params":{"generation":1,"framed":true}}\n')
            assert json.loads(r.readline())["result"]["framed"]
            request = dict(jsonrpc="2.0", id=1, method="terminal.attach",
                           params=dict(terminal=addr, observe=True, cols=80, rows=24, history=history))
            data = json.dumps(request).encode()
            c.sendall(struct.pack("<IBI", 0, 0, len(data)) + data)
            paint = bytearray()
            while len(paint) < 256 * 1024:
                channel, kind, length = struct.unpack("<IBI", r.read(9))
                data = r.read(length)
                if not channel:
                    assert "result" in json.loads(data), data
                elif kind == 0:
                    paint.extend(data)
                    if b"\x1b[?9001l" in paint or b"\x1b[?9001h" in paint:
                        return bytes(paint)
            raise AssertionError("core paint exceeds observer window")


def server_screen(s, tag, addr=None):
    """Read a settled H or R pane (default t1 or seed's first Rex block).

    Returns screen and history as right-trimmed lines, cursor as zero-based
    (x, y) or None, plus cols and rows. Core joins soft wraps. Rex drops trailing
    blank rows, so put a marker on the last row of scrollback fixtures.
    Never ask core to scroll an alternate-screen application.
    """
    if tag == "H":
        addr = addr or "t1"
        info = s.hc("terminal.get", terminal=addr)
        cols, rows = info["cols"], info["rows"]
        vt = core_paint(s, addr)
        screen = s.hc("terminal.read", terminal=addr)["text"].split("\n")
        history = []
        if not re.search(rb"\x1b\[\?(?:47|1047|1049)h", vt):
            full = s.hc("terminal.read", terminal=addr, lines=5000)["text"].split("\n")
            history = full[:-len(screen)]
    else:
        assert tag == "R"
        addr = addr or s.bid
        info = size(s, addr)
        cols, rows = info["columns"], info["rows"]

        def formatted(fmt):
            call = dict(session_id=s.sid, block_id=addr)
            result = s.api("com.superlogical.terminal.format", **call,
                           args=dict(format=fmt, extra_cursor=True, max_bytes=65536))
            data = result["content"].encode()
            while "id" in result and len(data) < result["total"]:
                part = s.api("com.superlogical.terminal.blob_read", **call,
                             args=dict(id=result["id"], offset=len(data)))
                data += part["data"].encode()
            return data

        vt = formatted("vt")
        full = formatted("text").decode().split("\n")
        history, screen = full[:-rows], full[-rows:]
    positions = re.findall(rb"\x1b\[(\d+);(\d+)H", vt)
    cursor = (int(positions[-1][1]) - 1, int(positions[-1][0]) - 1) if positions else None
    return dict(screen=[line.rstrip() for line in screen] + [""] * (rows - len(screen)),
                history=[line.rstrip() for line in history], cursor=cursor, cols=cols, rows=rows)


def shot(t, name):
    t.settle()
    path = t.screenshot(OUT / (name + ".png"))
    path.with_suffix(".txt").write_text(t.screen())
    return path


def send_stdin(t, data):
    subprocess.run(["kitten", "@", "--to", t.address, "send-text",
                    "--bracketed-paste=disable", "--stdin"], env=t.env,
                   input=data, timeout=15, check=True)


def paste(t, command):
    # A separate X11 key event can overtake kitty remote control. Deliver the
    # bracketed paste and Return as adjacent bytes in a single PTY write.
    # send-text argv interprets backslash escapes (even a shell printf
    # format). stdin preserves them until the shell executes the command.
    send_stdin(t, b"\x1b[200~" + command.encode() + b"\x1b[201~\r")


def line(t, command):
    t.type(command)
    t.key("enter")


def rename(t, key, name):
    prefix(t, key)
    t.wait_for("Rename")
    t.type(name)
    t.key("enter")
    t.wait_for(name)


def close(t, key):
    prefix(t, key)
    t.wait_for("Close")
    t.key("y")
    time.sleep(.2)


def fresh_prompt(t, s, addr, rename_tab):
    """Drive a prompt across a real foreground/title change on a new shell."""
    prefix(t, "comma" if rename_tab else "x")
    t.wait_for("Rename" if rename_tab else "Close")
    if rename_tab:
        t.type("Ht")
    # Ensure a title change while editing even on very fast machines.
    sent = r"printf '\033]2;FRESH\007'"
    leaked = s.root / "leaked-key"
    if not rename_tab:
        sent += f"; stty -icanon -echo; head -c 1 > {leaked}"
    s.hc("terminal.send", terminal=addr, text=sent)
    until(lambda: any(b["address"] == addr and b.get("title") == "FRESH"
                      for b in s.hc("terminal.list")["terminals"]), "shell title changed")
    t.wait_for("┌ FRESH")
    assert ("Rename" if rename_tab else "Close") in t.screen()
    shot(t, "H-fresh-" + ("rename" if rename_tab else "close"))
    if rename_tab:
        t.type("ab")
        t.key("enter")
        t.wait_for("Htab")
        # The PTY transcript must contain only the command from terminal.send.
        transcript = s.hc("terminal.read", terminal=addr)["text"]
        assert transcript.strip() == "$ " + sent + "\n$", transcript
    else:
        until(leaked.exists, "input probe ready")
        t.key("y")
        until(lambda: all(b["address"] != addr for b in s.hc("terminal.list")["terminals"]),
              "confirmation closed the terminal")
        assert leaked.read_bytes() == b""


def operations(t, s, rex):
    tag = "R" if rex else "H"
    print(tag, "operations", flush=True)
    switch(t, tag + "seed")
    count = len(s.hc("terminal.list")["terminals"])

    def sessions():
        if rex:
            return s.api("session.list")["sessions"]
        return hc_doc(s)["spaces"]

    prefix(t, "shift+c")
    until(lambda: len(sessions()) == 2, "create session")
    if rex:
        time.sleep(.25)
    else:
        t.wait_for("space 2")
    rename(t, "shift+4", tag + "work")
    work = until(lambda: next((x for x in sessions() if x.get("label" if rex else "name") == tag + "work"), None), "session label")

    def tabs():
        if rex:
            return s.api("session.view", session_id=work["session_id"]).get("windows", [])
        return next(x["tabs"] for x in sessions() if x["id"] == work["id"])

    def blocks():
        if rex:
            return tabs()[-1]["layers"][0]["blocks"]

        def walk(n):
            if "content" in n:
                return [n]
            return [b for c in n["children"] for b in walk(c)]
        return walk(tabs()[-1]["root"])

    assert len(tabs()) == len(blocks()) == 1
    prefix(t, "c")
    until(lambda: len(tabs()) == 2, "create tab")
    if rex:
        time.sleep(.25)
        rename(t, "comma", "Rtab")
    else:
        t.wait_for("2 shell")
        fresh_prompt(t, s, blocks()[0]["content"]["terminal"], True)
    until(lambda: tabs()[-1]["label" if rex else "name"] == tag + "tab", "tab label")
    rename(t, "r", tag + "left")
    until(lambda: blocks()[0].get("label" if rex else "title") == tag + "left", "pane label")
    prefix(t, "shift+5")
    until(lambda: len(blocks()) == 2, "split columns")
    t.wait_for("2  ")
    time.sleep(.25)
    w, h = t.cell
    x = (24 + t.cols) // 2
    t.drag(x*w, 8*h, (x+12)*w, 8*h)

    def ratio():
        if rex:
            return tabs()[-1]["layers"][0]["layout"]["split"]["ratio"]
        weights = [b.get("size", {}).get("weight", 1) for b in blocks()]
        return weights[0] / sum(weights)
    until(lambda: ratio() > .58, "resize divider")
    t.click(32*w, 7*h)
    time.sleep(.25)
    if rex:
        assert tabs()[-1]["focused_block_id"] == blocks()[0]["block_id"]
    else:
        assert "focused" not in tabs()[-1]
    line(t, "echo LEFTMARK")
    t.wait_for("LEFTMARK")
    if rex:
        left = s.api("com.superlogical.terminal.format", session_id=work["session_id"],
                     block_id=blocks()[0]["block_id"], args={"format": "vt"})["content"]
    else:
        left = str(s.hc("terminal.read", terminal=blocks()[0]["content"]["terminal"]))
    assert "LEFTMARK" in left
    shot(t, tag + "-divider")
    prefix(t, "o")
    time.sleep(.1)
    close(t, "x")
    until(lambda: len(blocks()) == 1, "close pane")
    # Select this tab explicitly after a removal, then exercise a row split.
    switch(t, tag + "left")
    prefix(t, "minus")
    until(lambda: len(blocks()) == 2, "split rows")
    if rex:
        assert tabs()[-1]["layers"][0]["layout"]["split"]["direction"] == "vertical"
    else:
        assert tabs()[-1]["root"]["children"][0]["type"] == "column"
    time.sleep(.25)
    close(t, "shift+7")
    until(lambda: len(tabs()) == 1, "close tab")
    switch(t, tag + "work")
    if not rex:
        prefix(t, "c")
        until(lambda: len(tabs()) == 2, "extra tab")
        t.wait_for("2 shell")
        fresh_prompt(t, s, blocks()[0]["content"]["terminal"], False)
        until(lambda: len(tabs()) == 1, "last pane removes tab")
        switch(t, "Hwork")
        prefix(t, "x")
        t.wait_for("This also closes the session Hwork")
        t.key("y")
        until(lambda: len(sessions()) == 1, "last pane removes its space")
        prefix(t, "shift+c")
        until(lambda: len(sessions()) == 2, "new session after last pane")
        t.wait_for("space 2")
    close(t, "shift+x")
    if rex:
        # The independent CLI check of session.view briefly attaches to
        # Rwork. Preserve the empty session for this recent client.
        t.wait_for("Kept empty session")
        assert not tabs()
        shot(t, "R-recent-client")
        prefix(t, "shift+c")
        new = until(lambda: next((row for row in sessions() if row["session_id"] not in
                                  (work["session_id"], s.sid)), None), "unshared session")
        t.wait_for(new["label"])
        close(t, "shift+x")
        until(lambda: new not in sessions(), "close unshared session")
    else:
        until(lambda: len(sessions()) == 1, "close session")
    if not rex:
        assert hc_doc(s)["extra"] == 42
        until(lambda: len(s.hc("terminal.list")["terminals"]) == count, "no orphan terminals")


def terminal_checks(t, s, tag):
    print(tag, "terminal", flush=True)
    switch(t, tag + "seed")
    t.wait_for("HISTORYEND")
    shot(t, tag + "-attach")
    prefix(t, "bracketleft")
    t.key("g")
    t.wait_for("│1 ")
    shot(t, tag + "-scrollback")
    t.key("q")
    prefix(t, "n")
    t.wait_for("ALTERNATE")
    if tag == "R":
        view = s.api("session.view", session_id=s.sid)
        assert view["active_window_id"] == view["windows"][1]["window_id"]
    shot(t, tag + "-alternate")
    prefix(t, "p")
    t.wait_for("HISTORYEND")
    t.resize(120, 34)
    if tag == "H":
        until(lambda: any(b["address"] == "t1" and (b["cols"], b["rows"]) == (94, 30)
                          for b in s.hc("terminal.list")["terminals"]), "core resize")
    else:
        until(lambda: size(s)["columns"] == 94 and size(s)["rows"] == 30, "rex resize")
    t.resize(114, 32)
    line(t, "echo TYPED" + tag)
    t.wait_for("│TYPED" + tag)
    paste(t, "echo PASTED" + tag)
    t.wait_for("│PASTED" + tag)
    reporter = s.root / "report.py"
    reporter.write_text(r"""import time
# Give the server time to observe the foreground process before its first OSC.
time.sleep(.25)
for state in ("working", "blocked"):
    print("\033]7501;state=" + state + ":app=test\033\\", end="", flush=True)
    input()
""")
    line(t, f"python3 {reporter}")
    for state in ("working", "blocked"):
        t.wait_for("● work" if state == "working" else "! block")
        if tag == "H":
            assert s.hc("terminal.list")["terminals"][0]["status"]["state"] == state
        else:
            records = s.api("com.superlogical.terminal.program_status", session_id=s.sid,
                            block_id=s.bid, args={})["records"]
            assert any(p["state"] == state for p in records)
        shot(t, tag + "-" + state)
        t.key("enter")
        time.sleep(.2)
    text = s.root / (tag + "edit")
    text.write_text("firsttext\nsecondtext\nthirdtext\n")
    paste(t, f"TERM=xterm-256color vim -Nu NONE -n -i NONE -c 'set mouse=a' {text}")
    t.wait_for("thirdtext")
    time.sleep(.25)
    w, h = t.cell
    t.click(29*w, 3*h + h//2)
    t.key("shift+a")
    t.type("EDITED")
    t.key("esc")
    t.wait_for("secondtextEDITED")
    shot(t, tag + "-vim")
    line(t, ":wq")
    until(lambda: "secondtextEDITED" in text.read_text(), "vim saved")
    time.sleep(.4)
    paste(t, f"python3 {HERE / 'graphics.py'}; echo GRAPHICS-DONE")
    t.wait_for("Images ready", timeout=15)
    from corral_graphics import server_images, expected, NONE
    server_images(t, OUT, tag + "-graphics", expected([25]))
    prefix(t, "n")
    t.wait_for("ALTERNATE")
    server_images(t, OUT, tag + "-hidden", NONE)
    prefix(t, "p")
    t.wait_for("Images ready")
    server_images(t, OUT, tag + "-cached", expected([25]))
    t.key("q")
    t.wait_for("│GRAPHICS-DONE")
    n = s.log().count("Connected")
    prefix(t, "shift+r")
    until(lambda: s.log().count("Connected") > n, "manual reconnect")
    t.wait_for("Images ready")
    server_images(t, OUT, tag + "-reattach", expected([25])[:2] + [[]] if tag == "R" else NONE)
    line(t, "echo RECONNECTED" + tag)
    t.wait_for("│RECONNECTED" + tag)


def simultaneous(t, s):
    print("second client", flush=True)
    switch(t, "Rseed")
    line(t, "echo OWNER")
    t.wait_for("│OWNER")
    first = size(s)
    assert first["columns"] == 88 and first["owner"]
    with Terminal(s.corral("--backend", "rex", state="viewer-rex"), cols=75, rows=16) as other:
        other.wait_for("OWNER")
        assert size(s)["owner"] == first["owner"]
        assert size(s)["columns"] == 88
        shot(other, "R-viewer")
        line(other, "echo SMALL")
        t.wait_for("│SMALL")
        assert size(s)["columns"] == 49 and size(s)["owner"] != first["owner"]
        line(t, "echo LARGE")
        other.wait_for("LARGE")
        assert size(s)["columns"] == 88
        prefix(other, "d")
    switch(t, "Hseed")
    line(t, "echo COREOWNER")
    t.wait_for("│COREOWNER")
    with Terminal(s.corral("--backend", "herdr-core", state="viewer-herdr-core"), cols=75, rows=16) as other:
        other.wait_for("COREOWNER")
        line(other, "echo CORESMALL")
        t.wait_for("CORESMALL")
        shot(other, "H-viewer")
        prefix(other, "d")


def mixed_layout(t, s):
    print("desktop projection", flush=True)
    doc = s.hc("doc.get", name="herdr-app")
    nodes = []
    for n in range(4):
        command = f"echo MIXED{n}; exec /bin/sh"
        terminal = s.hc("terminal.run", argv=["/bin/sh", "-c", command])
        nodes.append(dict(id=f"b{n}", type="block", content=dict(terminal=terminal["address"])))
    stack = dict(type="stack", id="stack", active="b3", children=nodes[2:])
    module = dict(type="block", id="module", content=dict(mod="private"))
    root = dict(type="row", id="mix", children=[nodes[0], module, nodes[1], stack])
    doc["value"]["spaces"].append(dict(name="Mixed", id="mixed",
                                       tabs=[dict(id="mix", name="Many", root=root)]))
    s.hc("doc.set", name="herdr-app", **doc)
    t.wait_for("Mixed")
    switch(t, "Mixed")
    for i in range(4):
        t.wait_for("MIXED" + str(i))
    screen = t.screen()
    def column(label):
        return next(line.index(label) for line in screen.splitlines() if label in line)
    assert column("MIXED3") < column("MIXED2")
    shot(t, "mixed")
    prefix(t, "o")
    time.sleep(.15)
    assert hc_doc(s) == doc["value"]
    # A stack creates one fixed visual seam. The surrounding real row
    # dividers must remain independently draggable in the very same tab.
    edges = [m.end()-1 for m in re.finditer("┐┌", t.screen().splitlines()[1])]
    assert len(edges) == 3
    w, h = t.cell
    t.drag(edges[-1]*w, 8*h, (edges[-1]+4)*w, 8*h)
    time.sleep(.24)
    assert hc_doc(s) == doc["value"] and "Divider disappeared" not in t.screen()
    t.drag(edges[0]*w, 8*h, (edges[0]+7)*w, 8*h)
    until(lambda: hc_doc(s) != doc["value"], "real divider beside a stack")
    changed = hc_doc(s)["spaces"][-1]["tabs"][0]["root"]["children"]
    assert changed[1] == module and changed[-1]["children"] == stack["children"]
    shot(t, "mixed-divider")
    close(t, "shift+x")
    until(lambda: len(s.hc("terminal.list")["terminals"]) == 3, "mixed space closed")


def heavy(t):
    print("concurrent output", flush=True)
    switch(t, "Hseed")
    prefix(t, "shift+5")
    time.sleep(.5)
    w, h = t.cell
    t.click(30*w, 5*h)
    paste(t, "for i in $(seq 1 50); do seq 1 5000; sleep .04; done; echo FLOODDONE")
    t.wait_for("│5000 ")
    t.click(85*w, 5*h)
    line(t, "echo RESPONDING")
    t.wait_for("│RESPONDING")
    assert "│FLOODDONE" not in t.screen()
    t.wait_for("│FLOODDONE", timeout=15)
    shot(t, "concurrent")
    close(t, "x")


def detach(t):
    prefix(t, "d")

    def gone():
        try:
            return not json.loads(t._remote("ls"))
        except subprocess.CalledProcessError:
            return True
    until(gone, "corral exit")


def recovery(s):
    print("missing and restarting server", flush=True)
    s.stop_rex()
    with Terminal(s.corral(), cols=114, rows=32) as t:
        t.wait_for("○ rex")
        t.wait_for("Hseed")
        until(lambda: "Server not running" in s.log(), "offline notice")
        shot(t, "missing")
        s.start_rex()
        t.wait_for("● rex", timeout=16)
        switch(t, "rex")
        prefix(t, "shift+c")
        created = until(lambda: s.api("session.list").get("sessions"), "Rex default label")
        t.wait_for(created[0]["label"])
        s.stop_rex()
        t.wait_for("○ rex")
        switch(t, "Hseed")
        line(t, "echo SURVIVED")
        t.wait_for("│SURVIVED")
        s.start_rex()
        t.wait_for("● rex", timeout=16)
        shot(t, "reconnected")
        detach(t)


@contextmanager
def sshd(s, ms, *, sessions=False, rex=None):
    daemon = shutil.which("sshd")
    d = s.root
    for name in ("host", "client"):
        s.command("/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", d / name)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    # StrictModes rejects the world-writable /tmp ancestor. All keys live
    # in a unique mode-0700 directory. The server allows no shell sessions
    # unless a test looks up sockets, and then names only the private ones.
    names = {**dict(v.split("=", 1) for v in s.env[2:] if v.startswith(("HOME=", "XDG_", "REX_R"))),
             "REX_SERVER": rex or s.uri, "HC_SOCKET": s.core}
    limit = ("SetEnv " + " ".join(f'"{k}={v}"' for k, v in names.items()) if sessions
             else "MaxSessions 0")
    (d / "sshd_config").write_text(f"""Port {port}
ListenAddress 127.0.0.1
HostKey {d}/host
AuthorizedKeysFile {d}/client.pub
PidFile {d}/pid
AuthenticationMethods publickey
PasswordAuthentication no
KbdInteractiveAuthentication no
StrictModes no
UsePAM no
AllowStreamLocalForwarding yes
{limit}
""")
    (d / "known_hosts").write_text(f"[127.0.0.1]:{port} " + (d / "host.pub").read_text())
    (d / "ssh_config").write_text(f"""Host loop
 HostName 127.0.0.1
 Port {port}
 IdentityFile {d}/client
 IdentitiesOnly yes
 StrictHostKeyChecking yes
 UserKnownHostsFile {d}/known_hosts
 GlobalKnownHostsFile /dev/null
""")
    wrapper = d / "ssh"
    wrapper.write_text(f'#!/bin/sh\nexec /usr/bin/ssh -F {d}/ssh_config "$@"\n')
    wrapper.chmod(0o700)
    process = subprocess.Popen([*s.env, daemon, "-D", "-e", "-f", d / "sshd_config"], cwd=d)
    try:
        until(lambda: process.poll() is not None or (d / "pid").exists(), "sshd startup")
        assert process.poll() is None
        with latency(s, ms, ssh_port=port) as relay:
            for name in ["known_hosts", "ssh_config"]:
                path = d / name
                path.write_text(path.read_text().replace(str(port), str(relay["ssh"]), 1))
            yield
    finally:
        process.terminate()
        process.wait(timeout=5)


def ssh_failures(s):
    """The loopback server presents a changed key, then refuses our key."""
    d = s.root

    def check(tag, reason, name):
        with Terminal(ssh_args(tag), cols=134, rows=26) as t:
            t.wait_for(reason)
            until(lambda: reason in s.log(), "SSH cause in log")
            shot(t, name)
            detach(t)

    def ssh_args(tag):
        kind = backend(tag)
        args = s.corral("--backend", kind, "--socket", f"{kind}=/private", "--ssh", kind + "=loop")
        args[args.index("PATH=/usr/bin:/bin")] = f"PATH={d}:/usr/bin:/bin"
        return args

    # Simulate a resolver error locally without performing any DNS lookup.
    wrapper = d / "ssh"
    wrapper.write_text("""#!/bin/sh
case " $* " in *" -oBatchMode=yes "*) ;; *) exit 1;; esac
head -c 100000 /dev/zero >&2
printf '\\033ssh: Could not resolve hostname loop\\007\\n' >&2
exit 255
""")
    wrapper.chmod(0o700)
    check("H", "Could not resolve hostname", "ssh-resolution")
    assert "\x1b" not in s.log() and "\a" not in s.log()
    if not shutil.which("sshd") or os.getuid() == 0:
        print("SKIP loopback failures require sshd and an ordinary user")
        return
    with sshd(s, 0):
        hosts = d / "known_hosts"
        old = hosts.read_text()
        hosts.write_text(old.split()[0] + " " + (d / "client.pub").read_text())
        check("R", "IDENTIFICATION HAS CHANGED", "ssh-changed")
        hosts.write_text(old)
        (d / "client.pub").write_text("")
        check("H", "Permission denied", "ssh-denied")


def localhost_ssh(s):
    """Optional Linux check using a private loopback-only sshd, never ~/.ssh."""
    print("localhost SSH", flush=True)
    daemon = shutil.which("sshd")
    if not daemon or os.getuid() == 0:
        print("SKIP localhost SSH requires sshd and an ordinary user")
        return
    d = s.root
    config = d / "XDG_CONFIG_HOME/corral/config.toml"
    config.parent.mkdir(exist_ok=True)
    config.write_text(f'''backends = ["viaH=herdr-core", "viaR=rex"]
[sockets]
viaH = "{s.core}"
viaR = "{s.rex}"
[ssh]
viaH = "loop"
''')
    with sshd(s, 0):
        args = s.corral("--ssh", "viaR=loop")
        args[args.index("PATH=/usr/bin:/bin")] = f"PATH={d}:/usr/bin:/bin"
        with Terminal(args, cols=114, rows=32) as t:
            t.wait_for("Rseed")
            t.wait_for("Hseed")
            switch(t, "Rseed")
            line(t, "echo SSHREX")
            t.wait_for("│SSHREX")
            switch(t, "Hseed")
            line(t, "echo SSHCORE")
            t.wait_for("│SSHCORE")
            shot(t, "ssh")
            detach(t)
    config.unlink()


@contextmanager
def delayed_connection(s, tag, ms, ssh):
    kind = backend(tag)
    if ssh:
        with sshd(s, ms):
            remote = s.core if tag == "H" else s.rex
            args = s.corral("--backend", kind, "--socket", f"{kind}={remote}", "--ssh", kind + "=loop")
            args[args.index("PATH=/usr/bin:/bin")] = f"PATH={s.root}:/usr/bin:/bin"
            yield args
    else:
        with latency(s, ms) as paths:
            yield s.corral("--backend", kind, "--socket", f"{kind}={paths[tag]}")


def delayed(tag, ms, ssh):
    """Time kitty-ready to first paint and input dispatch to visible echo."""
    key = f"{tag}-{'ssh' if ssh else 'unix'}-{ms}"

    def check(s):
        def tabs():
            if tag == "R":
                return s.api("session.view", session_id=s.sid)["windows"]
            return hc_doc(s)["spaces"][0]["tabs"]

        def count():
            if tag == "R":
                return len(tabs()[-1]["layers"][0]["blocks"])
            return len(tabs()[-1]["root"]["children"])

        with delayed_connection(s, tag, ms, ssh) as args, Terminal(args, cols=130, rows=32, timeout=16) as t:
            def raw(val):
                t._remote("send-text", "--bracketed-paste=disable", "--", val)

            def bench(name, data, expect, limit):
                start = time.monotonic()
                if data:
                    raw(data)
                t.wait_for(expect, timeout=limit)
                elapsed = time.monotonic() - start
                print(f"{key} {name}: {elapsed:.2f}s", flush=True)
                assert elapsed < limit, (name, elapsed, limit)

            try:
                bench("startup", "", "HISTORYEND", 8 if ssh else 4)
                bench("first", "a", "$ a", 2.5)
                bench("ready", "b", "$ ab", 1.5)
                raw("\x15")
                time.sleep(.25 + 2*ms/1000)
                bench("paste", "\x1b[200~echo HELLOTHERE\x1b[201~\r", "│HELLOTHERE", 1.5)
                t.resize(120, 34)
                until(lambda: server_grid(s, tag) == (94, 30), "delayed resize")
                bench("uncached", "\x02n", "ALTERNATE", 2.5)
                # Allow explicit focus, owner changes and the visibility RPC
                # to settle before measuring the next independent action.
                time.sleep(.3 + 4*ms/1000)
                bench("cached", "\x02p", "HELLOTHERE", 1.5)
                time.sleep(.3 + 4*ms/1000)
                bench("new+type", "\x02cecho NEWTAB\r", "│NEWTAB", 5)
                assert len(tabs()) == 3
                rename(t, "comma", "slowtab")
                until(lambda: tabs()[-1]["label" if tag == "R" else "name"] == "slowtab", "delayed rename")
                bench("split+type", "\x02%echo SPLITOK\r", "│SPLITOK", 6)
                assert count() == 2
                shot(t, key + "-split")
                close(t, "x")
                until(lambda: count() == 1, "delayed close pane")
                t.wait_for("NEWTAB")
                until(lambda: t.screen().splitlines()[1].count("┌") == 1, "single pane")
                close(t, "shift+7")
                until(lambda: len(tabs()) == 2, "delayed close tab")
                switch(t, "seed")
                if "ALTERNATE" in t.screen():
                    prefix(t, "p")
                t.wait_for("HELLOTHERE")
                paste(t, f"python3 {HERE / 'graphics.py'}; echo GRAPHICS-DONE")
                t.wait_for("Images ready")
                from corral_graphics import server_images, expected
                server_images(t, OUT, key + "-graphics", expected([25]))
                raw("q")
                t.wait_for("│GRAPHICS-DONE")
                paste(t, "echo BEFORE-RETURN")
                t.wait_for("│BEFORE-RETURN")
                n = s.log().count("Connected")
                prefix(t, "shift+r")
                until(lambda: s.log().count("Connected") > n, "manual reconnect", timeout=14)
                t.wait_for("│BEFORE-RETURN")
                paste(t, "echo RETURNED")
                t.wait_for("│RETURNED")
                shot(t, key + "-returned")
                detach(t)
            except Exception:
                print(key, t.screen()[-1200:], s.log()[-900:], flush=True)
                shot(t, key + "-failure")
                raise

    check.__name__ = key
    return check


def rex_input(t, s):
    print("Rex reattach, keyboard and legacy mouse", flush=True)
    switch(t, "Rseed")
    probe = s.root / "probe.py"
    probe.write_text(r"""import os, termios, tty
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    os.write(1, b"\033[2J\033[H\033[48;5;231mWHITE\033[0m\r\n"
                b"\033[48;5;123mERASE\033[K\033[0m\r\n"
                b"\033[48;2;30;40;50mRGB\033[K\033[0m\r\n"
                b"\033[>1u\033[?1000hPROBE-READY\r\n")
    while True:
        data = os.read(0, 4096)
        open(__file__ + ".bin", "ab").write(data)
        os.write(1, data.hex().encode() + b"\r\n")
        if b"q" in data:
            break
finally:
    os.write(1, b"\033[<u\033[?1000l")
    termios.tcsetattr(0, termios.TCSANOW, old)
""")
    line(t, f"python3 {probe}")
    t.wait_for("PROBE-READY")
    prefix(t, "n")
    t.wait_for("ALTERNATE")
    assert not size(s).get("owner"), size(s)
    old_size = size(s)["columns"]
    t.resize(148, 31)
    time.sleep(.3)
    assert size(s)["columns"] == old_size
    prefix(t, "p")
    t.wait_for("PROBE-READY")
    until(lambda: size(s)["columns"] == 122 and size(s)["rows"] == 27, "Rex shown grid")
    n = s.log().count("Connected")
    prefix(t, "shift+r")
    until(lambda: s.log().count("Connected") > n, "fresh Rex attach")
    t.wait_for("PROBE-READY")
    path = shot(t, "R-erase")
    w, h = t.cell
    # The colored name ends at column 30. No white fill at the old margin.
    assert not contains_color(path, "#ffffff", (40*w, 2*h, 90*w, 3*h), tolerance=1)
    assert contains_color(path, "#87ffff", (40*w, 3*h, 90*w, 4*h), tolerance=1)
    assert contains_color(path, "#1e2832", (40*w, 4*h, 90*w, 6*h), tolerance=1)
    t.key("esc")
    t.wait_for("1b5b323775")
    t.click(130*w + w//2, 9*h + h//2)
    result = Path(str(probe) + ".bin")
    until(lambda: b"\033[M " in result.read_bytes(), "wide legacy click")
    data = result.read_bytes()
    assert b"\033[M " + bytes([32 + 106, 32 + 8]) in data, data
    until(lambda: b"\033[M#" in result.read_bytes(), "wide legacy release")
    shot(t, "R-input")
    t.type("q")
    t.wait_for("│71")
    prefix(t, "shift+7")
    t.wait_for("Close")
    split = s.api("session.new_split", session_id=s.sid, anchor_id=s.bid,
                  direction="horizontal", side="after", focus=False,
                  layout=dict(block=dict(flavor="com.superlogical.terminal.shell")))
    t.wait_for("Cancelled")
    t.key("y")
    shot(t, "R-split-conflict")
    view = s.api("session.view", session_id=s.sid)
    assert len(view["windows"][0]["layers"][0]["blocks"]) == 2
    t.key("esc")
    s.api("block.close", session_id=s.sid, block_id=split["block_ids"][0])


def drag_burst(t, end):
    """Keep the mouse down until kitty has delivered the press at the divider.

    A single xdotool warp/press/move burst on window entry can report even
    the first SGR button-down at the final position under load.
    """
    w, h = t.cell
    divider = t.screen().splitlines()[1].index("┐┌") + 1
    t._x("mousemove", "--window", t.window, divider*w, 7*h, "mousedown", "1")
    try:
        t.wait_for("Resizing split")
        args = []
        for x in range(end-20, end+1):
            args += ["mousemove", "--window", t.window, x*w, 7*h]
        t._x(*args, "mouseup", "1")
    except BaseException:
        t._x("mouseup", "1")
        raise


def rex_drag(s):
    with Terminal(s.corral("--backend", "rex"), cols=150, rows=32) as t:
        t.wait_for("HISTORYEND")
        prefix(t, "shift+5")
        t.wait_for("┐┌")
        drag_burst(t, 109)

        def split():
            return s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["layout"]["split"]

        until(lambda: abs(split()["ratio"] - 85/126) < .002, "final Rex drag position")
        t.settle()
        assert abs(t.screen().splitlines()[1].index("┐┌") + 1 - 109) <= 1
        assert abs(split()["ratio"] - 85/126) < .002
        shot(t, "R-drag")
        detach(t)


def drag_feedback(s):
    """The guide is local even across a long pause. A lost focus cancels it."""
    for tag in "HR":
        def layout():
            if tag == "H":
                return s.hc("doc.get", name="herdr-app")["version"]
            return s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["layout"]

        with Terminal(s.corral("--backend", backend(tag)), cols=150, rows=32) as t:
            t.wait_for("HISTORYEND")
            prefix(t, "shift+5")
            t.wait_for("┐┌")
            w, h = t.cell
            before = layout()
            edge = t.screen().splitlines()[1].index("┐┌") + 1
            t._x("mousemove", "--window", t.window, edge*w, 7*h, "mousedown", "1")
            try:
                t.wait_for("Resizing split")
                t._x("mousemove", "--window", t.window, (edge+16)*w, 7*h)
                shot(t, tag + "-preview")
                assert layout() == before
                t._x("windowfocus", "0")
                t.wait_for("Resize cancelled · window lost focus")
            finally:
                t._x("mouseup", "1")
                t._x("windowfocus", "--sync", t.window)
            shot(t, tag + "-cancelled")
            assert layout() == before
            detach(t)


def desktop_changes(t, s):
    print("desktop conflicts, sizes and diagnostics", flush=True)
    switch(t, "Hseed")
    t.wait_for("HISTORYEND")
    original = hc_doc(s)

    def replace(value):
        version = s.hc("doc.get", name="herdr-app")["version"]
        s.hc("doc.set", name="herdr-app", version=version, value=value)

    prefix(t, "shift+7")
    t.wait_for("Close")
    changed = hc_doc(s)
    children = changed["spaces"][0]["tabs"][0]["root"]["children"]
    children.append(dict(id="desktop", type="block", content=dict(mod="editor")))
    replace(changed)
    time.sleep(.15)
    t.key("y")
    t.wait_for("review and try again")
    assert hc_doc(s) == changed and len(s.hc("terminal.list")["terminals"]) == 3
    prefix(t, "shift+7")
    t.wait_for("1 desktop-only")
    shot(t, "H-tab-warning")
    # The count stays the same, so the backend must check the actual document.
    refusals = s.log().count("Selection changed")
    children[-1]["content"] = dict(mod="viewer")
    replace(changed)
    t.key("y")
    until(lambda: s.log().count("Selection changed") > refusals, "desktop content comparison")
    assert hc_doc(s) == changed and len(s.hc("terminal.list")["terminals"]) == 3
    shot(t, "H-refused")
    prefix(t, "shift+7")
    t.wait_for("1 desktop-only")
    children.append(dict(id="second", type="block", content=dict(terminal="t3")))
    replace(changed)
    t.wait_for("Cancelled")
    t.key("y")
    shot(t, "H-split-conflict")
    assert hc_doc(s) == changed and len(s.hc("terminal.list")["terminals"]) == 3
    t.key("esc")
    children.pop()
    replace(changed)
    time.sleep(.2)
    assert "HISTORYEND" in t.screen() and "Hseed" in t.screen()
    # One known block in this tab and one hidden, desktop-only tab.
    changed["spaces"][0]["tabs"].append(dict(id="hidden", name="extra", root=dict(
        id="viewer", type="block", content=dict(mod="editor"))))
    replace(changed)
    time.sleep(.15)
    prefix(t, "shift+x")
    t.wait_for("2 desktop-only")
    shot(t, "H-space-warning")
    t.key("esc")
    children[-1]["content"] = dict(future_view={"complex": True})
    replace(changed)
    time.sleep(.25)
    for key in ("shift+7", "shift+x"):
        prefix(t, key)
        t.wait_for("Cannot close")
        assert "Close " not in t.screen(), t.screen()
    shot(t, "H-opaque")
    assert hc_doc(s) == changed
    rename(t, "r", "PRESERVED")
    children[0]["title"] = "PRESERVED"
    until(lambda: hc_doc(s) == changed, "rename next to an opaque block")
    # A second writer swaps the binding mid-rename. No title should leak.
    prefix(t, "r")
    t.wait_for("Rename")
    t.type("BADLABEL")
    children[0]["content"] = dict(terminal="t3")
    replace(changed)
    t.wait_for("Cancelled")
    t.key("enter")
    assert hc_doc(s) == changed
    shot(t, "H-rebound")
    replace(original)
    # Rebinding the focused pane cancels a prefix in progress. Wait for
    # the original tree before testing a fresh navigation command.
    t.wait_for("HISTORYEND")
    switch(t, "Hseed")
    t.wait_for("HISTORYEND")
    replace({"future_schema": []})
    t.wait_for("expected spaces array")
    t.wait_for("HISTORYEND")
    shot(t, "H-unreadable")
    replace(original)
    until(lambda: "expected spaces array" not in t.screen(), "layout recovered")
    changed = hc_doc(s)
    children = changed["spaces"][0]["tabs"][0]["root"]["children"]
    children[0]["size"] = dict(px=400)
    children.append(dict(id="flex", type="block", size=dict(weight=2), content=dict(terminal="t3")))
    replace(changed)

    def widths():
        return {b["address"]: b["cols"] for b in s.hc("terminal.list")["terminals"]}

    w, _ = t.cell
    until(lambda: abs(widths()["t1"] + 2 - 400/w) < 2 and widths()["t3"] > 30, "pixel shares")
    shot(t, "H-pixel")
    version = s.hc("doc.get", name="herdr-app")["version"]
    drag_burst(t, 86)
    until(lambda: s.hc("doc.get", name="herdr-app")["version"] > version, "one drag edit")
    time.sleep(.2)
    edited = s.hc("doc.get", name="herdr-app")
    assert edited["version"] == version + 1, edited
    sized = edited["value"]["spaces"][0]["tabs"][0]["root"]["children"]
    assert abs(sized[0]["size"]["px"] - 62*w) < 2*w and sized[1]["size"]["weight"] == 2, sized
    until(lambda: abs(t.screen().splitlines()[1].index("┐┌") + 1 - 86) <= 1, "final core drag position")
    t.resize(60, 7)
    time.sleep(.35)
    assert min(widths().values()) >= 12, widths()
    assert all(b["rows"] >= 3 for b in s.hc("terminal.list")["terminals"])
    t.resize(148, 31)
    replace(original)
    time.sleep(.25)
    retired = hc_doc(s)
    retired["spaces"][0]["tabs"].append(dict(id="retired", name="Retired", root=dict(
        type="block", id="old", content=dict(terminal="t9999"))))
    replace(retired)
    t.wait_for("Retired")
    switch(t, "Retired")
    t.wait_for("exited")
    shot(t, "H-exited")
    close(t, "shift+7")
    until(lambda: hc_doc(s) == original, "close exited tab")


def frozen(s):
    """Pause a private relay without sending signals to any server."""
    import select
    import threading
    print("frozen core", flush=True)
    path = s.root / "relay.sock"
    pause = threading.Event()
    with socket.socket(socket.AF_UNIX) as listener:
        listener.bind(str(path))
        listener.listen()
        listener.settimeout(5)

        def relay():
            local, _ = listener.accept()
            with local, socket.socket(socket.AF_UNIX) as remote:
                remote.connect(str(s.core))
                while not pause.is_set():
                    for src in select.select([local, remote], [], [], .1)[0]:
                        data = src.recv(65536)
                        if not data:
                            return
                        (remote if src is local else local).sendall(data)
                # Stay connected without answering any RPCs.
                while local.recv(65536):
                    pass

        worker = threading.Thread(target=relay, daemon=True)
        worker.start()
        with Terminal(s.corral("--socket", f"herdr-core={path}"), cols=114, rows=32) as t:
            t.wait_for("Hseed")
            t.wait_for("Rseed")
            time.sleep(5.5)
            t.wait_for("● herdr-core")
            pause.set()
            start = time.monotonic()
            t.wait_for("○ herdr-core", timeout=13)
            print("core offline after", round(time.monotonic()-start, 2), "seconds")
            switch(t, "Rseed")
            line(t, "echo RESPONSIVE")
            t.wait_for("│RESPONSIVE")
            shot(t, "H-frozen")
            detach(t)
        worker.join(2)
        assert not worker.is_alive()


def minimized(s):
    """A minimised layer is inert until an explicit restore."""
    def window():
        return s.api("session.view", session_id=s.sid)["windows"][0]

    def layer():
        return next(l for l in window()["layers"] if l["kind"] == "floating")

    def text(bid):
        return s.api("com.superlogical.terminal.format", session_id=s.sid,
                     block_id=bid, args={"format": "text"})["content"]

    shell = dict(flavor="com.superlogical.terminal.shell", label="Floating",
                 options={"shell": "none", "command": ["/bin/sh"]})
    floating = s.api("session.new_layer", session_id=s.sid, window_id=window()["window_id"],
                     bounds=[.1, .1, .6, .6], layout={"block": shell})["block_ids"][0]
    with Terminal(s.corral("--backend", "rex"), cols=130, rows=32) as t, \
         Terminal(s.corral("--backend", "rex", state="other"), cols=130, rows=32) as other:
        t.wait_for("HISTORYEND")
        other.wait_for("HISTORYEND")
        switch(t, "Floating")
        until(lambda: window()["focused_block_id"] == floating, "floating focus")
        s.api("session.set_layer_state", session_id=s.sid, layer_id=layer()["layer_id"],
              state="minimized")
        t.wait_for("Minimized")
        other.wait_for("Minimized")
        time.sleep(.65)
        t.wait_for("Return to resume")
        t.type("BEFOREESC")
        t.wait_for("discarded typed input")
        assert all("BEFOREESC" not in text(bid) for bid in (s.bid, s.ralt, floating))
        t.key("esc")
        line(t, "echo TILED-$((6*7))")
        t.wait_for("│TILED-42")
        assert "TILED-42" in text(s.bid) and "TILED-42" not in text(floating)
        assert window()["focused_block_id"] == s.bid
        shot(t, "R-minimized")
        prefix(t, "p")
        t.wait_for("Press Enter to restore this layer")
        t.type("NOLEAK")
        prefix(t, "n")
        t.wait_for("HISTORYEND")
        prefix(t, "p")
        t.wait_for("Press Enter to restore this layer")
        shot(t, "R-restore-entry")
        assert layer().get("state") == "minimized" and window()["focused_block_id"] == s.bid
        assert "NOLEAK" not in text(floating)
        assert "Minimized" in other.screen()
        t._remote("send-text", "--bracketed-paste=disable", "--", "\recho RESTORED-$((7*7))\r")
        t.wait_for("│RESTORED-49")
        assert layer().get("state") != "minimized" and window()["focused_block_id"] == floating
        assert "RESTORED-49" in text(floating) and "RESTORED-49" not in text(s.bid)
        other.wait_for("│RESTORED-49")
        shot(t, "R-layer-restored")
        detach(other)
        detach(t)


def distinct_sessions(s):
    for tag in "HR":
        with latency(s, 200) as paths:
            name = backend(tag)
            args = ["--backend", name, "--socket", f"{name}={paths[tag]}"]
            with Terminal(s.corral(*args), cols=125, rows=30) as left, \
                 Terminal(s.corral(*args, state="second"), cols=125, rows=30) as right:
                for t in (left, right):
                    t.wait_for("HISTORYEND")
                with ThreadPoolExecutor(2) as pool:
                    list(pool.map(lambda t: prefix(t, "shift+c"), (left, right)))
                def labels():
                    if tag == "H":
                        return [space["name"] for space in hc_doc(s)["spaces"]]
                    return [session["label"] for session in s.api("session.list")["sessions"]]
                until(lambda: len(labels()) == 3, "both clients created a session")
                names = labels()
                assert len(set(names)) == 3, names
                for t in (left, right):
                    for name in names[1:]:
                        t.wait_for(name)
                    detach(t)


def rename_replaced(s):
    with Terminal(s.corral("--backend", "herdr-core"), cols=125, rows=30) as t:
        t.wait_for("HISTORYEND")
        prefix(t, "t")
        t.wait_for("Rename")
        t.type("StaleEdit")
        doc = s.hc("doc.get", name="herdr-app")
        old, replacement = doc["value"]["spaces"][0]["tabs"]
        replacement.update(id=old["id"], name=old["name"])
        doc["value"]["spaces"][0]["tabs"] = [replacement]
        s.hc("doc.set", name="herdr-app", **doc)
        t.wait_for("Cancelled")
        t.key("enter")
        assert hc_doc(s) == doc["value"]
        shot(t, "H-tab-rebound")
        detach(t)


def paste_matrix(tag, ms, app):
    def check(s):
        name = backend(tag)
        with latency(s, ms) as paths, Terminal(
                s.corral("--backend", name, "--socket", f"{name}={paths[tag]}"),
                cols=110, rows=26, timeout=35) as t:
            t.wait_for("HISTORYEND")
            if app == "vim":
                line(t, "exec vim -Nu NONE -n -i NONE -c 'set nowrap' -c 'echo 42*99001'")
                t.wait_for("4158042")
            else:
                shell = "/bin/zsh -f" if app == "zsh" else "/bin/bash --noprofile --norc -i"
                line(t, f"PS1=PASTE-$((6*7)) exec {shell}")
                t.wait_for("PASTE-42")
            for n in (10, 10_000, 1_000_000):
                result = s.root / f"bytes{n}"
                body = b"01234567ab" * (n // 10)
                if app == "vim" and n >= 100:
                    body = (b"v" * 99 + b"\n") * (n // 100)
                before, after = (("iA", f"B\x1b:w! {result}\r:%delete _\r") if app == "vim"
                                 else ("printf %s A", f"B > {result}\r"))
                send_stdin(t, before.encode() + b"\x1b[200~" + body + b"\x1b[201~" + after.encode())
                expected = b"A" + body + b"B" + (b"\n" if app == "vim" else b"")
                until(lambda: result.exists() and result.stat().st_size >= len(expected),
                      f"{tag} {app} {ms} ms {n} bytes", 40)
                data = result.read_bytes()
                assert data == expected, (len(data), data[:40], data[-40:])
                print(tag, ms, app, n, "bytes matched", flush=True)
            detach(t)
    check.__name__ = f"{tag}-{app}-{ms}"
    return check


def rex_paste_limit(s):
    result = s.root / "paste"
    probe = s.root / "paste.py"
    probe.write_text(r"""import os, sys, tty
tty.setraw(0)
with open(sys.argv[1], "wb", buffering=0) as f:
    os.write(1, b"\033[?2004lNO-BRACKETS\r\n")
    while data := os.read(0,65536):
        f.write(data)
""")
    with Terminal(s.corral("--backend", "rex"), cols=130, rows=28) as t:
        t.wait_for("HISTORYEND")
        paste(t, f"exec python3 {probe} {result}")
        t.wait_for("NO-BRACKETS")
        send_stdin(t, b"\x1b[200~" + b'"' * 600000 + b"\x1b[201~")
        t.wait_for("Paste exceeds Rex limit")
        shot(t, "R-paste-limit")
        assert result.read_bytes() == b""
        send_stdin(t, b"A\x1b[200~Hello\x1bWorld\n" + "🐈".encode() + b"\x1b[201~B")
        until(lambda: result.read_bytes() == "AHello World\r🐈B".encode(), "native mode off")
        detach(t)


def paste_detach(s):
    for tag in "HR":
        name = backend(tag)
        out = s.root / f"drain{tag}"
        with latency(s, 800) as paths:
            cmd = s.corral("--backend", name, "--socket", f"{name}={paths[tag]}")
            with Terminal(["/bin/sh", "-c", '"$@"; echo EXIT=$?; sleep 50', "qa", *cmd],
                          cols=110, rows=26, timeout=40) as t:
                t.wait_for("HISTORYEND")
                send_stdin(t, f"\x02c\x1b[200~printf NEW-DST > {out}\x1b[201~\r\x02d".encode())
                t.wait_for("EXIT=0")
                until(lambda: out.exists() and out.read_bytes() == b"NEW-DST", "exact path")
                assert not Path(str(out) + "~").exists()


def layered(s):
    """The boundary between Rex layers is fixed, their inner splits are real."""
    def shell(label):
        return dict(block=dict(flavor="com.superlogical.terminal.shell", label=label))
    s.api("session.new_split", session_id=s.sid, anchor_id=s.bid,
          direction="horizontal", side="after", layout=shell("Tiled"))
    window = s.api("session.view", session_id=s.sid)["windows"][0]
    s.api("session.new_layer", session_id=s.sid, window_id=window["window_id"],
          bounds=[.1, .1, .8, .6], layout=dict(
        split=dict(direction="horizontal", before=shell("FloatA"), after=shell("FloatB"))))

    def ratios():
        layers = s.api("session.view", session_id=s.sid)["windows"][0]["layers"]
        return [layer["layout"]["split"]["ratio"] for layer in layers]

    with Terminal(s.corral("--backend", "rex"), cols=146, rows=34) as t:
        t.wait_for("FloatB")
        t.wait_for("HISTORYEND")
        edges = [m.end()-1 for m in re.finditer("┐┌", t.screen().splitlines()[1])]
        assert len(edges) == 3, t.screen()
        w, h = t.cell
        t.drag(edges[1]*w, 8*h, (edges[1]+8)*w, 8*h)
        time.sleep(.2)
        assert ratios() == [.5, .5] and "Divider disappeared" not in t.screen()
        for i, edge in enumerate(edges[::2]):
            t.drag(edge*w, 8*h, (edge+8)*w, 8*h)
            until(lambda: ratios()[i] > .58, "Rex split inside layer")
        shot(t, "R-layers")
        detach(t)


def two_creators(s):
    """Two real clients append to the same space while a third keeps editing."""
    import threading
    stopped = threading.Event()
    revisions = []
    def writer():
        while not stopped.wait(.004):
            doc = s.hc("doc.get", name="herdr-app")
            doc["value"]["spaces"][0]["name"] = f"work{doc['version']}"
            try:
                s.hc("doc.set", name="herdr-app", **doc)
                revisions.append(doc["version"])
            except AssertionError as e:
                if "conflict" not in str(e):
                    raise

    with Terminal(s.corral("--backend", "herdr-core"), cols=120, rows=32) as a, \
         Terminal(s.corral("--backend", "herdr-core"), cols=120, rows=32) as b:
        for t in [a, b]:
            t.wait_for("HISTORYEND")
        with ThreadPoolExecutor(3) as pool:
            editing = pool.submit(writer)
            try:
                def create(t, label):
                    commands = "".join(f"\x02cecho {label}{i}-%s | sed s/%s/OK/\r" for i in range(4))
                    t._remote("send-text", "--bracketed-paste=disable", "--", commands)
                    t.wait_for(f"{label}3-OK")
                both = [pool.submit(create, t, label) for t, label in [(a, "LEFT"), (b, "RIGHT")]]
                for task in both:
                    task.result()
            finally:
                stopped.set()
                editing.result()
        assert revisions
        print("Racing appends against", len(revisions), "desktop edits", flush=True)
        tabs = hc_doc(s)["spaces"][0]["tabs"]
        assert len(tabs) == 10
        assert len(s.hc("terminal.list")["terminals"]) == 11
        addresses = [tab["root"]["children"][0]["content"]["terminal"] for tab in tabs[2:]]
        def results():
            recorded = []
            for addr in addresses:
                text = s.hc("terminal.read", terminal=addr)["text"]
                matches = re.findall(r"(?:LEFT|RIGHT)[0-3]-OK", text)
                if len(matches) != 1:
                    return None
                recorded.extend(matches)
            return sorted(recorded)
        until(lambda: results() == [f"{side}{i}-OK" for side in ["LEFT", "RIGHT"] for i in range(4)],
              "eight exact creation destinations")
        for t, side in [(a, "LEFT"), (b, "RIGHT")]:
            assert side + "3-OK" in t.screen()
            shot(t, "H-racing-" + side)
            detach(t)


def creation_tokens(s):
    """Queue two creations and their input before either can get a reply."""
    for tag in "HR":
        with Terminal(s.corral("--backend", backend(tag)), cols=120, rows=32) as t:
            t.wait_for("HISTORYEND")
            with paused(s, tag):
                prefix(t, "c")
                line(t, "echo FIRST-%s | sed s/%s/OK/")
                prefix(t, "c")
                paste(t, "echo SECOND-%s | sed s/%s/OK/")
            t.wait_for("SECOND-OK")
            if tag == "H":
                tabs = hc_doc(s)["spaces"][0]["tabs"]
                ids = [tab["root"]["children"][0]["content"]["terminal"] for tab in tabs]
            else:
                windows = s.api("session.view", session_id=s.sid)["windows"]
                ids = [w["layers"][0]["blocks"][0]["block_id"] for w in windows]
            assert len(ids) == 4
            def screen(addr):
                return "\n".join(server_screen(s, tag, addr)["screen"])
            until(lambda: "FIRST-OK" in screen(ids[2]), f"{tag} earlier creation received input")
            assert "SECOND-OK" in screen(ids[3]) and "FIRST-OK" not in screen(ids[3])
            assert "SECOND-OK" not in screen(ids[2])
            assert "FIRST-" not in screen(ids[0]) and "SECOND-" not in screen(ids[0])
            shot(t, tag + "-created")
            detach(t)


def stream_loss(s):
    """Cut one Rex data connection, keeping the control channel healthy."""
    import select
    import socketserver
    import threading

    print("Rex isolated output loss, resumed and replacement streams", flush=True)
    relay = s.root / "relay.sock"
    connected = threading.Event()
    allow = threading.Event()
    allow.set()
    sockets = []
    early = None

    class Relay(socketserver.ThreadingUnixStreamServer):
        daemon_threads = True

    class Handler(socketserver.BaseRequestHandler):
        def handle(self):
            client = self.request
            try:
                head = b""
                while b"\r\n\r\n" not in head:
                    buf = client.recv(8192)
                    if not buf:
                        return
                    head += buf
                data = head.startswith(b"GET /api/data ")
                if data and not allow.wait(8):
                    return
                with socket.socket(socket.AF_UNIX) as upstream:
                    upstream.connect(str(s.rex))
                    if data:
                        sockets.append(client)
                        connected.set()
                    upstream.sendall(head)
                    while True:
                        for src in select.select([client, upstream], [], [])[0]:
                            buf = src.recv(65536)
                            if not buf:
                                return
                            if src is upstream and client is early:
                                # Model Rex sending Close before the last data
                                # and child_exited, leaving control intact.
                                client.sendall(b"\x88\x02" + struct.pack(">H", 4000))
                                return
                            (client if src is upstream else upstream).sendall(buf)
            except ConnectionError:
                pass

    raw = s.root / "stream"
    probe = s.root / "raw-stream.py"
    probe.write_text(r"""import os, sys, tty
tty.setraw(0)
with open(sys.argv[1], "ab", buffering=0) as f:
    os.write(1, b"\033[?2004hSTREAM-READY\r\n")
    while data := os.read(0,65536):
        f.write(data)
        if b"Z" in data:
            os.write(1, b"AFTER-RESUME\r\n")
        if b"X" in data:
            os.write(1, b"LAST-LINE\r\n")
            os._exit(7)
""")
    with Relay(str(relay), Handler) as proxy:
        thread = threading.Thread(target=proxy.serve_forever)
        thread.start()
        try:
            with Terminal(s.corral("--backend", "rex", "--socket", f"rex={relay}"),
                          cols=114, rows=32) as t:
                t.wait_for("HISTORYEND")
                line(t, f"exec python3 {probe} {raw}")
                t.wait_for("STREAM-READY")
                assert connected.is_set()
                count = s.log().count("Connected")
                start, end = "\x1b[200~", "\x1b[201~"
                t._remote("send-text", "--bracketed-paste=disable", "--", start + "HEAD")
                t.wait_for("Collecting paste")
                assert raw.read_bytes() == b""
                expected = b""
                for case in ("resume", "replace"):
                    connected.clear()
                    allow.clear()
                    sock = sockets[-1]
                    if case == "replace":
                        # WebSocket 1013 tells Rex consumers to request a new snapshot.
                        sock.sendall(b"\x88\x02" + struct.pack(">H", 1013))
                    else:
                        sock.shutdown(socket.SHUT_RDWR)
                    t.wait_for("stale")
                    if case == "resume":
                        t._remote("send-text", "--bracketed-paste=disable", "--", "TAIL" + end)
                    t.type("BAD")
                    time.sleep(.2)
                    assert b"BAD" not in raw.read_bytes() and b"TAIL" not in raw.read_bytes()
                    shot(t, f"R-stale-{case}")
                    allow.set()
                    assert connected.wait(5)
                    until(lambda: "stale" not in t.screen(), "Rex data stream restored")
                    t.wait_for("STREAM-READY")
                    # BAD was discarded while stale. Recovery must not
                    # execute the remainder of that line, including Return.
                    t.type("TAIL")
                    t.key("Return")
                    t.type("Z")
                    expected += b"Z"
                    until(lambda: raw.read_bytes() == expected, "exact repair before input")
                    t.wait_for("AFTER-RESUME")
                    shot(t, f"R-restored-{case}")
                    assert s.log().count("Connected") == count
                early = sockets[-1]
                t.type("X")
                t.wait_for("Rex closed a pane early (exit 7)")
                shot(t, "R-early-close")
                assert s.log().count("Rex closed a pane early") == 1
                detach(t)
        finally:
            allow.set()
            proxy.shutdown()
            thread.join()


def frozen_rex(s):
    import signal
    print("quiet and frozen Rex", flush=True)
    with Terminal(s.corral(), cols=114, rows=32) as t:
        t.wait_for("Rseed")
        t.wait_for("Hseed")
        switch(t, "Hseed")
        n = s.log().count("Connected")
        start = time.monotonic()
        i = 0
        while time.monotonic() - start < 12:
            s.api("session.set_label", session_id=s.sid, label=f"Busy{i}")
            i += 1
            time.sleep(.08)
        t.wait_for("Busy" + str(i - 1))
        time.sleep(12)
        assert s.log().count("Connected") == n and "● rex" in t.screen(), s.log()
        # Only signal this test's own subprocess. Always resume it for cleanup.
        start = time.monotonic()
        s.child.send_signal(signal.SIGSTOP)
        try:
            t.wait_for("○ rex", timeout=13)
            print("Rex offline after", round(time.monotonic()-start, 2), "seconds")
            line(t, "echo OTHERLIVE")
            t.wait_for("│OTHERLIVE")
            shot(t, "R-frozen")
        finally:
            s.child.send_signal(signal.SIGCONT)
        t.wait_for("● rex", timeout=18)
        detach(t)


def raw_input(t, s):
    """Check byte ordering across paste boundaries, app focus and cached size."""
    probe = s.root / "raw.py"
    probe.write_text(r"""import os, sys, termios, tty
old = termios.tcgetattr(0)
try:
    tty.setraw(0)
    with open(sys.argv[1], "wb", buffering=0) as f:
        os.write(1, b"\033[?1004h\033[?2004hRAW-READY\r\n")
        while True:
            data = os.read(0, 65536)
            if b"!" in data:
                break
            f.write(data)
finally:
    os.write(1,b"\033[?1004l\033[?2004l")
    termios.tcsetattr(0, termios.TCSANOW, old)
""")
    for tag in "HR":
        print(tag, "raw bytes, focus, hidden resize", flush=True)
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        result = s.root / (tag + ".bin")
        paste(t, f"python3 {probe} {result}")
        t.wait_for("RAW-READY")
        batch = "".join(f"\x1b[200~line{i}\x1b[201~\r" for i in range(30))
        t._remote("send-text", "--bracketed-paste=disable", "--", batch)
        until(lambda: len(result.read_bytes()) >= len(batch), "all paste bytes")
        assert result.read_bytes() == batch.encode(), result.read_bytes()
        def grid():
            if tag == "R":
                v = size(s)
            else:
                v = next(b for b in s.hc("terminal.list")["terminals"] if b["address"] == "t1")
            return (v.get("columns", v.get("cols")), v["rows"])
        t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[O\x1b[I")
        until(lambda: result.read_bytes().endswith(b"\x1b[I"), "owned focus cycle")
        assert result.read_bytes()[len(batch):] == b"\x1b[O\x1b[I", result.read_bytes()[-24:]
        batch += "\x1b[O\x1b[I"
        old = grid()
        prefix(t, "n")
        t.wait_for("ALTERNATE")
        t.resize(t.cols - 12, t.rows - 3)
        time.sleep(.2)
        assert grid() == old, grid()
        prefix(t, "p")
        t.wait_for("RAW-READY")
        until(lambda: grid() == (t.cols - 26, t.rows - 4), "cached grid on reveal")
        t.type("Z")
        until(lambda: result.read_bytes().endswith(b"Z"), "focus bytes delivered")
        data = result.read_bytes()[len(batch):]
        print(tag, "focus", data, "grid", grid(), flush=True)
        assert data == b"\x1b[O\x1b[IZ", data
        (OUT / (tag + "-input.bin")).write_bytes(result.read_bytes())
        shot(t, tag + "-focus")
        t.type("!")


def rapid(t, s):
    for tag in "HR":
        print(tag, "consecutive edits", flush=True)
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        def count():
            if tag == "R":
                return len(s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["blocks"])
            return len(hc_doc(s)["spaces"][0]["tabs"][0]["root"]["children"])
        for _ in range(2):
            prefix(t, "shift+5")
            until(lambda: count() == 2, "first split")
            time.sleep(.14)
            prefix(t, "x")
            t.wait_for("Close")
            t.key("y")
            until(lambda: count() == 1, "first close")
            start = time.monotonic()
            time.sleep(.13)
            prefix(t, "shift+5")
            until(lambda: count() == 2, "second split", timeout=.7)
            print(tag, "split after close", round(time.monotonic()-start, 2))
            time.sleep(.14)
            prefix(t, "shift+5")
            until(lambda: count() == 3, "third split")
            for remaining in (2, 1):
                time.sleep(.14)
                prefix(t, "x")
                t.wait_for("Close")
                t.key("y")
                until(lambda: count() == remaining, "consecutive close", timeout=.7)
        shot(t, tag + "-rapid")
    until(lambda: len(s.hc("terminal.list")["terminals"]) == 3, "no orphaned shells")


def close_on_exit(s):
    """A slow first shell must not delay the remaining stop requests."""
    print("close a space then exit during hangup", flush=True)
    doc = s.hc("doc.get", name="herdr-app")
    tabs = []
    for n in range(5):
        command = "trap '' HUP TERM; echo READY; exec /bin/sleep 20"
        addr = s.hc("terminal.run", argv=["/bin/sh", "-c", command])["address"]
        tabs.append(dict(id=f"slow{n}", name="Slow", root=dict(
            type="block", id=f"child{n}", content=dict(terminal=addr))))
    doc["value"]["spaces"].append(dict(id="z", name="Killmany", tabs=tabs))
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral(), cols=130, rows=32) as t:
        t.wait_for("Killmany")
        t.wait_for("Rseed")
        switch(t, "Killmany")
        t.wait_for("READY")
        prefix(t, "shift+x")
        t.wait_for("Close")
        t.key("y")
        until(lambda: len(hc_doc(s)["spaces"]) == 1, "space removed")
        detach(t)
    until(lambda: len(s.hc("terminal.list")["terminals"]) == 3, "all pending stops dispatched")


def backend(tag):
    return "herdr-core" if tag == "H" else "rex"


def server_grid(s, tag, alt=False):
    if tag == "R":
        record = size(s, s.ralt if alt else s.bid)
        return record["columns"], record["rows"]
    addr = "t2" if alt else "t1"
    record = next(t for t in s.hc("terminal.list")["terminals"] if t["address"] == addr)
    return record["cols"], record["rows"]


@contextmanager
def paused(s, tag):
    """Pause only the child we spawned or the authenticated private socket peer."""
    import signal
    import struct
    if tag == "R":
        pid = s.child.pid
    else:
        with socket.socket(socket.AF_UNIX) as peer:
            peer.connect(str(s.core))
            pid = struct.unpack("3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))[0]
    fd = os.pidfd_open(pid)
    try:
        env = Path(f"/proc/{pid}/environ").read_bytes().split(b"\0")
        assert os.fsencode("HOME=" + str(s.root / "HOME")) in env
        signal.pidfd_send_signal(fd, signal.SIGSTOP)
        try:
            yield
            time.sleep(.14)
        finally:
            signal.pidfd_send_signal(fd, signal.SIGCONT)
    finally:
        os.close(fd)


def nvim_case(s):
    if not shutil.which("nvim"):
        print("SKIP nvim resize requires Neovim")
        return
    print("Neovim insert mode", flush=True)
    home = s.root / "HOME"
    # Short, wrapped and blank lines, enough to fill every window size below.
    (home / "notes").write_text("Resize notes\n\n" + "".join(
        f"{i} short\n\n{i} " + "a longer line that wraps in the narrower windows, " * 3 + "\n"
        for i in range(40)))
    (home / "resize.vim").write_text("""set noswapfile
autocmd VimResized * call writefile([printf('%dx%d', &columns, &lines)], expand('~/dimensions'))
doautocmd VimResized
""")
    for tag in "HR":
        with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=38) as t:
            t.wait_for("HISTORYEND")
            paste(t, 'TERM=xterm-256color nvim -u NONE -i NONE -n -S "$HOME/resize.vim" "$HOME/notes"')
            t.wait_for("Resize notes")
            t.key("shift+g", "o")
            t.type("NVIM-EDITED")
            t.wait_for("-- INSERT --")
            # An equally sized passive viewer is ambiguous on legacy Core.
            with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=38) as viewer:
                viewer.wait_for("NVIM-EDITED")
                viewer.resize(106, 28)
                time.sleep(.35)
                assert server_grid(s, tag) == (104, 34)
                assert (home / "dimensions").read_text().strip() == "104x34"
                detach(viewer)
            for cols, rows in [(99, 24), (130, 38), (106, 27), (130, 38)]:
                t.resize(cols, rows)
                expected = cols-26, rows-4
                until(lambda: server_grid(s, tag) == expected, "Neovim server grid")
                until(lambda: (home / "dimensions").read_text().strip() == "%dx%d" % expected,
                      "Neovim VimResized")
                t.wait_for("NVIM-EDITED")
                t.wait_for("-- INSERT --")
                if cols == 99 or cols == 130:
                    shot(t, f"{tag}-nvim-{expected[0]}")
            w, h = t.cell
            args = []
            for cols in range(129, 99, -1):
                args.extend(["windowsize", t.window, cols*w, (cols//4)*h, "sleep", ".02"])
            t._x(*args)
            t.resize(105, 29)
            until(lambda: server_grid(s, tag) == (79, 25), "Neovim final server grid")
            until(lambda: (home / "dimensions").read_text().strip() == "79x25", "Neovim drag")
            t.wait_for("NVIM-EDITED")
            t.wait_for("-- INSERT --")
            shot(t, tag + "-nvim-drag")
            t.key("esc")
            line(t, ":q!")
            detach(t)


def drawing_probe(s):
    script = s.root / "paint.py"
    script.write_text(r"""import os, select, sys, tty
tty.setraw(0)
os.write(1, b"\033[?1049h\033[?25l\033[?2004h")
i = 0
last = None
with open(sys.argv[1], 'ab', buffering=0) as f:
    while True:
        if select.select([0], [], [], .024)[0]:
            data = os.read(0, 65536)
            if not data:
                break
            f.write(data)
        w, h = os.get_terminal_size()
        if (w, h) != last:
            os.write(1, b"\033[2J")
            open(sys.argv[1]+'.size','w').write(f"{w}x{h}")
            last = w,h
        i += 1
        os.write(1, f"\033[HGRID={w}x{h} {i%10}\033[K\033[{h};{w-1}H@".encode())
""")
    return script


def check_grid(s, tag, t, output, alt=False, expected=None):
    grid = expected or (t.cols - 26, t.rows - 4)
    dims = Path(str(output) + ".size")
    until(lambda: server_grid(s, tag, alt) == grid, f"{tag} server grid {grid}")
    until(lambda: dims.exists() and dims.read_text() == "%dx%d" % grid, f"{tag} PTY grid {grid}")
    if expected is None:
        t.wait_for("GRID=%dx%d" % grid)
        until(lambda: t.screen().splitlines()[-3][t.cols-3:t.cols-2] == "@", "bottom right cell")


def resize_cases(s, tag):
    print(tag, "resize on attach, continuous drawing and size ownership", flush=True)
    probe = drawing_probe(s)
    output = s.root / "resizes"
    command = f"exec python3 {probe} {output}"
    if tag == "H":
        s.hc("terminal.send", terminal="t2", text="")
        s.hc("terminal.send", terminal="t2", text=command)
    else:
        s.api("com.superlogical.terminal.write", session_id=s.sid, block_id=s.ralt,
              args={"data": "\r" + command + "\r"})
    until(output.exists, "second pane program started")
    with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=38) as t:
        t.wait_for("HISTORYEND")
        with paused(s, tag):
            prefix(t, "n")
            time.sleep(.13)
            t.resize(104, 29)
        check_grid(s, tag, t, output, True)
        w, h = t.cell
        args = []
        for i in range(27):
            args.extend(["windowsize", t.window, (130-i)*w, (27+i%11)*h, "sleep", ".017"])
        t._x(*args)
        t.resize(112, 31)
        check_grid(s, tag, t, output, True)
        prefix(t, "p")
        t.wait_for("HISTORYEND")
        for cols, rows in [(130, 38), (90, 25), (120, 31)]:
            t.resize(cols, rows)
        check_grid(s, tag, t, output, True, (86, 27))
        prefix(t, "n")
        check_grid(s, tag, t, output, True)
        # This viewer remains passive until it explicitly selects the second tab.
        with Terminal(s.corral("--backend", backend(tag)), cols=95, rows=22) as other:
            other.wait_for(tag + "seed")
            if "GRID=" not in other.screen():
                prefix(other, "n")
            other.wait_for("GRID=")
            other.type("k")
            check_grid(s, tag, other, output, True)
            t.resize(117, 35)
            time.sleep(.32)
            check_grid(s, tag, t, output, True, (69, 18))
            t.wait_for("GRID=69x18")
            t.type("q")
            check_grid(s, tag, t, output, True)
            detach(other)
        t.screenshot(OUT / f"{tag}-resize.png")
        detach(t)


def split_sizes(s, tag):
    print(tag, "clamp sibling grids and grow back", flush=True)

    def panes(node):
        if "split" in node:
            return panes(node["split"]["before"]) + panes(node["split"]["after"])
        if "children" in node:
            return [p for ch in node["children"] for p in panes(ch)]
        return [node["block_id"] if tag == "R" else node["content"]["terminal"]]

    def ids():
        if tag == "R":
            return panes(s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["layout"])
        return panes(hc_doc(s)["spaces"][0]["tabs"][0]["root"])

    def grids():
        if tag == "R":
            return [(g["columns"], g["rows"]) for g in (size(s, bid) for bid in ids())]
        live = {p["address"]: (p["cols"], p["rows"]) for p in s.hc("terminal.list")["terminals"]}
        return [live[addr] for addr in ids()]

    def widths():
        return [len(v) for v in re.findall(r"┌([^┐]+)┐", t.screen().splitlines()[1])]

    def check():
        dims = [(max(12, w), max(3, t.rows - 4)) for w in widths()]
        try:
            until(lambda: grids() == dims, f"{tag} grids {dims}")
        except TimeoutError:
            print(tag, t.screen().splitlines()[1], grids())
            raise
        return dims

    with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=36) as t:
        t.wait_for("HISTORYEND")
        paste(t, "echo CLAIMED")
        t.wait_for("│CLAIMED")
        for n in range(2, 5):
            prefix(t, "shift+5")
            until(lambda: len(widths()) == n, "split")
            check()
        assert min(widths()) < 12, widths()
        shot(t, tag + "-clamped")
        t.resize(176, 37)
        until(lambda: min(widths()) > 12, "grew past minimum")
        check()
        w, h = t.cell
        x = t.cols - widths()[-1] - 2
        time.sleep(.25)
        t.drag(x*w, 8*h, (x+9)*w, 8*h)
        time.sleep(.35)
        until(lambda: widths()[-1] < 12, "drag past minimum")
        dims = check()
        time.sleep(.4)
        assert grids() == dims
        x = t.cols - widths()[-1] - 2
        t.drag(x*w, 8*h, (x-9)*w, 8*h)
        until(lambda: widths()[-1] > 12, "drag back")
        check()
        shot(t, tag + "-grown")
        detach(t)


def split_h(s):
    split_sizes(s, "H")


def split_r(s):
    split_sizes(s, "R")


def owner_redraw(s):
    """A single SIGWINCH paint must use the new grid, with no later repair."""
    probe = s.root / "winch.py"
    probe.write_text(r"""import os, signal, tty
tty.setraw(0)
os.write(1, b"\033[?1049h")
def draw(*_):
    w, h = os.get_terminal_size()
    page = "".join(f"\033[{y};1H{w}x{h} {y:02} " + "*"*(w-9) for y in range(1, h+1))
    os.write(1, ("\033[H\033[2J" + page + f"\033[{h};{w}H").encode())
signal.signal(signal.SIGWINCH, draw)
draw()
while True:
    signal.pause()
""")
    with delayed_connection(s, "H", 50, False) as args, Terminal(args, cols=106, rows=16) as t:
        t.wait_for("HISTORYEND")
        paste(t, f"exec python3 {probe}")
        t.wait_for("80x12 01")
        for width, height in [(78, 21), (118, 12), (66, 15), (106, 20), (106, 16)] * 3:
            left = min(24, width // 3) + 1
            w, h = width - left - 1, height - 4
            t.resize(width, height)
            until(lambda: server_grid(s, "H") == (w, h), "owner resize")
            expected = [f"{w}x{h} {y:02} " + "*"*(w-9) for y in range(1, h+1)]

            def ready():
                text = t._remote("get-text", "--add-cursor")
                rows = [row[left:left+w].rstrip() for row in text.splitlines()[2:2+h]]
                return rows == expected and f"\x1b[{h+2};{w+left}H" in text

            until(ready, f"single redraw and cursor at {w}x{h}")
        t.screenshot(OUT / "H-owner-redraw.png")
        detach(t)


def resize_h(s):
    resize_cases(s, "H")


def resize_r(s):
    resize_cases(s, "R")


def resume_actions(s, tag):
    print(tag, "paused paste, rename, split and drag", flush=True)
    probe = drawing_probe(s)
    raw = s.root / "received"
    def blocks():
        if tag == "H":
            return hc_doc(s)["spaces"][0]["tabs"][0]["root"]["children"]
        return s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["blocks"]

    def ratio():
        if tag == "R":
            return s.api("session.view", session_id=s.sid)["windows"][0]["layers"][0]["layout"]["split"]["ratio"]
        weights = [item["size"]["weight"] for item in blocks()]
        return weights[0] / sum(weights)

    with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=38) as t:
        t.wait_for("HISTORYEND")
        paste(t, f"exec python3 {probe} {raw}")
        t.wait_for("GRID=")
        start, end = "\x1b[200~", "\x1b[201~"
        t._remote("send-text", "--bracketed-paste=disable", "--", start + "HEAD")
        if tag == "R":
            t.wait_for("Collecting paste")
            assert raw.read_bytes() == b""
        else:
            until(lambda: raw.read_bytes().startswith(start.encode()), "application entered paste")
        body = "abcdef" * 7800
        with paused(s, tag):
            t._remote("send-text", "--bracketed-paste=disable", "--", body + end)
        expected = (start + "HEAD" + body + end).encode()
        until(lambda: len(raw.read_bytes()) >= len(expected), "paused paste completed")
        assert raw.read_bytes() == expected, len(raw.read_bytes())
        prefix(t, "r")
        t.wait_for("Rename")
        t.type("Correct")
        with paused(s, tag):
            t.key("enter")
        field = "title" if tag == "H" else "label"
        until(lambda: blocks()[0].get(field) == "Correct", "paused rename")
        with paused(s, tag):
            prefix(t, "shift+5")
        until(lambda: len(blocks()) == 2, "paused split")
        until(lambda: "┐┌" in t.screen().splitlines()[1], "split displayed")
        w, h = t.cell
        start = t.screen().splitlines()[1].index("┐┌") + 1
        t._x("mousemove", "--window", t.window, start*w, 6*h, "mousedown", 1)
        with paused(s, tag):
            t._x("mousemove", "--window", t.window, 89*w, 6*h, "mouseup", 1)
        until(lambda: .59 < ratio() < .64, "paused drag")
        # A committed ratio precedes the new tree, PTY resize and redraw.
        until(lambda: t.screen().splitlines()[1].find("┐┌") > start + 6, "drag displayed")
        left = t.screen().splitlines()[1].index("┐┌") + 1
        check_grid(s, tag, t, raw, expected=(left - 26, t.rows - 4))
        t.wait_for(f"GRID={left - 26}x{t.rows - 4}")
        assert len(blocks()) == 2 and blocks()[0].get(field) == "Correct"
        assert raw.read_bytes() == expected
        t.screenshot(OUT / (tag + "-paused.png"))
        detach(t)


def restart_target(s, tag, name):
    raw = s.root / name
    argv = ["/usr/bin/python3", str(drawing_probe(s)), str(raw)]
    if tag == "H":
        s.command(HC, "server", "stop")
        s.command(HC, "server", "start")
        addr = s.hc("terminal.run", argv=argv)["address"]
        old = s.hc("doc.get", name="herdr-app")
        # Reuse the desktop block identity, with a different terminal.
        tab = dict(id="tab0", name="History", root=dict(id="tab0", type="row", children=[
            dict(id="pane0", type="block", content=dict(terminal=addr))]))
        s.hc("doc.set", name="herdr-app", version=old["version"],
             value=dict(spaces=[dict(id="work", name=name, tabs=[tab])]))
    else:
        s.stop_rex()
        s.start_rex()
        window = dict(layout=dict(block=dict(flavor="com.superlogical.terminal.shell",
                                             options=dict(shell="none", command=argv))))
        s.api("session.create", label=name, initial_windows=[window])
    return raw


def restart_actions(s, tag):
    print(tag, "restart during confirmation and paste", flush=True)
    with Terminal(s.corral("--backend", backend(tag)), cols=130, rows=38) as t:
        t.wait_for("Correct")
        prefix(t, "x")
        t.wait_for("Close")
        first = restart_target(s, tag, "Replacement")
        t.wait_for("Cancelled")
        t.wait_for("Replacement", timeout=16)
        t.key("y")
        t.key("esc")
        t.wait_for("GRID=")
        assert first.read_bytes() == b""
        t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[200~START")
        if tag == "R":
            t.wait_for("Collecting paste")
            assert first.read_bytes() == b""
        else:
            until(lambda: first.read_bytes().startswith(b"\x1b[200~"), "partial paste")
        notices = s.log().count("check pending input")
        second = restart_target(s, tag, "AfterPaste")
        until(lambda: s.log().count("check pending input") > notices, "interruption notice")
        t.wait_for("AfterPaste", timeout=16)
        t.wait_for("GRID=")
        t._remote("send-text", "--bracketed-paste=disable", "--", "LEAKED-TAIL\x1b[201~")
        # A replacement pane guards against unsolicited focus changes.
        # Check the whole interval for leaked bytes before fresh input.
        time.sleep(.65)
        t.type("guarded")
        t.key("enter")  # deliberate acknowledgement, consumed locally
        assert second.read_bytes() == b"", second.read_bytes()
        t.type("z")
        until(lambda: second.read_bytes() == b"z", "only new input reached replacement")
        t.screenshot(OUT / (tag + "-restart.png"))
        detach(t)


def interrupt_h(s):
    resume_actions(s, "H")
    restart_actions(s, "H")


def interrupt_r(s):
    resume_actions(s, "R")
    restart_actions(s, "R")


def ui_case(s, check, cols=150):
    with Terminal(s.corral(), cols=cols, rows=32) as t:
        try:
            t.wait_for("Rseed")
            t.wait_for("Hseed")
            t.wait_for("Unplaced")
            check(t, s)
            detach(t)
        except BaseException:
            print(t.screen(), s.log())
            raise


def input_cases(s):
    ui_case(s, rex_input)


def edits(s):
    ui_case(s, desktop_changes)


def focus_cases(s):
    ui_case(s, raw_input)


def rapid_cases(s):
    ui_case(s, rapid)


def live(s):
    def exercise(t, s):
        assert size(s, s.ralt)["desired"] == []
        hidden = s.hc("terminal.list")["terminals"]
        assert any(b["cols"] == 65 and b["rows"] == 17 for b in hidden)
        for tag in "HR":
            terminal_checks(t, s, tag)
        simultaneous(t, s)
        heavy(t)
        mixed_layout(t, s)
        switch(t, "Unplaced")
        line(t, "echo UNPLACED")
        t.wait_for("│UNPLACED")
        shot(t, "unplaced")
    ui_case(s, exercise, 114)
    assert len(s.hc("terminal.list")["terminals"]) == 3
    assert len(s.api("session.view", session_id=s.sid)["windows"]) == 2


def mutations(s):
    def exercise(t, s):
        for rex in (False, True):
            operations(t, s, rex)
    ui_case(s, exercise, 114)


def rex_last(s):
    """Last pane and last tab both require explicit session confirmation."""
    print("R last pane and tab", flush=True)
    s.api("block.close", session_id=s.sid, block_id=s.ralt)
    for key, name in [("x", "Rseed"), ("shift+7", "LastTab")]:
        if name == "LastTab":
            s.api("session.create", label=name, initial_windows=[
                dict(layout=dict(block=dict(flavor="com.superlogical.terminal.shell")))])
        with Terminal(s.corral("--backend", "rex"), cols=124, rows=26) as t:
            t.wait_for(name)
            prefix(t, key)
            t.wait_for("This also closes the session " + name)
            shot(t, "R-" + ("last-pane" if key == "x" else "last-tab"))
            t.key("y")
            until(lambda: not s.api("session.list").get("sessions"), "last close")
            t.wait_for("No sessions")
            detach(t)


def rex_empty(s):
    """Keep a shell's empty session, but start in the one with a live pane."""
    print("R exit and startup", flush=True)
    s.api("block.close", session_id=s.sid, block_id=s.ralt)
    args = s.corral("--backend", "rex")
    with Terminal(args, cols=124, rows=26) as t:
        t.wait_for("HISTORYEND")
        line(t, "exit")
        until(lambda: not s.api("session.view", session_id=s.sid).get("windows"), "shell exit")
        t.wait_for("Rseed")
        until(lambda: "HISTORYEND" not in t.screen(), "empty session displayed")
        shot(t, "R-empty-after-exit")
        detach(t)
    options = dict(shell="none", command=["/bin/sh", "-c", "echo LIVE; exec /bin/sh"])
    block = dict(flavor="com.superlogical.terminal.shell", options=options)
    s.api("session.create", label="Other", initial_windows=[dict(layout=dict(block=block))])
    with Terminal(args, cols=124, rows=26) as t:
        t.wait_for("LIVE")
        t.wait_for("Rseed")
        shot(t, "R-skip-empty")
        detach(t)


def exit_race(s):
    """Two viewers see the exit, but only one removes the desktop entry."""
    print("H simultaneous exit and last tab confirmation", flush=True)
    s.hc("terminal.kill", terminal="t3")
    doc = s.hc("doc.get", name="herdr-app")
    doc["value"].update(active="work", recent=[dict(name="Hseed", folder="/old", extra=1)]
                        + [dict(name=str(i), folder="") for i in range(20)])
    doc["value"]["spaces"][0].update(active="tab0", folder="/new")
    s.hc("doc.set", name="herdr-app", **doc)
    version = s.hc("doc.get", name="herdr-app")["version"]
    with (Terminal(s.corral("--backend", "herdr-core"), cols=126, rows=32) as t,
          Terminal(s.corral("--backend", "herdr-core", state="other"), cols=126, rows=32) as other):
        for viewer in (t, other):
            viewer.wait_for("HISTORYEND")
        line(t, "exit 17")
        for viewer in (t, other):
            viewer.wait_for("ALTERNATE")
            viewer.wait_for("exit 17")
        shot(t, "H-failed-exit")
        after = s.hc("doc.get", name="herdr-app")
        assert after["version"] == version + 1
        space = after["value"]["spaces"][0]
        assert space["active"] == "tab1" and len(space["tabs"]) == 1
        for key in ("x", "shift+7"):
            prefix(t, key)
            t.wait_for("This also closes the session Hseed")
            if key == "x":
                t.key("esc")
        shot(t, "H-last-tab")
        t.key("y")
        for viewer in (t, other):
            viewer.wait_for("No sessions")
            detach(viewer)
        doc = hc_doc(s)
        assert not doc["spaces"] and doc["active"] is None and doc["extra"] == 42
        assert len(doc["recent"]) == 20
        assert doc["recent"][0] == dict(name="Hseed", folder="/new", extra=1)
        assert [r["name"] for r in doc["recent"][1:]] == [str(i) for i in range(19)]


def exit_record(s):
    """A verified live process may disappear from the registry on exit (--rm)."""
    shell = s.hc("terminal.run", argv=["/bin/sh", "-c", "echo SHORTLIVED; exec /bin/sh"], rm=True)
    address = shell["address"]
    doc = s.hc("doc.get", name="herdr-app")
    tab = doc["value"]["spaces"][0]["tabs"][0]
    tab.update(focused="short", zoomed="short", before=["pane0"])
    tab["root"]["children"].append(dict(id="short", type="block", content=dict(terminal=address)))
    doc["value"].update(active="work")
    doc["value"]["spaces"][0].update(active="tab0")
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral("--backend", "herdr-core"), cols=126, rows=32) as t:
        t.wait_for("SHORTLIVED")
        line(t, "exit 13")
        t.wait_for("exit 13")
        t.wait_for("HISTORYEND")
        now = hc_doc(s)["spaces"][0]["tabs"][0]
        assert now["focused"] == "pane0" and now["zoomed"] is None and now["before"] == []
        assert [p["id"] for p in now["root"]["children"]] == ["pane0"]
        assert all(term["address"] != address for term in s.hc("terminal.list", all=True)["terminals"])
        shot(t, "H-removed-record")
        detach(t)


def exit_last(s):
    """Clean up a confirmed prior exit and the final pane without private view writes."""
    print("H startup cleanup and last shell exit", flush=True)
    s.hc("terminal.kill", terminal="t3")
    s.hc("terminal.kill", terminal="t2")
    until(lambda: s.hc("terminal.get", terminal="t2")["state"] == "finished", "killed tab")
    with Terminal(s.corral("--backend", "herdr-core"), cols=126, rows=32) as t:
        t.wait_for("HISTORYEND")
        until(lambda: len(hc_doc(s)["spaces"][0]["tabs"]) == 1, "hidden tab removed")
        line(t, "exit")
        t.wait_for("No sessions")
        shot(t, "H-empty-after-exit")
        assert hc_doc(s) == dict(extra=42, spaces=[])
        prefix(t, "shift+c")
        t.wait_for("space 1")
        line(t, "echo FRESH")
        t.wait_for("│FRESH")
        detach(t)


def incarnations(s):
    """A stale close and a partial paste must never follow a reused address."""
    print("H exited reference, PID replacement and queued paste", flush=True)
    doc = s.hc("doc.get", name="herdr-app")
    doc["value"]["spaces"][0]["tabs"][0]["root"]["children"][0]["content"]["terminal"] = "t4"
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral("--backend", "herdr-core"), cols=116, rows=30) as t:
        t.wait_for("exited")
        prefix(t, "x")
        t.wait_for("Close pane")
        rec = s.hc("terminal.run", argv=["/bin/sh", "-c", "echo RUNNING; exec /bin/sh"],
                   keep=True, size=dict(cols=90, rows=26))
        assert rec["address"] == "t4"
        t.wait_for("Cancelled")
        t.wait_for("RUNNING")
        t.key("y")
        time.sleep(.2)
        assert hc_doc(s) == doc["value"] and s.hc("terminal.get", terminal="t4")["pid"] == rec["pid"]
        shot(t, "H-future-address")
        t.key("esc")
        prefix(t, "x")
        t.wait_for("Close pane")
        burst = s.root / "last-output.py"
        burst.write_text(r"""import os
for n in range(2000):
    os.write(1, f"{n:04d} {'x'*45}\n".encode())
os.write(1, b"FINAL-123\n")
os.kill(os.getpid(), 9)
""")
        s.hc("terminal.send", terminal="t4", text=f"exec python3 {burst}")
        t.wait_for("Cancelled")
        t.wait_for("FINAL-123")
        assert "1999 " + "x"*45 in t.screen()
        shot(t, "H-final-output")
        t.key("y")
        t.key("esc")

        def changed(old):
            info = s.hc("terminal.get", terminal="t4")
            return info if info.get("pid") and info["pid"] != old["pid"] else None
        next_rec = until(lambda: changed(rec), "kept terminal restarted")
        assert next_rec["created_ms"] == rec["created_ms"] and hc_doc(s) == doc["value"]
        time.sleep(.4)
        # Have the private shell exit on the second client's signal during paste.
        trigger = s.root / "terminate"
        s.hc("terminal.send", terminal="t4", text=f"stty raw; echo READY; while [ ! -f {trigger} ]; do sleep .02; done; kill -9 $$")
        t.wait_for("READY")
        t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[200~first")
        time.sleep(.2)
        trigger.touch()
        until(lambda: changed(next_rec), "second restart")
        time.sleep(.4)
        t._remote("send-text", "--bracketed-paste=disable", "--", "BAD-TAIL\x1b[201~")
        time.sleep(.2)
        assert "BAD-TAIL" not in s.hc("terminal.read", terminal="t4")["text"]
        t.wait_for("Return to resume")
        t.type("BEFOREESC")
        t.wait_for("discarded paste and typed input")
        for terminal in s.hc("terminal.list")["terminals"]:
            assert "BEFOREESC" not in s.hc("terminal.read", terminal=terminal["address"])["text"]
        t.key("esc")
        line(t, "echo SURVIVED")
        t.wait_for("│SURVIVED")
        shot(t, "H-kept")
        detach(t)


def colors(s):
    """Check actual replies in raw mode, including an OSC program override."""
    print("H/R color queries", flush=True)
    probe = s.root / "colors.py"
    probe.write_text(r"""import os, sys, tty, select
tty.setraw(0)
with open(sys.argv[1], "wb") as result:
    for override in (b"", b"\033]11;#112233\007"):
        os.write(1, override+b"\033]10;?\007\033]11;?\007\033]12;?\007")
        while select.select([0], [], [], .4)[0]:
            result.write(os.read(0, 2048))
os.write(1,b"\r\nQUERIED")
""")
    with Terminal(s.corral(), cols=120, rows=30) as t:
        for tag in "HR":
            switch(t, tag + "seed")
            t.wait_for("HISTORYEND")
            path = s.root / (tag + ".colors")
            line(t, f"python3 {probe} {path}")
            t.wait_for("QUERIED")
            replies = path.read_bytes()
            assert all(replies.count(f"]{i};rgb:".encode()) == 2 for i in (10, 11, 12)), replies
            assert replies.count(b"]11;rgb:0000/0000/0000") == 1, replies
            assert replies.count(b"]11;rgb:1111/2222/3333") == 1, replies
            (OUT / (tag + "-colors.bin")).write_bytes(replies)
        detach(t)


def snapshot_links_and_crop(s):
    print("R saved links and a scrolled image", flush=True)
    cmd = r"""printf '\033c\033[3J\033_Ga=T,i=79,f=24,s=1,v=2,q=2,c=10,r=6,C=1;/wAAAP8A\033\\'; seq 1 25; printf '\033]8;id=test;https://example.com/ok\033\\LINKED\033]8;;\033\\\033]8;;mailto:test@example.org\033\\MAIL\033]8;;\033\\\033]8;;file:///tmp/private\033\\FILE\033]8;;\033\\\r\n'; sleep 60"""
    s.api("com.superlogical.terminal.write", session_id=s.sid, block_id=s.bid,
          args=dict(data=cmd + "\r"))
    until(lambda: "LINKEDMAILFILE" in server_screen(s, "R")["screen"], "saved screen")
    with Terminal(s.corral("--backend", "rex"), cols=106, rows=28) as t:
        for stage in ("attach", "reconnect"):
            if stage == "reconnect":
                before = s.log().count("Connected")
                prefix(t, "shift+r")
                until(lambda: s.log().count("Connected") > before, "Rex reconnect")
            t.wait_for("LINKED")
            path = shot(t, "R-crop-" + stage)
            assert contains_color(path, "#00ff00", tolerance=2), path
            assert not contains_color(path, "#ff0000", tolerance=2), path
            ansi = t._remote("get-text", "--ansi")
            assert "https://example.com/ok" in ansi, repr(ansi[-700:])
            assert "mailto:test@example.org" in ansi and "file:///tmp/private" not in ansi
        detach(t)


def pressure(s, tag):
    """Full paste and motion burst while a private server isn't reading."""
    print(tag, "paused input pressure", flush=True)
    probe = s.root / "pressure.py"
    data = s.root / "received"
    probe.write_text(r"""import os, sys, tty
tty.setraw(0)
with open(sys.argv[1], "wb", buffering=0) as f:
    os.write(1, b"\033[?1003h\033[?1006h\033[?2004hPRESSURE-READY\r\n")
    while True:
        f.write(os.read(0, 65536))
""")
    with Terminal(s.corral(), cols=126, rows=32, timeout=12) as t:
        t.wait_for("Hseed")
        t.wait_for("Rseed")
        other = "H" if tag == "R" else "R"

        def echo(marker):
            start = time.monotonic()
            paste(t, f"echo {marker}-%s | sed s/%s/OK/")
            t.wait_for(marker + "-OK", timeout=1.5)
            elapsed = time.monotonic() - start
            assert marker + "-OK" in "\n".join(server_screen(s, other)["screen"])
            return elapsed

        switch(t, other + "seed")
        t.wait_for("HISTORYEND")
        echo("WARM")
        idle = echo("IDLE")
        switch(t, tag + "seed")
        t.wait_for("HISTORYEND")
        paste(t, f"exec python3 {probe} {data}")
        t.wait_for("PRESSURE-READY")
        parts = 4 if tag == "R" else 1
        text = b"abc12345" * (384 * 1024 // parts)
        payload = (b"\x1b[200~" + text + b"\x1b[201~") * parts
        moves = b"\x1b[<35;40;6M\x1b[<35;41;6M" * 3200
        with paused(s, tag):
            subprocess.run(["kitten", "@", "--to", t.address, "send-text",
                            "--bracketed-paste=disable", "--stdin"], env=t.env,
                           input=moves + payload + b"\x02w", timeout=5, check=True)
            t.wait_for("Switch")
            t.type(other + "seed")
            t.key("enter")
            t.wait_for("IDLE-OK")
            loaded = echo("OTHER")
            print(f"{tag} paused, {other} echo idle {idle*1000:.0f} ms loaded {loaded*1000:.0f} ms", flush=True)
            assert loaded < min(.8, max(.30, 3 * idle)), (idle, loaded)
            shot(t, tag + "-pressure")
        until(lambda: data.stat().st_size >= len(payload), "drained paste", timeout=14)
        received = data.read_bytes()
        assert received.endswith(payload), (len(received), received[:64], received[-64:])
        assert 0 < received.count(b"M") < 6400, received[:64]
        switch(t, tag + "seed")
        t.wait_for("PRESSURE-READY")
        t.type("Z")
        until(lambda: data.read_bytes().endswith(b"Z"), "input resumed")
        detach(t)


def pressure_h(s):
    pressure(s, "H")


def pressure_r(s):
    pressure(s, "R")


def nvim_focus(s):
    """Neovim requests DECSET 1004 only after Corral is already focused."""
    if not shutil.which("nvim"):
        print("SKIP nvim focus requires Neovim")
        return
    print("H/R Neovim tab and window focus on first use, attach and reconnect", flush=True)
    for tag in "RH":
        log = s.root / (tag + ".events")
        log.write_text("")
        script = s.root / (tag + ".vim")
        script.write_text(f"""autocmd FocusLost * call writefile(["OUT"], "{log}", "a")
autocmd FocusGained * call writefile(["IN"], "{log}", "a")
call setline(1, 'FOCUSNVIM')
""")
        expected = []

        def change(event):
            expected.append(event)
            until(lambda: len(log.read_text().splitlines()) >= len(expected),
                  f"{tag} Neovim {event} after {expected[:-1]}", timeout=3)
            assert log.read_text().splitlines() == expected, log.read_text()

        for start in (True, False):
            with Terminal(s.corral("--backend", backend(tag)), cols=126, rows=32) as t:
                if start:
                    t.wait_for("HISTORYEND")
                    paste(t, f"TERM=xterm-256color nvim -u NONE -i NONE -n -S {script}")
                t.wait_for("FOCUSNVIM")
                time.sleep(.25)
                assert log.read_text().splitlines() == expected

                def switch_tabs():
                    prefix(t, "n")
                    t.wait_for("ALTERNATE")
                    change("OUT")
                    prefix(t, "p")
                    t.wait_for("FOCUSNVIM")
                    change("IN")

                def switch_window():
                    t._x("windowfocus", "0")
                    change("OUT")
                    t._x("windowfocus", "--sync", t.window)
                    change("IN")

                if tag == "R":
                    assert bool(size(s)["owner"]) == start
                switch_tabs()
                switch_tabs()
                switch_window()
                n = s.log().count("Connected")
                prefix(t, "shift+r")
                until(lambda: s.log().count("Connected") > n, "reconnect")
                t.wait_for("FOCUSNVIM")
                time.sleep(.2)
                if not start:
                    t.type("0")
                    if tag == "R":
                        until(lambda: size(s)["owner"], "size ownership after typing")
                switch_window()
                if tag == "R":
                    assert bool(size(s)["owner"]) != start
                switch_tabs()
                shot(t, tag + "-nvim-focus")
                detach(t)
                assert log.read_text().splitlines() == expected, log.read_text()
        (OUT / (tag + "-nvim-focus.log")).write_text(log.read_text())


def first_focus_loss(s):
    """A passive session starts focused from the outer terminal's perspective."""
    print("H/R first focus-out without ownership", flush=True)
    probe = s.root / "focus.py"
    probe.write_text(r"""import os, sys, tty
tty.setraw(0)
with open(sys.argv[1], "wb", buffering=0) as f:
    os.write(1, b"\033[?1004hFOCUSREADY\r\n")
    while True:
        f.write(os.read(0, 4096))
""")
    for tag in "RH":
        path = s.root / (tag + ".focus")
        cmd = f"exec python3 {probe} {path}"
        if tag == "R":
            s.api("com.superlogical.terminal.write", session_id=s.sid,
                  block_id=s.bid, args=dict(data=cmd + "\r"))
        else:
            s.hc("terminal.send", terminal="t1", text=cmd)
        until(path.exists, "focus probe")
        with Terminal(s.corral("--backend", backend(tag)), cols=126, rows=32) as t:
            t.wait_for("FOCUSREADY")
            expected = b""
            for code in ("O", "I", "O", "I"):
                t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[" + code)
                expected += ("\x1b[" + code).encode()
                until(lambda: len(path.read_bytes()) >= len(expected), "focus " + code)
                assert path.read_bytes() == expected, path.read_bytes()
                if tag == "R":
                    state = size(s)
                    assert state["owner"] is None and state["desired"] == [], state
            detach(t)


def unknown_containers(s):
    doc = s.hc("doc.get", name="herdr-app")
    tabs = doc["value"]["spaces"][0]["tabs"]
    hidden = dict(type="block", id="hid", content=dict(terminal="t3"))
    carousel = dict(type="carousel", id="zz", children=[hidden])
    tabs[0]["root"]["children"].append(carousel)
    tabs[1]["root"]["children"].append(dict(type="carousel", id="empty", children=[]))
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral("--backend", "herdr-core"), cols=126, rows=32) as t:
        t.wait_for("HISTORYEND")
        rename(t, "r", "VISIBLE")
        prefix(t, "shift+5")
        paste(t, "echo NEW-SIBLING")
        t.wait_for("│NEW-SIBLING")
        close(t, "x")
        until(lambda: len(s.hc("terminal.list")["terminals"]) == 3, "sibling stopped")
        assert hc_doc(s)["spaces"][0]["tabs"][0]["root"]["children"][1] == carousel
        switch(t, "Unplaced")
        line(t, "echo PROTECTED")
        t.wait_for("│PROTECTED")
        prefix(t, "x")
        t.wait_for("Cannot close")
        shot(t, "H-protected")
        assert s.hc("terminal.get", terminal="t3")["state"] == "live"
        detach(t)


def rex_close_race(s, session):
    """Split once Rex has answered the final view, before corral can act on it."""
    added = Future()
    armed = False

    def reply(data):
        if armed and not added.done() and b'"windows"' in data and s.bid.encode() in data:
            try:
                split = s.api("session.new_split", session_id=s.sid, anchor_id=s.bid,
                              direction="horizontal", side="after", focus=False,
                              layout=dict(block=dict(flavor="com.superlogical.terminal.shell")))
                added.set_result(split["block_ids"][0])
            except Exception as e:
                added.set_exception(e)

    with latency(s, 100, on_reply=reply) as sockets, Terminal(
            s.corral("--backend", "rex", "--socket", f"rex={sockets['R']}"),
            cols=106, rows=27) as t:
        t.wait_for("HISTORYEND")
        prefix(t, "shift+x" if session else "shift+7")
        t.wait_for("Close")
        armed = True
        t.key("y")
        new = added.result(timeout=6)
        t.wait_for("Kept new or unconfirmed panes")
        blocks = s.api("session.list_blocks", session_id=s.sid)["blocks"]
        assert {b["block_id"] for b in blocks} == ({new} if session else {new, s.ralt}), blocks
        shot(t, "R-kept-" + ("session" if session else "tab"))
        detach(t)


def rex_close_tab(s):
    rex_close_race(s, False)


def rex_close_session(s):
    rex_close_race(s, True)


def close_churn(s):
    print("H close after unrelated edits and after a target change", flush=True)
    with Terminal(s.corral("--backend", "herdr-core"), cols=126, rows=32) as t:
        t.wait_for("HISTORYEND")
        for change in (True, False):
            prefix(t, "x")
            t.wait_for("Close pane")
            for i in range(16):
                doc = s.hc("doc.get", name="herdr-app")
                doc["value"]["external"] = [change, i]
                if change and i == 5:
                    doc["value"]["spaces"][0]["tabs"][0]["root"]["children"][0]["extension"] = 42
                s.hc("doc.set", name="herdr-app", **doc)
                time.sleep(.09)
            t.key("y")
            if change:
                t.wait_for("review and try again")
                assert hc_doc(s) == doc["value"]
                assert s.hc("terminal.get", terminal="t1")["state"] == "live"
                shot(t, "H-churn-refused")
            else:
                t.wait_for("ALTERNATE")
                assert hc_doc(s)["spaces"][0]["tabs"] == doc["value"]["spaces"][0]["tabs"][1:]
                assert hc_doc(s)["external"] == [False, 15]
                until(lambda: len(s.hc("terminal.list")["terminals"]) == 2, "old pane stopped")
                shot(t, "H-churn-accepted")
        detach(t)


def named_agents(s):
    print("H/R named agents, Rex labels and H shared seen turns", flush=True)
    probe = s.root / "agent.py"
    probe.write_text(r"""from pathlib import Path
import time, sys
flag = Path(sys.argv[1])
print("READYAGENT", flag.name, flush=True)
while True:
    if flag.exists():
        for item in flag.read_text().split(","):
            print("\033]7501;state=" + item + ":app=qa\033\\", end="", flush=True)
        flag.unlink()
    time.sleep(.01)
""")

    def send(status):
        temp = s.root / "pending"
        temp.write_text(status)
        temp.replace(flag)
        until(lambda: not flag.exists(), "OSC sent")

    def record(addr="t1"):
        return s.hc("terminal.get", terminal=addr)

    def seen(addr="t1"):
        return record(addr).get("labels", {}).get("herdr.seen")

    def label(value):
        s.hc("terminal.label", terminal="t1", labels={"herdr.seen": value})

    for tag in "RH":
        flag = s.root / (tag + ".osc")
        if tag == "H":
            label("")
            assert seen() is None
        with Terminal(s.corral("--backend", backend(tag)), cols=126, rows=32) as t:
            t.wait_for("HISTORYEND")
            if tag == "R":
                rename(t, "comma", "Window deadbeef")
                rename(t, "shift+4", "Session cafebabe")
                assert s.api("session.view", session_id=s.sid)["windows"][0]["label"] == "Window deadbeef"
                assert s.api("session.list")["sessions"][0]["label"] == "Session cafebabe"
            paste(t, f"exec python3 {probe} {flag}")
            t.wait_for("READYAGENT")
            send("working:id=one,blocked:id=two")
            t.wait_for("! blocked")
            shot(t, tag + "-named")
            if tag == "H":
                assert record()["status"] is None and len(record()["records"]) == 2
            else:
                states = s.api("com.superlogical.terminal.program_status", session_id=s.sid,
                               block_id=s.bid, args={})
                assert "working" in str(states) and "blocked" in str(states), states
            send("idle:id=two")
            t.wait_for("● working")
            send("idle:id=one")
            until(lambda: "● working" not in t.screen(), "working cleared")
            for identity in ([":id=one", ""] if tag == "R" else [":id=one"]):
                for cycle in range(2):
                    send("working" + identity)
                    t.wait_for("● working")
                    prefix(t, "n")
                    t.wait_for("ALTERNATE")
                    send("done" + identity)
                    t.wait_for("✓ done")
                    if cycle == 1:
                        shot(t, tag + ("-named" if identity else "-default") + "-done")
                    prefix(t, "p")
                    t.wait_for("READYAGENT")
                    until(lambda: "✓ done" not in t.screen(), "completion seen")
                    prefix(t, "n")
                    t.wait_for("ALTERNATE")
                    assert "✓ done" not in t.screen()
                    prefix(t, "p")
                    t.wait_for("READYAGENT")
                send("idle" + identity)
            if tag == "H":
                assert record()["turn"] == 0 and seen() is None
            if tag == "R":
                detach(t)
                continue
            t.wait_for("○ idle")
            send("working")
            t.wait_for("● working")
            until(lambda: seen() == "0", "first root agent starts at turn zero")
            prefix(t, "n")
            t.wait_for("ALTERNATE")
            send("done")
            t.wait_for("✓ done")
            assert record()["turn"] == 1 and seen() == "0"
            shot(t, "H-hidden")
            t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[O")
            prefix(t, "p")
            t.wait_for("READYAGENT")
            time.sleep(.25)
            assert seen() == "0"
            prefix(t, "comma")
            t.wait_for("Rename")
            t._remote("send-text", "--bracketed-paste=disable", "--", "\x1b[I")
            time.sleep(.25)
            assert seen() == "0"
            t.key("esc")
            until(lambda: seen() == "1", "first turn looked at")
            t.wait_for("○ idle")
            label("0")
            t.wait_for("✓ done")
            time.sleep(.25)
            assert seen() == "0"
            prefix(t, "n")
            t.wait_for("ALTERNATE")
            prefix(t, "p")
            t.wait_for("READYAGENT")
            until(lambda: seen() == "1", "looked at again")
            label("99")
            send("working,done")
            until(lambda: record()["turn"] == 2, "second turn")
            time.sleep(.25)
            assert seen() == "99" and seen("t3") is None and seen("t2") == "0"
            # A loop of short shell commands lets core see the foreground
            # shell between iterations and clear the status before attachment.
            # Keep a single foreground program through turn zero.
            flag = s.root / "SIBLING"
            s.hc("terminal.send", terminal="t3", text=f"python3 {probe} {flag}")
            send("working")
            until(lambda: record("t3").get("status"), "off-screen agent")
            assert seen("t3") is None
            doc = s.hc("doc.get", name="herdr-app")
            doc["value"]["spaces"][0]["tabs"][0]["root"]["children"].append(
                dict(type="block", id="another", content=dict(terminal="t3")))
            s.hc("doc.set", name="herdr-app", **doc)
            t.wait_for("SIBLING")
            until(lambda: seen("t3") == "0", "visible, unfocused sibling joins at turn zero")
            # Reproduce core's reset on return to the shell inside one
            # debounce interval. The positive root turn survives the reset.
            send("idle,clear")
            until(lambda: seen("t3") == "1", "sibling finished")
            assert record("t3")["status"] is None and record("t3")["turn"] == 1
            assert seen() == "99"
            shot(t, "H-visible-siblings")
            detach(t)


def desktop_focus(s):
    """Use desktop focus on startup. User navigation leaves that document unchanged."""
    doc = s.hc("doc.get", name="herdr-app")
    doc["value"]["active"] = "work"
    space = doc["value"]["spaces"][0]
    space["active"] = "tab1"
    space["tabs"][1]["focused"] = "pane1"
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral(), cols=120, rows=28) as t:
        t.wait_for("ALTERNATE")
        shot(t, "H-active")
        prefix(t, "1")
        t.wait_for("HISTORYEND")
        assert hc_doc(s) == doc["value"]
        detach(t)


def desktop_tab_without_focus(s):
    doc = s.hc("doc.get", name="herdr-app")
    doc["value"]["active"] = "work"
    space = doc["value"]["spaces"][0]
    space["active"] = "tab1"
    # An exited desktop reference before the live pane cannot accept input.
    children = space["tabs"][1]["root"]["children"]
    children.insert(0, dict(type="block", id="gone", content=dict(terminal="t999")))
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral("--backend", "herdr-core"), cols=120, rows=28) as t:
        t.wait_for("ALTERNATE")
        paste(t, "leave alternate")
        until(lambda: "ALTERNATE" not in t.screen(), "the live pane has input focus")
        detach(t)


def desktop_space_without_tab(s):
    doc = s.hc("doc.get", name="herdr-app")
    doc["value"]["active"] = "another"
    spaces = doc["value"]["spaces"]
    spaces.append(dict(id="another", name="Another", tabs=[spaces[0]["tabs"].pop()]))
    s.hc("doc.set", name="herdr-app", **doc)
    with Terminal(s.corral("--backend", "herdr-core"), cols=120, rows=28) as t:
        t.wait_for("ALTERNATE")
        assert "Another / Alt" in t.screen()
        detach(t)


def agent_directory(s, tag):
    """An exiting foreground agent clears its mark. New shells inherit its parent's cwd."""
    project = s.root / "project with spaces"
    project.mkdir()
    status = s.root / "status.py"
    status.write_text(r'''import os, time
os.write(1, b"\033]7501;state=working:app=claude\033\\")
time.sleep(1.7)
''')
    with Terminal(s.corral("--backend", backend(tag)), cols=126, rows=32) as t:
        t.wait_for("HISTORYEND")
        paste(t, f"cd '{project}'; python3 {status}; echo FINISHED")
        t.wait_for("● working")
        shot(t, tag + "-working")
        t.wait_for("│FINISHED")
        until(lambda: "● working" not in t.screen(), "agent marker removed on exit")
        shot(t, tag + "-removed")
        if tag == "H":
            until(lambda: (s.hc("terminal.get", terminal="t1").get("foreground") or {}).get("cwd")
                  == str(project), "core observed the shell directory")
        # One write forces the split to follow immediately, before the new
        # shell necessarily has a foreground process in the server model.
        paths = [s.root / f"cwd{i}" for i in range(2)]
        t._remote("send-text", "--bracketed-paste=disable", "--",
                  f"\x02cpwd > {paths[0]}\r\x02%pwd > {paths[1]}\r")
        for path in paths:
            until(lambda: path.exists() and path.stat().st_size, "new shell cwd")
            assert path.read_text().strip() == str(project), path.read_text()
        detach(t)


def agent_h(s):
    agent_directory(s, "H")


def agent_r(s):
    agent_directory(s, "R")


def outer_effects(s):
    """Check the bytes reaching kitty, even for events invisible in text dumps."""
    import shlex

    if not shutil.which("script"):
        print("SKIP outer effects require util-linux script")
        return
    wrapper = s.root / "kitty"
    wrapper.write_text('#!/bin/sh\nexec ' + shlex.quote(shutil.which("kitty")) +
                       ' -o cursor_shape=beam "$@"\n')
    wrapper.chmod(0o700)
    emit = s.root / "report.py"
    emit.write_text(r'''import os
os.write(1, b"\a\a\a\033[2 q\033]8;;mailto:me@example.org\033\\MAIL\033]8;;\033\\"
            b"\033]8;;file:///tmp/private\033\\FILE\033]8;;\033\\\n")
''')
    for tag in "HR":
        record = s.root / (tag + ".tty")
        cmd = shlex.join(map(str, s.corral("--backend", backend(tag))))
        env = {"PATH": str(s.root) + ":" + os.environ["PATH"]}

        def effects():
            # Kitty's OSC 66 width markers use BEL as a terminator.
            tty = re.sub(rb"\x1b\][^\x07\x1b]*\x07", b"", record.read_bytes())
            return tty.count(b"\x07"), re.findall(rb"\x1b\[(\d*) q", tty)

        with Terminal(["script", "-qefc", cmd, record], cols=126, rows=32, env=env) as t:
            t.wait_for("HISTORYEND")
            shot(t, tag + "-beam")
            assert effects() == (0, []), effects()
            paste(t, f"python3 {emit}")
            t.wait_for("MAILFILE")
            shot(t, tag + "-block")
            assert effects() == (1, [b"2"]), effects()
            ansi = t._remote("get-text", "--ansi")
            assert "mailto:me@example.org" in ansi and "file:///tmp/private" not in ansi
            time.sleep(.3)
            paste(t, r"printf '\007\033[0 q'")
            until(lambda: effects() == (2, [b"2", b"0"]), "bell and default cursor")
            detach(t)
            assert effects() == (2, [b"2", b"0", b"0"]), effects()


def isolated(check):
    with private() as s:
        seed(s)
        try:
            check(s)
        finally:
            if (s.root / "XDG_STATE_HOME/corral/corral.log").exists():
                (OUT / (check.__name__ + ".log")).write_text(s.log())


def main():
    global OUT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=HERE / "artifacts/servers")
    parser.add_argument("--ssh", action="store_true", help="also test forwarding via throwaway localhost sshd")
    parser.add_argument("--regressions", action="store_true", help="run the independent close, size, input and freeze checks")
    parser.add_argument("--latency", action="store_true", help="run ordinary flows at 50 and 200 ms RTT, optionally via --ssh")
    parser.add_argument("--pastes", action="store_true", help="zsh, bash and Vim at 0, 200 and 800 ms RTT")
    args = parser.parse_args()
    if not HC or not REX:
        print("SKIP corral_servers requires both herdr-core and rex on PATH")
        return
    OUT = args.out.resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    cases = [
        rex_last, rex_empty, exit_race, exit_last, exit_record, minimized, distinct_sessions, rename_replaced, rex_paste_limit,
        desktop_focus, desktop_tab_without_focus, desktop_space_without_tab,
        outer_effects, agent_h, agent_r,
        frozen_rex, frozen, owner_redraw, resize_h, resize_r, interrupt_h, interrupt_r, nvim_case,
        split_h, split_r, pressure_h, pressure_r,
        focus_cases, rapid_cases, input_cases, edits, rex_drag, drag_feedback, close_on_exit,
        nvim_focus, first_focus_loss, close_churn, unknown_containers, rex_close_tab, rex_close_session, named_agents,
        incarnations, colors, snapshot_links_and_crop, stream_loss, creation_tokens, layered, two_creators,
    ] if args.regressions else [live, mutations, recovery]
    if args.pastes:
        cases = [paste_detach] + [paste_matrix(tag, ms, app)
                                for ms in [800, 200, 0] for tag in "RH"
                                for app in ["zsh", "bash", "vim"]]
    elif args.latency:
        if args.ssh and (not shutil.which("sshd") or os.getuid() == 0):
            print("SKIP --latency --ssh requires sshd and an ordinary user")
            return
        cases = [delayed(tag, ms, args.ssh) for ms in [200, 50] for tag in "HR"]
    elif args.ssh:
        cases.extend([localhost_ssh, ssh_failures])
    with ThreadPoolExecutor(max_workers=4) as pool:
        jobs = [pool.submit(isolated, case) for case in cases]
    failures = []
    for case, job in zip(cases, jobs):
        if error := job.exception():
            error.add_note(case.__name__)
            failures.append(error)
    if failures:
        raise ExceptionGroup("Server checks", failures)
    print("PASS", OUT)


if __name__ == "__main__":
    main()
