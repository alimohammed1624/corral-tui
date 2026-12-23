"""Check real kitty colours, hidden tabs, compact Switch rows and offline sockets."""
import argparse
from pathlib import Path
import re
import tempfile

from corral_servers import HC, REX, TARGET, Servers, prefix, private, seed, until
from harness import Terminal, contains_color

# Foreground, background and the palette slots used by the UI, in order.
SLOTS = (0, 2, 3, 6, 8, 10, 11, 14, 15)
THEMES = {
    "kitty-dark": "",
    "kitty-light": "111111 ffffff",  # default ANSI palette on a light background
    "solarized-light": "657b83 fdf6e3 073642 859900 b58900 2aa198 002b36 586e75 657b83 93a1a1 fdf6e3",
    "solarized-dark": "839496 002b36 073642 859900 b58900 2aa198 002b36 586e75 657b83 93a1a1 fdf6e3",
    "one-half-light": "383a42 fafafa 383a42 50a14f c18301 0997b3 4f525d 98c379 e4c07a 56b5c1 ffffff",
    "one-half-dark": "dcdfe4 282c34 282c34 98c379 e5c07b 56b6c2 5c6370 98c379 e5c07b 56b6c2 ffffff",
    "gruvbox-light": "3c3836 fbf1c7 fbf1c7 98971a d79921 689d6a 928374 79740e b57614 427b58 282828",
    "gruvbox-dark": "ebdbb2 282828 282828 98971a d79921 689d6a 928374 b8bb26 fabd2f 8ec07c ebdbb2",
}


def contrast(rgb, bg):
    def luminance(color):
        def linear(c):
            v = c / 255
            return v / 12.92 if v <= .04045 else ((v + .055) / 1.055) ** 2.4

        return .05 + sum(a * linear(b) for a, b in zip((.2126, .7152, .0722), color))

    lo, hi = sorted(map(luminance, (rgb, bg)))
    return hi / lo


def theme(out, name, palette):
    roles = ["10", "11", *(f"4;{n}" for n in SLOTS)]
    osc = "".join(f"\\033]{role};#{rgb}\\007" for role, rgb in zip(roles, palette.split()))
    script = f"printf '{osc}'; " if osc else ""
    script += 'exec "$0" --demo --no-update-check'
    with Terminal(["sh", "-c", script, TARGET / "debug/corral"], cols=100, rows=18) as t:
        t.wait_for("@demo")
        prefix(t, "shift+5")
        t.wait_for("▶ 2  bash")
        t.settle()
        shot = t.screenshot(out / f"{name}.png")
        colors = dict(re.findall(r"^(\w+)\s+#(\w+)$", t._remote("get-colors"), re.M))
        bg = bytes.fromhex(colors["background"])
        cyan = bytes.fromhex(colors["color6"])
        ansi = t.screen(ansi=True).splitlines()[1]

        def color_before(text=None):
            values = re.findall(r"38:2:(\d+):(\d+):(\d+)", ansi.split(text)[0] if text else ansi)
            return bytes(map(int, values[-1]))

        # The last explicit foreground on this line paints the right border.
        border = color_before()
        title = color_before("2  bash")
        inactive = color_before("┌")
        assert contrast(title, bg) >= 4.5 and contrast(border, bg) >= 3, (name, ansi)
        assert border != inactive and (contrast(cyan, bg) < 3 or border == cyan), (name, ansi)
        w, h = t.cell
        assert contains_color(shot, "#" + border.hex(), (99*w, 3*h, 100*w, 8*h), tolerance=2)
        print(name, border.hex(), round(contrast(border, bg), 2), round(contrast(title, bg), 2))
        prefix(t, "o")
        t.wait_for("▶ 1  bash")
        assert "▶ 2  bash" not in t.screen()


