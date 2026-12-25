"""Drive the settings menu through tmux with private servers and sshd.

Needs tmux, sshd, herdr-core and rex, but no X display. Build corral first.
"""
import argparse
from contextlib import contextmanager
from pathlib import Path
import re
import shutil
import socket
import subprocess
import time
import tomllib

from corral_servers import private, sshd, until


class Tmux:
    """One private tmux server with a real PTY, never the user's own."""

    count = 0

    def __init__(self, s, args, *, cols=100, rows=32, out=None):
        self.s, self.args, self.out = s, list(map(str, args)), out
        self.cols, self.rows = cols, rows
        # A server that was just told to exit can still hold the old socket.
        Tmux.count += 1
        self.socket = s.root / f"tmux{Tmux.count}"

    def run(self, *args):
        return subprocess.run(["tmux", "-S", str(self.socket), "-f", "/dev/null", *args],
                              capture_output=True, text=True, check=True, timeout=8).stdout

    def __enter__(self):
        self.run("new-session", "-d", "-x", str(self.cols), "-y", str(self.rows), *self.args)
        self.run("set", "-g", "remain-on-exit", "on")
        self.run("set", "-g", "mouse", "on")
        return self

    def __exit__(self, *_):
        self.run("kill-server")

    def screen(self, *args):
        return self.run("capture-pane", "-p", *args)

    def wait(self, text, timeout=15, absent=False):
        try:
            until(lambda: (text in self.screen()) != absent, text, timeout)
        except TimeoutError:
            raise AssertionError(f"{'still' if absent else 'no'} {text!r} in\n{self.screen()}") from None

    def key(self, *keys):
        for key in keys:
            self.run("send-keys", key)

    def type(self, text):
        self.run("send-keys", "-l", text)

    def menu(self):
        self.key("C-b", "m")
        self.wait("Settings ·")

    def selected(self, rows=None):
        rows = rows or self.screen("-e").splitlines()
        return next((i for i, r in enumerate(rows) if selected(r)), None)

    def choose(self, label):
        """Move with the arrow keys until this row is highlighted, then press Enter."""
        self.wait(f"│ {label}")
        for _ in range(30):
            rows = self.screen("-e").splitlines()
            at = next((i for i, r in enumerate(rows) if f"│ {label}" in plain(r)), None)
            here = self.selected(rows)
            if at is None or here is None:
                time.sleep(.05)  # Between two frames.
                continue
            if at == here:
                return self.key("Enter")
            self.key("Down" if at > here else "Up")
            # Other parts of the screen can change first. Wait for this key alone.
            until(lambda: self.selected() not in (None, here), "selection moves")
        raise AssertionError(label)

    def shot(self, name):
        if self.out:
            (self.out / f"{name}.txt").write_text(self.screen())
            (self.out / f"{name}.ansi").write_text(self.screen("-e"))


@contextmanager
def stale(s):
    """A killed server's socket, which the lookup must skip for the live one."""
    path = s.root / "stale.sock"
    with socket.socket(socket.AF_UNIX) as dead:
        dead.bind(str(path))
    yield path


def plain(row):
    return re.sub(r"\x1b\[[0-9;:]*m|\x1b\(B|[\x0e\x0f]", "", row)


