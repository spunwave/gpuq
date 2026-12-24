#!/usr/bin/env python3
"""Draw the README cover, docs/readme/cover.svg and cover-dark.svg:

    uv run --with fonttools --with brotli docs/readme/src/cover.py

The picture is VRAM (up) over time (right). ComfyUI does not fit above Ollama, so it waits;
once the model is unloaded it runs next to the render. Colors, type and logo are the spunwave
brand's; the red is gpuq's own on spunwave.com. The logo files are used as they are.
"""
import pathlib
import re

from outline import MONO, SANS, Font

HERE = pathlib.Path(__file__).resolve().parent
W, H = 1280, 540
LAGOON, TINT, GROUND, DEEP, INK, RED = '#008C7E', '#86D8CB', '#DDF4EF', '#006D62', '#16181C', '#E5534B'
THEMES = {
    'cover.svg': dict(logo='spunwave-lockup.svg', bg=GROUND, ink=INK, dots=LAGOON, dot_op=.27, line=INK,
                      llm=(LAGOON, '#fff'), wait=RED, comfy=(RED, '#fff'), render=(INK, '#fff'), encode=(TINT, INK)),
    'cover-dark.svg': dict(logo='spunwave-lockup-white.svg', bg=INK, ink='#fff', dots=TINT, dot_op=.2, line='#fff',
                           llm=(LAGOON, '#fff'), wait='#FF8A80', comfy=(RED, '#fff'), render=(GROUND, INK), encode=(TINT, INK)),
}
name, sans = Font(MONO, 500), Font(SANS, 600)

# the chart: 24 GB from FLOOR up to CEIL
FLOOR, CEIL, LEFT = 512, 128, 640
gb = lambda n: n * (FLOOR - CEIL) / 24
GAP = 5


def block(x1, x2, low, size, paint, label):
    """`size` GB from `low` GB up, between x1 and x2 (past the edge: it goes on)."""
    y, h = FLOOR - gb(low + size), gb(size)
    d, w = sans.path(label, 36, 0, 0, -.015)
    x = x1 + 24 if x2 > W else x1 + (x2 - x1 - w) / 2
    return (f'<rect x="{x1}" y="{y + GAP / 2:.1f}" width="{x2 - x1}" height="{h - GAP:.1f}" rx="12" fill="{paint[0]}"/>'
            f'<path fill="{paint[1]}" transform="translate({x:.1f} {y + h / 2 + 12:.1f})" d="{d}"/>')


def cover(t):
    logo = (HERE / t['logo']).read_text()
    box = re.search(r'viewBox="([^"]+)"', logo)[1]
    logo = re.sub(r'^.*?<svg[^>]*>|</svg>\s*$', '', logo, flags=re.S)
    text = lambda f, s, size, x, y, tr: f'<path fill="{t["ink"]}" d="{f.path(s, size, x, y, tr)[0]}"/>'
    y0, y1 = FLOOR - gb(27), FLOOR - gb(17)
    waits, ww = sans.path('waits', 36, 0, 0, -.015)
    cap, cw = sans.path('24 GB GPU', 32, 0, 0, -.01)
    return f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-label="gpuq by spunwave: share your GPUs without running out of VRAM">
<!-- Made by docs/readme/src/cover.py; do not edit by hand. -->
<defs><clipPath id="c"><rect width="{W}" height="{H}" rx="24"/></clipPath>
<pattern id="d" width="20" height="20" patternUnits="userSpaceOnUse"><circle cx="10" cy="10" r="1.3" fill="{t['dots']}" fill-opacity="{t['dot_op']}"/></pattern>
<linearGradient id="f"><stop offset=".36" stop-color="#fff" stop-opacity="0"/><stop offset=".62" stop-color="#fff"/></linearGradient>
<mask id="m"><rect width="{W}" height="{H}" fill="url(#f)"/></mask></defs>
<g clip-path="url(#c)"><rect width="{W}" height="{H}" fill="{t['bg']}"/>
<rect width="{W}" height="{H}" fill="url(#d)" mask="url(#m)"/>
<svg x="60" y="56" width="268" height="54.1" viewBox="{box}">{logo}</svg>
{text(name, 'gpuq', 232, 46, 316, -.055)}
{text(sans, 'Share your GPUs without', 44, 60, 436, -.02)}
{text(sans, 'running out of VRAM.', 44, 60, 488, -.02)}
{block(LEFT, 868, 0, 17, t['llm'], 'Ollama')}
{block(876, 1300, 0, 11, t['render'], 'Blender')}
{block(876, 1098, 11, 10, t['comfy'], 'ComfyUI')}
{block(1106, 1300, 11, 8, t['encode'], 'ffmpeg')}
<path fill="{t['ink']}" transform="translate({W - 40 - cw:.1f} {CEIL - 18})" d="{cap}"/>
<rect x="722" y="{y0:.1f}" width="146" height="{y1 - y0 - GAP / 2:.1f}" rx="12" fill="{t['bg']}" fill-opacity=".85" stroke="{t['wait']}" stroke-width="4" stroke-dasharray="11 8"/>
<path stroke="{t['line']}" stroke-width="3" d="M{LEFT} {CEIL}H{W}"/>
<path fill="{t['wait']}" transform="translate({722 + (146 - ww) / 2:.1f} {(y0 + y1) / 2 + 22:.1f})" d="{waits}"/>
</g></svg>
'''


for file, theme in THEMES.items():
    (HERE.parent / file).write_text(cover(theme))
    print(HERE.parent / file)
