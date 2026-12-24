#!/usr/bin/env python3
"""Draw the diagram of the README, docs/overview.svg:

    uv run --with fonttools --with brotli docs/readme/src/overview.py

Twice the same card and the same jobs: without gpuq one breaks at the edge of the card, with gpuq
it stands in line and goes in when there is room. The width of a block is its VRAM. The first
frame says it all, and is what stays where nothing moves (reduced motion). Colors and type are
those of the cover; the bird is the gpuq logo (docs/video/logo.js).
"""
import pathlib
import re

from outline import SANS, Font

DOCS = pathlib.Path(__file__).resolve().parents[2]
LOGO = dict(re.findall(r"(\w+): '([^']+)'", (DOCS / 'video/logo.js').read_text()))
W, H = 1200, 640
LAGOON, GROUND, INK, CORAL, RED = '#008C7E', '#DDF4EF', '#16181C', '#E5534B', '#C23A32'
# class: its fill (or stroke) in the light and in the dark theme
COLORS = {
    'bg': (GROUND, INK), 'ink': (INK, '#fff'), 'card': ('#fff', '#2A3036'), 'edge': (INK, '#fff'), 'bad': (RED, '#FF8A80'),
    'render': (INK, GROUND), 'on-render': ('#fff', INK), 'beak': (RED, '#FFB4A8'), 'eye': (GROUND, '#fff'),
}
sans = Font(SANS, 600)
GB, LEFT, HIGH, IN, GAP = 26, 44, 132, 8, 3   # one gigabyte, the card, its height, room around and between blocks
EDGE = LEFT + 24 * GB
TOP, LOW = 118, 460                            # the two cards
LINE = EDGE + 34                               # where the line starts


def text(s, size, x, y, look):
    return f'<path {look} d="{sans.path(s, size, x, y, -.015)[0]}"/>'


def block(x, y, gb, name, look, on):
    return (f'<rect x="{x + GAP}" y="{y + IN}" width="{gb * GB - 2 * GAP}" height="{HIGH - 2 * IN}" rx="12" {look}/>'
            + text(name, 40, x + 22, y + HIGH / 2 + 14, on))


def card(y):
    return f'<rect class="card edge" x="{LEFT}" y="{y}" width="{24 * GB}" height="{HIGH}" rx="17" stroke-width="4"/>'


def broken(x, y, gb, name):
    """A block whose part past the edge of the card is broken off."""
    y0, h, x1 = y + IN, HIGH - 2 * IN, x + gb * GB - GAP
    zig = [f'{EDGE + dx} {y0 + f * h:.1f}' for f, dx in [(0, 0), (.22, 9), (.4, -7), (.63, 8), (.8, -6), (1, 2)]]
    left = f'M{x + GAP + 12} {y0}L{"L".join(zig)}H{x + GAP + 12}q-12 0 -12 -12V{y0 + 12}q0 -12 12 -12z'
    right = f'M{x1 - 12} {y0 + h}q12 0 12 -12V{y0 + 12}q0 -12 -12 -12L{"L".join(zig)}z'
    red = f'fill="{RED}"'
    return (f'<path {red} d="{left}"/><path {red} transform="translate(30 14) rotate(9 {EDGE} {y0 + h})" d="{right}"/>'
            + text(name, 36, x + 17, y + HIGH / 2 + 13, 'fill="#fff"'))


def bird(x, y, h):
    s = h / 134.2
    return (f'<g transform="translate({x - 84 * s:.1f} {y - h}) scale({s:.4f})"><path class="beak" d="{LOGO["beak"]}"/>'
            f'<path fill="{CORAL}" fill-rule="evenodd" d="{LOGO["bird"]}"/><circle class="eye" cx="10.6" cy="10.3" r="2.7"/></g>')


# ---- what moves: seconds of a 20 s loop, and the state from there on ----
LOOP = 20


def x(v):
    return f'transform:translateX({v}px)'


def o(v):
    return f'opacity:{v}'