def selected(row):
    """The menu row in reverse video, not a highlighted sidebar row."""
    return re.search(r"│(\x1b\[[0-9;:]*m)* (\x1b\[[0-9;:]*m)*\x1b\[([0-9:]+;)*7[;m]", row) is not None


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", type=Path)
    out = parser.parse_args().out
    if out:
        out.mkdir(parents=True, exist_ok=True)
    with private() as s, stale(s) as old, sshd(s, 0, sessions=True, rex=old):
        home = s.root / "HOME/.ssh"
        home.mkdir(mode=0o700)
        (home / "config").write_text("Host loop\nHost nowhere\nHost *\n")
        with (s.root / "ssh_config").open("a") as f:
            # Refused on loopback. Never look the name up on a real network.
            f.write("Host nowhere\n HostName 127.0.0.1\n Port 1\n")
        config = s.root / "XDG_CONFIG_HOME/corral/config.toml"
        saved = lambda: tomllib.loads(config.read_text())
        args = s.corral()
        # A private copy, so that a build at the same time cannot replace it.
        binary = s.root / "corral-under-test"
        shutil.copy2(args[args.index("--log") - 1], binary)
        args[args.index("--log") - 1] = binary
        args[args.index("PATH=/usr/bin:/bin")] = f"PATH={s.root}:/usr/bin:/bin"
        with Tmux(s, args, out=out) as t:
            t.wait("● herdr-core")
            t.wait("● rex")
            t.shot("start")

            # Add a remote Rex by picking it from the SSH config.
            t.menu()
            t.shot("menu")
            t.choose("+ Add a machine")
            t.wait("ssh loop")
            assert "ssh *" not in t.screen()
            t.shot("pick")
            t.choose("ssh loop")
            t.wait("loop (automatic)")
            t.key("Enter")  # Test connection is already selected.
            t.wait("✓ Connected to rex")
            t.shot("tested")
            t.choose("Save")
            t.wait("Restart Corral to apply")
            assert saved()["ssh"] == {"loop": "loop"}, saved()
            t.shot("saved")
            t.key("r")
            t.wait("● rex · loop")
            t.wait("● rex")
            t.shot("connected")
            print("added, tested and connected a remote Rex without naming its socket")

            # The same host can also provide herdr-core.
            t.menu()
            t.choose("+ Add a machine")
            t.choose("ssh loop")
            t.choose("Server")
            t.choose("Test connection")
            t.wait("✓ Connected to herdr-core")
            t.choose("Save")
            t.wait("Restart Corral to apply")
            t.key("r")
            t.wait("● herdr · loop")
            print("found a remote herdr-core on the same host")

            # A host that fails explains why, and can still be removed.
            t.menu()
            t.choose("+ Add a machine")
            t.choose("ssh nowhere")
            t.key("Enter")
            t.wait("✗ SSH")
            t.wait("cannot answer SSH prompts")
            t.shot("failed")
            t.key("Escape")
            for name in ("loop-herdr", "loop"):
                t.choose(name + " ")
                t.wait("Edit machine")
                t.choose("Remove this machine")
                t.wait("Remove " + name)
                t.choose("Yes, remove")
                t.wait("Settings ·")
            assert saved()["backends"] == ["herdr-core", "rex"], saved()
            t.key("r")
            t.wait("● rex · loop", absent=True)
            t.wait("● rex")
            print("explained a failing host and removed both machines")

            # An explicit path without a server behind it names that path.
            t.menu()
            t.choose("+ Add a machine")
            t.choose("ssh loop")
            t.key("Up")
            t.type("/no/such.sock")
            t.wait("/no/such.sock▏")
            t.choose("Test connection")
            t.wait("✗ rex does not answer at /no/such.sock")
            for kind, path in (("rex", s.core), ("herdr-core", s.rex)):
                t.key("Up")
                if kind == "herdr-core":
                    t.key("Up", "Enter", "Down")  # Server type
                t.key("C-u")
                t.type(str(path))
                t.wait("▏")
                t.choose("Test connection")
                t.wait(f"✗ Another kind of server answers here, not {kind}")
            t.key("Escape", "Escape")

            # A restart takes the SSH client of an unfinished test with it.
            wrapper = s.root / "ssh"
            real = wrapper.read_text()
            wrapper.write_text("#!/bin/sh\nexec sleep 98765\n")
            t.menu()
            t.choose("+ Add a machine")
            t.choose("ssh loop")
            t.choose("Test connection")
            t.wait("Connecting…")
            pid = int(t.run("display", "-p", "#{pane_pid}"))
            tree = lambda: subprocess.run(["ps", "--ppid", str(pid), "-o", "args="],
                                          capture_output=True, text=True).stdout
            until(lambda: "98765" in tree(), "hanging test")
            t.choose("Save")
            t.wait("Restart Corral to apply")
            until(lambda: "98765" not in tree(), "test stopped on leaving the form")
            wrapper.write_text(real)
            t.key("r")
            t.wait("● rex · loop")
            assert "defunct" not in tree(), tree()
            t.menu()
            t.choose("loop ")
            t.choose("Remove this machine")
            t.choose("Yes, remove")
            t.wait("Restart Corral to apply")
            # An upgrade can remove the file under a running program.
            binary.rename(s.root / "moved")
            t.key("r")
            t.wait("● rex · loop", absent=True)
            t.wait("● rex")
            # Or still be writing the new one.
            t.menu()
            t.choose("Write a log file")
            t.choose("Check for updates")
            t.choose("+ Add a machine")
            t.choose("ssh loop")
            t.choose("Save")
            t.wait("Restart Corral to apply")
            shutil.copy2(s.root / "moved", binary)
            with binary.open("r+b"):
                t.key("r")
                t.wait("● rex · loop")
            t.menu()
            t.choose("loop ")
            t.choose("Remove this machine")
            t.choose("Yes, remove")
            t.wait("Restart Corral to apply")
            t.key("r")
            t.wait("● rex · loop", absent=True)
            print("left no SSH client behind and restarted without its file")

            # Appearance changes show at once and survive a new start.
            t.menu()
            t.choose("Sidebar  ")
            t.wait("hidden")
            t.choose("Accent color")
            t.wait("blue")
            t.choose("Prefix key")
            t.key("C-a")
            t.wait("Ctrl-a")
            t.shot("appearance")
            t.key("Escape")
            t.wait("Settings ·", absent=True)
            t.key("C-a", "d")
            until(lambda: "Pane is dead" in t.screen(), "detach")
        assert (saved()["sidebar"], saved()["accent"], saved()["prefix"]) == (False, "blue", "ctrl-a")
        # A machine named only by options, whose reason is longer than its row.
        extra = ["--backend", "rex,only=rex", "--ssh", "only=loop", "--socket",
                 "only=/no/such/directory/with/a/long/name/server.sock"]
        with Tmux(s, [*args, *extra], cols=40, rows=14, out=out) as t:
            t.wait("Ctrl-a")
            t.key("C-a", "m")
            t.wait("Settings ·")
            t.key("Down", "Down")
            t.wait("only · rex does not")
            t.wait("server.sock · retrying")
            t.shot("option-only")
        print("explained a machine that exists only on the command line")
        with Tmux(s, args, out=out) as t:
            t.wait("Ctrl-a")
            assert "● rex" not in t.screen()
            t.shot("no-sidebar")
            t.key("C-a", "b")
            t.wait("● rex")
        print("kept the hidden sidebar, accent and prefix across a new start")


if __name__ == "__main__":
    main()
