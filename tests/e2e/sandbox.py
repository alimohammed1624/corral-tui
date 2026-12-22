"""Linux process supervisor for harness.py. EOF on stdin ends the session."""
import ctypes
import json
import os
from pathlib import Path
import select
import signal
import struct
import subprocess
import sys
import tempfile


def environment(root):
    env = dict(PATH=os.environ["PATH"], LANG="C.UTF-8", SHELL="/bin/sh",
               HOME=str(root), TMPDIR=str(root), TMUX_TMPDIR=str(root),
               XAUTHORITY=str(root / "auth"), LIBGL_ALWAYS_SOFTWARE="1",
               DBUS_SESSION_BUS_ADDRESS=f"unix:path={root}/no-bus")
    for key in ("CONFIG_HOME", "DATA_HOME", "STATE_HOME", "CACHE_HOME", "RUNTIME_DIR"):
        path = root / key.lower()
        path.mkdir(mode=0o700)
        env["XDG_" + key] = str(path)
    # Xauthority FamilyWild with empty display number works before -displayfd
    # assigns the display. The file and random cookie are unique to this run.
    fields = (b"", b"", b"MIT-MAGIC-COOKIE-1", os.urandom(16))
    (root / "auth").write_bytes(b"\xff\xff" + b"".join(
        struct.pack(">H", len(v)) + v for v in fields))
    return env


def reap_tree():
    # Only our unreaped direct children can be listed here. Killing a parent
    # reparents its children to this subreaper, even across setsid/double fork.
    children = Path(f"/proc/self/task/{os.getpid()}/children")
    while True:
        for pid in children.read_text().split():
            os.kill(int(pid), signal.SIGKILL)
        try:
            os.waitpid(-1, 0)
        except ChildProcessError:
            return


def serve(root, log):
    env = environment(root)
    x = subprocess.Popen(["Xvfb", "-displayfd", "1", "-auth", env["XAUTHORITY"],
                          "-nolisten", "tcp", "-noreset", "-dpi", "96",
                          "-screen", "0", "2560x1600x24"], env=env,
                         stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=log)
    try:
        if not select.select([x.stdout], [], [], 8)[0]:
            raise TimeoutError("Xvfb startup")
        env["DISPLAY"] = ":" + str(int(x.stdout.readline()))
        print(json.dumps(env), flush=True)
        line = sys.stdin.readline()
        if not line:
            return
        args, extra = json.loads(line)
        kitty = subprocess.Popen(args, env=env | extra, stdin=subprocess.DEVNULL,
                                 stdout=log, stderr=log)
        sys.stdin.read()
        if kitty.poll() is None:
            kitty.terminate()
            try:
                kitty.wait(timeout=0.6)
            except subprocess.TimeoutExpired:
                kitty.kill()
                kitty.wait()
    finally:
        # Give Xvfb time to unlink its lock and socket before reaping orphans.
        x.terminate()
        try:
            x.wait(timeout=2)
        except subprocess.TimeoutExpired:
            x.kill()
            x.wait()
        reap_tree()


if __name__ == "__main__":
    PR_SET_CHILD_SUBREAPER = 36
    if ctypes.CDLL(None).prctl(PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0):
        raise RuntimeError("cannot supervise session descendants")
    with tempfile.TemporaryDirectory(prefix="corral-", dir="/tmp") as tmp:
        with open(Path(tmp) / "kitty.log", "wb") as output:
            serve(Path(tmp), output)
