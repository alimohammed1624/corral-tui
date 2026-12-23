"""Compare a Corral viewport against private servers' independent dumps."""

import argparse
import concurrent.futures
import itertools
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
    deadline = time.monotonic() + 4
    while not (s.root / "sent").exists():
        if time.monotonic() > deadline:
            raise TimeoutError("fixture wrote output")
        time.sleep(0.004)
    (s.root / "sent").unlink()


def raw(t, data):
    t._remote("send-text", "--bracketed-paste=disable", "--", data)


def viewport(t, height):
    text = t._remote("get-text", "--add-cursor")
    position = re.search(r"\x1b\[(\d+);(\d+)H", text)
    cursor = (int(position[2]) - 26, int(position[1]) - 3) if position else None
    lines = [line[25:-1].rstrip() for line in text.splitlines()[2 : 2 + height]]
    return lines, cursor


class OlderWraps:
    """Keep only the logical rows wholly outside the primary attach dump."""

    def __init__(self):
        self.rows = {}
        self.height = 0

    def capture(self, s, full, width):
        self.rows.clear()
        window = s.hc("terminal.read", terminal="t1", lines=0)["text"].split("\n")
        if full[-len(window) :] == window:
            self.rows = {
                i: (row, width) for i, row in enumerate(full[: -len(window)]) if len(row) > width
            }

    def project(self, full):
        # A paint turns each unknown soft break into a hard newline.
        # Change only breaks in unchanged rows at their original indices.
        projected = []
        for i, row in enumerate(full):
            old, width = self.rows.get(i, (None, 0))
            if old == row:
                projected.extend(row[x : x + width] for x in range(0, len(row), width))
            else:
                self.rows.pop(i, None)
                projected.append(row)
        return projected


