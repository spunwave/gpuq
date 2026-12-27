#!/usr/bin/env python3
"""Draw the diagram of the README, docs/overview.svg:

    uv run --with fonttools --with brotli docs/readme/src/overview.py

Twice the same card and the same jobs: without gpuq one breaks at the edge of the card, with gpuq
it stands in line and goes in when there is room. The width of a block is its VRAM. The first
frame says it all, and is what stays where nothing moves (reduced motion). The type and the blocks
are those of the cover, the name is the gpuq logo (gpuq-lockup.svg), and coral stands for gpuq only:
the bird and the card it looks after.
"""
import pathlib
import re

from outline import SANS, Font

HERE = pathlib.Path(__file__).resolve().parent
DOCS = HERE.parents[1]
BEAK, BIRD, NAME = re.findall(r' d="([^"]+)"', (HERE / 'gpuq-lockup.svg').read_text())
W, H = 1200, 640
LAGOON, TINT, BLUSH, INK, CORAL, RED = '#008C7E', '#86D8CB', '#FFE9E4', '#16181C', '#E5534B', '#C23A32'
# class: its fill (or stroke) in the light and in the dark theme
COLORS = {
    'bg': (BLUSH, INK), 'ink': (INK, '#fff'), 'paper': ('#fff', INK), 'card': ('#fff', '#2A3036'), 'edge': (INK, '#fff'),
    'render': (INK, BLUSH), 'on-render': ('#fff', INK), 'beak': (RED, '#FFB4A8'), 'eye': (BLUSH, '#fff'),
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


def card(y, edge='class="card edge"'):
    return f'<rect {edge} x="{LEFT}" y="{y}" width="{24 * GB}" height="{HIGH}" rx="17" stroke-width="4"/>'


def broken(x, y, gb, name):
    """A block whose part past the edge of the card is broken off."""
    y0, h, x1 = y + IN, HIGH - 2 * IN, x + gb * GB - GAP
    zig = [f'{EDGE + dx} {y0 + f * h:.1f}' for f, dx in [(0, 0), (.22, 9), (.4, -7), (.63, 8), (.8, -6), (1, 2)]]
    left = f'M{x + GAP + 12} {y0}L{"L".join(zig)}H{x + GAP + 12}q-12 0 -12 -12V{y0 + 12}q0 -12 12 -12z'
    right = f'M{x1 - 12} {y0 + h}q12 0 12 -12V{y0 + 12}q0 -12 -12 -12L{"L".join(zig)}z'
    return (f'<path {COMFY[0]} d="{left}"/><path {COMFY[0]} transform="translate(30 14) rotate(9 {EDGE} {y0 + h})" d="{right}"/>'
            + text(name, 36, x + 17, y + HIGH / 2 + 13, COMFY[1]))


def fails(x, y, s):
    """What the program says, with a cross: no color, so it is not taken for gpuq's."""
    w = sans.path(s, 38, 0, 0, -.015)[1]
    return (f'<rect class="ink" x="{x}" y="{y - 34}" width="{w + 88:.1f}" height="68" rx="12"/>'
            f'<path class="cross" stroke-width="6" stroke-linecap="round" d="M{x + 24} {y - 10}l20 20m0 -20l-20 20"/>'
            + text(s, 38, x + 62, y + 13, 'class="paper"'))


def title(word, y, k, bird):
    """`word` and the name on one baseline; with the bird it is the logo as it is, `k` times its size."""
    x = LEFT + sans.path(word, 54, 0, 0, -.015)[1] + 20
    name = f'<path class="ink" transform="translate({106 if bird else 0} 92.2)" d="{NAME}"/>'
    if bird:
        name += (f'<path class="beak" d="{BEAK}"/><path fill="{CORAL}" fill-rule="evenodd" d="{BIRD}"/>'
                 '<circle class="eye" cx="10.6" cy="10.3" r="2.7"/>')
    return text(word, 54, LEFT, y, ink) + f'<g transform="translate({x:.1f} {y - 92.2 * k:.1f}) scale({k})">{name}</g>'


# ---- what moves: seconds of a 20 s loop, and the state from there on ----
LOOP = 20


def x(v):
    return f'transform:translateX({v}px)'


def o(v):
    return f'opacity:{v}'


comfy_in, blender_in, out = LEFT - LINE, LEFT + 10 * GB - (LINE + 10 * GB + 6), W - LINE + 10
MOVES = {
    'llama': [(3.2, o(1)), (4, o(0)), (13, o(0)), (13.8, o(1))],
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
    return ''.join(f'.{c}{{{"stroke" if c == "edge" else "fill"}:{v[i]}}}' for c, v in COLORS.items()) \
        + f'.cross{{stroke:{COLORS["paper"][i]}}}'


def g(cls, body):
    return f'<g class="a {cls}">{body}</g>'


ink = 'class="ink"'
COMFY = f'fill="{TINT}"', f'fill="{INK}"'
says = ('Without gpuq, ComfyUI does not fit next to llama.cpp and runs out of memory. '
        'With gpuq, ComfyUI and Blender wait in line and run when the card has room.')
line = (g('comfy', block(LINE, LOW, 10, 'ComfyUI', *COMFY))
        + g('blender', block(LINE + 10 * GB + 6, LOW, 11, 'Blender', 'class="render"', 'class="on-render"')))
svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-label="{says}">
<!-- Made by docs/readme/src/overview.py; do not edit by hand. -->
<style>{style(0)}.run{{opacity:0}}
@media (prefers-color-scheme:dark){{{style(1)}}}
@media (prefers-reduced-motion:no-preference){{.a{{animation:{LOOP}s cubic-bezier(.65,0,.35,1) infinite}}{"".join(frames(k, v) for k, v in MOVES.items())}}}</style>
<defs><clipPath id="c"><rect width="{W}" height="{H}" rx="24"/></clipPath></defs>
<g clip-path="url(#c)"><rect class="bg" width="{W}" height="{H}"/>
{title('Without', TOP - 34, .76, False)}
{text('24 GB GPU', 32, EDGE - sans.path('24 GB GPU', 32, 0, 0, -.015)[1], TOP - 34, ink)}
{card(TOP)}
{block(LEFT, TOP, 17, 'llama.cpp', f'fill="{LAGOON}"', 'fill="#fff"')}
{broken(LEFT + 17 * GB, TOP, 10, 'ComfyUI')}
{fails(LINE + 116, TOP + HIGH / 2, 'out of memory')}
{title('With', LOW - 42, .92, True)}
{card(LOW, f'class="card" stroke="{CORAL}"')}
{g('llama', block(LEFT, LOW, 17, 'llama.cpp', f'fill="{LAGOON}"', 'fill="#fff"'))}
{g('gone', line)}
{g('wait', text('wait their turn', 46, LINE + 4, LOW - 34, ink))}
{g('run', text('run side by side', 46, LINE + 4, LOW + HIGH / 2 + 16, ink))}
</g></svg>
'''
(DOCS / 'overview.svg').write_text(svg)
print(f'{DOCS / "overview.svg"}: {len(svg) // 1024} KiB')