def offline(out):
    with tempfile.TemporaryDirectory(prefix="corral-offline-") as root:
        s = Servers(Path(root))
        config = s.root / "XDG_CONFIG_HOME/corral/config.toml"
        config.parent.mkdir()
        for kind, path in [("rex", s.rex), ("herdr-core", s.core)]:
            for source in ("default", "config", "cli"):
                args = []
                settings = f'backends=["work={kind}"]\n'
                if source == "config":
                    settings += '[sockets]\nwork="~/missing.sock"\n'
                elif source == "cli":
                    args = ["--socket", "work=~/missing.sock"]
                config.write_text(settings)
                expected = path if source == "default" else s.root / "HOME/missing.sock"
                with Terminal(s.corral(*args), cols=100, rows=10) as t:
                    t.wait_for("Server not running")
                    t.wait_for(str(expected))
                    if source == "config":
                        t.resize(40, 10)
                        t.settle()
                        t.screenshot(out / f"offline-{kind}.png")
                        assert "missing.sock" in t.screen(), t.screen()


def layouts(out):
    with private() as s:
        seed(s)
        doc = s.hc("doc.get", name="herdr-app")
        tabs = doc["value"]["spaces"][0]["tabs"]
        names = ["build", "dev", "tests", "logs", "infra", "notes", "db", "docs", "api", "ssh"]
        for i, name in enumerate(names, 3):
            addr = s.hc("terminal.run", argv=["/bin/sh", "-c", f"echo READY{i}; exec /bin/sh"])["address"]
            block = dict(type="block", id=f"pane{i}", content=dict(terminal=addr))
            tabs.append(dict(id=f"tab{i}", name=name, root=dict(type="row", id=f"row{i}", children=[block])))
        s.hc("doc.set", name="herdr-app", **doc)
        with Terminal(s.corral(), cols=120, rows=24) as t:
            t.wait_for("HISTORYEND")
            prefix(t, "5")
            t.wait_for("READY5")
            for width in (120, 80, 56, 55, 40, 20, 12):
                t.resize(width, 24)
                t.settle()
                t.screenshot(out / f"width-{width}.png")
                lines = t.screen().splitlines()
                bar = lines[0]
                assert "5 tests" in bar, bar
                if width < 56:
                    assert "herdr-core" in lines[-1], lines[-1]
                if width <= 56:
                    first = int(re.search(r"‹(\d+)", bar)[1])
                    last = int(re.search(r"(\d+)›", bar)[1])
                    assert first + last + len(re.findall(r" \d+ \w+", bar)) == len(tabs), bar
                if width == 40:
                    prefix(t, "w")
                    t.wait_for("Switch")
                    t.settle()
                    t.screenshot(out / "switch-40.png")
                    assert "t5 p1  tests" in t.screen() and "t6 p1  logs" in t.screen(), t.screen()
                    t.key("Escape")
                    t.wait_for("READY5")
                    w, h = t.cell
                    t.click(w // 2, h // 2)
                    t.wait_for("ALTERNATE")
                    prefix(t, "5")
                    t.wait_for("READY5")
                    t.click(39 * w + w // 2, h // 2)
                    t.wait_for("READY7")
                    prefix(t, "5")
                    t.wait_for("READY5")
            t.resize(80, 24)
            t.wait_for("● herdr-core")
            prefix(t, "b")
            until(lambda: "herdr-core" in t.screen().splitlines()[-1], "server in status")
            t.settle()
            t.screenshot(out / "hidden-80.png")
            t.resize(40, 24)
            prefix(t, "1")
            t.wait_for("HISTORYEND")
            t.settle()
            t.screenshot(out / "first-40.png")
            assert "‹" not in t.screen().splitlines()[0]
            prefix(t, "p")
            t.wait_for("READY12")
            t.settle()
            t.screenshot(out / "last-40.png")
            assert "›" not in t.screen().splitlines()[0]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--out", type=Path, default=TARGET / "layout")
    args = parser.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)
    for name, palette in THEMES.items():
        theme(args.out, name, palette)
    offline(args.out)
    if HC and REX:
        layouts(args.out)
    else:
        print("SKIP private server layouts require herdr-core and rex")
