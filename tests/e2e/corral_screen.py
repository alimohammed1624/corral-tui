"""Compare a Corral viewport against private servers' independent dumps."""

import argparse
import base64
import concurrent.futures
import itertools
import os
import random
import re
import select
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
    server_grid,
    server_screen,
    until,
)
from harness import wait_for_pixels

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
        if payload.endswith((b"\033[6n", b"\033[5n")):
            marker = b"R" if payload.endswith(b"6n") else b"n"
            reply = b""
            while not reply.endswith(marker) and select.select([0], [], [], 2)[0]:
                reply += os.read(0, 1)
            if marker == b"n" and b"\033[0n" not in reply:
                raise AssertionError(("fixture status report", reply))
            (root / "position").write_bytes(reply)
            # Inline editors mix relative movement with absolute redraw.
            if match := re.search(rb"(\d+);(\d+)R", reply):
                os.write(1, b"\x1b[1D!\x1b[%s;1HQUERY" % (match[1],))
        (root / "sent").touch()


def emit(s, text):
    tmp = s.root / "part"
    tmp.write_bytes(text if isinstance(text, bytes) else text.encode())
    tmp.rename(s.root / "output")
    deadline = time.monotonic() + 4
    while not (s.root / "sent").exists():
        if time.monotonic() > deadline:
            raise TimeoutError("fixture wrote output")
        time.sleep(0.004)
    (s.root / "sent").unlink()


def raw(t, data):
    t._remote("send-text", "--bracketed-paste=disable", "--", data)


