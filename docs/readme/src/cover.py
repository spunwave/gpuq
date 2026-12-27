#!/usr/bin/env python3
"""Draw the README cover, docs/readme/cover.svg:

    uv run --with fonttools --with brotli docs/readme/src/cover.py

The picture is VRAM (up) over time (right). ComfyUI does not fit above llama.cpp, so it waits;
once the model is unloaded it runs next to the render. Colors, type and logo are the spunwave
brand's; the red is gpuq's own on spunwave.com. The logo files are used as they are.
The file holds both themes and follows prefers-color-scheme: a <picture> with a second file
would break on crates.io, which leaves relative paths in srcset alone.
"""
import pathlib
import re

from outline import MONO, SANS, Font

HERE = pathlib.Path(__file__).resolve().parent
W, H = 1280, 540
LAGOON, TINT, GROUND, INK, RED = '#008C7E', '#86D8CB', '#DDF4EF', '#16181C', '#E5534B'
# class: its fill (or stroke) in the light and in the dark theme
COLORS = {
    'bg': (GROUND, INK), 'ink': (INK, '#fff'), 'dot': (LAGOON, TINT), 'line': (INK, '#fff'),
    'wait': (RED, '#FF8A80'), 'render': (INK, GROUND), 'on-render': ('#fff', INK),
}
name, sans = Font(MONO, 500), Font(SANS, 600)

# the chart: 24 GB from FLOOR up to CEIL
FLOOR, CEIL, LEFT = 512, 128, 640
gb = lambda n: n * (FLOOR - CEIL) / 24
GAP = 5
# x, y, width, height. The ring of the bird stands on the baseline of the name and is as high as its x.
LOCKUP, BIRD = (60, 56, 268, 54.1), (60, 152, 130.2, 208)


def block(x1, x2, low, size, fill, on, label):
    """`size` GB from `low` GB up, between x1 and x2 (past the edge: it goes on)."""
    y, h = FLOOR - gb(low + size), gb(size)
    d, w = sans.path(label, 36, 0, 0, -.015)
    x = x1 + 24 if x2 > W else x1 + (x2 - x1 - w) / 2
    return (f'<rect x="{x1}" y="{y + GAP / 2:.1f}" width="{x2 - x1}" height="{h - GAP:.1f}" rx="12" {fill}/>'
            f'<path {on} transform="translate({x:.1f} {y + h / 2 + 12:.1f})" d="{d}"/>')


def logo(file, theme, x, y, w, h):
    """The logo as it is, shown in one theme."""
    svg = (HERE / file).read_text().replace('gap', f'gap-{theme}')
    box = re.search(r'viewBox="([^"]+)"', svg)[1]
    inner = re.sub(r'^.*?<svg[^>]*>|</svg>\s*$', '', svg, flags=re.S)
    return f'<svg class="{theme}" x="{x}" y="{y}" width="{w}" height="{h}" viewBox="{box}">{inner}</svg>'


def style(i):
    return ''.join(f'.{c}{{{"stroke" if c == "line" else "fill"}:{v[i]}}}' for c, v in COLORS.items()) \
        + f'.box{{stroke:{COLORS["wait"][i]}}}.{("dark", "light")[i]}{{display:none}}.{("light", "dark")[i]}{{display:inline}}'


text = lambda f, s, size, x, y, tr: f'<path class="ink" d="{f.path(s, size, x, y, tr)[0]}"/>'
fill = lambda c: f'fill="{c}"'
y0, y1 = FLOOR - gb(27), FLOOR - gb(17)
waits, ww = sans.path('waits', 36, 0, 0, -.015)
cap, cw = sans.path('24 GB GPU', 32, 0, 0, -.01)
svg = f'''<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" aria-label="gpuq by spunwave: share your GPUs without running out of VRAM">
<!-- Made by docs/readme/src/cover.py; do not edit by hand. -->
<style>{style(0)}
@media (prefers-color-scheme:dark){{{style(1)}}}</style>
<defs><clipPath id="c"><rect width="{W}" height="{H}" rx="24"/></clipPath>
<pattern id="d" width="20" height="20" patternUnits="userSpaceOnUse"><circle class="dot" cx="10" cy="10" r="1.3" fill-opacity=".25"/></pattern>
<linearGradient id="f"><stop offset=".36" stop-color="#fff" stop-opacity="0"/><stop offset=".62" stop-color="#fff"/></linearGradient>
<mask id="m"><rect width="{W}" height="{H}" fill="url(#f)"/></mask></defs>
<g clip-path="url(#c)"><rect class="bg" width="{W}" height="{H}"/>
<rect width="{W}" height="{H}" fill="url(#d)" mask="url(#m)"/>
{logo('spunwave-lockup.svg', 'light', *LOCKUP)}
{logo('spunwave-lockup-white.svg', 'dark', *LOCKUP)}
{logo('gpuq-mark.svg', 'light', *BIRD)}
{logo('gpuq-mark-dark.svg', 'dark', *BIRD)}
{text(name, 'gpuq', 157, 218, 293, -.055)}
{text(sans, 'Share your GPUs without', 44, 60, 436, -.02)}
{text(sans, 'running out of VRAM.', 44, 60, 488, -.02)}
{block(LEFT, 868, 0, 17, fill(LAGOON), fill('#fff'), 'llama.cpp')}
{block(876, 1300, 0, 11, 'class="render"', 'class="on-render"', 'Blender')}
{block(876, 1098, 11, 10, fill(RED), fill('#fff'), 'ComfyUI')}
{block(1106, 1300, 11, 8, fill(TINT), fill(INK), 'ffmpeg')}
<path class="ink" transform="translate({W - 40 - cw:.1f} {CEIL - 18})" d="{cap}"/>
<rect class="bg box" x="722" y="{y0:.1f}" width="146" height="{y1 - y0 - GAP / 2:.1f}" rx="12" fill-opacity=".85" stroke-width="4" stroke-dasharray="11 8"/>
<path class="line" stroke-width="3" d="M{LEFT} {CEIL}H{W}"/>
<path class="wait" transform="translate({722 + (146 - ww) / 2:.1f} {(y0 + y1) / 2 + 22:.1f})" d="{waits}"/>
</g></svg>
'''
out = HERE.parent / 'cover.svg'
out.write_text(svg)
print(f'{out}: {len(svg) // 1024} KiB')
