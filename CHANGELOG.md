# Changelog

## Unreleased

- Matched the Python dashboard’s colours, spacing, bold aliases and usage indicators. Added weekly pace warnings, local reset clocks, plan and login details, model limits and an Auto view ordered by headroom.

- Bare `cswap` and `tui` open the account overview and action menu. Choose Auto-switch view (`g`) for a dry-run, then press `l` and confirm to go live. Esc stops Auto and returns to the menu. The active account expands in place with usage bars and reset times. Watch shows all cards and Auto shows recent decisions. Theme offers a session-only ASCII animation. Added switch confirmation and a read-only `--cached` view.
- Restored the upstream defaults of 90%, `best` and account-wide limits. Log monitoring and additional near-limit polling now require explicit settings. Existing settings remain in effect.
- On Unix the idle dashboard and auto loop sleep until input, a signal or the next scheduled check. The dashboard redraws only changed rows.

Updates for [claude-swap 1.9.0](https://github.com/realiti4/claude-swap/tree/v1.9.0)

- Added API-key session launches, `tui --auto`, `watch --auto`, `--no-mouse`, and `on` and `off` for boolean settings.
- Added a handoff to the optional upstream pin proxy for Remote Control.
- Usage bars respect account thresholds. Capped spend shows zero when the server omits utilization. Organizations with no plan back off for a day.
- Automatic switching accepts held usage readings, respects exhausted accounts’ poll intervals, and skips rejected logins or unreadable session records.
- Preserved newer backups and damaged profile configs. Added checks for slot moves, removals, conflicting placeholder addresses, stale locks and interrupted migrations.
- Adopted the upstream development branch’s `.auto-live.lock` to coordinate live engines.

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
