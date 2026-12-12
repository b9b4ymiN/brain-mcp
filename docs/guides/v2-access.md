# v2 access: tokens, spaces, page policy, Cloudflare Access

This guide covers the v2 P0 changes that let any MCP agent (Claude Code,
Claude Desktop, claude.ai connectors, Codex, n8n, any Streamable HTTP MCP
client) connect to one brain safely. Everything here is opt-in: with no
token registry configured, `/mcp` behaves as before (legacy
`BRAIN_MCP_TOKENS` = admin).

## 1. Token registry (P0.1)

Each MCP client gets its own token with scopes and spaces. The file is
TOML; point the server at it with `[serve] mcp_access_file` in
`config.toml` or the `BRAIN_MCP_ACCESS_FILE` env var (env wins).

Make a token (printed once; only its SHA-256 goes in the file):

```sh
llm-wiki token new --name claude-code --scopes read,propose --spaces personal,company
```

Example `access.toml`:

```toml
default_space = "personal"

[[spaces]]
name = "personal"
page_write = "auto"     # default for the default space
outbound = "allow"      # default for the default space: may go to GLM (secret filter still applies)

[[spaces]]
name = "company"
page_write = "inbox"    # default for every other space
outbound = "deny"       # default for every other space: never sent to the AI provider

[[tokens]]
name = "claude-code"
sha256 = "<sha256 printed by llm-wiki token new>"
scopes = ["read", "propose"]
spaces = ["personal", "company"]

[[tokens]]
name = "claude-desktop"
sha256 = "<...>"
scopes = ["read", "propose", "confirm"]
spaces = ["personal", "company"]

[[tokens]]
name = "n8n"
sha256 = "<...>"
scopes = ["read", "propose"]
spaces = ["personal"]

[[tokens]]
name = "glm-worker"     # runs brain_extract on chunks it ingested itself
sha256 = "<...>"
scopes = ["propose", "extract"]
spaces = ["personal"]

[[tokens]]
name = "admin"
sha256 = "<...>"
scopes = ["admin"]
spaces = ["*"]
```

