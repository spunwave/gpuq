"""Text as SVG outlines, in the two typefaces of the spunwave brand (SIL OFL 1.1).

GitHub loads no fonts inside an SVG, so every letter in the README pictures is a path.
The fonts are fetched once from the @fontsource packages into ~/.cache/gpuq-readme.
"""
import pathlib
import urllib.request

from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.pens.transformPen import TransformPen
from fontTools.ttLib import TTFont

CACHE = pathlib.Path.home() / '.cache/gpuq-readme'
SANS, MONO = 'instrument-sans', 'geist-mono'


class Font:
    def __init__(self, family, weight):
        name = f'{family}-latin-{weight}-normal.woff2'
        path = CACHE / name
        if not path.exists():
            CACHE.mkdir(parents=True, exist_ok=True)
            urllib.request.urlretrieve(f'https://cdn.jsdelivr.net/npm/@fontsource/{family}@5/files/{name}', path)
        self.font = TTFont(path)
        self.cmap = self.font.getBestCmap()
        self.glyphs = self.font.getGlyphSet()
        self.upm = self.font['head'].unitsPerEm

    def path(self, text, size, x=0, y=0, tracking=0):
        """The outline of `text` with its baseline at (x, y), and its width. `tracking` in em."""
        k = size / self.upm
        pen = SVGPathPen(self.glyphs, ntos=lambda v: f'{v:.2f}'.rstrip('0').rstrip('.'))
        start = x
        for c in text:
            g = self.glyphs[self.cmap[ord(c)]]
            g.draw(TransformPen(pen, (k, 0, 0, -k, x, y)))
            x += g.width * k + tracking * size
        return pen.getCommands(), x - tracking * size - start
