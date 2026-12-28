# Changelog

## Unreleased

## 0.3.0

Tracks [claude-swap 1.9.0](https://github.com/realiti4/claude-swap/tree/v1.9.0) and the nine upstream fixes that followed it, adds the keyboard dashboard, and restores upstream’s auto-switch defaults. This is the first release also distributed as a PyPI wheel (`uv tool install cswap-rust`), a crates.io crate (`cargo install cswap`) and prebuilt GitHub release binaries; see the README install section.

### Dashboard

- Matched the Python dashboard’s colours, spacing, bold aliases and usage indicators. Added weekly pace warnings, local reset clocks, plan and login details, model limits and an Auto view ordered by headroom.
- Bare `cswap` and `tui` open the account overview and action menu. Choose Auto-switch view (`g`) for a dry-run, then press `l` and confirm to go live. Esc stops Auto and returns to the menu. The active account expands in place with usage bars and reset times. Watch shows all cards and Auto shows recent decisions. Theme offers a session-only ASCII animation. Added switch confirmation and a read-only `--cached` view.
- On Unix the idle dashboard and auto loop sleep until input, a signal or the next scheduled check. The dashboard redraws only changed rows.

### From claude-swap 1.9.0

- Added API-key session launches, `tui --auto`, `watch --auto`, `--no-mouse`, and `on` and `off` for boolean settings.
- Added a handoff to the optional upstream pin proxy for Remote Control.
- Usage bars respect account thresholds. Capped spend shows zero when the server omits utilization. Organizations with no plan back off for a day.
- Automatic switching accepts held usage readings, respects exhausted accounts’ poll intervals, and skips rejected logins or unreadable session records.
- Preserved newer backups and damaged profile configs. Added checks for slot moves, removals, conflicting placeholder addresses, stale locks and interrupted migrations.
- Adopted the upstream development branch’s `.auto-live.lock` to coordinate live engines.

### Post-1.9.0 upstream fixes

- `add` chooses and verifies its slot at write time under the lock: a slot that changed while the question was asked is refused, as is an account list removed meanwhile, and the live login’s drift is re-checked under the lock.
- Directory mappings match under other capitals or Unicode form when they name the same directory on disk.
- A spend percentage ends compact account rows and stands in for “usage unknown” among auto-switch candidates.
- A renewed login without account ids is attributed by its sign-in stamp to its own slot, for the active-slot decision and the switch verdict alike.
- One live auto engine per machine: standby is announced once, promotion is reported, and the loop banner says `(standby)`.
- A refresh reply keeps its new tokens when another field is missing or malformed. `cswap run` stops when a set-aside login cannot be read.
- Auto-switch identity-checks a renewed token also when it could only be set aside; quarantine names both logins and holds when the set-aside token is adopted.
- A refreshed login that cannot be saved is not lost: `stash-write-failed` is its own error kind end to end, the gate makes a last set-aside attempt, and a session profile holding the spent grant is marked stale.

### Changed defaults

Unset `autoswitch.*` keys now take upstream 1.9.0’s values, reversing this port’s 0.2.0 choices: switch threshold 99.9% → 90%, strategy `weekly-first` → `best`, per-model limits (all) → account-wide only, limit watch on → off, and near-limit polling (60 s) → off. Settings files that set these keys keep their values; nothing already configured changes. To keep the 0.2.0 behaviour, set `autoswitch.threshold 99.9`, `autoswitch.strategy weekly-first`, `autoswitch.model all`, `autoswitch.limitWatch true` and `autoswitch.nearLimitIntervalSeconds 60`.

### Performance

- The token ledger scan (`cswap tokens`) makes fewer per-record allocations: timestamps are read in place, prompt and path lookups borrow instead of cloning, and hex keys are written into one buffer. On the new `benches/` fixture (60 transcripts × 100 prompts) a cold scan measures about 5% faster, with byte-identical output and ledger; incremental scans and the `--cached` surfaces are unchanged.

### Known gaps

- Not ported: the macOS menu bar app, `cswap desktop` on Windows, and setup-token usage probes (setup-token accounts show “usage unavailable”). `cswap upgrade` prints per-install-method upgrade commands rather than updating in place.
- Windows is untested, and Linux is verified in CI only — it has not been run by hand against real accounts there.
- Usage fetches and token refreshes have run against the test mock, not the real API, and `cswap desktop` has never started the real app. See “Status” in the README.

## 0.2.0

Follows [claude-swap](https://github.com/realiti4/claude-swap) 1.7.0 (from 1.3.0), and adds switching at the limit.

### From claude-swap 1.4 to 1.7

- **The live login decides which account is active.** `~/.claude.json` only names an account, and another program signed in to a different one can rewrite it. `list`, `status`, `switch`, `auto`, `run`, `export` and `import` now go by the login itself: the account ids recent Claude Code versions record inside it, then the stored copy holding the same login, then the name in the config. `status` says when the live login is not a managed account's.
- **Switching never files another account's login under the named slot** when the identity lookup has no answer (an expired token gets none). If the login turns out to be another managed account's newer one, that account's stored copy is updated.
- **Refresh tokens are spent later and more carefully.** An idle account's usage is requested first and its refresh token is used only after the server's own 401, never on a stored expiry time, a timeout, a network error, a 429 or a 5xx. The reply is waited for 30 seconds. The active account's renewal checks the login's ids under the locks and re-reads the live store before writing, so a sign-in that landed meanwhile is left alone.
- No request follows a redirect.
- A quarantined account is taken back up from its session profile when a `/login` there left a good login.
- `swap` and `move` refuse while the slot's login is being refreshed, and take a login an earlier refresh had set aside along with the account.
- A stored-login write that keeps the same refresh token no longer signs the account's session profile out.
- `cswap run`: `--require-session` refuses a directory with no mapped account; a launch stops if its slot is renumbered while it is being prepared; sessions no longer inherit `CLAUDE_SECURESTORAGE_CONFIG_DIR`.
- `cswap login`: refuses an input that cannot carry the sign-in code (use `--browser`); replaces an idle saved login, and keeps only the one Claude Code is using.
- `cswap add-token` refuses a claude.ai session key (`sk-ant-sid…`).
- New: `cswap rc` / `cswap remote-control`, `cswap tokens`, `cswap desktop` (macOS only in this port), `cswap list --usable-first` and `usableAt` in `list --json`, usage bars in `list` and `status` on a terminal.
- New setting `claude.disableAccountDialog`, which sets `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` in Claude Code's `settings.json` so open sessions continue after a switch without asking.
- macOS: a stored login too long for `security`'s standard input goes to the owner-only `.enc` file instead of the command line. The log file is owner-only.

### cswap's own

- `cswap auto` defaults: switch at 99.9% (was 90%), land on the account whose weekly window resets soonest (`weekly-first`, was `best`), and count every per-model weekly limit such as Fable's (`autoswitch.model all`).
- Limit watch (`autoswitch.limitWatch`): `cswap auto` switches as soon as Claude Code logs a quota refusal, read from the running sessions' logs every 5 seconds with no usage requests. `list`, `status` and `switch --strategy` take those reports into account.
- The active account is read more often close to its switch line while Claude Code is working (`autoswitch.nearLimitIntervalSeconds`), within the usage endpoint's hourly budget.
- A live login on a lineage the stored copy does not know is kept in a safety copy before the stored login is restored over it.

Not ported from 1.7.0: `cswap desktop` on Windows.

## 0.1.0

First version: a Rust port of [claude-swap](https://github.com/realiti4/claude-swap) 1.3.0 that shares its data directory and file formats.

- Account management: `add`, `login`, `add-token`, `remove`, `alias`, `move`, `swap`, `enable`/`disable`, `threshold`, `priority`.
- Switching: rotation, explicit target, `--strategy best` and `next-available`, `--force`, with ownership checks, safety copies and rollback.
- Usage: `list`, `status` and `watch`, with the shared usage cache, per-account poll plans, backoff and subscription plan labels.
- Token refresh through a per-account gate, with dead-token quarantine.
- `auto`: the `best`, `weekly-first`, `consume-first` and `priority-consume-first` strategies, per-model limits, cooldown, hysteresis, `--once`, `--dry-run` and the JSON event stream.
- Session mode: `run`, `map`, `unmap`.
- `export`, `import`, `import-usage`, `config`, `unclaimed`, `purge`.
- New: `list --cached` and `status --cached` (strictly read-only), and `--yes` for confirmation prompts.

Not ported: the full-screen TUI, the macOS menu bar app, `upgrade`, and setup-token usage probes.
