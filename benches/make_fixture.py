#!/usr/bin/env python3
"""Build the fixed sandboxed HOME fixture used by benches/bench.py.

Mirrors tests/common's Sandbox (linux file backends): a roster with eight
stored accounts, file credentials, a primed usage cache, a switch log and a
set of Claude Code transcripts. Content is deterministic (seeded); only the
base time moves with the clock, so records stay inside the ledger's
retention and report windows whenever the fixture is rebuilt.

Usage: make_fixture.py <fixture-dir> [--files N] [--prompts-per-file N]
The fixture home is <fixture-dir>/home. Nothing here is read by the shipped
binary at build or run time beyond what any HOME would provide.
"""

import argparse
import base64
import json
import random
import shutil
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

ACCOUNTS = [
    (n, f"bench{n}@example.com", f"uuid-bench-{n}", f"org-bench-{n}", f"Bench Org {n}")
    for n in range(1, 9)
]
ACTIVE = 2
MODELS = ["claude-opus-5-5", "claude-sonnet-4-5", "claude-haiku-4-5"]


def compact(value) -> str:
    return json.dumps(value, separators=(",", ":"), ensure_ascii=True)


def credential(access: str, refresh: str, now: datetime) -> str:
    return compact({
        "claudeAiOauth": {
            "accessToken": access,
            "refreshToken": refresh,
            "expiresAt": int((now + timedelta(hours=1)).timestamp() * 1000),
            "scopes": ["user:inference", "user:profile"],
        }
    })


def oauth_account(email: str, uuid: str, org_uuid: str, org_name: str) -> dict:
    return {
        "emailAddress": email,
        "accountUuid": uuid,
        "organizationUuid": org_uuid,
        "organizationName": org_name,
    }


def iso_ms(at: datetime) -> str:
    return at.strftime("%Y-%m-%dT%H:%M:%S.") + f"{at.microsecond // 1000:03d}Z"


def write_transcripts(projects: Path, now: datetime, files: int, prompts_per_file: int) -> None:
    rng = random.Random(20261229)
    project = projects / "-work-bench"
    project.mkdir(parents=True, exist_ok=True)
    # Records spread over the last six hours, oldest first within each file.
    span_s = 6 * 3600
    for f in range(files):
        session = f"bench-sess-{f:03d}"
        start = now - timedelta(seconds=span_s - f * (span_s // max(files, 1)))
        step = timedelta(seconds=max(1, span_s // max(prompts_per_file * 4, 1)))
        at = start
        lines = []
        account = ACCOUNTS[f % len(ACCOUNTS)]
        lines.append(compact({
            "type": "session-owner",
            "accountUuid": account[2],
            "organizationUuid": account[3],
        }))
        for p in range(prompts_per_file):
            lines.append(compact({
                "type": "user", "timestamp": iso_ms(at), "sessionId": session,
                "cwd": "/work/bench",
                "message": {"role": "user", "content": "bench prompt text " + "x" * 40},
            }))
            at += step
            for r in range(2):
                lines.append(compact({
                    "type": "assistant", "timestamp": iso_ms(at), "requestId": "bench",
                    "message": {
                        "id": f"{session}-m{p}-{r}",
                        "model": MODELS[rng.randrange(len(MODELS))],
                        "role": "assistant",
                        "content": [{"type": "text", "text": "bench reply " + "y" * 120}],
                        "usage": {
                            "input_tokens": 100 + rng.randrange(400),
                            "cache_read_input_tokens": rng.randrange(500_000),
                            "cache_creation_input_tokens": rng.randrange(50_000),
                            "output_tokens": 500 + rng.randrange(4000),
                        },
                    },
                }))
                at += step
                if r == 0:
                    lines.append(compact({
                        "type": "user", "timestamp": iso_ms(at),
                        "message": {"role": "user", "content": [
                            {"type": "tool_result", "content": "bench tool output " + "z" * 400}
                        ]},
                    }))
                    at += step
            # Filler the byte pre-filter can skip, as in real transcripts.
            if p % 4 == 3:
                lines.append(compact({
                    "type": "summary", "timestamp": iso_ms(at),
                    "summary": "bench summary " + "s" * 200,
                }))
        (project / f"{session}.jsonl").write_text("\n".join(lines) + "\n", encoding="utf-8")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("fixture", type=Path)
    parser.add_argument("--files", type=int, default=60)
    parser.add_argument("--prompts-per-file", type=int, default=100)
    args = parser.parse_args()

    now = datetime.now(timezone.utc).replace(microsecond=0)
    home = args.fixture / "home"
    if args.fixture.exists():
        shutil.rmtree(args.fixture)
    data = home / ".local" / "share" / "claude-swap"
    (home / ".claude").mkdir(parents=True)
    (data / "credentials").mkdir(parents=True)
    (data / "configs").mkdir(parents=True)
    (data / "cache").mkdir(parents=True)

    roster_accounts = {}
    usage_accounts = {}
    for num, email, uuid, org_uuid, org_name in ACCOUNTS:
        roster_accounts[str(num)] = {
            "email": email, "uuid": uuid,
            "organizationUuid": org_uuid, "organizationName": org_name,
            "added": "2026-12-01T00:00:00Z",
        }
        cred = credential(f"at-bench-{num}", f"rt-bench-{num}", now)
        enc = base64.b64encode(cred.encode()).decode()
        (data / "credentials" / f".creds-{num}-{email}.enc").write_text(enc, encoding="utf-8")
        config = {
            "numStartups": 7,
            "oauthAccount": oauth_account(email, uuid, org_uuid, org_name),
        }
        (data / "configs" / f".claude-config-{num}-{email}.json").write_text(
            json.dumps(config, indent=2), encoding="utf-8")
        usage_accounts[str(num)] = {
            "email": email, "organizationUuid": org_uuid,
            "lastGood": {
                "five_hour": {"pct": 10.0 + num, "resets_at": iso_ms(now + timedelta(hours=2))},
                "seven_day": {"pct": 5.0 + num, "resets_at": iso_ms(now + timedelta(days=3))},
            },
            "fetchedAt": now.timestamp(),
        }

    (data / "sequence.json").write_text(json.dumps({
        "activeAccountNumber": ACTIVE,
        "lastUpdated": "2026-12-28T00:00:00Z",
        "sequence": [num for num, *_ in ACCOUNTS],
        "accounts": roster_accounts,
    }, indent=2), encoding="utf-8")
    (data / "cache" / "usage.json").write_text(
        json.dumps({"schemaVersion": 2, "accounts": usage_accounts}, indent=2), encoding="utf-8")

    _, email, uuid, org_uuid, org_name = ACCOUNTS[ACTIVE - 1]
    (home / ".claude.json").write_text(json.dumps({
        "numStartups": 7,
        "projects": {"/work/bench": {"allowedTools": []}},
        "oauthAccount": oauth_account(email, uuid, org_uuid, org_name),
    }, indent=2), encoding="utf-8")
    (home / ".claude" / ".credentials.json").write_text(
        credential(f"at-bench-{ACTIVE}", f"rt-bench-{ACTIVE}", now), encoding="utf-8")

    switched = now - timedelta(hours=3)
    (data / "claude-swap.log").write_text(
        f"{switched.strftime('%Y-%m-%d %H:%M:%S')},000 - INFO - Switched from account 1 to {ACTIVE}\n",
        encoding="utf-8")

    write_transcripts(home / ".claude" / "projects", now, args.files, args.prompts_per_file)
    print(f"fixture home: {home} (files={args.files}, prompts/file={args.prompts_per_file})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
