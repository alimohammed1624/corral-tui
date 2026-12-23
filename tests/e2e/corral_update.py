"""Run with python3 tests/e2e/corral_update.py [--out DIR].

Build disposable debug binaries (offline Cargo cache required). Serve only on
loopback. Private server and kitty prerequisites are the same as corral_servers.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess
import tarfile
import tempfile
from threading import Thread
import time

from corral_servers import prefix, private, seed, until
from harness import Terminal

ROOT = Path(__file__).resolve().parents[2]
TARGET = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target")).resolve() / "update-test"
NAME = f"corral-{platform.machine()}-unknown-linux-musl"
ASSET = NAME + ".tar.gz"
CURRENT = re.search(r'^version = "(.+)"', (ROOT / "Cargo.toml").read_text(), re.M)[1]
NEXT = f"{int(CURRENT.split('.')[0]) + 1}.0.0"


def builds(root):
    # Real versions and --version checks, with no test code in release builds.
    source = root / "src"
    source.mkdir()
    for folder in ("src", "crates"):
        shutil.copytree(ROOT / folder, source / folder, copy_function=shutil.copy,
                        ignore=shutil.ignore_patterns("target"))
    for name in ("Cargo.toml", "Cargo.lock"):
        shutil.copy(ROOT / name, source / name)
    env = dict(os.environ, CARGO_TARGET_DIR=str(TARGET), CARGO_PROFILE_DEV_DEBUG="0")
    env.pop("CORRAL_RELEASE", None)
    for name in ("cargo", CURRENT, NEXT):
        if name == NEXT:
            for file in ("Cargo.toml", "Cargo.lock"):
                p = source / file
                key = f'name = "corral"\nversion = "{CURRENT}"'
                assert key in p.read_text()
                p.write_text(p.read_text().replace(key, key.replace(CURRENT, NEXT)))
        if name != "cargo":
            env["CORRAL_RELEASE"] = "1"
        subprocess.run(["cargo", "build", "--quiet", "--offline", "--locked"],
                       cwd=source, env=env, check=True)
        shutil.copy(TARGET / "debug/corral", root / name)


def package(binary):
    data = io.BytesIO()
    with tarfile.open(fileobj=data, mode="w:gz", compresslevel=1, format=tarfile.GNU_FORMAT) as tf:
        tf.add(binary, arcname=NAME + "/corral")
    return data.getvalue()


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def do_GET(self):
        server = self.server
        server.requests.append((self.path, dict(self.headers)))
        if self.path == "/latest":
            tag = server.version
            time.sleep(server.delay)
            if server.redirect:
                self.send_response(302)
                self.send_header("Location", f"/releases/tag/v{tag}")
                self.end_headers()
                return
            data = json.dumps({"tag_name": "v" + tag}).encode()
        else:
            _, folder, version, asset = self.path.split("/")
            if folder != "download" or version[1:] not in server.files or server.failure == "missing" and asset == ASSET:
                self.send_error(404)
                return
            archive = server.files[version[1:]]
            if server.failure == "truncated":
                archive = archive[:len(archive) // 2]
            elif server.failure == "wrong version":
                archive = server.files[CURRENT]
            if asset == "SHA256SUMS":
                checksum = hashlib.sha256(archive).hexdigest() if server.failure != "checksum" else "0" * 64
                data = f"{checksum}  {ASSET}\n".encode()
            else:
                assert asset == ASSET
                data = archive
        self.send_response(200)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        try:
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass


@contextmanager
def releases(root):
    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        server.files = {v: package(root / v) for v in (CURRENT, NEXT)}
        server.requests = []
        server.version = NEXT
        server.redirect = False
        server.delay = 0
        server.failure = None
        Thread(target=server.serve_forever, daemon=True).start()
        try:
            yield server
        finally:
            server.shutdown()


def cli(root, server):
    env = dict(PATH="/usr/bin:/bin", HOME=str(root), HC_SOCKET=str(root / "hc.sock"),
               REX_SERVER=f"unix://{root}/rex.sock", CORRAL_TEST_UPDATE_PORT=str(server.server_port))
    for key in ("STATE_HOME", "CONFIG_HOME", "RUNTIME_DIR", "DATA_HOME", "CACHE_HOME"):
        env["XDG_" + key] = str(root / key)
    exe = root / ".local/bin/corral"
    link = root / "link"
    link.symlink_to(exe)

    def run(*args, code=0, **extra):
        p = subprocess.run(["env", "-i", *(f"{k}={v}" for k, v in (env | extra).items()), *args],
                           text=True, capture_output=True, timeout=15)
        assert p.returncode == code, (args, p.returncode, p.stdout, p.stderr)
        return p.stdout + p.stderr

    def install(version, shell="dash", code=0, **extra):
        base = f"http://127.0.0.1:{server.server_port}/download/v{version}"
        return run(shell, ROOT / "install.sh", code=code, CORRAL_DOWNLOAD_BASE=base, **extra)

    fake = root / "fake"
    fake.mkdir()
    (fake / "uname").write_text("#!/bin/sh\necho unsupported\n")
    (fake / "uname").chmod(0o755)
    assert "cargo install" in install(NEXT, PATH=f"{fake}:/usr/bin:/bin", code=1)
    assert "export PATH" in install(NEXT)
    assert NEXT in run(link, "--version")
    old = exe.stat().st_ino
    install(NEXT, "bash")
    assert exe.stat().st_ino != old
    install(CURRENT, CORRAL_VERSION=CURRENT)
    assert CURRENT in run(link, "--version")
    assert "cargo install" in run(root / "cargo", "update", code=1)
    assert not any(path == "/latest" for path, _ in server.requests)
    run(link, "check-update", "extra", code=2)
    run(link, "update", "extra", code=2)
    run(link, "check-update", code=100, CI="1")
    assert server.requests[-1][1] == {"Host": f"127.0.0.1:{server.server_port}", "User-Agent": f"corral/{CURRENT}"}
    server.redirect = True
    run(link, "check-update", code=100)
    for version in (CURRENT, "0.0.0", NEXT + "-rc.1"):
        server.version = version
        run(link, "check-update")
        run(link, "update")
        assert CURRENT in run(link, "--version")
    server.version = NEXT
    old = exe.stat().st_ino
    for failure in ("checksum", "missing", "truncated", "wrong version"):
        server.failure = failure
        install(NEXT, CORRAL_VERSION=f"v{NEXT}", code=1)
        assert "install.sh | sh" in run(link, "update", code=1)
        assert exe.stat().st_ino == old and CURRENT in run(link, "--version")
    server.failure = None
    exe.parent.chmod(0o555)
    try:
        install(NEXT, code=1)
        assert "cannot write" in run(link, "update", code=1)
    finally:
        exe.parent.chmod(0o755)
    assert list(exe.parent.iterdir()) == [exe]
    server.requests.clear()
    server.delay = .25
    with ThreadPoolExecutor(2) as pool:
        results = list(pool.map(lambda _: run(link, "update"), range(2)))
    assert all(NEXT in result for result in results)
    assert link.is_symlink() and NEXT in run(link, "--version")
    assert sum(path.endswith(ASSET) for path, _ in server.requests) == 1
    server.delay = 6
    start = time.monotonic()
    run(link, "check-update", code=1)
    assert time.monotonic() - start < 4
    run(link, "check-update", code=1, CORRAL_TEST_UPDATE_PORT="0")
    server.delay = 0
    print("Installer, CLI, failures, symlink and competing updates passed", flush=True)


def demo(root, server):
    port = str(server.server_port)
    exe = root / CURRENT
    server.requests.clear()
    for case in ("flag", "CORRAL_NO_UPDATE_CHECK", "CI", "config"):
        env = dict(CORRAL_TEST_UPDATE_PORT=port)
        cmd = [exe, "--demo"]
        if case == "flag":
            cmd.append("--no-update-check")
        elif case == "config":
            cmd = ["sh", "-c", 'mkdir -p "$XDG_CONFIG_HOME/corral"; echo "update_check = false" '
                   '> "$XDG_CONFIG_HOME/corral/config.toml"; exec "$@"', "sh", *cmd]
        else:
            env[case] = "1"
        with Terminal(cmd, env=env) as t:
            t.wait_for("@demo")
            prefix(t, "shift+u")
            t.type("echo OK$((1+2))")
            t.key("enter")
            t.wait_for("OK3")
            assert not server.requests and "is available" not in t.screen()
    for mode in ("offline", "slow"):
        server.delay = 8
        cmd = ["sh", "-c", '"$@" && echo DETACHED; exec sleep 20', "sh", exe, "--demo"]
        with Terminal(cmd, env={"CORRAL_TEST_UPDATE_PORT": "0" if mode == "offline" else port}) as t:
            t.wait_for("@demo", timeout=2)
            if mode == "slow":
                until(lambda: server.requests, "check started")
            t.type("echo OK$((3+2))")
            t.key("enter")
            t.wait_for("OK5", timeout=1)
            assert "is available" not in t.screen()
            prefix(t, "d")
            t.wait_for("DETACHED", timeout=1.5)
    server.delay = 0
    print("All opt-outs made zero requests, offline and slow startup/input/exit passed", flush=True)


def servers(root, server, out):
    with private() as s:
        seed(s)
        for kind in ("herdr-core", "rex"):
            exe = root / kind
            shutil.copy(root / CURRENT, exe)
            cache = s.root / "XDG_STATE_HOME/corral/update-check.json"
            cache.unlink(missing_ok=True)
            cmd = [*s.env, "CORRAL_NO_UPDATE_CHECK=0", f"HC_SOCKET={s.core}", f"REX_SERVER={s.uri}",
                   f"CORRAL_TEST_UPDATE_PORT={server.server_port}", exe, "--backend", kind]
            with Terminal(cmd, cols=108, rows=26) as t:
                t.wait_for("HISTORYEND")
                t.wait_for("is available")
                assert sum(path == "/latest" for path, _ in server.requests) == 1
                t.wait_for("↑ v" + NEXT)
                capture(t, out, kind + "-notice")
                t.type("printf 'APP_%s\\n' WAIT; read answer; echo ANSWER_$answer")
                t.key("enter")
                t.wait_for("APP_WAIT")
                prefix(t, "shift+u")
                t.wait_for("Update now")
                capture(t, out, kind + "-box")
                t.key("x", "enter", "space", "ctrl+u")
                t._remote("send-text", "--bracketed-paste", "enable", "UNRELATED")
                t.wait_for("Update now")
                t.resize(18, 5)
                t.wait_for("Enlarge")
                t.key("u", "s", "l")
                t.resize(108, 26)
                t.wait_for("Update now")
                t.key("l")
                prefix(t, "shift+u")
                t.wait_for("Update now")
                t.key("s")
                until(lambda: json.loads(cache.read_text()).get("skipped") == NEXT, "saved skip")
                prefix(t, "d")
            with Terminal(cmd, cols=108, rows=26) as t:
                t.wait_for("APP_WAIT")
                t.wait_for("↑ v" + NEXT)
                assert "is available" not in t.screen()
                if kind == "herdr-core":
                    server.failure = "checksum"
                    prefix(t, "shift+u")
                    t.wait_for("Update now")
                    t.key("u")
                    t.wait_for("checksum mismatch")
                    t.wait_for("install.sh | sh")
                    capture(t, out, "failure")
                    t.key("esc")
                    server.failure = None
                prefix(t, "shift+u")
                t.wait_for("Update now")
                t.key("u")
                t.wait_for("Restart now")
                capture(t, out, kind + "-restart")
                t.key("l")
                prefix(t, "shift+u")
                t.wait_for("Restart now")
                t.key("r")
                until(lambda: any(h.get("User-Agent") == f"corral/{NEXT}" for _, h in server.requests),
                      "new binary checked after restart")
                t.wait_for("APP_WAIT")
                until(lambda: "Restart now" not in t.screen() and "APP_WAIT" in t.screen(), "reconnected")
                t.type("survived")
                t.key("enter")
                t.wait_for("ANSWER_survived")
                t.type("echo LIVE$((6+1))")
                t.key("enter")
                t.wait_for("LIVE7")
                capture(t, out, kind + "-live")
                prefix(t, "d")
            print(f"{kind} live program, overlay, skip, update and restart passed", flush=True)
            server.requests.clear()


def capture(t, out, name):
    t.settle()
    t.screenshot(out / (name + ".png"))
    (out / (name + ".txt")).write_text(t.screen())


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=TARGET / "screenshots")
    args = parser.parse_args()
    args.out.mkdir(exist_ok=True, parents=True)
    TARGET.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory(dir=TARGET) as tmp:
        root = Path(tmp)
        builds(root)
        with releases(root) as server:
            cli(root, server)
            demo(root, server)
            server.requests.clear()
            servers(root, server, args.out)
        print("Screenshots in", args.out)
