# Kitty end-to-end tests

Run from `tests/e2e` on Linux with Python 3.9+, Xvfb, kitty and kitten,
xdotool, ImageMagick (`import`, `convert`), DejaVu Sans Mono and Vim.
No Python packages are needed. Run `python3 selftest.py` or add
`--out artifacts/run1` to keep the screenshots and plain and ANSI dumps.
Choose different output directories for concurrent runs.

Each `Terminal` context owns an authenticated X display, software-rendered
kitty, a private control socket, home, XDG directories and tmux directory.
It inherits PATH and the working directory. Supply additional application
variables with repeated `--env NAME=VALUE` or Python's `env` mapping.
Use test commands and disposable servers. Processes can still access the
host filesystem. The supervisor reaps descendants when the context closes.

## Worked example

Kitty on a software-rendered virtual display can take up to about a second
to present the first image after the text appears. A stable screenshot from
`settle` can still show an empty frame. Use `wait_for_pixels` for image
assertions. It watches X11 without sending input, prints the measured delay
and requires every pixel of each requested colour to be inside the supplied
solid rectangles. An empty list checks that the colour disappears and stays
absent across subsequent frames. The default deadline is two seconds.

Capture three image placements, then send a real keystroke to delete them.

```sh
mkdir -p artifacts
python3 harness.py --size 80x24 --timeout 8 \
  -a 'wait:Images ready' -a settle -a png:artifacts/before.png \
  -a key:d -a 'wait:Images deleted' -a settle -a png:artifacts/after.png \
  -a text:artifacts/screen.txt -a ansi:artifacts/screen.ansi -- python3 graphics.py
```

```python
from harness import Terminal, color_bbox, contains_color, wait_for_pixels

with Terminal(["python3", "graphics.py"]) as t:
    t.wait_for("Images ready")
    w, h = t.cell
    expected = {"#ef325b": [(3*w, 3*h, 11*w, 7*h)]}
    shot = wait_for_pixels(t, "artifacts/before.png", expected)
    assert color_bbox(shot, "#ef325b", tolerance=2) == (3*w, 3*h, 11*w, 7*h)
    assert contains_color(shot, "#ef325b", (4*w, 4*h, 5*w, 5*h), tolerance=2)
    print(t.screen(ansi=True))
    t.key("d")
    t.wait_for("Images deleted")
    wait_for_pixels(t, "artifacts/after.png", {"#ef325b": []})
```

Regions use pixel coordinates with exclusive right and bottom edges. Tolerance
applies per RGB channel. A missing color gives a bounding box of `None`.

Actions run in order. Use `-a 'type:hello'`, `-a key:ctrl+b,c`, `-a key:enter`
or other X key names. Mouse actions take zero-based window pixels, e.g.
`click:50,20`, `drag:10,20,50,40`, `wheel:50,20,-2` (negative scrolls down).
Use `resize:100,30` for columns and rows. In Python the equivalents are
`t.type("hello")`, `t.key("ctrl+b", "c")`, `t.click(x,y)`, `t.drag(x,y,x2,y2)`,
`t.wheel(x,y,steps)` and `t.resize(cols,rows)`. `settle` waits for unchanged
pixels for 200 ms. With no actions the CLI settles and prints plain text.

Keep the command running through capture. For the Unicode and color fixture,
run `python3 harness.py -- sh -c 'python3 text.py; exec sleep 60'`.
Inside an existing test pane, `python3 graphics.py show` and
`python3 graphics.py delete` emit one-shot graphics commands.
