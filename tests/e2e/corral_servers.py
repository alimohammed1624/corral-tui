"""Real kitty and two isolated servers. Build corral first, then run this file."""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import shutil
import socket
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
                   TERM="xterm-256color", HC_SESSION="private", REX_AUTOSTART="0")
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

    def corral(self, *args):
        return [*self.env, "HC_SOCKET=" + str(self.core), "REX_SERVER=" + self.uri,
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


def shot(t, name):
    t.settle()
    path = t.screenshot(OUT / (name + ".png"))
    path.with_suffix(".txt").write_text(t.screen())
    return path


def paste(t, command):
    t._remote("send-text", "--bracketed-paste=enable", "--", command)
    t.key("enter")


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
    time.sleep(.35)
    rename(t, "shift+4", tag + "work")
    work = until(lambda: next((x for x in sessions() if x.get("label" if rex else "name") == tag + "work"), None), "session label")

    def tabs():
        if rex:
            return s.api("session.view", session_id=work["session_id"])["windows"]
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
    time.sleep(.25)
    rename(t, "comma", tag + "tab")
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
        assert tabs()[-1]["root"]["children"][0]["children"][0]["type"] == "column"
    time.sleep(.25)
    close(t, "shift+7")
    until(lambda: len(tabs()) == 1, "close tab")
    switch(t, tag + "work")
    if not rex:
        prefix(t, "c")
        until(lambda: len(tabs()) == 2, "extra tab")
        time.sleep(.25)
        close(t, "x")
        until(lambda: len(tabs()) == 1, "last pane removes tab")
        switch(t, "Hwork")
        close(t, "x")
        until(lambda: not tabs(), "space retained without tabs")
        prefix(t, "c")
        until(lambda: len(tabs()) == 1, "reuse empty space")
        time.sleep(.25)
    close(t, "shift+x")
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
    for state in ("working", "blocked"):
        line(t, "printf '\\033]7501;state=" + state + ":app=test\\033\\\\'; read answer")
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
    paste(t, f"python3 {HERE / 'graphics.py'}")
    t.wait_for("Images ready")
    path = shot(t, tag + "-graphics")
    for color in ("#ef325b", "#16cd91", "#456bfa"):
        assert contains_color(path, color, tolerance=2), path
    t.key("q")
    time.sleep(.2)
    n = s.log().count("Connected")
    prefix(t, "shift+r")
    until(lambda: s.log().count("Connected") > n, "manual reconnect")
    time.sleep(.35)
    line(t, "echo RECONNECTED" + tag)
    t.wait_for("│RECONNECTED" + tag)


def simultaneous(t, s):
    print("second client", flush=True)
    switch(t, "Rseed")
    line(t, "echo OWNER")
    t.wait_for("│OWNER")
    first = size(s)
    assert first["columns"] == 88 and first["owner"]
    with Terminal(s.corral("--backend", "rex"), cols=75, rows=16) as other:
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
    with Terminal(s.corral("--backend", "herdr-core"), cols=75, rows=16) as other:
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
    assert screen.index("MIXED3") < screen.index("MIXED2")
    shot(t, "mixed")
    prefix(t, "o")
    time.sleep(.15)
    assert hc_doc(s) == doc["value"]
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
        t.wait_for("session 1")
        s.stop_rex()
        t.wait_for("○ rex")
        switch(t, "Hseed")
        line(t, "echo SURVIVED")
        t.wait_for("│SURVIVED")
        s.start_rex()
        t.wait_for("● rex", timeout=16)
        shot(t, "reconnected")
        detach(t)


def localhost_ssh(s):
    """Optional Linux check using a private loopback-only sshd, never ~/.ssh."""
    print("localhost SSH", flush=True)
    daemon = shutil.which("sshd")
    if not daemon or os.getuid() == 0:
        print("SKIP localhost SSH requires sshd and an ordinary user")
        return
    d = s.root
    for name in ("host", "client"):
        s.command("/usr/bin/ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", d / name)
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        port = probe.getsockname()[1]
    # StrictModes rejects the world-writable /tmp ancestor. All keys live
    # in a unique mode-0700 directory. The server allows no shell sessions.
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
MaxSessions 0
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
    config = d / "XDG_CONFIG_HOME/corral/config.toml"
    config.parent.mkdir(exist_ok=True)
    config.write_text(f'''backends = ["viaH=herdr-core", "viaR=rex"]
[sockets]
viaH = "{s.core}"
viaR = "{s.rex}"
[ssh]
viaH = "loop"
''')
    process = subprocess.Popen([*s.env, daemon, "-D", "-e", "-f", d / "sshd_config"], cwd=d)
    try:
        until(lambda: process.poll() is not None or (d / "pid").exists(), "sshd startup")
        assert process.poll() is None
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
    finally:
        config.unlink()
        process.terminate()
        process.wait(timeout=5)


def main():
    global OUT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=HERE / "artifacts/servers")
    parser.add_argument("--ssh", action="store_true", help="also test forwarding via throwaway localhost sshd")
    args = parser.parse_args()
    if not HC or not REX:
        print("SKIP corral_servers requires both herdr-core and rex on PATH")
        return
    OUT = args.out.resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    with private() as s:
        seed(s)
        try:
            with Terminal(s.corral(), cols=114, rows=32) as t:
                try:
                    t.wait_for("Rseed")
                    t.wait_for("Hseed")
                    t.wait_for("Unplaced")
                    assert size(s, s.ralt)["desired"] == []
                    hidden = s.hc("terminal.list")["terminals"]
                    assert any(b["cols"] == 65 and b["rows"] == 17 for b in hidden)
                    for tag in "HR":
                        terminal_checks(t, s, tag)
                    simultaneous(t, s)
                    for rex in (False, True):
                        operations(t, s, rex)
                    heavy(t)
                    mixed_layout(t, s)
                    switch(t, "Unplaced")
                    line(t, "echo UNPLACED")
                    t.wait_for("│UNPLACED")
                    shot(t, "unplaced")
                    detach(t)
                except BaseException:
                    print(t.screen())
                    raise
            assert len(s.hc("terminal.list")["terminals"]) == 3
            assert len(s.api("session.view", session_id=s.sid)["windows"]) == 2
            if args.ssh:
                localhost_ssh(s)
            recovery(s)
        finally:
            if (s.root / "XDG_STATE_HOME/corral/corral.log").exists():
                (OUT / "connections.log").write_text(s.log())
    print("PASS", OUT)


if __name__ == "__main__":
    main()