comfy_in, blender_in, out = LEFT - LINE, LEFT + 10 * GB - (LINE + 10 * GB + 6), W - LINE + 10
MOVES = {
    'ollama': [(3.2, o(1)), (4, o(0)), (13, o(0)), (13.8, o(1))],
    'comfy': [(4.4, x(0)), (5.8, x(comfy_in)), (12.7, x(comfy_in)), (12.71, x(out)), (14.2, x(out)), (15.6, x(0))],
    'blender': [(6.2, x(0)), (7.6, x(blender_in)), (12.7, x(blender_in)), (12.71, x(out)), (14.8, x(out)), (16.2, x(0))],
    'gone': [(11.8, o(1)), (12.6, o(0)), (12.8, o(0)), (12.81, o(1))],
    'wait': [(4, o(1)), (4.4, o(0)), (16.4, o(0)), (17, o(1))],
    'run': [(7.8, o(0)), (8.4, o(1)), (11.6, o(1)), (12, o(0))],
}


def frames(name, steps):
    first, last = steps[0][1], steps[-1][1]
    body = f'0%{{{first}}}' + ''.join(f'{t / LOOP * 100:.5g}%{{{s}}}' for t, s in steps) + f'to{{{last}}}'
    return f'@keyframes {name}{{{body}}}.{name}{{animation-name:{name}}}'


def style(i):
    return ''.join(f'.{c}{{{"stroke" if c == "edge" else "fill"}:{v[i]}}}' for c, v in COLORS.items())


def g(cls, body):
    return f'<g class="a {cls}">{body}</g>'


ink = 'class="ink"'
says = ('Without gpuq, ComfyUI does not fit next to Ollama and runs out of memory. '
        'With gpuq, ComfyUI and Blender wait in line and run when the card has room.')
line = (g('comfy', block(LINE, LOW, 10, 'ComfyUI', f'fill="{CORAL}"', 'fill="#fff"'))
        + g('blender', block(LINE + 10 * GB + 6, LOW, 11, 'Blender', 'class="render"', 'class="on-render"')))
svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-label="{says}">
<!-- Made by docs/readme/src/overview.py; do not edit by hand. -->
<style>{style(0)}.run{{opacity:0}}
@media (prefers-color-scheme:dark){{{style(1)}}}
@media (prefers-reduced-motion:no-preference){{.a{{animation:{LOOP}s cubic-bezier(.65,0,.35,1) infinite}}{"".join(frames(k, v) for k, v in MOVES.items())}}}</style>
<defs><clipPath id="c"><rect width="{W}" height="{H}" rx="24"/></clipPath></defs>
<g clip-path="url(#c)"><rect class="bg" width="{W}" height="{H}"/>
{text('Without gpuq', 50, LEFT, TOP - 34, ink)}
{text('24 GB GPU', 36, EDGE - sans.path('24 GB GPU', 36, 0, 0, -.015)[1], TOP - 34, ink)}
{card(TOP)}
{block(LEFT, TOP, 17, 'Ollama', f'fill="{LAGOON}"', 'fill="#fff"')}
{broken(LEFT + 17 * GB, TOP, 10, 'ComfyUI')}
{text('out of memory', 46, LINE + 142, TOP + HIGH / 2 + 16, 'class="bad"')}
{text('With gpuq', 50, LEFT, LOW - 34, ink)}
{card(LOW)}
{g('ollama', block(LEFT, LOW, 17, 'Ollama', f'fill="{LAGOON}"', 'fill="#fff"'))}
{g('gone', line)}
{bird(EDGE - 24, LOW - 1, 160)}
{g('wait', text('wait their turn', 46, LINE + 4, LOW - 34, ink))}
{g('run', text('run side by side', 46, LINE + 4, LOW + HIGH / 2 + 16, ink))}
</g></svg>
'''
(DOCS / 'overview.svg').write_text(svg)
print(f'{DOCS / "overview.svg"}: {len(svg) // 1024} KiB')
