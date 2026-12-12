# Consolidation report (v2 P2.2)

`llm-wiki brain consolidation-report` looks through every active claim and
lists **duplicates** (the same fact stored twice) and **conflicts** (two
values for the same fact whose valid time overlaps). It is a report only:
it reads the semantic store and changes nothing. You fix what it finds in
the Console Inbox or with `brain_propose`, the normal way.

## Two passes

| Pass | What it does | Leaves the server? |
|---|---|---|
| Rules | Groups claims by space + subject. Same predicate + same value = duplicate. Same predicate, different value, overlapping valid time = conflict. | No |
| AI (GLM) | For each subject with 2+ claims, asks the provider which claims say the same thing in other words, or cannot both be true. | Only for spaces with `outbound = "allow"` |

The AI pass follows the same rules as everything else that talks to the
provider:

- A space with `outbound = "deny"` (the default for every space except the
  default space) is never sent. The report lists it under "Skipped".
- Each prompt goes through the outbound secret filter. A subject whose claims
  contain something that looks like a key or password stays local and is
  counted as "filtered".
- Claims are sent as data between BEGIN/END markers; ids the model returns
  that are not in the group are dropped.
- At most `--max-ai-groups` subjects per run (default 20), biggest first.

## Running it

```bash
# rules only, nothing leaves the server
llm-wiki --config /data/config.toml brain consolidation-report --no-ai

# rules + GLM, at most 10 subjects
llm-wiki --config /data/config.toml brain consolidation-report --max-ai-groups 10

# print the JSON instead of a summary
llm-wiki --config /data/config.toml brain consolidation-report --format json
```

The space rules come from the access file (`BRAIN_MCP_ACCESS_FILE` or
`[serve] mcp_access_file`), so set the same variable the server uses. The
provider comes from `[provider]` in the config, the same as `brain_extract`.

Each run writes two files to `<state_dir>/reports/consolidation/` (or
`--out DIR`): `<time>.json` for tools and `<time>.md` for people.

## Weekly run

Docker (the container already has the env vars):

```bash
# crontab -e on the VM: Sunday 03:00
0 3 * * 0 docker exec brain-mcp llm-wiki --config /data/config.toml brain consolidation-report --max-ai-groups 20 >> /var/log/brain-consolidation.log 2>&1
```

systemd timer (no Docker):

```ini
# /etc/systemd/system/brain-consolidation.service
[Service]
Type=oneshot
EnvironmentFile=/etc/brain-mcp.env
ExecStart=/usr/local/bin/llm-wiki --config /srv/brain/config.toml brain consolidation-report

# /etc/systemd/system/brain-consolidation.timer
[Timer]
OnCalendar=Sun 03:00
Persistent=true
[Install]
WantedBy=timers.target
```

Container names and paths above are examples; use yours.

## What it does not do

- It does not merge, retract or edit anything. A later version may turn a
  finding into an Inbox proposal; that would still need your approval.
- It does not look at wiki pages, only claims.