def compare(t, s, tag, alternate, op=None, *, continuations=None, attached_in_alt=False, older=None):
    # The text APIs trim trailing blank lines. Keep the final physical row
    # identifiable while leaving the program cursor in place.
    if op != "blank-grow":
        emit(s, "\0337\033[999;1H#\0338")
    time.sleep(0.035)
    result = "full"
    hard_history = hard_screen = None
    if older is not None and op in ("reattach", "history"):
        older.rows.clear()
    if tag == "R":
        expected = server_screen(s, tag)
        h, w = expected["rows"], expected["cols"]
        history, screen, target = expected["history"], expected["screen"], expected["cursor"]
    else:
        state = s.hc("terminal.get", terminal="t1")
        h, w = state["rows"], state["cols"]
        vt = core_paint(s, "t1")
        # The fixture's "sent" file means write(2) returned. A delayed
        # reader may still have the previous region on screen. Wait for
        # this operation's output before taking the reference snapshot.
        if op == "region" and b"region" not in vt:
            vt = until(lambda: p if b"region" in (p := core_paint(s, "t1")) else None, "region applied")
        history = []
        # A positive lines count in alt sends wheel events to the app.
        # Confirm the actual buffer in addition to tracking fixture writes.
        assert bool(re.search(rb"\x1b\[\?(?:47|1047|1049)h", vt)) == alternate, "unexpected buffer"
        positions = re.findall(rb"\x1b\[(\d+);(\d+)H", vt)
        target = (int(positions[-1][1]) - 1, int(positions[-1][0]) - 1) if positions else None

        # terminal.read joins soft wraps and may combine across a scroll
        # region. The observer gives a physical screen independent of the
        # terminal.read history. These fixtures only write ASCII characters.
        def physical(lines):
            return [row[i : i + w].rstrip() for row in lines for i in range(0, max(len(row), 1), w)]

        def observer(data=None):
            page = (data if data is not None else core_paint(s, "t1")).rsplit(b"\x1b[H", 1)[1]
            page = re.split(rb"\x1b\[\d+;\d+H", page)[0].decode()
            page = re.sub(r"\x1b\[(\d+)C", lambda m: " " * int(m[1]), page)
            page = re.sub(r"\x1b\[[\d;]*m", "", page)
            assert "\x1b" not in page, repr(page)
            return physical(page.split("\r\n"))

        screen = observer(vt)
        if not alternate:
            full = s.hc("terminal.read", terminal="t1", lines=5000)["text"].split("\n")
            if older is not None and op in ("fresh", "reattach"):
                older.capture(s, full, w)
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
            # ED1 erases row 1 and the fixture writes "above" in
            # column 3 of row 2. Core may insert extra padding from the
            # last nonempty row, even after these cells move to history.
            for j, row in enumerate(full):
                if j >= 2 and not full[j - 1] and len(row) > w:
                    padding = w - len(full[j - 2])
                    if padding > 0 and row.startswith(" " * (padding + 2) + "above"):
                        full[j] = row[padding:]
                        result = "core-padding"
            dump = physical(full)
            history = dump[:-h]
            if older is not None and older.rows and dump[-h:] == screen:
                hard = physical(older.project(full))
                if hard != dump:
                    hard_history, hard_screen = hard[:-h], hard[-h:]
            if continuations is None:
                continuations = set()
            if dump[-h:] != screen:
                # A wrap into a now-empty next row is represented by one
                # full-width logical line. Find the exact screen suffix,
                # without inferring history from the observer.
                merged = [
                    line for j, line in enumerate(screen) if line or not j or len(screen[j - 1]) != w
                ]
                if merged and dump[-len(merged) :] == merged:
                    history = dump[: -len(merged)]
                    # Keep the physical wrap witness after it scrolls off
                    # screen. Zooming back with the cursor on the bottom
                    # confirms both servers pull that blank into view.
                    continuations.update(
                        a for a, b in itertools.pairwise(screen) if len(a) == w and not b
                    )
                    result = "core-wrap"
                elif (
                    op == "above"
                    and not screen[0]
                    and len(dump) >= h
                    and len(dump[-h]) == w
                    and dump[1 - h :] == screen[1:]
                ):
                    # With ED1 the empty first row is the continuation of
                    # the last history row, so it has no text in the dump.
                    history = dump[: 1 - h]
                    result = "core-wrap"
                elif op == "region":
                    result = "screen-only"
                else:
                    raise AssertionError(("terminal.read suffix", dump[-h:], screen))
            if any(row in continuations for row in history):
                history = [
                    item for row in history for item in ([row, ""] if row in continuations else [row])
                ]
                result = "core-wrap"
        screen += [""] * (h - len(screen))
    if tag == "H" and op == "blank-grow":
        # Upstream trims the two trailing blanks on attach. They reappear
        # on the server when growing, leaving the client two rows short.
        assert screen[:4] == ["boundary", "", "", "visible00"] and target == (4, 26)
        screen = ["boundary", *screen[3:], "", ""]
        target = (4, 24)
        result = "trimmed"
    grew = older is not None and 0 < older.height < h
    if older is not None:
        older.height = h
    deadline = time.monotonic() + 1.6
    while True:
        actual, cursor = viewport(t, h)
        if actual == screen and cursor == target:
            break
        if time.monotonic() > deadline:
            if grew and actual == hard_screen and actual != screen and cursor == target:
                n = s.log().count("Connected")
                raw(t, "\x02R")
                until(lambda n=n: s.log().count("Connected") > n, "reconnected for old wraps")
                until(
                    lambda: viewport(t, h) == (screen, target), "reconnect restores older wrapped rows"
                )
                older.rows.clear()
                return "older-wrap-grow"
            raise AssertionError(f"{w}x{h} cursor {cursor} != {target}\nlocal={actual}\nserver={screen}")
        time.sleep(0.04)
    if result == "screen-only":
        return result
    if alternate:
        assert not history, history[-2:]
    raw(t, "\x02[\x1b[5~")
    view = until(lambda: v if "COPY" in (v := t.screen()) else None, "copy mode")
    match = re.search(r"COPY ↑(\d+)", view)
    offset = int(match[1]) if match else 0
    rows = [line[25:-1].rstrip() for line in view.splitlines()[2 : 2 + offset]]
    raw(t, "q")
    until(lambda: "COPY" not in t.screen(), "leave copy")

    def equivalent(lines):
        return offset == min(h - 1, len(lines)) and rows == (lines[-offset:] if offset else [])

    if (
        tag == "H"
        and (op == "reattach" or attached_in_alt and op == "alt" and not alternate)
        and not equivalent(history)
        and history
        and not history[-1]
    ):
        while history and not history[-1] and not equivalent(history):
            history.pop()
        result = "trimmed"
    if (
        not equivalent(history)
        and hard_history is not None
        and hard_screen == screen
        and equivalent(hard_history)
    ):
        return "older-wrap"
    assert equivalent(history), ("scrollback", offset, rows, len(history), history[-(h - 1) :])
    return result


def start_fixture(s, tag):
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


