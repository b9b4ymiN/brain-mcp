<div align="center">

# 🧠 brain-mcp

**One long-term memory that every MCP agent can share, with a person approving what it learns.**

Markdown + Git pages · confirmed facts with valid time · Thai search · one token per agent · Inbox approval

[![Release](https://img.shields.io/github/v/release/b9b4ymiN/brain-mcp?include_prereleases&sort=semver)](https://github.com/b9b4ymiN/brain-mcp/releases)
[![Image](https://img.shields.io/badge/ghcr.io-b9b4ymin%2Fbrain--mcp-2496ED?logo=docker&logoColor=white)](https://github.com/b9b4ymiN/brain-mcp/pkgs/container/brain-mcp)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#-license)

[How it works](#-how-it-works) · [Agent tools](#-agent-tools-at-a-glance) · [Quick start](#-quick-start) · [Connect your agent](#-connect-your-agent) · [Deploy](#-deploy) · [Docs](docs/v2/README.md)

</div>

---

## Why brain-mcp

Claude Code, Codex, Claude Desktop, claude.ai and n8n each forget what the
others learned. brain-mcp gives them one memory on your own server. Agents
read freely and write proposals. You decide what becomes knowledge.

| | |
|---|---|
| **You approve what it learns** | Agent writes land in an Inbox. A different token with `confirm`, or you in the Console, approves them. A token never approves its own proposal (an `admin` token excepted). |
| **One token per agent** | Each client gets its own token with scopes (`read`, `propose`, `confirm`, `extract`, `admin`) and spaces. A typical agent token sees 6 or 7 tools, not 40. |
| **Spaces keep work apart** | `personal` and `company` (or any spaces you add) have their own write policy and their own rule on whether text may leave the server. |
| **Search works in Thai** | Pages are indexed with a Thai bigram tokenizer, so `ค้นหา` finds `ผลค้นหา`. On the built-in Thai eval (50 queries, small synthetic set) `brain_recall` success@5 went from 0.42 to 1.00. |
| **Plain files you own** | Pages are Markdown in Git: readable, diffable, easy to back up. Facts live in SQLite with an audit ledger and encrypted backups. |
| **Facts have time** | Each confirmed claim has a valid time. `brain_recall` drops claims that were replaced or retracted, and `as_of` asks what was true then. |

---

## ✨ Features

### Memory
- **Pages**: Markdown + YAML frontmatter, one Git repo per wiki, typed by JSON Schema (`concept`, `doc`, `procedure`, `profile`, …).
- **Claims**: subject · predicate · value facts in a SQLite semantic store, each with its evidence, space and valid time.
- **Profile**: your rules, identity, style, stack and constraints, read by every agent with `profile_get`.
- **Procedures**: runbooks that agents report runs of; 3 passing runs (one per token per UTC day) propose `verified`.

### Retrieval
- **`brain_recall`**: one search over pages and confirmed claims, fused with reciprocal-rank fusion, plus pages one link away.
- **Thai-aware BM25** in Tantivy (`en_stem_th` tokenizer) and SQLite FTS5 for claims.
- **Graph** from wikilinks and typed frontmatter edges.

### Safety
- **Write policy per space**: `auto` (write and commit now) or `inbox` (wait for approval). Profile and procedure pages always wait.
- **Outbound rule per space**: only `outbound = "allow"` spaces may send text to the GLM provider, and everything sent passes a secret filter. The default space is `allow` and other spaces are `deny` unless you change them; nothing is sent until you turn on `[provider]`.
- **Auth**: registry tokens are stored as SHA-256 only, plus Cloudflare Access JWTs when you put Access in front.
- **SSRF-guarded ingest**, redacted session summaries, audit rows for every write, encrypted backups and a restore drill.

### Operations
- **Console** web app: Home, Today, Inbox, Search, Entity, Activity, Status, Operations, Config (tokens and spaces).
- `/health`, `/ready` and Prometheus `/metrics`.
- Multi-arch image `ghcr.io/b9b4ymin/brain-mcp` (linux/amd64, linux/arm64).

---

## 🔍 How it works

**brain-mcp in one picture.** Your agents connect through one gate. Each
agent has its own token, and the token decides what it may do. Reading is
free inside the agent's spaces. Writing is a proposal, and most proposals
wait until you, or another token you trust, approve them. Everything lands in
one shared memory: pages, facts with time, and a search index that reads Thai.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/00-at-a-glance-dark.svg">
  <img alt="Block diagram in four layers. 1: your AI agents (Claude Code, Codex, Claude Desktop, claude.ai, n8n). 2: a gate where every agent has its own token, which decides its tools and spaces. 3: three actions: read (search pages and facts, Thai works), propose (suggest a fact or a page; most wait for approval), and approve (you in the Console or another trusted token). 4: the shared memory: pages in Markdown and Git, facts in SQLite with time, and a Thai-aware search index. Proposals go to approve, approved changes go to memory, and reads come from memory." src="docs/assets/diagrams/00-at-a-glance-light.svg" width="560">
</picture>

### What is kept where, and why

brain-mcp keeps three kinds of data, each in the format that suits it.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/08-what-is-kept-where-dark.svg">
  <img alt="Three columns. Pages: Markdown files in Git. They keep notes, research, runbooks, profile and procedure pages, because you can read and edit them and Git shows every change and who made it. If lost, restore the wiki folder from a Git remote; recovery backup does not cover it. Facts: an SQLite ledger. It keeps short subject, predicate, value facts with their history, because facts change: it keeps every version and answers what was true on a date. If lost, restore an encrypted recovery backup. Search index: Tantivy, one per wiki. It keeps word lists that point to pages, with Thai cut into 2-character pieces, for fast ranked search. It is only a copy of the pages, so if lost it is rebuilt when the server starts or with index rebuild." src="docs/assets/diagrams/08-what-is-kept-where-light.svg" width="640">
</picture>

| | Pages | Facts | Search index |
|---|---|---|---|
| **Example** | `wiki/procedural/deploy-vm.md`, a runbook you read top to bottom | `CATL` · `revenue` · `CNY 424B`, true from a given date | the words of every page, ranked with BM25 |
| **On disk** | `data/wikis/<wiki>/` (a Git repo) | `data/semantic-store/`: `semantic.sqlite3` and encrypted `objects/` | `data/indexes/<wiki>/search-index/` |
| **Written by** | `brain_propose` (auto or after approval), you in any editor | `brain_capture`, `brain_propose`, `brain_extract`, then approval | the server, after each page write; `serve --watch` also picks up edits you make outside |
| **Source of truth?** | yes | yes | no, a copy |
| **Back up with** | `git push` to a remote, or a copy of the folder | `llm-wiki recovery backup`, then copy the backup and `data/semantic-store/backup.key` off the host, kept apart | nothing; rebuilt at server start or with `llm-wiki index rebuild` |

Two small files sit next to them in `data/`: `v2-pages.sqlite3` holds page
proposals that wait for approval, the page-write audit, procedure runs,
per-token activity and the space of each capture; `access.toml` holds
tokens (as SHA-256 hashes) and their scopes. Neither is in `recovery
backup`, so copy them with the rest of `data/`.

For which tool writes where, see
[data-flow-wiki-vs-claims.md](docs/guides/data-flow-wiki-vs-claims.md).

Facts are stored as an append-only, hash-chained event ledger. Nothing is
overwritten: a new value supersedes the old one, so `as_of` can still answer
what was true before. Each stored object is encrypted with its own key. A hard
purge (Console API) destroys that key and the encrypted object, and deletes
the backups this store made that could still decrypt it; copies you made
elsewhere are yours to delete. When the object confirmed a fact, the purge
also clears the plain-text copy of the value kept for fact search, rebuilds
the search index and rewrites the database file (`VACUUM`, then a WAL
checkpoint), so that text is gone from the store's files too. The value is also in the
fact's proposal object, so name both the proposal and the confirmation object
to erase it fully. The fact's subject, predicate and domain stay, because
other facts and the entity model share them; only the value is erased.
Search, lists, `brain_get` and a fact's history then leave the purged fact
out, as if it had never been confirmed. The keys
sit in the same SQLite file, so this encryption is for erasing, not for
secrecy: anyone who copies all of `data/` can read the facts. Protect the disk
itself (for example, VM disk encryption).

<details>
<summary><b>Why not one database? The options we weighed</b></summary>
<br>

| Option | What it would add | What it would cost | Decision |
|---|---|---|---|
| Everything in Postgres | many writers at once, SQL over everything | a database server to run; pages stop being files you can open, diff and edit | No. One owner and one server process per `data/` folder do not need it. |
| Facts as Markdown pages too | one store instead of two | no per-fact history or `as_of`; Git keeps every old version, so one fact cannot be erased without rewriting history | No |
| A vector database (embeddings) | matches by meaning, such as "car" for "automobile" | an embedding model to run or pay for, more storage, results that are harder to explain | Not yet. Our 50-query Thai set tests word splitting, not meaning, so it cannot show what vectors add. Decide with a meaning-based set built from real data ([experiment notes](docs/v2/p1-8-vector-experiment.md)). |
| SQLite FTS5 for pages too (facts already use FTS5 with a trigram tokenizer) | one search engine instead of two | lose Tantivy's BM25 ranking and the Thai tokenizer that is built and tested | Keep both for now; worth looking at again if two engines cost too much to maintain. |
| A graph database | stored links between pages | another service | No. Links are read from the pages and cached in `data/snapshots/`. |

</details>

The diagrams below zoom in on each part.

**What talks to what?** Agents and your browser reach one container through
Cloudflare. Each request is matched to a token, and the token decides the tools
and spaces it gets.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/01-system-overview-dark.svg">
  <img alt="System overview: MCP agents and the owner reach the brain-mcp container through Cloudflare. A Bearer token or Cloudflare Access JWT is looked up in access.toml. Agent tools read the Tantivy index and the SQLite semantic store, write to the Inbox or straight to Git in auto spaces, and send text to the GLM provider only for spaces with outbound allow." src="docs/assets/diagrams/01-system-overview-light.svg">
</picture>

**How does a write become knowledge?** Every agent write is a `brain_propose`.
Claims always wait for approval. Pages follow the space's `page_write` rule,
except profile and procedure pages, which always wait.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/03-write-propose-confirm-dark.svg">
  <img alt="Write path: brain_propose splits into claims and pages. Claims go to the Inbox. Profile and procedure pages go to the Inbox. Other pages follow the space policy: auto writes and commits now, inbox waits. An approver, another token with confirm or the owner in the Console, approves or rejects." src="docs/assets/diagrams/03-write-propose-confirm-light.svg" width="480">
</picture>

**How does an agent read?** `brain_recall` searches only the spaces the token
holds, fuses page and claim results, and returns short items. `brain_get` reads
one item in full.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/02-read-brain-recall-dark.svg">
  <img alt="Read path: brain_recall scopes to the token's spaces, runs Tantivy BM25 over pages and SQLite FTS5 over confirmed claims, fuses them with reciprocal-rank fusion k=60, adds pages one link away at half weight, keeps claims valid at as_of, and returns the top results. brain_get reads one item in full." src="docs/assets/diagrams/02-read-brain-recall-light.svg" width="340">
</picture>

<details>
<summary><b>Ingest a source and extract claims</b></summary>
<br>

`brain_ingest_source` takes a URL (through an SSRF guard), a file inside the
wiki root, or text, splits it into chunks and stores each chunk with its space. `brain_extract` (a GLM
worker token with `extract`) turns chunks into proposed claims, but only for
spaces with `outbound = "allow"`. Everything else is refused before anything is
sent.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/04-ingest-extract-dark.svg">
  <img alt="Ingest path: a URL, file or text goes through brain_ingest_source, the SSRF guard and chunking into the semantic store, tagged with its space. brain_extract checks the space's outbound rule. Allow passes the secret filter to the GLM provider, whose claims wait in the Inbox. Deny is refused and nothing is sent." src="docs/assets/diagrams/04-ingest-extract-light.svg" width="300">
</picture>

</details>

<details>
<summary><b>Session-end summary from Claude Code</b></summary>
<br>

A `SessionEnd` hook ([`scripts/hooks/brain_session_end.py`](scripts/hooks/brain_session_end.py))
sends the first prompt and last reply as a `session_summary`. The server caps
each token at 5 a day, removes secrets and holds the summary in the Inbox. The
hook always exits 0, so a brain outage never blocks Claude Code. Guide:
[v2-session-hook.md](docs/guides/v2-session-hook.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/05-session-hook-dark.svg">
  <img alt="Sequence: Claude Code runs the hook script on SessionEnd. The hook calls brain_propose with kind session_summary. Over the daily cap it is refused; under the cap the server removes secrets and stores a proposal in the Inbox. The owner reviews it; approve commits the page, reject leaves the wiki unchanged." src="docs/assets/diagrams/05-session-hook-light.svg">
</picture>

</details>

<details>
<summary><b>Weekly consolidation report</b></summary>
<br>

`llm-wiki brain consolidation-report` finds duplicate and conflicting claims.
The rules pass runs locally; the optional AI pass only sees `outbound = "allow"`
spaces. It writes JSON and Markdown reports and never changes the store. Guide:
[v2-consolidation.md](docs/guides/v2-consolidation.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/06-consolidation-dark.svg">
  <img alt="A weekly cron job runs llm-wiki brain consolidation-report, which reads current claims. The rules pass finds duplicates and conflicts. The AI pass runs only for outbound allow spaces through the secret filter, others are listed as skipped. Reports go to reports/consolidation as JSON and Markdown, and the owner fixes findings in the Inbox." src="docs/assets/diagrams/06-consolidation-light.svg" width="440">
</picture>

</details>

<details>
<summary><b>Procedure lifecycle</b></summary>
<br>

Agents report runs with `brain_propose {kind: "procedure_run", uri, outcome}`.
Three passing runs since the last failure propose `verified` for a page that is
not verified yet. A run counts once per token per UTC day, so one agent alone
needs three days. A failing run of a verified page proposes `needs_review`. Each change waits in the Inbox. Guide:
[v2-procedures.md](docs/guides/v2-procedures.md).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/diagrams/07-procedure-lifecycle-dark.svg">
  <img alt="State diagram: an approved procedure page starts as draft. Three passes propose verified. One fail proposes needs_review. Three passes from needs_review propose verified again. The owner can set verified or needs_review pages to deprecated." src="docs/assets/diagrams/07-procedure-lifecycle-light.svg" width="300">
</picture>

</details>

The diagrams are rendered with [Pele](https://pele.run) from the Mermaid
sources in [`docs/diagrams/`](docs/diagrams/). To change one, edit its `.mmd`
file and run `cd docs/diagrams && npm ci && node render.mjs`.

---

## 🧰 Agent tools at a glance

An agent token sees only the tools its scopes allow. A hidden tool is refused
as if it did not exist. An `admin` token sees every tool, including the
`wiki_*` maintenance tools.

| Tool | Scope | What it does |
|---|---|---|
| `brain_recall` | `read` | Search pages and confirmed claims in the token's spaces. Thai works. Optional `spaces`, `as_of`, `history`, `expand`. |
| `brain_get` | `read` | Read one page, claim or entity in full by URI or id. |
| `profile_get` | `read` | Read your profile (rules, identity, style, stack, constraints). |
| `brain_status` | `read` | Active claims in the token's spaces, schema version, ledger head. |
| `brain_propose` | `propose` | Propose a claim, a page, a session summary or a procedure run. |
| `brain_ingest_source` | `propose` | Store a URL, file or text as chunks in a space. |
| `brain_confirm` | `confirm` | List what waits, or approve / reject a proposal made by another token. |
| `brain_extract` | `extract` | GLM extraction from ingested chunks, only in `outbound = "allow"` spaces. |

A `read,propose` token gets 6 tools; add `confirm` and it gets 7.

**Example: write a page, then find it in Thai.** These are real responses from
a fresh server (the `curl` wrapper adds the token and the JSON-RPC envelope):

```jsonc
// brain_propose {"uri": "wiki://brain/concepts/thai-search-readme",
//                 "content": "---\ntitle: Thai search\ntype: concept\n---\nbrain-mcp ค้นหาภาษาไทยได้ด้วย bigram tokenizer\n"}
{ "status": "written", "uri": "wiki://brain/concepts/thai-search-readme", "space": "personal",
  "commit_sha": "7ce0d25516d86be847c603460b07d47607bc89e3", "policy": "auto" }

// brain_recall {"query": "ค้นหา", "top_k": 3}   (one of two results shown, some fields left out)
{ "count": 2, "spaces": ["personal"], "results": [ { "kind": "page", "title": "Thai search",
  "snippet": "brain-mcp <b>ค้นหา</b>ภาษาไทยได้ด้วย bigram tokenizer",
  "uri": "wiki://brain/concepts/thai-search-readme", "space": "personal", "score": 0.016129 }, … ] }
```

**Example: a claim needs someone else's approval.**

```jsonc
// claude-code token: brain_propose {"operation_id": "readme-claim-1", "utterance": "brain-mcp listens on port 2901",
//                                   "subject": "brain-mcp", "predicate": "default_port", "value": "2901"}
{ "event_seq": 5, "proposal_id": "01a26ab2-4d07-7601-a73d-67e8b6038dff", "status": "proposed" }

// claude-code token: brain_confirm  →  hidden for this token
{ "error": { "code": -32602, "message": "tool 'brain_confirm' is not available for this token" } }

// claude-desktop token (read, propose, confirm): brain_confirm {"proposal_id": "01a26ab2-4d07-…", "operation_id": "readme-confirm-1"}
{ "claim_id": "01a26ab2-4d41-7b11-a5ca-4539e8d94b57", "event_seq": 6, "proposed_by": "token.claude-code",
  "space": "personal", "status": "confirmed" }
```

Agent claims carry the source text as `utterance`, which becomes the evidence
the approver sees. Full scope and space rules: [v2-access.md](docs/guides/v2-access.md).

---

## 🧱 Tech stack

<p align="center">
  <img src="https://skillicons.dev/icons?i=rust,sqlite,svelte,ts,docker,git,cloudflare,githubactions" alt="Rust, SQLite, Svelte, TypeScript, Docker, Git, Cloudflare, GitHub Actions">
</p>

| Layer | Technology |
|---|---|
| Server | Rust 1.95, axum 0.8, rmcp 1.7 (MCP over Streamable HTTP or stdio) |
| Pages | Markdown + YAML frontmatter, Git (git2), JSON Schema validation |
| Page search | Tantivy 0.26 BM25 with the `en_stem_th` tokenizer (English stemming + Thai bigrams) |
| Claims | SQLite semantic store: FTS5 trigram search, audit ledger, AES-GCM encrypted backups |
| v2 sidecar | `v2-pages.sqlite3`: page proposals, page audit, procedure runs, token activity |
| AI provider | GLM through Z.ai's OpenAI-compatible API (optional, off by default) |
| Console | Svelte 5 + Vite, served by the same binary |
| Delivery | Docker image on GHCR (amd64 + arm64), Cloudflare Tunnel + Access in front |

---

## 🚀 Quick start

You need Docker on a Linux host. The steps below start a fresh brain with one
space (`personal`) and two agent tokens. Upgrading an existing v1 store is
different: see [Upgrade from v1](#upgrade-from-v1).

The folder has three parts: `config/config.toml` (read-only in the
container), `data/` (wiki, store and `access.toml`, owned by uid 1000) and
`backups/`.

1. **Make the folders and get the example config.**

   ```bash
   IMAGE=ghcr.io/b9b4ymin/brain-mcp:2.0.0-rc.1
   mkdir -p brain/config brain/data brain/backups && cd brain
   curl -fsSL https://raw.githubusercontent.com/b9b4ymiN/brain-mcp/v2.0.0-rc.1/examples/config.docker.toml \
     -o config/config.toml
   sudo chown -R 1000:1000 data backups      # the container runs as uid 1000
   brain() {
     docker run --rm -it -v "$PWD/data:/data" -v "$PWD/config/config.toml:/data/config.toml:ro" \
       -e LLM_WIKI_CONFIG=/data/config.toml "$IMAGE" "$@"
   }
   ```

2. **Create the first wiki.** The example config names it `brain`; it holds
   the pages of the default space, `personal`.

   ```bash
   docker run --rm -v "$PWD/data:/data" "$IMAGE" \
     spaces create /data/wikis/brain --name brain --config /data/first-run.toml
   ```

   The throwaway `--config` makes 2.0.0-rc.1 also create the wiki's Git
   repo, which every page write needs. Releases after rc.1 do this with the
   normal config too. You can delete `data/first-run.toml` afterwards.

3. **Make one token per agent.** Each command prints the token once and a
   `[[tokens]]` block that holds only its SHA-256.

   ```bash
   brain token new --name claude-code    --scopes read,propose         --spaces personal
   brain token new --name claude-desktop --scopes read,propose,confirm --spaces personal
   ```

   Write `data/access.toml` with the line `default_space = "personal"`
   followed by both blocks, for example with `sudo nano data/access.toml`,
   then `sudo chown 1000:1000 data/access.toml`. The file holds only hashes.
   Keep the printed tokens in each client's secret store, not in this folder.

4. **Start the server** on the loopback port.

   ```bash
   docker run -d --name brain --restart unless-stopped \
     -p 127.0.0.1:2901:2901 \
     -v "$PWD/data:/data" -v "$PWD/backups:/backups" \
     -v "$PWD/config/config.toml:/data/config.toml:ro" \
     -e LLM_WIKI_CONFIG=/data/config.toml \
     -e BRAIN_MCP_ACCESS_FILE=/data/access.toml \
     -e BRAIN_USERNAME=owner -e BRAIN_PASSWORD='<a long password>' \
     --health-cmd 'curl -sf http://127.0.0.1:2901/health' \
     "$IMAGE" serve --http :2901 --watch
   ```

   `--health-cmd` matches the port; the image's built-in check looks at 8080.

5. **Check it.**

   ```bash
   curl -s 127.0.0.1:2901/ready
   # {"status":"ready","checks":{"db_reachable":true,"migrations_applied":true,"index_open":true}}
   ```

   Open `http://127.0.0.1:2901/` for the Console (through an SSH tunnel or your
   proxy when the server is remote) and sign in with `BRAIN_USERNAME` /
   `BRAIN_PASSWORD`.

> These steps were run with the release binary and the same paths, not
> inside the published image, which could not be pulled from the build
> machine.

For a long-running setup you can use [`docker-compose.yml`](docker-compose.yml)
instead. Copy it into the same folder and change four things: set `image:` to
the release image and remove the `build:` block; set
`BRAIN_MCP_ACCESS_FILE=/data/access.toml` (leave the separate `access.toml`
mount commented out); copy `rules/` from the repo or remove the `./rules` and
`./secrets` mounts; and put `BRAIN_USERNAME` and `BRAIN_PASSWORD` in a `.env`
file.

### Environment

| Variable | Required | Purpose |
|---|---|---|
| `LLM_WIKI_CONFIG` | Yes | Path of `config.toml` inside the container (`/data/config.toml`). |
| `BRAIN_MCP_ACCESS_FILE` | Yes for agents | Token registry (scopes, spaces, page and outbound rules). Wins over `[serve] mcp_access_file`. |
| `BRAIN_USERNAME`, `BRAIN_PASSWORD` | For the Console | Console sign-in. The example config also explains a secret-file option. With neither, the Console API is not served. |
| `ZAI_API_KEY` | No | GLM key for `brain_extract`, AI review and the consolidation AI pass. Also needs `[provider]` enabled in `config.toml`. |
| `BRAIN_MCP_TOKENS` | No (legacy) | Comma-separated plain tokens from v1. Each is treated as admin. Use the access file instead. |
| `BRAIN_SESSION_SUMMARY_DAILY_CAP` | No | Session summaries per token per UTC day (default 5). |
| `BRAIN_PROCEDURE_PROMOTE_AT` | No | Passing runs that propose `verified` (default 3). |
| `RUST_LOG` | No | Log filter, e.g. `llm_wiki=info,warn`. |
| `LLM_WIKI_WATCH_BACKEND`, `LLM_WIKI_WATCH_POLL_MS` | No | Force the file watcher's backend or poll interval (bind mounts on NFS, SMB, Docker Desktop). |

### CLI commands you will use

All run as `docker exec brain llm-wiki …` (or the `brain` helper above).

| Command | What it does |
|---|---|
| `spaces create <path> --name <wiki>` | Create a wiki (folder, schemas, Git repo) and register it. |
| `token new --name <client> --scopes … --spaces …` | Make an agent token; prints it once. |
| `recovery upgrade [--dry-run]` | Upgrade the semantic store to the current schema (v6). |
| `recovery backup --output /data/<new-dir>` | AES-256-GCM encrypted snapshot of the store (the folder must be new and under `/data`). |
| `index rebuild` | Rebuild the search index (server stopped). |
| `brain consolidation-report [--no-ai]` | Duplicate and conflict report; changes nothing. |
| `serve --http :2901 [--watch]` | Run the server; `--watch` reindexes files edited on disk. |

### Upgrade from v1

A v1 store (schema v5 or older) must be upgraded to v6 with the server stopped,
after a backup and a rehearsal on a copy. The server refuses an old store.
Follow [v2-upgrade-runbook.md](docs/guides/v2-upgrade-runbook.md), then the
deploy order in [docs/v2/README.md](docs/v2/README.md).

---

## 🔌 Connect your agent

Every client below talks to `https://<your-brain-host>/mcp` with its own token.
Keep the token in an environment variable or the client's secret store.

**Claude Code**

```bash
claude mcp add --transport http brain https://brain.example.com/mcp \
  --header "Authorization: Bearer $BRAIN_MCP_TOKEN"
```

**Codex** (`~/.codex/config.toml`)

```toml
[mcp_servers.brain]
url = "https://brain.example.com/mcp"
bearer_token_env_var = "BRAIN_MCP_TOKEN"
```

**Claude Desktop** (`claude_desktop_config.json`, through `mcp-remote`)

```json
{
  "mcpServers": {
    "brain": {
      "command": "npx",
      "args": ["-y", "mcp-remote", "https://brain.example.com/mcp",
               "--header", "Authorization: Bearer ${BRAIN_MCP_TOKEN}"],
      "env": { "BRAIN_MCP_TOKEN": "<token with read,propose,confirm>" }
    }
  }
}
```

**claude.ai** (custom connector): add `https://brain.example.com/mcp` as a
connector, put the host behind a Cloudflare Access application with its OAuth
support for MCP turned on, and map your email to a token entry with
`access_identities`. See [v2-access.md § Cloudflare Access](docs/guides/v2-access.md#5-cloudflare-access-p06).

**n8n**: use the MCP Client node with the endpoint
`https://brain.example.com/mcp` and a header credential
`Authorization: Bearer <n8n token>`. Give n8n `read,propose` only.

**Local, no network** (stdio): `llm-wiki serve` speaks MCP over stdio for a
client on the same machine. stdio clients read the space map once at start, so
restart them after you add a space.

> **Tested here:** the JSON-RPC calls in this README with `curl` against a
> local server (a `read,propose` token sees exactly 6 tools).
> **Not tested yet:** the client configs above in the real clients, claude.ai
> through Cloudflare Access, and n8n.

---

## 🗂 Project structure

```text
brain-mcp/
├── src/
│   ├── main.rs, cli.rs          # llm-wiki CLI
│   ├── server.rs                # HTTP server: /mcp, /api/v1, /health, /ready, /metrics
│   ├── mcp/                     # MCP tools; v2.rs = agent surface + brain_recall
│   ├── access.rs, access_live.rs, cf_access.rs   # tokens, spaces, Cloudflare Access JWT
│   ├── page_inbox.rs            # page write policy, Inbox, page audit
│   ├── semantic.rs              # SQLite claim store, ledger, backups
│   ├── search.rs, thai_tokenizer.rs   # Tantivy BM25 + Thai bigrams
│   ├── session_summary.rs, procedures.rs, consolidation_report.rs
│   ├── source_ingest.rs         # SSRF-guarded fetch + chunking
│   └── api.rs, console.rs       # Console API
├── web/console/                 # Svelte 5 Console
├── schemas/                     # JSON Schemas for page types
├── rules/                       # subject validator rules
├── examples/config.docker.toml  # config for the Docker image
├── scripts/hooks/               # Claude Code session-end hook
├── scripts/v2/                  # DR drill, vector experiment
├── tests/                       # Rust integration tests
├── docs/
│   ├── v2/README.md             # what changed in v2, deploy order
│   ├── guides/                  # access, upgrade runbook, hooks, procedures, DR drill …
│   ├── diagrams/                # Mermaid sources + Pele render script
│   └── archive/README-v1.md     # the previous README
├── Dockerfile, docker-compose.yml
└── .github/workflows/release-image.yml   # builds the GHCR image on a v* tag
```

---

## 🌐 Deploy

The intended target is one Linux VM with Docker, reached through a Cloudflare
Tunnel.

1. **Keep port 2901 on loopback.** Publish `127.0.0.1:2901:2901` (as
   `docker-compose.yml` does) so the only way in is through the tunnel.
   Publishing `0.0.0.0` would let anyone who reaches the host skip Cloudflare
   Access.
2. **Point the tunnel at the container** (`http://brain:2901` on a shared
   Docker network, or `http://127.0.0.1:2901`).
3. **Optional: Cloudflare Access.** Add `[cloudflare_access]` with your team
   domain and AUD tag to `access.toml`; the server then also accepts the
   `Cf-Access-Jwt-Assertion` header and maps its identity to a token entry.
   Bearer-only clients (Claude Code, Codex, n8n) need a way past the edge, such
   as an Access service token or a separate policy.
4. **Back up** the wiki Git repos, `backup.key`, `access.toml`, `config.toml`
   and an encrypted `recovery backup`, then run the
   [DR drill](docs/guides/v2-dr-drill.md) on a spare machine. The last drill
   rebuilt a 10,000-page brain in 1.7 s with recall p95 104 ms.

Things that caught us before:

- Mount `config.toml` at `/data/config.toml`: the server keeps its state in
  the folder that holds the config, so that folder must be the writable
  `/data` volume.
- Change tokens and spaces in the Console (Config → Access) to apply them
  without a restart. The Console saves by replacing the file, so keep
  `access.toml` in `data/` rather than as a separate read-only mount.
- `llm-wiki --version` prints the upstream crate version (0.4.15); the
  release version is the image tag.
- `mcp-remote` needs the default `serve.mcp_stateful_mode = false`. In that
  stateless mode a client that polls `GET /mcp` gets 405.

> **Not tested yet:** a real Cloudflare Access login, claude.ai as a remote
> connector, live GLM calls, and an upgrade of a real v1 store on the VM. The
> published image was built by CI but has not been run yet.

---

## 🗺 Roadmap

- [x] v2: tokens, spaces, Inbox, page policy, Thai search, `brain_recall`
- [x] Session hook, procedure lifecycle, consolidation report, DR drill
- [x] Multi-arch image on GHCR
- [ ] First deploy on the VM and a real Cloudflare Access test
- [ ] Thai eval on real pages (50 queries, success@5 ≥ 0.70)
- [ ] Vector search, only if that eval falls short ([experiment harness](docs/v2/p1-8-vector-experiment.md))

---

## ⚠️ Disclaimer

brain-mcp stores what you and your agents choose to keep. It is not a password
manager: do not store keys, passwords or client secrets in it, even though the
session hook and outbound filter remove common secret patterns. Spaces with
`outbound = "allow"` may send text to the AI provider you configure.

---

## 📄 License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your
option, the same as the upstream project.

brain-mcp is a fork of [llm-wiki](https://github.com/geronimo-iia/llm-wiki) by
Jerome Guibert; the binary is still named `llm-wiki` and the crate
`llm-wiki-engine`. The Hugo site scaffold in `web/hugo-cms/` comes from
[llm-wiki-hugo-cms](https://github.com/geronimo-iia/llm-wiki-hugo-cms).
