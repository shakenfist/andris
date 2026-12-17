#!/usr/bin/env python3
"""A scrolling terminal for the desktop cost measurement.

Opens a borderless xterm at the top left of $DISPLAY, sized to fill --geometry
(1024x768 by default) with a fixed-cell font, and writes one line into it
every 1/--rate seconds (60 lines a second by default), on the script's own
clock. One line scrolls the terminal by one row, so the rate is also the
number of times a second the desktop changes, and it has to exceed the frame
rate being measured or the workload becomes the limit: 60 is above the 50
frames a second that andris's shortest frame interval allows. The rate is
the script's statement, never "as fast as the terminal goes": a terminal
asked to scroll faster than it can draw coalesces its redraws,
and the frame rate seen at the far end would then measure xterm's
scheduling rather than the desktop. A line is written, then the script sleeps
until the next is due; if the terminal stalls the script falls behind and says
so in the rate it reports, but never bursts to catch up.

Each line is a counter followed by random printable characters out to the
last column, so every cell of every row differs from the row it replaces and
the whole terminal changes with every line. Identical or short lines would
let a tile comparison see less change than a real scroll produces.

xterm is the real terminal, not a stand-in: a synthetic scroll would not be
comparable with the same workload on a person's own desktop. If xterm is not
installed the script stops. There is no window manager on a bare Xvfb, so the
terminal is placed and sized by its own options. The script checks that the
terminal came up with the rows and columns it asked for.

Prints READY once the terminal is up and the first line is about to be
written. After --duration seconds, or on SIGUSR1, writing stops and the
terminal stays on screen; the script prints

    STOPPED lines=N seconds=S rate=R cols=C rows=R

where rate is lines written over the writing period. The script then idles
until SIGTERM or SIGINT, when it closes the terminal.

Standard library only. Output is line-buffered so the shell script can wait
on it.
"""

import argparse
import os
import random
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time

# A fixed-cell bitmap font, so that columns and rows follow from pixels.
FONT = '9x15'
CELL_WIDTH = 9
CELL_HEIGHT = 15

# Printable characters for the body of a line: letters, digits and punctuation
# that the shell and the terminal pass through untouched.
ALPHABET = ('ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789'
            '!"#$%&()*+,-./:;<=>?@[]^_{|}~')

# Longest the script sleeps without checking for a stop request, in seconds.
SLICE = 0.05


def parse_geometry(text):
    try:
        width, height = (int(v) for v in text.lower().split('x'))
    except ValueError:
        raise SystemExit(f'--geometry must be WxH, for example 1024x768; got {text!r}')
    if width < CELL_WIDTH * 20 or height < CELL_HEIGHT * 5:
        raise SystemExit(f'--geometry {text} is too small for a terminal')
    return width, height


def make_line(rng, n, cols):
    """Line n: a counter, then random characters, cols - 1 wide so that it never wraps."""
    head = f'{n:08d} '
    return head + ''.join(rng.choices(ALPHABET, k=cols - 1 - len(head)))


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--geometry', default='1024x768', help='pixels the terminal fills, WxH')
    parser.add_argument('--rate', type=float, default=60.0,
                        help='lines a second to write, which is also how often the desktop changes')
    parser.add_argument('--duration', type=float, default=0.0,
                        help='seconds to write before stopping; 0 writes until SIGUSR1')
    parser.add_argument('--seed', type=int, default=8, help='line content seed')
    args = parser.parse_args()
    if args.rate <= 0:
        raise SystemExit('--rate must be positive')
    width, height = parse_geometry(args.geometry)
    cols = width // CELL_WIDTH
    rows = height // CELL_HEIGHT

    if not os.environ.get('DISPLAY'):
        raise SystemExit('DISPLAY is not set')
    xterm = shutil.which('xterm')
    if xterm is None:
        raise SystemExit('xterm is not installed; there is no substitute for the real terminal')

    state = {'writing': True, 'running': True}

    def stop_writing(_signum, _frame):
        state['writing'] = False

    def stop(_signum, _frame):
        state['running'] = False
        state['writing'] = False

    signal.signal(signal.SIGUSR1, stop_writing)
    signal.signal(signal.SIGTERM, stop)
    signal.signal(signal.SIGINT, stop)

    scratch = tempfile.mkdtemp(prefix='e2e-scroll.')
    fifo = os.path.join(scratch, 'lines')
    size_file = os.path.join(scratch, 'size')
    xterm_log = os.path.join(scratch, 'xterm.log')
    os.mkfifo(fifo)
    # The shell records the terminal's real size, then shows whatever arrives
    # on the fifo. -hold keeps the last screen up after the writer stops.
    shell = 'stty size > "$1"; exec cat "$2"'
    # -geometry is in cells, so the size the shell reports is the requested one
    # whatever font loaded. xterm substitutes its default for a missing font
    # and says so only on stderr, which is therefore what is checked.
    log = open(xterm_log, 'w')
    proc = subprocess.Popen(
        [xterm, '-hold', '-fn', FONT, '-b', '0', '-bw', '0', '+sb', '-geometry', f'{cols}x{rows}+0+0',
         '-e', 'sh', '-c', shell, 'sh', size_file, fifo], stderr=log)
    try:
        # Opening the write end blocks until cat has opened the read end, which
        # is the terminal being up.
        out = None
        while out is None:
            if proc.poll() is not None:
                raise SystemExit(f'xterm exited with status {proc.returncode} before it was ready')
            try:
                out = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
            except OSError:
                time.sleep(0.05)
        os.set_blocking(out, True)

        with open(size_file) as f:
            got_rows, got_cols = (int(v) for v in f.read().split())
        with open(xterm_log) as f:
            font_complaints = [line.strip() for line in f if re.search(r'(unable|cannot|can.t|could not) (to )?(open|load|find)\b.*font', line, re.I)]
        if font_complaints:
            raise SystemExit(f'xterm could not use font {FONT}, so the terminal is not the size asked for: '
                             f'{font_complaints[0]}; is xfonts-base installed?')
        if (got_cols, got_rows) != (cols, rows):
            raise SystemExit(f'asked for a {cols}x{rows} terminal and got {got_cols}x{got_rows}; '
                             f'is the display large enough?')
        print('READY', flush=True)

        rng = random.Random(args.seed)
        interval = 1.0 / args.rate
        start = time.monotonic()
        deadline = start + args.duration if args.duration > 0 else None
        due = start
        n = 0
        stopped = False
        while state['running']:
            now = time.monotonic()
            if state['writing'] and deadline is not None and now >= deadline:
                state['writing'] = False
            if not state['writing'] and not stopped:
                stopped = True
                seconds = now - start
                rate = n / seconds if seconds > 0 else 0.0
                print(f'STOPPED lines={n} seconds={seconds:.2f} rate={rate:.2f} cols={cols} rows={rows}', flush=True)
                os.close(out)
            if not state['writing']:
                time.sleep(0.2)
                continue
            if now < due:
                time.sleep(min(due - now, SLICE))
                continue
            os.write(out, (make_line(rng, n, cols) + '\n').encode())
            n += 1
            # Keep the cadence, but never burst to catch up after a stall.
            due = max(due + interval, time.monotonic())
    finally:
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        shutil.rmtree(scratch, ignore_errors=True)
    return 0


if __name__ == '__main__':
    sys.exit(main())