def run(tag, number, args):
    rng = random.Random(number)
    backend = "herdr-core" if tag == "H" else "rex"
    with private() as s:
        seed(s)
        cmd = s.corral("--backend", backend)
        cmd[cmd.index("--log") - 1] = args.binary.resolve()
        if number == -2:
            start_fixture(s, tag)
            state = s.hc("terminal.get", terminal="t1") if tag == "H" else server_screen(s, tag)
            cols = state["cols"]
            exact = "X" * cols
            soft = "abcdefghijklmnopqrstuvwxyz" * (cols // 13) + "TAIL"
            emit(s, "\033c\033[3J" + (exact + "\r\n" + soft + "\r\n") * 10 + "FRESH-END")
            time.sleep(0.1)
        with Terminal(cmd, cols=106, rows=28) as t:
            t.wait_for("FRESH-END" if number == -2 else "HISTORYEND")
            # Explicitly select the original block so Rex grants size control.
            raw(t, "\x021")
            if number != -2:
                start_fixture(s, tag)
            else:
                # Capture history and the screen across real width changes,
                # before writing any other application content.
                errors = []
                older = OlderWraps()
                phases = {"full": 0, "older-wrap": 0, "older-wrap-grow": 0}
                for width in [106, 127, 88]:
                    if width != 106:
                        t.resize(width, 28)
                        time.sleep(0.35)
                    try:
                        outcome = compare(
                            t, s, tag, False, "fresh" if width == 106 else "resize", older=older
                        )
                        phases[outcome] += 1
                    except AssertionError as exc:
                        t.screenshot(args.out / f"{tag}-fresh-wrap-{width}.png")
                        errors.append(f"{tag} fresh-wrap {width}: {exc}")
                if errors:
                    raise AssertionError("\n".join(errors))
                results = " ".join(f"{k}={v}" for k, v in phases.items())
                print(f"{tag} fresh-wrap {results} screen-only=0 skipped=0", flush=True)
                return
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
            if number == -3:
                # At attach, only scrollback contains this 110-cell logical
                # line. At 60 columns its old hard breaks cost an extra row.
                # Grow by two with the cursor on the bottom to expose it.
                emit(
                    s,
                    "\033c\033[3J"
                    + "B" * 80
                    + "C" * 30
                    + "\r\n"
                    + "".join(f"row{i:02}\r\n" for i in range(23))
                    + "last",
                )
                t.wait_for("row00")
                n = s.log().count("Connected")
                raw(t, "\x02R")
                until(lambda n=n: s.log().count("Connected") > n, "reattached with old wrapped line")
                t.wait_for("row00")
                if tag == "R":
                    raw(t, "\x021")
                time.sleep(0.23)
                older = OlderWraps()
                phases = {"full": 0, "older-wrap": 0, "older-wrap-grow": 0}
                for width, height, op in [(106, 28, "reattach"), (86, 28, "narrow"), (86, 30, "grow")]:
                    if op != "reattach":
                        t.resize(width, height)
                        time.sleep(0.3)
                    phases[compare(t, s, tag, False, op, older=older)] += 1
                    t.screenshot(args.out / f"{tag}-history-wrap-{op}.png")
                results = " ".join(f"{k}={v}" for k, v in phases.items())
                print(f"{tag} history-wrap {results} screen-only=0 skipped=0", flush=True)
                return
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
            continuations = set()
            attached_in_alt = False
            older = OlderWraps()
            counts = {
                "full": 0,
                "older-wrap": 0,
                "older-wrap-grow": 0,
                "core-wrap": 0,
                "screen-only": 0,
                "trimmed": 0,
                "core-padding": 0,
            }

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
                    if op in ("history", "wide", "narrow") and not alternate:
                        continuations.clear()
                    if op == "reattach" and alternate:
                        attached_in_alt = True
                    outcome = compare(
                        t,
                        s,
                        tag,
                        alternate,
                        op,
                        continuations=continuations,
                        attached_in_alt=attached_in_alt,
                        older=older,
                    )
                    if not alternate:
                        attached_in_alt = False
                    counts[outcome] += 1
                    if outcome == "trimmed":
                        # Independent subsequent steps need a shared history.
                        older.rows.clear()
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
    parser.add_argument("--seed", type=int, nargs="+", action="extend")
    parser.add_argument("--steps", type=int, default=36)
    parser.add_argument("--tag", choices=["H", "R"])
    parser.add_argument("--fixture", type=Path)
    args = parser.parse_args()
    if args.fixture:
        fixture(args.fixture)
    else:
        args.out.mkdir(parents=True, exist_ok=True)
        seeds = args.seed or [61, 743, 1002, 2004]
        with concurrent.futures.ThreadPoolExecutor(8) as pool:
            jobs = [
                pool.submit(run, tag, n, args)
                for n in [-3, -2, *seeds, -1]
                for tag in (args.tag or "HR")
            ]
            failed = False
            for job in jobs:
                try:
                    job.result()
                except (AssertionError, TimeoutError, RuntimeError) as error:
                    print(error, flush=True)
                    failed = True
            sys.exit(int(failed))
