# cswap

A fast multi-account switcher for Claude Code, in a single binary.

`cswap` is a Rust port of [claude-swap](https://github.com/realiti4/claude-swap) by Onur Cetinkol, following its 1.7.0 release. It keeps the same commands, the same data directory and the same file formats, so the two tools are drop-in replacements for each other: install `cswap` next to an existing claude-swap setup and it picks up your accounts as they are.

- Switch between Claude accounts without logging out.
- See every account's plan, 5-hour and 7-day usage and reset times at a glance.
- Let it switch for you before you hit a rate limit.
- Run a second account in one terminal while the rest stay on your default.

## Why a port

Same behaviour, less waiting. Measured on an Apple Silicon Mac against claude-swap 1.3.0 (Python 3.13):

| | claude-swap | cswap |
|---|---|---|
| `--version` (start-up) | 99 ms | 7 ms |
| Peak memory at start-up | 34 MB | 6 MB |
| Installed size | 18 MB virtualenv + Python | 4 MB binary |
| Reading 12 stored logins from the macOS Keychain | 343 ms, one after another | 66 ms, concurrently |
| `tokens`, first scan of 9.4 GB of Claude Code transcripts (claude-swap 1.7.0) | 28 s, 3.1 GB of memory | 3.6 s, 0.8 GB |

With 12 accounts, `cswap list --cached` prints in about 50 ms and `cswap status --cached` in about 25 ms.

How these were measured: the `tokens` row is one run of each tool's ledger over the same 3,240 transcript files on an 18-core machine, with matching totals (later runs only read what is new: about 0.3 s). Median wall time over 30 runs for start-up (about 6 ms of both figures is the cost of spawning any process from the measuring script); Keychain figures are 12 lookups with the system `security` tool, sequential versus concurrent. Commands that read live usage are bound by the network, not by either tool.

## Install

```bash
git clone https://github.com/Tarang/cswap.git
cd cswap
cargo install --path .
```

Requires Rust 1.89 or newer, and Claude Code installed and logged in. macOS and Linux are supported; Windows is untested (see [Status](#status)).

If you already use claude-swap, both tools install a `cswap` command. Whichever comes first on your `PATH` wins; they can be used interchangeably on the same data.

## Usage

### Add accounts

```bash
cswap add        # save the login Claude Code is using now
cswap login      # sign in to another account; the active one stays
```

`cswap login` runs Claude Code's own sign-in and prints a link. Open it in a private window, sign in to the other account and paste the code back. A normal window that is already logged in to claude.ai would sign in that account again.

Pasting the code needs a terminal. From a script, or anywhere else with no terminal to paste into, use `cswap login --browser`, which finishes in the default browser instead.

Signing in to an account that is already saved replaces its stored login, unless it is the one Claude Code is using right now: that login is kept, and `cswap login N` replaces it on purpose.

### Switch

```bash
cswap switch                          # rotate to the next account
cswap switch 2                        # by slot number
cswap switch user@example.com         # by email
cswap switch work                     # by alias (cswap alias 2 work)
cswap switch --strategy best          # the account with the most quota left
cswap switch --strategy next-available  # rotate, skipping rate-limited accounts
```

You usually don't need to restart Claude Code. On Linux the new account takes effect on your next message. On macOS a running session picks it up once its Keychain cache expires (about 30 seconds); restart Claude Code to apply it immediately.

### See usage

```bash
cswap list             # every account: plan, 5h / 7d usage, reset times
cswap status           # the active account
cswap watch            # the list, refreshed live (also: bare `cswap`)
cswap list --cached    # stored readings only: no network, no token refresh, nothing written
cswap list --usable-first  # usable accounts first, then those at a limit by when it resets
cswap tokens           # tokens sent and received per prompt, from this computer's logs
```

```
Accounts:
  1: work (a@example.com) (active) · Max 20x
     ├ 5h:  45%   resets 20:39         in 1h 59m
     └ 7d:  62%   resets Dec 20 22:20  in 2d 23h  (ahead of pace)

  2: b@example.com · Pro
     ├ 5h:  12%   resets 21:10         in 2h 30m
     └ 7d:   8%   resets Dec 22 09:00  in 4d 10h · 6m ago
```

On a terminal wide enough, each window is drawn as a bar with a tick at the auto-switch line; piped output keeps the plain layout above.

The account marked active is the one whose login Claude Code holds, which is not always the one `~/.claude.json` names: another program signed in to a different account (Claude Desktop's Code tab, for one) can relabel that file while the command line's login stays. `list`, `status`, `switch` and `auto` all go by the login.

Usage readings are cached and refreshed every few minutes: faster for the account in use or close to switching, slower for idle ones. An age note like `· 6m ago` means the next scheduled read hasn't come yet, not that something is stuck.

`cswap tokens` counts what Claude Code's own session logs on this computer record: tokens sent and received per prompt, credited to the account that was active when each request went out. Only counts are kept, never the text of a prompt or a reply. The per-account split is an estimate; the usage figures above are the server's.

### Automatic switching

```bash
cswap auto                           # foreground loop
cswap auto --threshold 90            # switch earlier (default 99.9%)
cswap auto --weekly-threshold 97     # a separate line for the 7-day and per-model windows
cswap auto --model none              # ignore per-model weekly limits (default: all)
cswap auto --strategy best           # land on the most quota left (default: weekly-first)
cswap auto --once                    # single check, for cron
cswap auto --dry-run                 # log what it would do, never switch
```

By default it uses each account to the end of its quota, then moves to the account whose weekly window resets soonest, because weekly quota left unused at its reset is lost.

**It switches the moment Claude Code hits a limit.** The usage endpoint can only be read about 30 times an hour per account, far too rarely to catch the moment an account runs out. But Claude Code records every quota refusal in its session log, with the limit and its reset time. `cswap auto` reads the end of the running sessions' logs every 5 seconds (no requests, and only that record is parsed, never your prompts or replies) and switches at once. Turn it off with `cswap config set autoswitch.limitWatch false`.

**A spent model limit counts.** If the active account's Fable weekly limit is used up, it switches even when the account-wide week still has room, and it never lands on an account whose model limit is spent. `--model Fable` narrows this to named models; `--model none` turns it off.

**It reads usage more often close to the line.** Within 5 points of its switch line, while Claude Code is working, the active account is read every 2 minutes; within 2 points, every minute (`autoswitch.nearLimitIntervalSeconds`). It stops short of the endpoint's hourly budget, since overrunning that blocks usage reads for up to an hour.

| Strategy | Switches | Lands on |
|---|---|---|
| `weekly-first` (default) | when the active account reaches its threshold or its limit | the account whose weekly window resets soonest and that has room; then the most quota left |
| `best` | same | the account with the most quota left |
| `consume-first` | at the threshold, and earlier whenever an account that resets sooner has room | the account whose weekly window resets soonest |
| `priority-consume-first` | whenever a higher-tier account is usable | your highest tier (`cswap priority`), then the soonest weekly reset |

Per-account controls: `cswap disable 2` holds an account out of rotation, `cswap threshold 2 85` gives it its own switch-away line, `cswap priority 2 100` ranks it for `priority-consume-first`.

**Open sessions may stop to ask.** Recent Claude Code pauses a running session with "This session belongs to another account" when the login changes under it. For unattended switching, `cswap config set claude.disableAccountDialog true` turns that check off by setting `CLAUDE_CODE_DISABLE_ACCOUNT_DIALOG` in Claude Code's own `settings.json` (for sessions started afterwards; the conversation's history is then shared with the account switched to). `cswap auto` reminds you until you set it either way.

Thresholds are switch-away lines, not hard caps: with nothing under its line, or the active account at its limit, auto-switch still lands somewhere rather than stall. A cooldown (5 minutes) and a hysteresis margin stop it flip-flopping. An account whose refresh token has died is quarantined and reported until you sign it in again with `cswap login N`.

For cron, `--once` reports the outcome in its exit code (`0` switched, `1` error, `2` nothing to do, `3` blocked) and `--json` emits one event per line:

```bash
*/5 * * * * cswap auto --once --json >> ~/.cswap-auto.log 2>&1
```

### Run two accounts at once

```bash
cswap run 2                     # Claude Code as account 2, this terminal only
cswap run 2 -- --resume         # everything after `--` goes to claude
cswap map 2 ~/work/client-app   # bind a directory to an account...
cd ~/work/client-app && cswap run   # ...and a bare `run` there uses it
```

`--require-session` refuses any launch that would end up as plain `claude` on the default login: the account is already the default one, or no account was given and the directory has no mapping. `cswap rc 2 laptop` is short for `cswap run 2 -- remote-control --name laptop`.

Sessions use your normal `~/.claude` setup (settings, CLAUDE.md, skills, user-scope MCP servers) and share its chat history, so a conversation started under one account shows up in `--resume` under the others. `--no-share-history` keeps one launch's history to itself.

### Everything else

```bash
cswap remove 2                  # remove an account
cswap alias 2 dev               # short alias, usable anywhere a number or email is
cswap move 2 1                  # assign an account to a slot (swaps if taken)
cswap swap 2 3                  # exchange two slot numbers
cswap add-token sk-ant-oat01-…  # register a setup-token or API key without a browser
cswap export backup.cswap       # all accounts to a file (plaintext JSON)
cswap import backup.cswap       # skips accounts that already exist; --force overwrites
cswap config                    # show settings; `config set KEY VALUE` to change one
cswap unclaimed                 # list safety copies of credentials cswap would not overwrite
cswap desktop 2                 # macOS, experimental: a separate Claude Desktop window for account 2
cswap purge                     # remove all cswap data (never your Claude Code login)
```

`list`, `status` and `switch` take `--json` for scripting. `cswap help` lists every command and flag.

## How it works

Claude Code keeps one login: an OAuth credential (the macOS Keychain, or `~/.claude/.credentials.json` elsewhere) and an identity (`oauthAccount` in `~/.claude.json`). cswap keeps a copy of each per account and swaps them.

A switch is treated as a small transaction, because those stores have independent writers:

- **Locks.** It holds Claude Code's own credential and config locks while writing, so a swap never interleaves with a token refresh.
- **Ownership.** The config only names an account, and it can be wrong. Before the outgoing login is saved into a slot, cswap establishes whose it is: from the account ids recent Claude Code versions record inside the login, from the stored copy that holds the same login, or by asking the API. A credential that is not provably that account's is kept in a safety copy (`cswap unclaimed`) and never written into the slot; when it turns out to be another managed account's newer login, that account's stored copy is brought up to date instead.
- **Only the login moves.** Machine-wide state inside the credential (MCP server sign-ins, plugin secrets) stays with the machine; account-bound state stays with the account. The rest of `~/.claude.json` is left alone.
- **Atomic writes and rollback.** Every file is written to a temporary file and renamed. A failure part-way restores the previous login.
- **Single-use refresh tokens.** A refresh token is spent the moment it is sent. cswap spends one only after the server itself has refused the access token (never because a stored expiry time has passed, and never after a timeout or a network error), only under a per-account lock, never the one Claude Code is using right now, and it stores the successor (or preserves it) before doing anything else. `swap` and `move` wait for a refresh of the slot to finish.
- **No redirects.** Every request carries a token, so none follows a redirect: a redirected answer is never taken for the endpoint's own.

On macOS, credentials are read and written through the system `security` tool, exactly as Claude Code and claude-swap do. Items remember which program created them; using the same tool means no "wants to use your keychain" prompts and full interoperability.

## Data locations

| Platform | Credentials | Everything else |
|---|---|---|
| macOS | macOS Keychain (service `claude-swap`) | `~/.claude-swap-backup/` |
| Linux / WSL | files under `credentials/` in the data directory (0600) | `${XDG_DATA_HOME:-~/.local/share}/claude-swap/` |

The data directory holds the account list (`sequence.json`), per-account identity backups, the usage cache, settings, session profiles and the log (`claude-swap.log`).

## Compatibility with claude-swap

Shared, and interchangeable: the account list, stored credentials, identity backups, settings, the usage cache and its rate-limit bookkeeping, auto-switch state, directory mappings, session profiles, the export file format, and the `--json` output schemas.

Different in this port:

| | |
|---|---|
| Built-in defaults for `cswap auto` | switch at 99.9% (claude-swap: 90%), land on the soonest weekly reset (`weekly-first`; claude-swap: `best`), count every per-model weekly limit (claude-swap: none). Both tools read the same `settings.json`, so a value set there applies to both; an unset one falls back to each tool's own default |
| Limit watch | new: `cswap auto` switches as soon as Claude Code logs a quota refusal, and `list` / `switch` take those reports into account |
| `cswap desktop` | macOS only; the Windows half is not ported |
| Interactive dashboard | `cswap watch` redraws the `list` view; the full-screen TUI is not ported |
| macOS menu bar app | not ported |
| `cswap upgrade` | not ported (reinstall to upgrade) |
| Setup-token usage via probe requests (`usage.headerProbe`, `usage.fableProbe`) | not ported; setup-token accounts show `usage unavailable`. Readings the Python tool cached this way are still understood |
| History kept by a session profile from before sharing existed | left where it is with a notice, rather than merged into `~/.claude` |
| Terminal theme | `ui.theme auto` uses the dark palette instead of probing the terminal background |
| Roster edits (`alias`, `threshold`, `disable`, `add`, …) | take the data-directory lock, so they cannot race a running `cswap auto` |
| Restoring the active login from its stored copy | a live login on an unknown lineage is kept in a safety copy first, instead of being replaced outright |
| `list --cached`, `status --cached` | new: strictly read-only |
| `--yes` | new: answers confirmation prompts for `remove`, `purge` and slot overwrites |

## Status

Version 0.2, following claude-swap 1.7.0. What has and has not been exercised:

- 321 automated tests, most of them end to end: the real binary driven in a sandbox with a temporary home, a stand-in Keychain and a local mock of the usage, token and profile endpoints. They cover both storage backends, every switch outcome (including rollback, foreign and wiped credentials), which account is active when the config and the live login disagree, when a refresh token may be spent (and that a failed or redirected request spends none), quarantine and its recovery, the auto-switch strategies, session mode, sign-in, export/import, and reading data written by the Python tool.
- `cswap tokens` is additionally compared with claude-swap's own ledger: on randomised transcripts during development (same report, same `--json`, same cache, each continuing from the other's), and once on a real week of logs.
- Verified by hand on macOS against a real 12-account claude-swap setup: reading the Keychain and all state files (`list --cached`, `status --cached`, with the data directory unchanged afterwards), and a write/read/delete round trip through the real Keychain.
- **Not yet exercised against the real API:** usage fetches and token refreshes have only run against the mock. The request shapes follow claude-swap's, and a rejected or failed refresh is designed to leave stored logins untouched, but treat the first live runs as a trial: start with `cswap list --cached`, then `cswap list`.
- **`cswap desktop` has never started the real app.** Its tests use stand-ins for the process list and the launcher. It is experimental upstream too: it relies on a switch Anthropic does not document for Claude Desktop.
- **Linux has not been built yet.** The Linux storage paths are covered by the test suite (which runs them on macOS), and a CI workflow for Linux and macOS is included, but it has not had a successful run.
- Windows is untested: session mode and file locking there need work, and `cswap desktop` is macOS only.

## Development

```bash
cargo test                                   # unit and end-to-end tests
cargo test -- --ignored real_keychain        # macOS: round-trips a throwaway Keychain item
cargo clippy --all-targets -- -D warnings
cargo fmt -- --check
```

Debug builds never touch the real login Keychain, the real API or the real Claude Desktop app: they refuse the Keychain unless `CSWAP_FAKE_KEYCHAIN_DIR` (a directory that stands in for it) or `CSWAP_ALLOW_REAL_KEYCHAIN=1` is set, honour `CSWAP_TEST_API_BASE`, and `cswap desktop` starts nothing unless `CSWAP_ALLOW_REAL_DESKTOP=1` is set. These switches are compiled out of release builds.

## Credits and license

cswap is a port of [claude-swap](https://github.com/realiti4/claude-swap) by Onur Cetinkol. The design is his: the storage layout, the switch transaction, the auto-switch rules, and the many hard-won edge cases behind them.

MIT licensed; see [LICENSE](LICENSE).

Not affiliated with or endorsed by Anthropic. Use it within the terms of the services you sign in to.
