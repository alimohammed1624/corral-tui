"""Compare a Corral viewport against private servers' independent dumps."""

import argparse
import concurrent.futures
import os
import random
import re
import shlex
import sys
import time
import tty
from pathlib import Path

from corral_servers import (
    HC,
    TARGET,
    Terminal,
    core_paint,
    private,
    seed,
    server_screen,
    until,
)

HERE = Path(__file__).resolve()


def fixture(root):
    tty.setraw(0)
    (root / "ready").touch()
    while True:
        job = root / "output"
        while not job.exists():
            time.sleep(0.005)
        payload = job.read_bytes()
        job.unlink()
        os.write(1, payload)
        (root / "sent").touch()


def emit(s, text):
    tmp = s.root / "part"
    tmp.write_bytes(text.encode())
    tmp.rename(s.root / "output")
    until((s.root / "sent").exists, "fixture wrote output")
    (s.root / "sent").unlink()


def raw(t, data):
    t._remote("send-text", "--bracketed-paste=disable", "--", data)


def viewport(t, height):
    text = t._remote("get-text", "--add-cursor")
    position = re.search(r"\x1b\[(\d+);(\d+)H", text)
    cursor = (int(position[2]) - 26, int(position[1]) - 3) if position else None
    lines = [line[25:-1].rstrip() for line in text.splitlines()[2 : 2 + height]]
    return lines, cursor


def compare(t, s, tag, alternate, op=None):
    # The text APIs trim trailing blank lines. Keep the final physical row
    # identifiable while leaving the program cursor in place.
    if op != "blank-grow":
        emit(s, "\0337\033[999;1H#\0338")
    time.sleep(0.035)
    expected = server_screen(s, tag)
    h, w = expected["rows"], expected["cols"]
    history, screen = expected["history"], expected["screen"]
    result = "full"
    if tag == "H":
        # terminal.read joins soft wraps and may combine across a scroll
        # region. The observer gives a physical screen independent of the
        # terminal.read history. These fixtures only write ASCII characters.
        def physical(lines):
            return [row[i : i + w].rstrip() for row in lines for i in range(0, max(len(row), 1), w)]

        def observer():
            page = core_paint(s, "t1").rsplit(b"\x1b[H", 1)[1]
            page = re.split(rb"\x1b\[\d+;\d+H", page)[0].decode()
            page = re.sub(r"\x1b\[(\d+)C", lambda m: " " * int(m[1]), page)
            page = re.sub(r"\x1b\[[\d;]*m", "", page)
            assert "\x1b" not in page, repr(page)
            return physical(page.split("\r\n"))

        screen = observer()
        if not alternate:
            full = s.hc("terminal.read", terminal="t1", lines=5000)["text"].split("\n")
            # After a region scroll, core's text formatter can prefix a
            # continuation with the preceding row's unused columns, even
            # after that row scrolls into history. Only recognize the exact
            # padding and content pair verified against the absolute grid.
            for j, row in enumerate(full):
                if j and len(row) > w and row.startswith(" "):
                    padding = w - len(full[j - 1])
                    if padding > 0 and row == " " * padding + row.lstrip() and len(row.lstrip()) <= w:
                        if j >= len(full) - h:
                            y = j - (len(full) - h)
                            assert screen[y] == row.lstrip() and screen[y - 1] == full[j - 1]
                            # A write at column 1 replaces the *first*
                            # character of the continuation on both sides.
                            emit(s, f"\0337\033[{y + 1};1H!\0338")
                            probe = screen.copy()
                            probe[y] = "!" + probe[y][1:]
                            until(
                                lambda probe=probe: observer() == probe and viewport(t, h)[0] == probe,
                                "absolute write",
                            )
                            emit(s, f"\0337\033[{y + 1};1H{screen[y][0]}\0338")
                            until(lambda: observer() == screen, "restored absolute write")
                        full[j] = row.lstrip()
                        result = "core-padding"
            dump = physical(full)
            history = dump[:-h]
            if dump[-h:] != screen:
                # A wrap into a now-empty next row is represented by one
                # full-width logical line. Find the exact screen suffix,
                # without inferring history from the observer.
                merged = [
                    line for j, line in enumerate(screen) if line or not j or len(screen[j - 1]) != w
                ]
                if merged and dump[-len(merged) :] == merged:
                    history = dump[: -len(merged)]
                elif op == "region":
                    result = "screen-only"
                else:
                    raise AssertionError(("terminal.read suffix", dump[-h:], screen))
        screen += [""] * (h - len(screen))
    target = expected["cursor"]
    if tag == "H" and op == "blank-grow":
        # Upstream trims the two trailing blanks on attach. They reappear
        # on the server when growing, leaving the client two rows short.
        assert screen[:4] == ["boundary", "", "", "visible00"] and target == (4, 26)
        screen = ["boundary", *screen[3:], "", ""]
        target = (4, 24)
        result = "trimmed"
    deadline = time.monotonic() + 1.6
    while True:
        actual, cursor = viewport(t, h)
        if actual == screen and cursor == target:
            break
        if time.monotonic() > deadline:
            raise AssertionError(f"{w}x{h} cursor {cursor} != {target}\nlocal={actual}\nserver={screen}")
        time.sleep(0.04)
    if result == "screen-only":
        return result
    if alternate:
        assert not history, history[-2:]
    raw(t, "\x02[\x1b[5~")
    t.wait_for("COPY")
    view = t.screen()
    match = re.search(r"COPY ↑(\d+)", view)
    offset = int(match[1]) if match else 0
    rows = [line[25:-1].rstrip() for line in view.splitlines()[2 : 2 + offset]]
    raw(t, "q")
    until(lambda: "COPY" not in t.screen(), "leave copy")

    def equivalent(lines):
        return offset == min(h - 1, len(lines)) and rows == (lines[-offset:] if offset else [])

    if tag == "H" and op == "reattach" and not equivalent(history) and history and not history[-1]:
        while history and not history[-1] and not equivalent(history):
            history.pop()
        result = "trimmed"
    assert equivalent(history), ("scrollback", offset, rows, len(history), history[-(h - 1) :])
    return result