def viewport(t, height, width=None):
    text = t._remote("get-text", "--add-cursor")
    position = re.search(r"\x1b\[(\d+);(\d+)H", text)
    left = (min(24, t.cols // 3) if t.cols >= 56 else 0) + 1
    cursor = (int(position[2]) - (left + 1), int(position[1]) - 3) if position else None
    lines = [
        line[left : left + width if width and width < t.cols - left - 1 else -1].rstrip()
        for line in text.splitlines()[2 : 2 + height]
    ]
    return lines, cursor


class OlderWraps:
    """Keep only the logical rows wholly outside the primary attach dump."""

    def __init__(self):
        self.rows = {}
        self.height = 0
        self.alt_attach = None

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
        # A successful DSR is ordered after the marker on the same PTY.
        # Waiting for write(2) alone races the server's terminal parser.
        emit(s, "\0337\033[999;1H#\0338\033[5n")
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
        if older is not None and op == "reattach":
            older.alt_attach = None
            if alternate:
                # Capture what the server actually supplied for the hidden
                # primary page. Its replay omits trailing history blanks.
                paint = core_paint(s, "t1", history=5000)
                match = re.search(rb"\x1b\[2J([a-zA-Z\r\n]+)\x1b\[0m\r\n+\x1b\[H", paint)
                if match:
                    older.alt_attach = (w, h, match[1].decode().split("\r\n"))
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
                if j >= 2 and not full[j - 1] and len(row) > w and row.lstrip().startswith("above"):
                    # More than one blank can separate the prior text
                    # from the erase (12021). Check the exact padding.
                    previous = next((v for v in reversed(full[: j - 1]) if v), "")
                    padding = w - len(previous)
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
            first_continuation = None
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
                    # Identical full-width strings can also occur in
                    # unrelated history. Remember the dump index too.
                    index = len(history)
                    for a, b in itertools.pairwise(screen):
                        if len(a) == w and not b:
                            continuations.add((index, a))
                        else:
                            index += 1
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
                    first_continuation = (len(history) - 1, history[-1])
                    result = "core-wrap"
                elif op == "region":
                    result = "screen-only"
                else:
                    raise AssertionError(("terminal.read suffix", dump[-h:], screen))
            if continuations:
                expanded = []
                for entry in enumerate(history):
                    expanded.append(entry[1])
                    # Repeated ED1 keeps this blank on screen (12046).
                    if entry in continuations and entry != first_continuation:
                        expanded.append("")
                        result = "core-wrap"
                history = expanded
            if first_continuation is not None:
                # This blank still belongs to the screen. Remember it
                # for a subsequent shrink moving it into history. Seed
                # 7103 verified it via observer paint and growing back.
                continuations.add(first_continuation)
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
            if (
                tag == "H" and op == "alt" and attached_in_alt and not alternate
                and older is not None and older.alt_attach is not None
            ):
                # 12044: grow by two, then narrow while still in alt. The
                # missing blank exposes precisely the last replayed row.
                old_w, old_h, rows = older.alt_attach
                if (
                    h == old_h + 2 and w < old_w
                    and len(rows) > 1 and all(len(v) == old_w for v in rows[:-1])
                    and 0 < len(rows[-1]) < w
                    and full == ["".join(rows), *([""] * (2 * (old_h - 1))), "#", "", "#"]
                    and screen == [""] * (old_h - 1) + ["#", "", "#"]
                    and actual == [rows[-1], *screen[:-2], "#"]
                    and target == (0, 0) and cursor == (0, 1)
                ):
                    n = s.log().count("Connected")
                    raw(t, "\x02R")
                    until(lambda n=n: s.log().count("Connected") > n, "reconnect after alt")
                    until(lambda: viewport(t, h) == (screen, target), "trimmed alt restored")
                    return "trimmed"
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
    left = (min(24, t.cols // 3) if t.cols >= 56 else 0) + 1
    width = w
    rows = [
        line[left : left + width if width and width < t.cols - left - 1 else -1].rstrip()
        for line in view.splitlines()[2 : 2 + offset]
    ]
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


def wrap_boundaries(t, s, tag, args):
    # At 80 columns these all look like physical row breaks. Widen to
    # distinguish a wrap from a newline, including across empty rows.
    a = "A" * 80
    text = a + "Bbb\r\nC\r\nD\r\nE\r\nF"
    region, top, bottom = "\033[2;6r", "\033[2;1H", "\033[6;1H"
    up = [a, "C"] if tag == "R" else [a + "C"]
    down = [a, "", "Bbb"] if tag == "R" else [a, "Bbb"]
    moved = a + "Bbb" + region + bottom + "region\r\n" * 3
    # Pin a red square to the B on the second physical row. Widening
    # joins B onto the first. Compare text and cursor independently too.
    w, h = t.cell
    red = base64.b64encode(bytes.fromhex("ef325b") * w * h).decode()
    image = f"\033_Ga=T,i=77,f=24,s={w},v={h},c=1,r=1,C=1,z=1,q=2;{red}\033\\"
    cases = [
        ("image", text + top + image, [a + "Bbb"]),
        ("write", text + top + "X", [a + "Xbb"]),
        ("EL", text + top + "\033[K", [a + "C"]),
        ("ED", text + top + "\033[J\033[3;1HC", [a + "C"]),
        ("ECH", text + top + "\033[X", [a + " bb"]),
        ("IL", text + region + top + "\033[L", down),
        ("DL", text + region + top + "\033[M", up),
        ("SU", text + region + "\033[S", up),
        ("SD", text + region + "\033[T", down),
        ("RI", text + region + top + "\033M", down),
        ("RI-no-scroll", text + region + bottom + "\033M", [a + "Bbb"]),
        ("IND", text + region + bottom + "\033D", [a + "C"]),
        ("LF", text + region + bottom + "\n", [a + "C"]),
        ("moved-blank", moved, [a, "region"]),
        ("replay-blank", moved, [a, "region"]),
    ]
    for label, program, expected in cases:
        t.resize(106, 28)
        until(lambda: server_grid(s, tag) == (80, 24), "wrap grid")
        emit(s, "\033c\033[3J" + program + "\033[r\033[10;1HEND\033[5n")
        if label == "replay-blank":
            # Move both halves into history, then reattach before reflow.
            emit(s, "\033[24;1H\r\n\r\n\033[5n")
            n = s.log().count("Connected")
            raw(t, "\x02R")
            until(lambda n=n: s.log().count("Connected") > n, "reconnected")
            t.wait_for("Hseed" if tag == "H" else "Rseed")
            if tag == "R":
                raw(t, "\x021")
            t.wait_for("END")
        rows = 32 if label == "replay-blank" else 28
        t.resize(146, rows)
        until(lambda rows=rows: server_grid(s, tag) == (120, rows - 4), "wider grid")
        try:
            assert compare(t, s, tag, False) == "full"
            actual = viewport(t, rows - 4)[0][: len(expected)]
            assert actual == expected, (actual, expected)
            if label == "image":
                left = 25 + len(a)
                wait_for_pixels(
                    t, args.out / f"{tag}-pin.png",
                    {"ef325b": [(left * w, 2 * h, (left + 1) * w, 3 * h)]},
                )
        except (AssertionError, TimeoutError) as exc:
            t.screenshot(args.out / f"{tag}-wrap-{label}.png")
            raise AssertionError(f"{tag} wrap-boundaries {label}: {exc}") from exc
    print(f"{tag} wrap-boundaries full={len(cases)}", flush=True)


def partially_filled(t, s, tag, args, *, combined=False):
    # Do not write the scrollback witness used by compare() before
    # resizing. That would turn all these grids into full-height pages.
    rng = random.Random(611)

    def wait_grid(w, h):
        until(lambda: server_grid(s, tag) == (w, h), f"server grid {w}×{h}")

    def check(label, query=True):
        w, h = server_grid(s, tag)
        target = server_screen(s, tag)["cursor"]
        if query:
            emit(s, b"\033[6n")
            reply = (s.root / "position").read_bytes()
            assert reply == f"\033[{target[1] + 1};{target[0] + 1}R".encode(), (label, reply, target)
        # Rex trims trailing empty rows. Mark the *last column* only
        # after the resize and redraw, then reset before the next case.
        emit(s, "\0337\033[999;999H#\0338\033[5n")

        def reference():
            data = server_screen(s, tag)
            if tag == "H":
                page = core_paint(s, "t1").rsplit(b"\x1b[H", 1)[1]
                page = re.split(rb"\x1b\[\d+;\d+H", page)[0].decode()
                page = re.sub(r"\x1b\[(\d+)C", lambda m: " " * int(m[1]), page)
                page = re.sub(r"\x1b\[[\d;]*m", "", page)
                rows = [line.rstrip() for line in page.split("\r\n")]
            else:
                rows = data["screen"]
            if len(rows) == h and rows[-1].endswith("#"):
                return rows, data["cursor"]

        expected = until(reference, "reference grid with witness")
        try:
            until(lambda: viewport(t, h, w) == expected, "same visible cells and cursor", 2)
        except TimeoutError as exc:
            t.screenshot(args.out / f"{tag}-partial-{label}.png")
            raise AssertionError((tag, label, viewport(t, h, w), expected)) from exc

    def fill(n, y, x):
        emit(
            s,
            "\033c\033[3J"
            + "\r\n".join(chr(65 + j) * rng.randint(48, 73) for j in range(n))
            + f"\033[{y};{x}H",
        )
        until(lambda: viewport(t, 12)[1] == (x - 1, y - 1), "cursor before resize")

    if combined:
        # A combined width decrease and height increase is not generally
        # equivalent to either ordering of the two individual resizes.
        for order, length, y in itertools.product(
            ("both", "narrow-first", "tall-first"), (5, 55, 95), (5, 12)
        ):
            t.resize(106, 16)
            wait_grid(80, 12)
            body = "\r\n".join(chr(65 + j) * length for j in range(16))
            emit(s, f"\033c\033[3J{body}\033[{y};5H\033[5n")
            until(lambda y=y: viewport(t, 12)[1] == (4, y - 1), "combined resize setup")
            if order == "narrow-first":
                t.resize(63, 16)
                wait_grid(40, 12)
            elif order == "tall-first":
                t.resize(106, 30)
                wait_grid(80, 26)
            if order != "both":
                emit(s, b"\033[5n")
            t.resize(63, 30)
            wait_grid(40, 26)
            emit(s, b"\033[5n")
            check(f"{order}-{length}-{y}")
            if order == "both" and length == 55 and y == 12:
                t.screenshot(args.out / f"{tag}-combined.png")
        print(tag, "combined and staged resizes, 18 cases passed", flush=True)
        return

    t.resize(106, 16)
    wait_grid(80, 12)
    for i in range(13):
        y, x = rng.randint(1, 12), rng.randint(1, 80)
        if i in (1, 3, 6):
            y = i + 1
        if i == 12:
            y = 1
        fill(i, y, x)
        t.resize(63, 16)
        wait_grid(40, 12)
        check(f"height-{i}")
        t.resize(106, 16)
        wait_grid(80, 12)
    # A short page can follow a screen clear that kept wrapped history.
    for n in (0, 1, 3, 4, 5):
        history = "\r\n".join(chr(65 + j) * 55 for j in range(20))
        body = "\r\n".join(chr(97 + j) * 60 for j in range(n))
        emit(s, f"\033c\033[3J{history}\033[H\033[2J{body}\033[4;1H")
        until(lambda: viewport(t, 12)[1] == (0, 3), "partially cleared screen")
        t.resize(63, 16)
        wait_grid(40, 12)
        check(f"history-{n}")
        t.resize(106, 16)
        wait_grid(80, 12)
    # Invalid lead/continuation bytes, overlong forms, surrogates,
    # out-of-range code points and interrupted maximal subparts.
    invalid = [bytes([b]) for b in range(128, 256)] + [
        b"\xc0\x80",
        b"\xe0\x80\x80",
        b"\xf0\x80\x80\x80",
        b"\xed\xa0\x80",
        b"\xf4\x90\x80\x80",
        b"\xe1\x80",
        b"\xe1\xc2\xa2",
        b"\xf0\x9f\x8e",
        b"\xc2\x80",
        b"\xc2\x9b",
        b"\xf5\x80\x80\x80",
        b"\xe1\x80\xff",
    ]
    emit(
        s,
        b"\033c\033[3J"
        + b"\r\n".join(b"|".join(invalid[i : i + 20]) + b"|" for i in range(0, len(invalid), 20)),
    )
    for chunk in [b"\xe2", b"\x82", b"\xac\xf0\x9f", b"\x8e", b"\xb5|", b"\xf0\x9f", b"\x82", b"END"]:
        emit(s, chunk)
    t.wait_for("END")
    check("invalid", False)
    fill(3, 4, 1)
    raw(t, "\x02%")
    until(lambda: server_grid(s, tag)[0] < 48, "column split")
    raw(t, "\x02o")
    until(lambda: viewport(t, 12)[1] == (0, 6), "original focused")
    check("split")
    t.screenshot(args.out / f"{tag}-partial-split.png")
    emit(s, "\033c\033[3J" + "W" * 72 + "\r\n" + "T" * 64 + "\033[3;15H")
    until(lambda: viewport(t, 12)[1] == (14, 2), "cursor in split")
    raw(t, "\x02z")
    wait_grid(80, 12)
    check("zoom")
    t.screenshot(args.out / f"{tag}-partial-zoom.png")
    print(tag, "partial fill 0..12, split, zoom, CPR redraw, UTF-8 passed", flush=True)


# These cases have a known 80x24 page and no history. Compare the server's
# independent physical paint, including colour/attributes, with kitty's ANSI
# dump. The mixed resize/history runs below retain their blank-row boundary.
def vt_program(number):
    rng = random.Random(number)
    esc, csi = "\033", "\033["

    def cup(y, x=1):
        return f"{csi}{y};{x}H"

    def style():
        return csi + rng.choice(["1", "3", "4", "4:2", "21", "7", "9", "1;21", "31;44",
                                 "38;5;124", "48;5;39", "38;2;96;128;200"]) + "m"

    def at(y, margin):
        return cup(y, 80) + "W" if margin else cup(y, rng.randrange(4, 19))

    operations = [csi + cmd for cmd in (
        "K", "0K", "1K", "2K", "J", "1J", "2J", "3J", "?K", "?J", "X", "P", "@",
        "2X", "3P", "2@", "L", "M", "2L", "2M", "S", "T", "I", "Z", "2I", "2Z", "g",
        "3g", "1D", "1C", "1A", "1B", "3G", "3d", "2e", "2a", "2E", "2F", "2;2H",
        "4h", "4l", "?7l", "?7h", "21m", "0m", "31m", "2b", "s", "u", "?1048h",
        "?1048l", "5;14r", "?6h", "?6l", "?47h", "?1047h", "?1049h", "!p",
    )] + [esc + t for t in ("7", "8", "D", "M", "E", "H", "(0", "(A", ")0")]
    operations += list("\r\n\t\b\v\f\x0e\x0f") + ["界", "\u0301"]
    operations += [csi + tail for tail in ("?2K", "?1J", "?2J", "?3J", "?47l", "?1047l", "?1049l")]
    data = csi + "?1049l" + esc + "c" + csi + "3J"
    # Repeated partial wide-glyph edits across varying offsets and counts.
    for y in (2, 3, 4):
        data += cup(y) + "ab界中語de\u0301" + cup(y, rng.randint(3, 8))
        data += csi + rng.choice(["@", "P", "X", "2P", "2X", "3@", "K", "1K"])
    data += cup(13) + "中中中中" + cup(13, 4) + csi + "4hA" + csi + "4l"
    data += cup(5) + style() + "red界e\u0301" + csi + "0m Q"
    data += cup(6) + esc + "(0lqqk" + esc + "(B " + esc + "(A#" + esc + "(B"
    data += csi + "3g" + cup(7, 6) + esc + "H" + cup(7, 15) + esc + "H" + cup(7) + "\tA\tB"
    data += csi + "9;14r" + csi + "?6h" + cup(2, 2) + esc + "7" + csi + "?6l" + esc + "8X"
    data += cup(1, 1) + "Y" + csi + "3Bz" + csi + "?6l" + csi + "r"
    data += cup(15, 1) + csi + "?7l" + ("x" * 80) + "Z" + csi + "?7h"
    mode = rng.choice(("47", "1047", "1049"))
    data += cup(16) + "main" + csi + "?" + mode + "hALT" + csi + "?" + mode + "lBACK"
    data += cup(17) + "p" + csi + "5b" + "界" + csi + "2b"
    for y in (19, 20, 21):
        data += at(y, rng.choice((True, False))) + rng.choice(operations[:38]) + "A"
    # One independently observable pending wrap before every operation.
    data += at(8, True) + operations[number % len(operations)] + "Z"
    return data


def styled_row(text, style):
    import unicodedata
    text = re.sub(r"\033\]66;[^;]*;([^\a]*)\a", r"\1", text)
    row = []
    erase = 0
    for part in re.split(r"(\033\[[\d:;]*[mCX])", text):
        if part.startswith("\033["):
            if part.endswith("X"):
                erase = int(part[2:-1] or 1)
                continue
            if part.endswith("C"):
                count = int(part[2:-1] or 1)
                row.extend((" ", (("bg", style["bg"]),) if "bg" in style and i < erase else ())
                           for i in range(count))
                erase = 0
                continue
            values = iter(part[2:-1].split(";"))
            for item in values:
                code, *args = map(int, (item or "0").split(":"))
                if code == 0:
                    style.clear()
                elif code in (1, 2, 3, 4, 7, 9):
                    style[code] = args[0] if args else 1
                elif code in (22, 23, 24, 27, 29):
                    style.pop(code - 20, None)
                    if code == 22:
                        style.pop(1, None)
                elif code in (38, 48):
                    if not args:
                        mode = int(next(values))
                        args = [mode] + [int(next(values)) for _ in range(3 if mode == 2 else 1)]
                    style["fg" if code == 38 else "bg"] = tuple(args)
                elif code in (39, 49):
                    style.pop("fg" if code == 39 else "bg", None)
                elif 30 <= code <= 37 or 40 <= code <= 47:
                    style["fg" if code < 40 else "bg"] = (5, code % 10)
                else:
                    raise AssertionError(("unknown SGR", part))
            continue
        assert "\033" not in part, repr(part)
        attrs = tuple(sorted(style.items(), key=lambda item: str(item[0])))
        for c in part:
            if unicodedata.combining(c):
                # Combining marks on a wide glyph belong to its lead cell.
                i = -2 if row and row[-1][0] == "" else -1
                if row:
                    row[i] = (row[i][0] + c, row[i][1])
                continue
            # No styled spaces are emitted by this fixture. Core pads
            # gaps in the preceding rendition whereas Rex moves via CUF.
            if c == " ":
                row.append((c, (("bg", style["bg"]),) if "bg" in style else ()))
            else:
                row.append((c, attrs))
            if unicodedata.east_asian_width(c) in ("W", "F"):
                row.append(("", attrs))
    return row


def styled_view(t, s, tag):
    if tag == "H":
        vt = core_paint(s, "t1").rsplit(b"\033[H", 1)[1].decode()
    else:
        vt = s.api("com.superlogical.terminal.format", session_id=s.sid, block_id=s.bid,
                   args=dict(format="vt", extra_cursor=True, max_bytes=65536))["content"]
    match = re.search(r"\033\[(\d+);(\d+)H", vt)
    assert match, repr(vt[-120:])
    ref_cursor = (int(match[2]), int(match[1]))
    page = re.sub(r"\033\[\d+;\d+r", "", vt[:match.start()])
    # herdr-core writes literal runs of spaces, Rex uses ECH + CUF.
    style = {}
    ref = [styled_row(row, style) for row in page.split("\r\n")][-24:]
    ref.extend([] for _ in range(24 - len(ref)))
    outer = t._remote("get-text", "--ansi", "--add-cursor")
    cur = re.search(r"\033\[(\d+);(\d+)H", outer)
    cursor = (int(cur[2]) - 25, int(cur[1]) - 2) if cur else None
    actual = [styled_row(row, {})[25:105] for row in outer.splitlines()[2:26]]
    for y, (a, b) in enumerate(zip(ref, actual, strict=True), 1):
        a.extend([(" ", ())] * (80 - len(a)))
        if a != b:
            for x, (left, right) in enumerate(itertools.zip_longest(a, b), 1):
                if left != right:
                    return (x, y, left, right)
    if ref_cursor != cursor:
        return ("cursor", ref_cursor, cursor)


def extended(tag, numbers, args):
    with private() as s:
        seed(s)
        cmd = s.corral("--backend", "herdr-core" if tag == "H" else "rex")
        cmd[cmd.index("--log") - 1] = args.binary.resolve()
        failures = []
        with Terminal(cmd, cols=106, rows=28) as t:
            t.wait_for("HISTORYEND")
            raw(t, "\x021")
            start_fixture(s, tag)
            until(lambda: server_grid(s, tag) == (80, 24), "extended VT size")
            for number in numbers:
                data = vt_program(number)
                emit(s, data)
                time.sleep(.06)
                diff = styled_view(t, s, tag)
                if diff:
                    time.sleep(.25)
                    diff = styled_view(t, s, tag)
                if diff:
                    failures.append((number, diff))
                    path = args.out / f"vt-{tag}-{number}"
                    path.with_suffix(".bin").write_bytes(data.encode())
                    if len(failures) <= 5:
                        t.screenshot(path.with_suffix(".png"))
                    print(tag, number, diff, flush=True)
            t.screenshot(args.out / f"vt-{tag}-end.png")
            print(tag, len(numbers), "VT seeds", len(failures), "mismatches", flush=True)
            assert not failures, failures[:3]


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
            if number == -6:
                return wrap_boundaries(t, s, tag, args)
            if number in (-5, -4):
                return partially_filled(t, s, tag, args, combined=number == -5)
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
    parser.add_argument("--extended", action="store_true", help="run 100 styled VT seeds per server, or --seed cases")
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
            jobs = [pool.submit(extended, tag, args.seed or range(100), args) for tag in (args.tag or "HR")] if args.extended else [
                pool.submit(run, tag, n, args)
                for n in [-6, -5, -4, -3, -2, *seeds, -1]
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
