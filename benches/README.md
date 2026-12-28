# Benchmark baseline

A repeatable timing baseline on a fixed sandboxed fixture. Nothing here is
part of the shipped binary or its runtime path.

## Fixture

`make_fixture.py` builds a sandboxed HOME the way `tests/common`'s Sandbox
does (linux file backends): eight stored accounts, file credentials, a primed
usage cache, a switch log, and 60 transcript files of 100 prompts each
(seeded content; only the base time follows the clock so records stay inside
the ledger's windows).

The sandbox seams (`CSWAP_TEST_PLATFORM`, fake Keychain) are compiled out of
release builds, so on a Mac the shipped binary cannot run against this
fixture. Build a bench binary instead — release profile (same opt-level and
LTO) with only `debug-assertions` added back to enable those seams; there
are no `debug_assert!` calls in `src/`, so codegen is otherwise identical:

```sh
RUSTFLAGS="-C debug-assertions=yes -C overflow-checks=no" \
  CARGO_TARGET_DIR=.context/tmp/bench-target cargo build --release
```

## Run

```sh
python3 benches/make_fixture.py .context/tmp/bench-fixture
python3 benches/bench.py --bin .context/tmp/bench-target/release/cswap
```

`bench.py` needs no hyperfine: it times repeated runs (warmups discarded)
and reports min/median/mean for `--version`, `list --cached`,
`status --cached`, `tokens` cold (ledger deleted per run) and `tokens`
incremental (warm ledger). Report binary size from the true
`cargo build --release` artifact, not the bench binary.
