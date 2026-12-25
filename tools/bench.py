#!/usr/bin/env python
"""Small rg vs rgapi benchmark.

Creates temporary text fixtures, then compares ripgrep CLI startup/search cost with rgapi's in-process search. Import and fixture creation time are outside the timed sections.
"""

import argparse, shutil, subprocess, tempfile, timeit
from pathlib import Path

from rgapi import rg as rgapi_rg

PATTERN = "needle_rgapi_bench"
REPEATS = 7
# Directory, filename, file count, target bytes, matching indices, searches per timing.
FIXTURES = (
    ("large", "large_{:02}.txt", 6, 2_000_000, (1,4), 1),
    ("many-small", "small_{:04}.txt", 800, 1_500, (123,654), 1),
    ("tiny", "tiny_{}.txt", 8, 400, (3,), 30),
)


def make_fixture(directory, filename, count, size, hits):
    directory.mkdir()
    line = "alpha beta gamma delta epsilon zeta eta theta iota kappa\n"
    text = line * max(1, size // len(line))
    for i in range(count):
        content = text + f"{PATTERN} only here\n" if i in hits else text
        (directory/filename.format(i)).write_text(content)


def rg_cli(root, pattern):
    cmd = ["rg", "--color", "never", "--no-heading", "--line-number", pattern, str(root)]
    return subprocess.run(cmd, check=True, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True).stdout


def rgapi(root, pattern): return rgapi_rg(pattern, str(root))


def bench_one(name, func, root, pattern, number=1):
    timer = timeit.Timer(lambda: func(root, pattern))
    times = timer.repeat(repeat=REPEATS, number=number)
    best = min(times) / number
    avg = sum(times) / len(times) / number
    print(f"{name:24} best {best * 1000:8.2f} ms   avg {avg * 1000:8.2f} ms")


def bench(root, pattern):
    print(f"fixture: {root}")
    print(f"pattern: {pattern}")
    for name, filename, count, size, hits, number in FIXTURES:
        make_fixture(root/name, filename, count, size, hits)
        if number==1: print(f"{name.replace('-', ' ')} files: {count} x {size:,} bytes")
    print(f"repeats: {REPEATS}\n")

    # Warm imports, dynamic libraries, and disk caches before timing.
    rgapi(root/'large', pattern)
    rg_cli(root/'large', pattern)

    for name, *_, number in FIXTURES:
        label = name if number==1 else f"{name} x{number}"
        for program, func in [("rg", rg_cli), ("rgapi", rgapi)]: bench_one(f"{program} {label}", func, root/name, pattern, number)
        print()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pattern", default=PATTERN, help="Regex to search; fixtures contain 'needle_rgapi_bench only here'")
    args = parser.parse_args()
    if shutil.which("rg") is None: raise SystemExit("rg executable not found")
    with tempfile.TemporaryDirectory(prefix="rgapi-bench-") as d: bench(Path(d), args.pattern)


if __name__ == "__main__": main()
