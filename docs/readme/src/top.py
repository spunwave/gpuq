#!/usr/bin/env python3
"""Draw a recording of `gpuq top` (record.py) as an animated SVG, docs/readme/top.svg:

    uv run --with fonttools --with brotli docs/readme/src/top.py RECORDING.json

Every character and color is the recorded one; only the 16 basic terminal colors go through
the theme below, as in any terminal. What never changes is drawn once. Each part that changes
is a strip of its states, moved one step at a time.
"""
import json
import pathlib
import sys
from html import escape

from outline import MONO, Font

rec = json.loads(pathlib.Path(sys.argv[1]).read_text())
COLS, ROWS, LENGTH, frames = rec['cols'], rec['rows'], rec['length'], rec['frames']
STILL = 14   # the moment shown where nothing moves (reduced motion), in seconds
CW, CH, SIZE = 10, 22, 10 / .6
PAD, BAR = 22, 44
W, H = COLS * CW + 2 * PAD, ROWS * CH + BAR + 2 * PAD - 6
THEME = {'default': '#e6e9ec', 'e5e5e5': '#aab1ba', '7f7f7f': '#8d95a0', '00cd00': '#4fd6a4', 'cdcd00': '#f0c661',
         'cd0000': '#ff7b72'}
fonts = {False: Font(MONO, 400), True: Font(MONO, 600)}
ids, defs = {}, []
color = lambda c: THEME.get(c, '#' + c)


def glyph(ch, bold):
    if (ch, bold) not in ids:
        ids[ch, bold] = f'g{len(ids)}'
        shape = {'●': '<circle cx="5" cy="-5.6" r="4.2"/>', '■': '<path d="M.8 -10h8.4v8.4h-8.4z"/>'}.get(ch)
        if shape is None:
            shape = f'<path d="{fonts[bold].path(ch, SIZE)[0]}"/>'
        defs.append(shape.replace(' ', f' id="{ids[ch, bold]}" ', 1))
    return ids[ch, bold]


def draw(cells, y):
    """One row of cells ((column, char, fg, bg, bold), ...) with its top at y."""
    out, i = [], 0
    while i < len(cells):   # backgrounds
        j = i
        while j < len(cells) and cells[j][3] == cells[i][3] and cells[j][0] - cells[i][0] == j - i:
            j += 1
        if cells[i][3] != 'default':
            out.append(f'<path fill="{color(cells[i][3])}" d="M{cells[i][0] * CW} {y}h{(j - i) * CW}v{CH}h-{(j - i) * CW}z"/>')
        i = j
    i = 0
    while i < len(cells):   # runs of one color; block characters as one shape
        ch, fg = cells[i][1], cells[i][2]
        block = ch in '█░'
        j = i
        while j < len(cells) and cells[j][2] == fg and (cells[j][1] == ch if block else cells[j][1] not in '█░'):
            j += 1
        run = cells[i:j]
        if block:
            fill = color(fg) if ch == '█' else 'url(#s)'
            x, w = run[0][0] * CW, len(run) * CW
            out.append(f'<path fill="{fill}" d="M{x} {y + 2}h{w}v{CH - 4}h-{w}z"/>')
        else:
            uses = ''.join(f'<use href="#{glyph(c[1], c[4])}" x="{c[0] * CW}"/>' for c in run if c[1] != ' ')
            if uses:
                out.append(f'<g fill="{color(fg)}" transform="translate(0 {y + 16})">{uses}</g>')
        i = j
    return ''.join(out)


body, css = [], []
still = max(i for i, f in enumerate(frames) if f['t'] <= STILL)
for y in range(ROWS):
    rows = [[tuple(c) for c in f['rows'][y]] for f in frames]
    # a space looks the same whatever its text color
    rows = [[(c[0], 'default', c[2], False) if c[0] == ' ' else c for c in r] for r in rows]
    moving = [x for x in range(COLS) if any(r[x] != rows[0][x] for r in rows)]
    body.append(draw([(x, *rows[0][x]) for x in range(COLS) if x not in set(moving)], y * CH))
    parts = []
    for x in moving:
        if parts and x - parts[-1][1] <= 3:
            parts[-1][1] = x
        else:
            parts.append([x, x])
    for a, b in parts:
        fixed = {x for x in range(a, b + 1)} - set(moving)
        states, steps = [], []
        for f, r in zip(frames, rows):
            s = tuple((x - a, *r[x]) for x in range(a, b + 1) if x not in fixed)
            if s not in states:
                states.append(s)
            k = states.index(s)
            if not steps or steps[-1][1] != k:
                steps.append((f['t'], k))
        name = f'k{len(css)}'
        at = states.index(tuple((x - a, *rows[still][x]) for x in range(a, b + 1) if x not in fixed))
        stops = [(0 if i == 0 else t / LENGTH * 100, k) for i, (t, k) in enumerate(steps)]
        css.append(f'@keyframes {name}{{' + ''.join(
            f'{p:.2f}%{{transform:translateY({-k * CH}px)}}' for p, k in stops)
            + f'to{{transform:translateY({-stops[-1][1] * CH}px)}}}}#{name}{{animation-name:{name};transform:translateY({-at * CH}px)}}')
        body.append(f'<svg x="{a * CW}" y="{y * CH}" width="{(b - a + 1) * CW}" height="{CH}"><g id="{name}">'
                    + ''.join(draw(s, i * CH) for i, s in enumerate(states)) + '</g></svg>')

title, tw = fonts[False].path('gpuq top', 15, 0, 0)
label = 'gpuq top: two GPUs with their VRAM bars, the running leases, the waiting jobs and the latest events'
svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-label="{escape(label)}">
<!-- The real screen of gpuq top on simulated cards. Made by docs/readme/src/record.py and top.py; do not edit by hand. -->
<style>
g[id^=k]{{animation-duration:{LENGTH}s;animation-iteration-count:infinite;animation-timing-function:step-end}}
{"".join(css)}
svg svg>path,g[id^=k]>path{{shape-rendering:crispEdges}}
@media (prefers-reduced-motion:reduce){{g[id^=k]{{animation:none}}}}
</style>
<defs><pattern id="s" width="5" height="5.5" patternUnits="userSpaceOnUse"><path fill="#59616c" d="M0 0h2v2h-2zM2.5 2.75h2v2h-2z"/></pattern>
{"".join(defs)}</defs>
<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="#16181c" stroke="#3a4049"/>
<path stroke="#2b3037" d="M1 {BAR}.5h{W - 2}"/>
<g fill="#4b525c"><circle cx="24" cy="22.5" r="6"/><circle cx="44" cy="22.5" r="6"/><circle cx="64" cy="22.5" r="6"/></g>
<path fill="#8d95a0" transform="translate({(W - tw) / 2:.1f} 27.5)" d="{title}"/>
<svg x="{PAD}" y="{BAR + PAD - 6}" width="{COLS * CW}" height="{ROWS * CH}">{"".join(body)}</svg>
</svg>
'''
out = pathlib.Path(__file__).resolve().parent.parent / 'top.svg'
out.write_text(svg)
print(f'{out}: {len(svg) // 1024} KiB, {len(css)} moving parts, {W}x{H}')
