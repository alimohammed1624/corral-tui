"""Real kitty and two isolated servers. Build corral first, then run this file."""
import argparse
from concurrent.futures import ThreadPoolExecutor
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
    # A separate X11 key event can overtake kitty remote control. Deliver the
    # bracketed paste and Return as adjacent bytes in a single PTY write.
    t._remote("send-text", "--bracketed-paste=disable", "--",
              "\x1b[200~" + command + "\x1b[201~\r")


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
        close(t, "x")
        until(lambda: not tabs(), "space retained without tabs")
        prefix(t, "c")
        until(lambda: len(tabs()) == 1, "reuse empty space")
        t.wait_for("1 shell")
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
    paste(t, f"python3 {HERE / 'graphics.py'}")
    t.wait_for("Images ready", timeout=15)
    path = shot(t, tag + "-graphics")
    for color in ("#ef325b", "#16cd91", "#456bfa"):
        assert contains_color(path, color, tolerance=2), path
    prefix(t, "n")
    t.wait_for("ALTERNATE")
    prefix(t, "p")
    t.wait_for("Images ready")
    path = shot(t, tag + "-cached")
    for color in ("#ef325b", "#16cd91", "#456bfa"):
        assert contains_color(path, color, tolerance=2), path
    t.key("q")
    time.sleep(.2)
    n = s.log().count("Connected")
    prefix(t, "shift+r")
    until(lambda: s.log().count("Connected") > n, "manual reconnect")
    t.wait_for("Images ready")
    path = shot(t, tag + "-reattach")
    for color in ("#ef325b", "#16cd91"):
        assert contains_color(path, color, tolerance=2) == (tag == "R"), path
    assert not contains_color(path, "#456bfa", tolerance=2), path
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
    def column(label):
        return next(line.index(label) for line in screen.splitlines() if label in line)
    assert column("MIXED3") < column("MIXED2")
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
    children[-1]["content"] = dict(future_view={"complex": True})
    replace(changed)
    time.sleep(.2)
    assert "HISTORYEND" in t.screen() and "Hseed" in t.screen()
    # One opaque block in this tab and one hidden, desktop-only tab.
    changed["spaces"][0]["tabs"].append(dict(id="hidden", name="extra", root=dict(
        id="viewer", type="block", content=dict(mod="editor"))))
    replace(changed)
    time.sleep(.15)
    prefix(t, "shift+x")
    t.wait_for("2 desktop-only")
    shot(t, "H-space-warning")
    t.key("y")
    t.wait_for("future_view")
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

    w, h = t.cell
    until(lambda: abs(widths()["t1"] + 2 - 400/w) < 2 and widths()["t3"] > 30, "pixel shares")
    shot(t, "H-pixel")
    version = s.hc("doc.get", name="herdr-app")["version"]
    divider = t.screen().splitlines()[1].index("┐┌") + 1
    args = ["mousemove", "--window", t.window, divider*w, 7*h, "mousedown", "1"]
    for x in range(66, 87):
        args += ["mousemove", "--window", t.window, x*w, 7*h]
    t._x(*args, "mouseup", "1")
    until(lambda: s.hc("doc.get", name="herdr-app")["version"] > version, "one drag edit")
    time.sleep(.2)
    edited = s.hc("doc.get", name="herdr-app")
    assert edited["version"] == version + 1, edited
    sized = edited["value"]["spaces"][0]["tabs"][0]["root"]["children"]
    assert abs(sized[0]["size"]["px"] - 62*w) < 2*w and sized[1]["size"]["weight"] == 2, sized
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
    args = parser.parse_args()
    if not HC or not REX:
        print("SKIP corral_servers requires both herdr-core and rex on PATH")
        return
    OUT = args.out.resolve()
    OUT.mkdir(parents=True, exist_ok=True)
    cases = [frozen_rex, frozen, focus_cases, rapid_cases, input_cases, edits, close_on_exit] if args.regressions else [
        live, mutations, recovery]
    if args.ssh:
        cases.append(localhost_ssh)
    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(isolated, cases))
    print("PASS", OUT)


if __name__ == "__main__":
    main()
