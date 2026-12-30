# Changelog

## Unreleased

## 0.3.1

Restores the thin upstream usage bars with terminal-background sensing, and brings in the upstream fixes merged since 0.3.0’s baseline — through [claude-swap](https://github.com/realiti4/claude-swap) `53550e3` and then `57c4cd1`. Install names are unchanged: the PyPI distribution is `cswap-rust` and the Cargo package and command remain `cswap`. The known gaps listed under 0.3.0 are unchanged.

### Dashboard

- Restored the thin upstream-style usage bars (`━`/`╸` on a `─` track with the `┃` threshold tick) in `list`, `status` and the watch/dashboard cards, replacing 0.3.0’s block glyphs. Widths, severity colours, half-cell precision and the plain piped layout are unchanged.
- `ui.theme=auto` now senses the terminal background (OSC 11 + DA1, fail-safe to dark) before choosing a palette, fixing the light-background case where the empty track was painted near-black and 0% looked full. Explicit `dark`/`light` never probe, and nothing probes for `--json`, piped output, `run`/`rc`/`pin`, multiplexers without passthrough, or non-terminal output; `ui.theme=light` remains the override there.

### Upstream fixes through 53550e3

- `add --slot` (and `add-token`) now store the new login before deleting the old one: credentials, config and roster are published first, the previous login is restored on failure, case-only email changes are refused, and a cleanup error after publishing is logged rather than reported as failure.
- A login confirmed to belong to another lineage is named as such (`foreign-lineage`) by auto-switch and `cswap run` instead of being blamed on the network, and is refused before a refresh is spent on it.
- When a login read during a macOS Keychain failure cannot be verified and so is not saved, that is now logged once (fingerprint head only, never credential bytes).
- Automatic switching and `switch` rotation/`best` now pass over an account whose login has ended, naming the remedy (`cswap login N`); an explicit `switch N` is unchanged, and ended accounts are still polled so a session-renewed login can rejoin the same tick.
- Every token-refresh request is logged with its account, result and duration; the transient cause carries only the status and sanitised `retry-after`/`x-request-id` headers — never response bodies or tokens.
- Each auto-switch tick now reads every account whose usage is due, backed by a shared attempts ledger that caps usage reads at 28 per hour (rows without the new field, from either tool, read as zero attempts and stay eligible).

### Upstream session and login fixes through 57c4cd1

- `cswap run` saves a session profile’s newer login before it writes the profile again, so a token the session refreshed is not overwritten; if that login cannot be saved or read, the launch stops with a sign-in remedy instead.
- A read that cannot see an account’s stored login no longer decides the login is dead: quarantine is struck only on a confirmed verdict, with backoff and any live lease preserved.
- A quarantine now follows its account when the account moves to another slot (matched by account and organisation ids), instead of staying behind on the old slot.
- On macOS, an unchanged account store is not re-read for the dashboard’s display snapshot, and a saved login already read is kept for display while the Keychain has not changed. Every fetch, refresh and switch still reads fresh; a manual refresh, switch or account edit invalidates the snapshot.
- `cswap run` leaves a running session’s login alone when the login check fails or cannot confirm the account, joining the profile only on a confirmed match.

### Skipped upstream work and coverage

- Not ported: the menu-bar “Quit waits for a running refresh or switch” change (#825) — this build has no menu-bar app. The related cache-invalidation one-liners for the menu bar/Textual app map to the dashboard’s refresh/switch/edit invalidation above.
- Regression coverage now pins the slim bar’s glyph set and filled extent at 0/3/39/74/99/100% on `list`, `status` and the watch cards, so neither the block glyphs nor the dark-palette-on-light track can return unnoticed.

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
