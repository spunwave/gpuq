#!/usr/bin/env python3
"""Make the overview video, docs/overview.mp4 (1920x1080) and docs/overview-square.mp4 (1080x1080), from scenes.html:

    uv run --with playwright docs/video/render.py

Needs ffmpeg with libx264 and a Chromium: `playwright install chromium`, or CHROMIUM=/usr/bin/chromium.
A few browsers share the frames (JOBS=4); a frame that is the same as the one before is not drawn again.
"""
import os
import pathlib
import subprocess
import tempfile
from concurrent.futures import ProcessPoolExecutor

from playwright.sync_api import sync_playwright

HERE = pathlib.Path(__file__).resolve().parent
DOCS = HERE.parent
FPS = 30
JOBS = int(os.environ.get('JOBS', 4))
OUTPUTS = [(1920, 1080, DOCS / 'overview.mp4'), (1080, 1080, DOCS / 'overview-square.mp4')]


def frames(w, h, folder, part):
    """Draw one part of the JOBS parts of the video into `folder`; returns the number of all frames."""
    with sync_playwright() as p:
        browser = p.chromium.launch(executable_path=os.environ.get('CHROMIUM'), args=['--disable-lcd-text'])
        page = browser.new_page(viewport={'width': w, 'height': h})
        page.on('pageerror', lambda e: print(e))
        page.goto(f'{(HERE / "scenes.html").as_uri()}?w={w}&h={h}')
        fonts = page.evaluate('''async () => { await document.fonts.ready; draw(0); draw(5); draw(TOTAL - 1);
            await Promise.all([...document.fonts].map(f => f.load())); before = ''; return document.fonts.size }''')
        assert fonts == 4
        total = round(page.evaluate('TOTAL') * FPS)
        last = None
        for i in range(total * part // JOBS, total * (part + 1) // JOBS):
            out = pathlib.Path(folder, f'f{i:04d}.png')
            if page.evaluate(f'draw({i / FPS})'):
                page.screenshot(path=out)
                last = out
            else:
                out.symlink_to(last)
        browser.close()
    return total


def main():
    with ProcessPoolExecutor(JOBS) as pool:
        for w, h, out in OUTPUTS:
            with tempfile.TemporaryDirectory(dir=os.environ.get('FRAMES')) as tmp:
                total = max(pool.map(frames, [w] * JOBS, [h] * JOBS, [tmp] * JOBS, range(JOBS)))
                subprocess.run(['ffmpeg', '-loglevel', 'error', '-y', '-framerate', str(FPS), '-i', f'{tmp}/f%04d.png',
                                '-vf', 'scale=out_color_matrix=bt709:out_range=tv', '-c:v', 'libx264', '-preset', 'slow',
                                '-crf', '18', '-threads', str(JOBS), '-pix_fmt', 'yuv420p', '-colorspace', 'bt709',
                                '-color_primaries', 'bt709', '-color_trc', 'bt709', '-movflags', '+faststart', str(out)],
                               check=True)
            print(f'{out.relative_to(DOCS.parent)}: {w}x{h}, {total / FPS:.1f} s, {out.stat().st_size / 1e6:.1f} MB')


if __name__ == '__main__':
    main()
