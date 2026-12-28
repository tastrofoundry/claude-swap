#!/usr/bin/env python3
"""Repeatable timing baseline for cswap on the fixed bench fixture.

No hyperfine on this Mac, so this is the timing loop: each command runs in
the sandboxed fixture HOME (tests/common's linux file backends via
CSWAP_TEST_PLATFORM), warmups are discarded, and min/median/mean wall times
are reported. `tokens (cold)` deletes cache/tokens_ledger.json before every
timed run; `tokens (incremental)` keeps the ledger the first cold run built.

Usage:
  python3 benches/make_fixture.py .context/tmp/bench-fixture
  python3 benches/bench.py [--bin target/release/cswap] [--fixture .context/tmp/bench-fixture]
"""

import argparse
import os
import statistics
import subprocess
import sys
import time
from pathlib import Path


def bench_env(fixture: Path) -> dict:
    home = fixture / "home"
    return {
        "HOME": str(home),
        "USER": "tester",
        "PATH": os.environ.get("PATH", ""),
        "CSWAP_TEST_PLATFORM": "linux",
        "NO_COLOR": "1",
        "TZ": "UTC",
    }


def run_once(binary: str, args: list[str], env: dict, cwd: str) -> float:
    start = time.perf_counter()
    done = subprocess.run(
        [binary, *args], env=env, cwd=cwd,
        stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )
    elapsed = time.perf_counter() - start
    if done.returncode != 0:
        raise SystemExit(f"cswap {' '.join(args)} exited {done.returncode}")
    return elapsed * 1000.0


def measure(name: str, runs: int, fn) -> None:
    for _ in range(2):
        fn()
    samples = [fn() for _ in range(runs)]
    print(f"| {name} | {min(samples):.2f} | {statistics.median(samples):.2f} | "
          f"{statistics.fmean(samples):.2f} | {runs} |")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", default="target/release/cswap")
    parser.add_argument("--fixture", type=Path, default=Path(".context/tmp/bench-fixture"))
    args = parser.parse_args()

    binary = str(Path(args.bin).resolve())
    # Absolute: HOME is interpreted relative to the child's cwd (the fixture
    # home itself), so a relative fixture would silently measure an empty one.
    args.fixture = args.fixture.resolve()
    home = args.fixture / "home"
    if not home.is_dir():
        raise SystemExit(f"fixture missing: {home} (run make_fixture.py first)")
    env = bench_env(args.fixture)
    cwd = str(home)
    ledger = home / ".local" / "share" / "claude-swap" / "cache" / "tokens_ledger.json"

    size = Path(binary).stat().st_size
    print(f"binary: {binary} ({size} bytes)")
    print(f"fixture: {home}")
    print()
    print("| command | min ms | median ms | mean ms | runs |")
    print("|---|---:|---:|---:|---:|")

    measure("--version", 30, lambda: run_once(binary, ["--version"], env, cwd))
    measure("list --cached", 30, lambda: run_once(binary, ["list", "--cached"], env, cwd))
    measure("status --cached", 30, lambda: run_once(binary, ["status", "--cached"], env, cwd))

    def cold() -> float:
        ledger.unlink(missing_ok=True)
        return run_once(binary, ["tokens"], env, cwd)

    def incremental() -> float:
        return run_once(binary, ["tokens"], env, cwd)

    measure("tokens (cold)", 9, cold)
    # The last cold run left a warm ledger; incremental re-stats only.
    measure("tokens (incremental)", 15, incremental)
    return 0


if __name__ == "__main__":
    sys.exit(main())