Scopes: `read` (search and read), `propose` (propose claims and pages,
ingest sources), `extract` (run `brain_extract`: send this token's own
ingested chunks to the AI provider, only from spaces with
`outbound = "allow"`), `confirm` (approve or reject someone else's proposal),
`admin` (every tool, every space; may approve its own proposals).

Legacy `BRAIN_MCP_TOKENS` keeps working and acts as admin. A server bound
to a non-loopback address (including `http_bind_all_interfaces = true`,
as in the Docker example config) refuses to start unless at least one
enabled token is configured, legacy or registry; the registry alone is
enough.
Registry edits need a server restart.

## 2. What an agent sees (P0.2)

`tools/list` is filtered per token. Agents see at most 7 tools:

| Tool | Scope |
|---|---|
| `brain_recall` (one search over pages + claims) | read |
| `brain_get` | read |
| `profile_get` | read |
| `brain_status` | read |
| `brain_propose` (claim or page) | propose |
| `brain_ingest_source` | propose |
| `brain_confirm` | confirm |

Admin tokens (and the legacy token) see all tools. Calling a hidden tool
is refused.

## 3. Spaces and the store upgrade (P0.3)

Every claim now has a space; a page's space is the space of the wiki it
lives in (`[[spaces]] wiki = "..."`, default: the wiki with the same
name). A token reads and writes only its spaces.

The semantic store schema goes from v5 to v6 (adds the space column; all
existing claims become `personal`). **The server refuses to open a v5
store** (brain_* tools are disabled until it is upgraded), so upgrade
before starting the new binary:

1. Stop the server.
2. Back up the store directory inside the same parent directory (the
   store marker pins its parent):
   `cp -a <state>/semantic-store <state>/semantic-store.v5-backup`
3. `llm-wiki --config <config.toml> recovery upgrade --dry-run` prints the
   plan (`v5 → v6`, one reversible step). Then run it without `--dry-run`.
4. Start the server and check `brain_status`: `schema_version` 6 and the
   same `active_claims` as before.
5. To undo: stop the server and run
   `llm-wiki --config <config.toml> recovery upgrade --rollback`
   (defaults: from the current version back one step), or put the backup
   directory back in place.

A store older than v5 (for example still at v3, before Task 22) goes up
every version in the same `recovery upgrade` run; see
[v2-upgrade-runbook.md](v2-upgrade-runbook.md), which also explains why a
rehearsal copy must sit at the store's own path.

Tested on a scratch v5 store made by the old binary: upgrade, rollback and
upgrade again kept every row (events, claims, proposals, search index).
`--rollback` failed from the CLI before this series (it always planned
the upgrade direction); patch 8 fixes that.

## 4. Page writes and approvals (P0.4, P0.5)

Agents write pages with `brain_propose {uri, content}` (full Markdown with
frontmatter). What happens depends on the space's `page_write` policy:

- `auto`: written at once, with an audit row and a git commit naming the
  token and the space (`v2 page write: <slug> [space=personal] by
  token.n8n (auto-pass)`).
- `inbox`: waits for approval; nothing is written until then.

Profile and procedure pages always wait for approval, in every space:
frontmatter `type` profile, procedure, procedural or runbook (old or new
content), or a slug under `profile/`, `profiles/`, `procedural/` or
`procedures/`. A v2 page write commits only that page; anything else
already staged in the repo stays staged.

Claims: `brain_propose {operation_id, subject, predicate, value,
utterance}` always creates a proposal. The claim kind defaults to
`agent_reported` with confidence 0.7 (the utterance is kept as evidence;
the store still records its provenance as `user_assertion`, and the
proposing token as `proposed_by`). Only an admin may set `claim_kind:
"user_assertion"` there.

Approving: `brain_confirm {}` lists proposals waiting in your spaces (page
proposals include their content, first 8,000 characters);
`brain_confirm {proposal_id}` approves, `decision: "reject"` rejects. A
token cannot approve or reject its own proposal (only an admin may), and
needs the proposal's space. A page proposal is refused if the page
changed after it was proposed. v2 page writes (approve and auto-pass)
are serialised inside one server process; run one HTTP server per state
directory (the page inbox lives there). The Console API has the same for pages:
`GET /api/v1/pages/inbox`, `GET /api/v1/pages/audit`,
`POST /api/v1/pages/inbox/{id}/approve|reject`.

Admin `wiki_content_write` is unchanged (direct write).

## 5. Cloudflare Access (P0.6)

When brain-mcp runs behind a Cloudflare Access application, Cloudflare
adds a signed JWT (`Cf-Access-Jwt-Assertion`) to every request it lets
through. brain-mcp can accept that JWT alongside Bearer tokens:

```toml
[cloudflare_access]
team_domain = "https://<your-team>.cloudflareaccess.com"
aud = ["<Application Audience (AUD) tag of the Access application>"]

[[tokens]]
name = "claude-ai"
scopes = ["read", "propose"]
spaces = ["personal"]
access_identities = ["you@example.com"]   # email of the person

[[tokens]]
name = "n8n-cf"
scopes = ["read", "propose"]
spaces = ["company"]
access_identities = ["<service token Client ID>"]   # common_name
```

- The JWT is checked with RS256 against
  `<team_domain>/cdn-cgi/access/certs` (cached for an hour), plus `aud`,
  `iss` and expiry.
- The identity maps to the entry listing it; an identity on no entry is
  refused. `sha256` may be left out for entries used only this way.
- A known Bearer token still wins. An unknown Bearer header with a valid
  JWT uses the JWT.

On the Cloudflare side (done in the Cloudflare dashboard, not by this
code): put the brain hostname behind an Access application, enable the
OAuth support Cloudflare offers for MCP clients if you want claude.ai
connectors to sign in through Access, copy the application's AUD tag and
your team domain into the file above, and decide how Bearer-only clients
pass the edge (for example an Access service token, or a separate
hostname/policy). These steps were not tested against a live Cloudflare
account.

## 6. Port 2901 (P0.7)

`docker-compose.yml` now publishes `127.0.0.1:2901:2901`, so only
processes on the host (cloudflared, Caddy, nginx) can reach the server.
After `docker compose up -d`, check:

```sh
ss -ltnp | grep 2901     # expect 127.0.0.1:2901, not 0.0.0.0:2901
```

Anything else on the host that listens publicly and forwards to 2901 is
another way in that skips Cloudflare. For example, the repo's
`Caddyfile` listens on `0.0.0.0` for its own domain; if Cloudflare is the
intended entry point, close or restrict that listener.

## Defaults you can change

| Default | Where |
|---|---|
| Default space `personal` | `default_space` |
| `page_write`: auto for the default space, inbox elsewhere | `[[spaces]] page_write` |
| `outbound`: allow for the default space, deny elsewhere | `[[spaces]] outbound` |
| Profile + procedure pages always need approval | code (`page_inbox::ALWAYS_INBOX_TYPES`) |
| Agent tool set (7 tools) | code (`mcp::v2::AGENT_TOOLS`) |
| JWT clock skew 60 s, key cache 1 h, refetch gap 30 s | code (`cf_access`) |

## Outbound rule per space (v2 P2.3)

Every call to the AI provider (GLM via Z.ai) checks the space of the
content first:

- `brain_extract`: the space recorded when the chunk was ingested
  (`brain_ingest_source` stores it in `v2-pages.sqlite3`, table
  `capture_spaces`). A chunk with no record (ingested before this change,
  or not a `brain_ingest_source` chunk) is refused, unless the token is an
  admin token; then it counts as the default space. The caller must still
  hold that space, and the extracted claims land in that space.
- Console AI review: the proposal's space. When the space is `deny`, only
  the deterministic checks run (`ai_used: false`). When it is `allow`, the
  prompt carries only existing claims from that same space.

`deny` is refused before anything is read or sent. `allow` still goes
through the secret filter. Change the rule in Console › Config ›
Access ("Send to AI"), or with `outbound = "allow" | "deny"` in the file;
it applies to the next request without a restart.

## One token per automated client (v2 P2.5)

Give each automated client its own token instead of sharing one. Then the
Console shows what each one does, and you can stop one without touching the
others.

| Client | Scopes | Spaces | Why |
|---|---|---|---|
| n8n | `read`, `propose` | the spaces its flows write to | flows search and propose; a person approves |
| zcrew | `read`, `propose` | `company` (or what it works on) | same, kept out of personal |
| GLM worker | `propose`, `extract` | spaces whose outbound is `allow` | ingests sources and extracts claims; no read, no confirm |

None of them needs `confirm`: their proposals wait in the Inbox for you.

Make each token once and give it only to that client:

```bash
llm-wiki token new --name n8n        --scopes read,propose     --spaces personal
llm-wiki token new --name zcrew      --scopes read,propose     --spaces company
llm-wiki token new --name glm-worker --scopes propose,extract  --spaces personal
```

Each command prints the token once and a `[[tokens]]` block to paste into
the access file (or use Console › Access › Create token, which writes the file
for you). Put each token in that client's own secret store (the n8n
credential, the zcrew env file), never in a flow or a repo.

**Activity per token.** Every MCP tool call is counted per token, per day,
per tool, as ok / error / refused, with the time of the last call. Only the
counts are kept, never arguments or results; rows older than 90 days are
deleted (checked once a day, on the next call). A call to a tool name the
server does not know is counted under `unknown`. Console › Access
shows the last 7 days next to each token (hover for the tools it uses);
`GET /api/v1/access/activity?days=N` returns the same as JSON. A token that is
refused a lot is either misconfigured or being misused.

**Stopping one client.** Disable or delete its token in Console › Access (or
remove its block from the file and reload). Its next request gets `401`; the
other tokens keep working with no restart. A deleted token's call history
stays in the activity view, marked as deleted. If a token may have leaked,
use Rotate: the old value stops working at once and the new one is shown
once.
