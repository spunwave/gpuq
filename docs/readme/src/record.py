#!/usr/bin/env python3
"""Record the real `gpuq top` for the README: uv run --with pyte docs/readme/src/record.py GPUQ OUT.json

Starts a private gpuq daemon (own home, state and ports) on two simulated cards: a directory
laid out like amdgpu's sysfs, whose VRAM counters follow the simulated programs below. gpuq
itself is the real binary, and so are the leases, the queue and the screen. Nothing here touches
a gpuq service or a GPU of the machine. top.py turns OUT.json into docs/readme/top.svg.

An OUT that ends in .js gets the other story, the one of the overview video, on one card:
    uv run --with pyte docs/readme/src/record.py GPUQ docs/video/recording.js
"""
import json
import os
import pathlib
import pty
import select
import shutil
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import fcntl
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

import pyte

GPUQ = str(pathlib.Path(sys.argv[1]).resolve())
OUT = pathlib.Path(sys.argv[2])
VIDEO = OUT.suffix == '.js'
WARMUP = float(os.environ.get('WARMUP', 20 if VIDEO else 200))   # seconds of history before the recording
COLS, ROWS = (136, 18) if VIDEO else (112, 24)
API, GATE, LLM = 19390, 19434, 19435
CARDS = {'gpu0': ('0000:03:00.0', 24560), 'gpu1': ('0000:0c:00.0', 16368)}
MODEL, MODEL_MIB = 'qwen3.8:27b', 18900
if VIDEO:
    CARDS = {'gpu0': CARDS['gpu0']}
    MODEL_MIB = 17 * 1024
MIB = 1024 * 1024
IDLE = 10 if VIDEO else 9   # the chat pause a batch job waits for (300 s by default)

root = pathlib.Path(tempfile.mkdtemp(prefix='gpuq-demo-'))
use = root / 'use'
use.mkdir()
sysfs = root / 'sysfs'
for i, (pci, total) in enumerate(CARDS.values()):
    d = sysfs / pci
    d.mkdir(parents=True)
    for name, text in [('mem_info_vram_total', total * MIB), ('mem_info_vram_used', 0),
                       ('mem_info_gtt_used', 0), ('mem_info_vram_vendor', 'samsung'),
                       ('unique_id', f'{0x1111aaaa2222bbbb + i:016x}')]:
        (d / name).write_text(f'{text}\n')

(root / 'config.toml').write_text(f'''
[gate]
port = {GATE}
backend = "http://127.0.0.1:{LLM}"
[api]
port = {API}
[gpu]
vendor = "amd"
sysfs_root = "{sysfs}"
driver_settle_s = 1
[llm]
backend = "ollama"
resident = "{MODEL}"
idle_s = {IDLE}
gap_s = 4
reload_delay_s = {2 if VIDEO else 3}
''')
env = {'HOME': str(root), 'PATH': f'{root}:/usr/bin:/bin', 'TERM': 'xterm-256color', 'COLORTERM': 'truecolor',
       'LANG': 'C.UTF-8', 'TZ': 'UTC', 'GPUQ_API': f'127.0.0.1:{API}', 'DEMO_USE': str(use)}

# A simulated GPU program: takes its VRAM over two seconds, keeps it, gives it back at the end.
(root / 'job.py').write_text('''
import os, pathlib, random, signal, sys, time
mib, secs = int(sys.argv[1]), float(sys.argv[2])
f = pathlib.Path(os.environ["DEMO_USE"]) / f"{os.environ['GPUQ_CARD']}.{os.getpid()}"
end = [time.time() + secs]
for s in (signal.SIGUSR1, signal.SIGTERM, signal.SIGINT):
    signal.signal(s, lambda *_: end.__setitem__(0, time.time() + 1.2))   # save, then exit
start = time.time()
while time.time() < end[0]:
    k = min(1, (time.time() - start + .3) / 2)
    f.write_text(str(int(mib * k * random.uniform(.975, 1))))
    time.sleep(.4)
f.unlink()
''')
# `blender`, for the command shown in the video
(root / 'blender').write_text(f'#!/bin/sh\nexec /usr/bin/python3 {root}/job.py 9900 25\n')
(root / 'blender').chmod(0o755)

