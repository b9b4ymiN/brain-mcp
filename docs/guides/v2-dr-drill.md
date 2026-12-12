# Disaster-recovery drill (v2 P2.6)

`scripts/v2/dr_drill.py` builds a throwaway deployment, fills it, backs it
up, deletes it, rebuilds it from the backup and checks that it answers the
same. Run it before you trust a backup, and again after big changes.

```bash
python3 -I scripts/v2/dr_drill.py --bin /path/to/llm-wiki \
    --workdir /tmp/brain-drill --pages 10000 --claims 500 --port 2950
```

- It writes only inside `--workdir` (which must not exist yet) and points
  `HOME` there, so it never touches your real `~/.llm-wiki` or store.
- It refuses to reuse a work dir, keeps it on a FAIL for inspection, and
  deletes it on a PASS unless you add `--keep`.
- Standard library only; it starts and stops its own server on `--port`.

## What it backs up, and what you must keep offsite too

| Piece | Why |
| --- | --- |
| Git repo of every wiki (`git clone --mirror`) | the pages are the source of truth |
| `llm-wiki recovery backup` (encrypted) | claims, entities, proposals, audit |
| `semantic-store/backup.key` | without it the encrypted backup cannot be read |
| `config.toml`, `access.toml` | spaces, tokens (hashes only), policy |
| `v2-pages.sqlite3` | page Inbox, page audit, procedure runs, capture spaces, token activity |

Keep `backup.key` apart from the encrypted backup (another disk or a
password manager); either one alone is useless.

## How the rebuild works

1. Install the binary, put `config.toml` and `access.toml` back.
2. Clone each wiki back to its path.
3. **Start the server once and stop it.** `recovery restore` needs a live
   store at the same state directory to restore into (the store only opens
   at the path it was created at).
4. `llm-wiki recovery restore` from the backup into a sibling directory,
   then swap it in place of the empty store; copy `backup.key` and
   `v2-pages.sqlite3` back.
5. `llm-wiki index rebuild` for each wiki, then start the server.

## Checks (all must pass)

1. every claim active before the disaster
2. most queries find something (≥ 80 %)
3. `brain_recall` returns claims, not only pages
4. recall p95 ≤ 500 ms at that size
5. rebuild under 30 minutes
6. the same queries give identical results after the rebuild
7. sidecar tables restored with the same row counts (and not empty)
8. `brain_status` active_claims unchanged
9. `brain_status` schema_version unchanged

## Measured here (Dec 12 2026, cloud VM, release build, generated data)

10,000 pages (Thai + English, two spaces), 500 confirmed claims: **PASS 9/9**.

| Step | Time |
| --- | --- |
| generate + commit pages | 1.0 s |
| index rebuild (before) | 0.9 s |
| add 500 claims | 12.4 s |
| backup | 1.1 s |
| rebuild: clone + restore + files | 0.9 s |
| rebuild: index rebuild | 0.3 s |
| rebuild: server start | 0.5 s |
| **rebuild total** | **1.7 s** |

`brain_recall` over 60 queries: p50 23 ms, p95 104 ms before; p50 22 ms,
p95 104 ms after. 57 of 57 queries returned identical results.

Generated pages are short and the machine was idle, so treat these as a
lower bound. Run the drill on your VM with a copy of your real data
(`--workdir` on the same disk) for numbers that mean something.
