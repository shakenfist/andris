#!/usr/bin/env python3
"""Read andris's session figures out of shaped-link rig case directories.

Each argument is a case directory holding an andris.log. For each one, in
argument order, print a record of the figures on the session-end line (the
longest-lived session, if the log holds several). Every figure is found by
its own label, so the timestamp, level and target that tracing puts in front
of the line, and the fields it puts after, do not matter.

A case in which andris logged no session end (a link too slow to finish the
setup) gets a record with status no-session, and the exit status is still 0.
Such a record still counts the periodic metrics lines, which tell a case where
andris never sent a frame from one whose session-end line was lost.

Usage: parse-andris-session.py [--tsv] CASE_DIR [CASE_DIR ...]
"""

import argparse
import json
import os
import re
import sys

ANSI = re.compile(r'\x1b\[[0-9;]*m')
SESSION_END = re.compile(r'session ends after (?P<secs>\d+(?:\.\d+)?) s: (?P<body>.*?); (?P<kb>\d+) kB written in all')
# Logged once an interval, and only when a frame went out, so a count of them
# is a floor on how long andris was serving a client.
METRICS = re.compile(r'metrics: \d')

# Each figure is anchored on its own label. The display rate is "display N
# kbit/s", which the stream's "stream frames N at N kbit/s" cannot match.
FIGURES = (
    ('display_kbit_s', r'\bdisplay (\d+(?:\.\d+)?) kbit/s'),
    ('ack_lag_ms', r'\back lag (\d+(?:\.\d+)?|-) ms'),
    # The shaped RTT, for checking the link was shaped as asked for.
    ('ping_ms', r'\bping (\d+(?:\.\d+)?|-) ms'),
    ('jpeg_draws', r'\bjpeg=(\d+)'),
    ('lz4_draws', r'\blz4=(\d+)'),
    # Draws sent uncompressed, which matters on a byte-starved link.
    ('bitmap_draws', r'\bbitmap=(\d+)'),
    ('streams_created', r'\bstreams created=(\d+)'),
    ('server_drops', r'\bserver drops (\d+)'),
    ('window_waits', r'\bwindow waits (\d+) for \d+ ms'),
    ('window_wait_ms', r'\bwindow waits \d+ for (\d+) ms'),
    # The display byte budget's own waits, which the ack window's do not
    # cover: either gate can hold a frame, and the two are told apart
    # here as the summary tells them apart.
    ('budget_waits', r'\bbudget waits (\d+) for \d+ ms'),
    ('budget_wait_ms', r'\bbudget waits \d+ for (\d+) ms'),
)
KEYS = (
    'case', 'status', 'sessions', 'duration_s', *(name for name, _ in FIGURES), 'kb_written',
    'metrics_lines',
)


def number(text):
    """Turn a figure into an int or a float; a dash, meaning unmeasured, is None."""
    if text == '-':
        return None
    return float(text) if '.' in text else int(text)


def sessions(lines):
    """Return an andris log's session-end matches, and how many periodic lines it holds.

    `lines` is any iterable of lines, so a log is read a line at a time rather
    than held whole: the slow cells run for minutes, and a longer run's log is
    correspondingly larger.
    """
    found = []
    periodic = 0
    for line in lines:
        plain = ANSI.sub('', line)
        match = SESSION_END.search(plain)
        if match:
            found.append(match)
        elif METRICS.search(plain):
            periodic += 1
    return found, periodic


def record(case_dir):
    """Build the record for one case directory."""
    out = dict.fromkeys(KEYS)
    out['case'] = os.path.basename(os.path.normpath(case_dir))
    out['sessions'] = 0
    out['metrics_lines'] = 0
    path = os.path.join(case_dir, 'andris.log')
    if not os.path.isfile(path):
        out['status'] = 'no-log'
        return out
    # UTF-8 explicitly, not the locale's encoding: the same log must parse the
    # same way under any LC_ALL.
    with open(path, encoding='utf-8', errors='replace') as f:
        found, out['metrics_lines'] = sessions(f)
    out['sessions'] = len(found)
    if not found:
        out['status'] = 'no-session'
        return out
    longest = max(found, key=lambda m: float(m.group('secs')))
    out['status'] = 'ok'
    out['duration_s'] = float(longest.group('secs'))
    out['kb_written'] = int(longest.group('kb'))
    for name, pattern in FIGURES:
        match = re.search(pattern, longest.group('body'))
        out[name] = number(match.group(1)) if match else None
    return out


def main(argv=None):
    parser = argparse.ArgumentParser(description='Parse andris session figures from rig case directories.')
    parser.add_argument('--tsv', action='store_true', help='print a header and tab-separated rows, not JSON lines')
    parser.add_argument('case_dirs', nargs='+', metavar='CASE_DIR')
    args = parser.parse_args(argv)
    for case_dir in args.case_dirs:
        if not os.path.isdir(case_dir):
            parser.error(f'{case_dir} is not a directory')
    records = [record(case_dir) for case_dir in args.case_dirs]
    if args.tsv:
        print('\t'.join(KEYS))
        for rec in records:
            print('\t'.join('' if rec[k] is None else str(rec[k]) for k in KEYS))
    else:
        for rec in records:
            print(json.dumps(rec))
    return 0


if __name__ == '__main__':
    sys.exit(main())