llm_mib = 0.0
loaded = False


def counters():
    """Keep the cards' VRAM counters at the sum of what runs on them."""
    while True:
        sums = {c: 310 if c == 'gpu0' else 40 for c in CARDS}
        sums['gpu0'] += int(llm_mib)
        for f in use.iterdir():
            try:
                sums[f.name.split('.')[0]] += int(f.read_text() or 0)
            except (FileNotFoundError, ValueError):
                pass
        for c, (pci, _) in CARDS.items():
            p = sysfs / pci / 'mem_info_vram_used'
            p.with_suffix('.new').write_text(f'{sums[c] * MIB}\n')
            p.with_suffix('.new').rename(p)
        time.sleep(.1)


class Ollama(BaseHTTPRequestHandler):
    """The few Ollama routes gpuq uses, with one model."""
    def log_message(self, *_):
        pass

    def answer(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        models = [{'name': MODEL, 'model': MODEL, 'size_vram': MODEL_MIB * MIB}] if loaded else []
        self.answer({'models': models} if self.path == '/api/ps' else {'version': '0.12.0'})

    def do_POST(self):
        global llm_mib, loaded
        body = json.loads(self.rfile.read(int(self.headers.get('Content-Length', 0))) or b'{}')
        if body.get('keep_alive') == 0:
            loaded, llm_mib = False, 0
        elif not loaded:
            for k in range(1, 13):
                llm_mib = MODEL_MIB * k / 12
                time.sleep(.2)
            loaded = True
        time.sleep(body.get('options', {}).get('demo_s', 0))
        self.answer({'model': MODEL, 'done': True})


procs = []


def job(name, cls, vram, mib, secs, *flags):
    procs.append(subprocess.Popen(
        [GPUQ, 'run', '--class', cls, '--vram', vram, '--name', name, *flags, '--',
         '/usr/bin/python3', str(root / 'job.py'), str(mib), str(secs)],
        env=env, cwd=root, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, start_new_session=True))


def chat(secs):
    def ask():
        req = urllib.request.Request(f'http://127.0.0.1:{GATE}/api/chat', method='POST',
                                     data=json.dumps({'model': MODEL, 'options': {'demo_s': secs}}).encode(),
                                     headers={'Content-Type': 'application/json'})
        urllib.request.urlopen(req, timeout=120).read()
    threading.Thread(target=ask, daemon=True).start()


W = WARMUP
SCRIPT = [   # (seconds, what)
    (0, lambda: job('whisper', 'interactive', '4G', 3700, 9999, '--card', 'gpu1')),
    (W * .3, lambda: job('train-lora', 'batch', '9G', 8900, W * .7 + 16, '--card', 'gpu1', '--yieldable')),
    (W - 14, lambda: chat(15)),
    (W - 12, lambda: job('blender-render', 'batch', '11G', 10400, 999, '--card', 'gpu0', '--yieldable')),
    (W - 5, lambda: job('comfyui', 'interactive', '10G', 9500, 14, '--card', 'gpu0')),
    (W + 2, lambda: job('video-encode', 'batch', '6G', 5400, 11, '--card', 'gpu1')),
    (W + 24, lambda: chat(9)),
]
LENGTH = 34
COMMAND = 'gpuq run --vram 10G -- blender -b scene.blend -a'
if VIDEO:
    SCRIPT = [
        (W - 6, lambda: chat(8)),
        (W + 5, lambda: procs.append(subprocess.Popen(
            [GPUQ, *COMMAND.split()[1:]], env=env, cwd=root, stdout=subprocess.DEVNULL,
            stderr=open(root / 'run.log', 'w'), start_new_session=True))),
        (W + 26, lambda: job('comfyui', 'interactive', '8G', 7600, 12)),
    ]
    LENGTH = 52


def runs(row):
    """A row as runs of one look, [text, fg, bg, bold], without the blanks at its end."""
    out = []
    for ch, *look in row:
        if out and out[-1][1:] == look:
            out[-1][0] += ch
        else:
            out.append([ch, *look])
    while out and not out[-1][0].strip() and out[-1][2] == 'default':
        out.pop()
    return out


def version():
    """What `gpuq --version` prints in a terminal: the bird, and the text beside it."""
    pid, fd = pty.fork()
    if pid == 0:
        time.sleep(.5)   # until the size is set
        os.execve(GPUQ, [GPUQ, '--version'], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', 20, 80, 0, 0))
    screen = pyte.Screen(80, 20)
    stream = pyte.ByteStream(screen)
    try:
        while data := os.read(fd, 65536):
            stream.feed(data)
    except OSError:   # the end, on Linux
        pass
    os.waitpid(pid, 0)
    rows = [runs([(c.data, c.fg, c.bg, c.bold) for c in (screen.buffer[y][x] for x in range(80))]) for y in range(20)]
    return [r for r in rows if r]


def main():
    threading.Thread(target=counters, daemon=True).start()
    threading.Thread(target=ThreadingHTTPServer(('127.0.0.1', LLM), Ollama).serve_forever, daemon=True).start()
    log = open(root / 'daemon.log', 'w')
    daemon = subprocess.Popen([GPUQ, 'daemon', '-c', str(root / 'config.toml')], env=env, cwd=root,
                              stdout=log, stderr=log)
    top = 0
    try:
        time.sleep(4)
        t0 = time.time()
        todo = list(SCRIPT)
        top, fd = pty.fork()
        if top == 0:
            os.execve(GPUQ, [GPUQ, 'top', '--interval', '0.5'], env)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack('HHHH', ROWS, COLS, 0, 0))
        os.kill(top, signal.SIGWINCH)
        screen = pyte.Screen(COLS, ROWS)
        stream = pyte.ByteStream(screen)
        frames = []
        while (t := time.time() - t0) < W + LENGTH:
            while todo and t >= todo[0][0]:
                todo.pop(0)[1]()
            got = False
            while select.select([fd], [], [], .05)[0]:
                stream.feed(os.read(fd, 65536))
                got = True
            if got and t >= W:
                rows = [[(c.data, c.fg, c.bg, c.bold) for c in (screen.buffer[y][x] for x in range(COLS))]
                        for y in range(ROWS)]
                if not frames or frames[-1]['rows'] != rows:
                    frames.append({'t': round(t - W, 2), 'rows': rows})
        rec = {'cols': COLS, 'rows': ROWS, 'length': LENGTH, 'frames': frames}
        if VIDEO:   # each different line once; a frame is its time and the numbers of its lines
            lines = {}
            for f in frames:
                f['rows'] = [lines.setdefault(json.dumps(runs(r), ensure_ascii=False), len(lines)) for r in f['rows']]
            rec |= {'frames': [[f['t'], f['rows']] for f in frames], 'command': COMMAND, 'version': version(),
                    'answer': (root / 'run.log').read_text().splitlines()}
            OUT.write_text('// The real screen of gpuq top on a simulated card. Made by docs/readme/src/record.py; '
                           f'do not edit by hand.\nconst REC = {json.dumps(rec)};\nREC.lines = [\n'
                           + ',\n'.join(lines) + '\n];\n')
        else:
            OUT.write_text(json.dumps(rec))
        print(f'{len(frames)} frames')
    finally:
        for p in procs:
            if p.poll() is None:
                p.terminate()
        if top:
            os.kill(top, signal.SIGTERM)
        time.sleep(1.5)
        daemon.terminate()
        daemon.wait()
        shutil.rmtree(root, ignore_errors=True)


main()
