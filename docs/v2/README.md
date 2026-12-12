# brain-mcp v2: what changed and how to deploy it

v2 turns the server into one brain that any MCP agent can connect to with
its own token: agents see a small tool set, every write is a proposal
unless a space allows it, and search works in Thai.

Design: the "brain-mcp v2 — Design Document" (P0 7 items, P1 8, P2 6).
This branch implements all 21 items on top of commit 7580595.

## What an agent sees

| Tool | Scope | What it does |
| --- | --- | --- |
| `brain_recall` | read | one search over pages and confirmed claims in the spaces the token may read (BM25 + Thai bigrams, FTS5, RRF, 1-hop links, valid time) |
| `brain_get` | read | read one page, claim or entity by URI or id |
| `profile_get` | read | the profile page |
| `brain_status` | read | active claims in the token's spaces, schema version, ledger head |
| `brain_propose` | propose | claims, page writes, session summaries, procedure runs; queued in the Inbox unless the space says `page_write = "auto"` |
| `brain_ingest_source` | propose | store a source and its chunks in a space |
| `brain_confirm` | confirm | approve or reject; a token never approves its own proposal |
| `brain_extract` | extract | GLM extraction, only for spaces with `outbound = "allow"` |

An `admin` token sees all 40+ tools. Everything else is hidden per token.

## Deploy on the VM (order matters)

1. **Back up first.** Git repos of every wiki, `state/semantic-store`
   (with `recovery backup`), `backup.key`, `config.toml`.
2. **Build or pull the image** from this branch.
3. **Upgrade the store to v6** with the server stopped. Follow
   [v2-upgrade-runbook.md](../guides/v2-upgrade-runbook.md): rehearse in a
   throwaway container first, then `llm-wiki recovery upgrade` (no
   `--from/--to`) walks v3→v4→v5→v6 in one run. The server refuses an old
   store.
4. **Thai tokenizer.** New configs default to `en_stem_th`. A
   `config.toml` that already says `en_stem` keeps it until you run
   `llm-wiki config set --global index.tokenizer en_stem_th`. The next
   start rebuilds every index built with another tokenizer.
5. **Access file.** Make one token per client with `llm-wiki token new`
   and write `access.toml` as in [v2-access.md](../guides/v2-access.md).
   Point the server at it with `[serve] mcp_access_file` or
   `BRAIN_MCP_ACCESS_FILE`. After that, tokens and spaces can be changed in
   the Console (Config → Access) without a restart.
6. **Network.** docker-compose now publishes 2901 on 127.0.0.1 only;
   Cloudflare Tunnel or Caddy reaches it locally. Cloudflare Access JWTs
   are accepted alongside Bearer when `[cloudflare_access]` is set.
7. **Start and check:** `/ready`, then `brain_status` with an agent token
   (schema_version 6), then one `brain_recall` in Thai.
8. **Optional:** session-end hook for Claude Code
   ([v2-session-hook.md](../guides/v2-session-hook.md)), weekly
   consolidation report ([v2-consolidation.md](../guides/v2-consolidation.md)),
   procedure lifecycle ([v2-procedures.md](../guides/v2-procedures.md)).
9. **Disaster-recovery drill** on a spare machine or directory:
   [v2-dr-drill.md](../guides/v2-dr-drill.md).

## Environment variables added in v2

- `BRAIN_MCP_ACCESS_FILE`: token registry (wins over the config key)
- `BRAIN_SESSION_SUMMARY_DAILY_CAP`: session summaries per token per UTC day (default 5)
- `BRAIN_PROCEDURE_PROMOTE_AT`: passing runs to propose `verified` (default 3)

`BRAIN_MCP_TOKENS` still works for a single legacy token, which is treated
as admin. Use the access file instead.

## Things to know

- **Spaces.** Every claim has a space (store v6). Claims stored before the
  upgrade land in `personal`, whatever your default space is called.
  Source chunks ingested before v2 have no recorded space, so only an
  admin token can run `brain_extract` on them.
- **A new space cannot take another space's wiki.** Adding a space whose
  name matches a wiki already mapped to a different space is refused (409).
  The same rule applies to an access file you already have: a space with
  no `wiki` key whose name is another space's wiki (or the default
  space's wiki) gets no wiki. Give it `wiki = "..."` explicitly.
- **Removing a space** unmounts its wiki and strips it from tokens. A token
  left with no space at all is deleted, so it cannot fall back to reading
  everything. Its files and Git history stay. Proposals already queued for
  it stay in the Inbox; approve or reject them there.
- **stdio clients** (Claude Desktop, Claude Code with a local command) read
  the access file's space map once, at start. Restart them after you add or
  remove a space.
- **Search ranking.** Pages tied on score come back in slug order, so a
  rebuilt index normally answers the same as the original (the DR drill
  got 57 of 57 queries identical). Two cases can still differ: more than 32
  pages tied at the cut-off, and an index that still counts deleted pages
  in its BM25 statistics, which a fresh rebuild does not.
- **Thai limits.** A one-letter Thai query matches nothing in pages (the
  index works on two-letter pieces). Thai text inside an English word, and
  words joined by `-` or `_`, are split as written, not by dictionary.
- **`as_of`** in `brain_recall` asks which claims were valid at that time.
  It does not bring back claims that a later claim replaced; use
  `brain_get` on the entity for its history.
- **Index rebuilds.** Only `serve` rebuilds, on start, an index whose
  tokenizer changed. Other commands only warn, so a CLI call next to a
  running server does not rebuild under it. An explicit
  `llm-wiki index rebuild` still rebuilds: run it with the server stopped. A config that defines
  its own `[search.status]` table does not pick up the new multipliers;
  add `verified = 1.2`, `needs_review = 0.6` and `deprecated = 0.2` to it
  yourself.
- **Thai eval.** `make thai-eval` runs 50 queries over a small synthetic
  corpus. It shows the tokenizer fix works (success@5 0.42 → 1.00 for
  `brain_recall`); it does not predict ranking quality on your real pages.
  Add your own queries before trusting it.
- **Vector search** is not switched on. P1.8 ships the experiment harness;
  see [p1-8-vector-experiment.md](p1-8-vector-experiment.md) for when it
  is worth adding.
- **Not tested here:** a real Cloudflare Access login, claude.ai as a
  remote connector, Claude Desktop, live GLM calls (Z.ai is not reachable
  from the build machine), and your real store.
