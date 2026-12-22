"""Emit three kitty graphics placements. Press d to delete, q to quit."""
import argparse
import base64
import struct
import sys
import termios
import tty
import zlib

ESC = "\x1b"
COLORS = ("ef325b", "16cd91", "456bfa")


def png(width, height, rgba):
    def chunk(name, data):
        return struct.pack(">I", len(data)) + name + data + struct.pack(">I", zlib.crc32(name + data))

    header = struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)
    scanlines = (b"\0" + rgba * width) * height
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", header)
            + chunk(b"IDAT", zlib.compress(scanlines)) + chunk(b"IEND", b""))


def emit(params, payload=""):
    sys.stdout.write(f"{ESC}_G{params};{payload}{ESC}\\")


def transmit(image_id, rgb, raw=False):
    pixel = bytes.fromhex(rgb) + b"\xff"
    data = pixel * (80 * 76) if raw else png(80, 76, pixel)
    encoded = base64.b64encode(data).decode()
    fmt = "32,s=80,v=76" if raw else "100"
    for offset in range(0, len(encoded), 4096):
        params = f"a=t,f={fmt},i={image_id}," if not offset else ""
        more = int(offset + 4096 < len(encoded))
        emit(f"{params}q=2,m={more}", encoded[offset:offset+4096])


def move(col, row):
    sys.stdout.write(f"{ESC}[{row};{col}H")


def show():
    sys.stdout.write(f"{ESC}[2J{ESC}[H{ESC}[?25l")
    for i, color in enumerate(COLORS):
        image_id, col = 41 + i, 4 + 16 * i
        move(col, 2)
        sys.stdout.write(("PNG", "chunked RGBA", "placeholder")[i])
        move(col, 4)
        transmit(image_id, color, raw=i == 1)
        params = f"a=p,q=2,i={image_id},c=8,r=4,C=1"
        if i < 2:
            emit(params)
            continue
        emit(params + ",U=1")
        # First eight entries from kitty's rowcolumn-diacritics.txt.
        marks = "\u0305\u030d\u030e\u0310\u0312\u033d\u033e\u033f"
        for row in range(4):
            move(col, row + 4)
            sys.stdout.write(f"{ESC}[38;5;{image_id}m")
            for column in range(8):
                sys.stdout.write("\U0010eeee" + marks[row] + marks[column])
            sys.stdout.write(f"{ESC}[39m")
    move(4, 10)
    print("Images ready   d delete   q quit", end="", flush=True)


def delete():
    for image_id in range(41, 44):
        emit(f"a=d,d=I,i={image_id},q=2")
    move(4, 10)
    print(f"{ESC}[KImages deleted", end="", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("show", "delete", "interactive"),
                        nargs="?", default="interactive")
    action = parser.parse_args().action
    if action == "show":
        show()
        print(f"{ESC}[?25h")
    elif action == "delete":
        delete()
        print()
    else:
        old = termios.tcgetattr(0)
        try:
            tty.setcbreak(0)
            show()
            while (key := sys.stdin.read(1)) and key != "q":
                if key == "d":
                    delete()
        finally:
            sys.stdout.write(f"{ESC}[?25h\n")
            termios.tcsetattr(0, termios.TCSANOW, old)
