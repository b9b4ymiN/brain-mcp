# Session-end summaries (v2 P1.6)

When an agent session ends, a short summary can go to the brain's Inbox.
Nothing is written to the wiki until someone with the `confirm` scope
approves it (Console Inbox, or `brain_confirm` from Claude Desktop).

## What the server does

`brain_propose {kind: "session_summary", summary, session_id?, title?, space?}`

- needs the `propose` scope and a space the token holds;
- removes secrets before storing: private keys, JWTs, `sk-…`, GitHub and
  Slack tokens, `Bearer …`, `password=… / token=… / api_key=…` style
  assignments and email addresses (the response lists what was removed in
  `redacted`);
- caps each token at **5 summaries per UTC day** (env
  `BRAIN_SESSION_SUMMARY_DAILY_CAP` to change it); the 6th is refused with
  `daily cap reached`;
- stores the summary as a proposal for `wiki://<the space's wiki>/sessions/<time>-<id>` (the wiki that `[spaces]` maps the space to; by default the same name)
  with frontmatter `type: doc`, tag `session-summary`, `source_client` and
  `session_id`. It always goes to the Inbox, even in `personal`.
- summaries over 16 KiB are refused.

The cap counts per UTC day, so in Bangkok it resets at 07:00.

## Claude Code

`scripts/hooks/brain_session_end.py` uses only the Python standard library.
It reads the hook JSON, takes the first user prompt and the last assistant
reply from the transcript (1,500 characters at most) and calls the tool.
It always exits 0, so a brain outage never blocks Claude Code.

Set the token in your shell profile or a secrets manager, never in the
repo:

```bash
export BRAIN_MCP_URL="https://brain.example.com/mcp"
export BRAIN_MCP_TOKEN="<a token with read+propose>"
# optional: export BRAIN_MCP_SPACE=company
```

`~/.claude/settings.json`:

```json
{
  "hooks": {
    "SessionEnd": [
      {
        "hooks": [
          { "type": "command", "command": "python3 /path/to/brain-mcp/scripts/hooks/brain_session_end.py" }
        ]
      }
    ]
  }
}
```

## Other clients

- Claude Desktop and claude.ai have no hooks. Ask the agent to call
  `brain_propose` with `kind: "session_summary"` at the end of a session,
  or leave it out.
- Codex, n8n and scripts can call the same tool over MCP with their own
  token; each token has its own daily cap.
