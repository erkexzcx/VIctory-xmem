#!/usr/bin/env python3
"""blackblip.py VIDEO [VIDEO..] [--area 300] [--dark 16] [--lit 40] [--crops OUTDIR]

Finds black flashes in a recording of the game: frames where a patch goes near-black
for a frame or two while the frames two before and two after show it lit (a face, a
lamp or a pole black for a moment after a camera cut). Prints one line per flagged
frame: file, frame, pixels, box (at 480x270). Camera cuts and loading screens flag
too (whole-frame boxes): look at the crops. Needs ffmpeg and numpy.
"""
import subprocess, sys, os
import numpy as np

args = sys.argv[1:]
def opt(name, default, conv=float):
    if name in args:
        i = args.index(name); v = conv(args[i + 1]); del args[i:i + 2]; return v
    return default
area = opt('--area', 300, int)
dark = opt('--dark', 16)
lit = opt('--lit', 40)
crops = opt('--crops', None, str)
W, H = 480, 270

def frames(video):
    p = subprocess.Popen(['ffmpeg', '-v', 'fatal', '-i', video, '-fps_mode', 'passthrough', '-vf',
                          f'scale={W}:{H},format=gray', '-f', 'rawvideo', '-'], stdout=subprocess.PIPE)
    n = W * H
    while True:
        b = p.stdout.read(n)
        if len(b) < n:
            break
        yield np.frombuffer(b, np.uint8).reshape(H, W).astype(np.int16)
    p.wait()

total = 0
for video in args:
    buf = []
    hits = []
    for i, f in enumerate(frames(video)):
        buf.append(f)
        if len(buf) > 5:
            buf.pop(0)
        if len(buf) < 5:
            continue
        a2, a1, c, b1, b2 = buf
        m = (c < dark) & (a2 > lit) & (b2 > lit)
        k = int(m.sum())
        if k >= area:
            ys, xs = np.nonzero(m)
            hits.append((i - 2, k, xs.min(), ys.min(), xs.max(), ys.max()))
    n = i + 1 if 'i' in dir() else 0
    for t, k, x0, y0, x1, y1 in hits:
        print(f'{os.path.basename(video)}\tframe {t}\tpixels {k}\tbox ({x0},{y0})-({x1},{y1})')
    print(f'{os.path.basename(video)}: {len(hits)} flagged of {n} frames', file=sys.stderr)
    total += len(hits)
    if crops and hits:
        os.makedirs(crops, exist_ok=True)
        for t, k, x0, y0, x1, y1 in hits[:20]:
            out = os.path.join(crops, f'{os.path.basename(video)}-{t:05d}.png')
            subprocess.run(['ffmpeg', '-v', 'error', '-i', video, '-fps_mode', 'passthrough', '-vf',
                            f"select='between(n,{t-2},{t+2})',scale=480:270,tile=5x1", '-frames:v', '1',
                            '-y', out])
print(f'total flagged {total}', file=sys.stderr)