def run(tag, number, args):
    rng = random.Random(number)
    backend = "herdr-core" if tag == "H" else "rex"
    with private() as s:
        seed(s)
        cmd = s.corral("--backend", backend)
        cmd[cmd.index("--log") - 1] = args.binary.resolve()
        with Terminal(cmd, cols=106, rows=28) as t:
            t.wait_for("HISTORYEND")
            # Explicitly select the original block so Rex grants size control.
            raw(t, "\x021")
            command = shlex.join(["python3", str(HERE), "--fixture", str(s.root)])
            if tag == "H":
                s.command(HC, "send", "--force", "t1", command)
            else:
                s.api(
                    "com.superlogical.terminal.write",
                    session_id=s.sid,
                    block_id=s.bid,
                    args={"data": command + "\r"},
                )
            until((s.root / "ready").exists, "fixture started")
            alternate = False
            split = False
            zoom = False
            operations = [
                "lines",
                "reattach",
                "clear",
                "grow",
                "above",
                "below",
                "history",
                "lines",
                "shrink",
                "wrap",
                "narrow",
                "wide",
                "region",
                "alt",
                "grow",
                "alt",
                "split",
                "clear",
                "zoom",
                "zoom",
                "reattach",
            ]
            options = [
                "lines",
                "clear",
                "above",
                "below",
                "history",
                "wrap",
                "grow",
                "shrink",
                "narrow",
                "wide",
                "region",
                "alt",
                "zoom",
                "reattach",
                "absolute",
            ]
            operations.extend(rng.choices(options, k=max(0, args.steps - len(operations))))
            if number == -1:
                # Named regression. The three history rows are "boundary",
                # blank, blank. Growing after a fresh attach must reveal all.
                emit(
                    s,
                    "\x1bc\x1b[3Jboundary\r\n\r\n\r\n"
                    + "".join(f"visible{j:02}\r\n" for j in range(23))
                    + "last",
                )
                compare(t, s, tag, False)
                n = s.log().count("Connected")
                raw(t, "\x02R")
                until(lambda n=n: s.log().count("Connected") > n, "reconnected for blank history")
                t.wait_for("visible00")
                if tag == "R":
                    raw(t, "\x021")
                time.sleep(0.25)
                limit = "trimmed" if tag == "H" else "full"
                assert compare(t, s, tag, False, "reattach") == limit
                t.resize(106, 31)
                time.sleep(0.3)
                assert compare(t, s, tag, False, "blank-grow") == limit
                t.screenshot(args.out / f"{tag}-blank-history-grow.png")
                n = s.log().count("Connected")
                raw(t, "\x02R")
                until(lambda n=n: s.log().count("Connected") > n, "reconnect restores exact grid")
                t.wait_for("visible00")
                time.sleep(0.25)
                assert compare(t, s, tag, False) == "full"
                t.screenshot(args.out / f"{tag}-blank-history-restored.png")
                print(
                    f"{tag} blank-history-grow full={2 if tag == 'H' else 4} screen-only=0 skipped=0 trimmed={2 if tag == 'H' else 0} reconnect=exact",
                    flush=True,
                )
                return
            counts = {"full": 0, "screen-only": 0, "trimmed": 0, "core-padding": 0}

            def stats():
                return " ".join(f"{k}={v}" for k, v in counts.items()) + " skipped=0"

            emit(s, "\x1bc\x1b[3J")
            for step, op in enumerate(operations[: args.steps]):
                try:
                    if op == "split":
                        raw(t, "\x02-")
                        until(
                            lambda: sum("┐" in row for row in t.screen().splitlines()) >= 2, "row split"
                        )
                        raw(t, "\x02o")
                        split = True
                        time.sleep(0.24)
                    elif op == "zoom":
                        raw(t, "\x02z")
                        zoom = not zoom
                        time.sleep(0.22)
                    elif op == "reattach":
                        n = s.log().count("Connected")
                        raw(t, "\x02R")
                        until(lambda n=n: s.log().count("Connected") > n, "reconnected")
                        t.wait_for("Hseed" if tag == "H" else "Rseed")
                        if tag == "R":
                            raw(t, "\x021")
                        time.sleep(0.23)
                    elif op in ("grow", "shrink", "narrow", "wide"):
                        w, h = t.cols, t.rows
                        if op == "grow":
                            h = rng.randint(32, 43)
                        if op == "shrink":
                            h = rng.randint(20, 26)
                        if op == "narrow":
                            w = rng.randint(78, 91)
                        if op == "wide":
                            w = rng.randint(111, 131)
                        t.resize(w, h)
                        time.sleep(0.21)
                    else:
                        if op == "alt":
                            alternate = not alternate
                        data = {
                            "lines": "".join(f"{step}-{j:03}\r\n" for j in range(rng.randint(34, 66)))
                            + "END",
                            "clear": "\033[H\033[2Jfresh",
                            "above": "\033[2;3H\033[1Jabove",
                            "below": f"\033[{rng.randint(2, 6)};2H\033[0Jbelow",
                            "history": "\033[3J",
                            "wrap": "\033[H\033[2J"
                            + "abcdefghijklmnopqrstuvwxyz" * rng.randint(6, 11)
                            + "END",
                            "region": "\033[2;6r\033[6;1H" + "region\r\n" * rng.randint(2, 7) + "\033[r",
                            "alt": "\033[?1049hALT" if alternate else "\033[?1049l",
                            "absolute": f"\033[{rng.randint(1, 6)};{rng.randint(2, 24)}Hpick-{step}",
                        }[op]
                        emit(s, data)
                    outcome = compare(t, s, tag, alternate, op)
                    counts[outcome] += 1
                    if outcome == "trimmed":
                        # Independent subsequent steps need a shared history.
                        emit(s, "\033[3J")
                        assert compare(t, s, tag, alternate) == "full"
                except Exception as exc:
                    path = args.out / f"{tag}-{number}-{step}-{op}.png"
                    t.screenshot(path)
                    raise AssertionError(
                        f"{tag} seed={number} step={step} {op} {stats()} split={split} zoom={zoom}: {exc}"
                    ) from exc
            t.screenshot(args.out / f"{tag}-{number}.png")
            print(f"{tag} seed={number} {stats()} passed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=TARGET / "debug/corral")
    parser.add_argument("--out", type=Path, default=HERE.parent / "artifacts/corral-screen")
    parser.add_argument("--seed", type=int, nargs="+", default=[61, 743])
    parser.add_argument("--steps", type=int, default=36)
    parser.add_argument("--tag", choices=["H", "R"])
    parser.add_argument("--fixture", type=Path)
    args = parser.parse_args()
    if args.fixture:
        fixture(args.fixture)
    else:
        args.out.mkdir(parents=True, exist_ok=True)
        with concurrent.futures.ThreadPoolExecutor(4) as pool:
            jobs = [
                pool.submit(run, tag, n, args) for n in [*args.seed, -1] for tag in (args.tag or "HR")
            ]
            failed = False
            for job in jobs:
                try:
                    job.result()
                except (AssertionError, TimeoutError, RuntimeError) as error:
                    print(error, flush=True)
                    failed = True
            sys.exit(int(failed))
