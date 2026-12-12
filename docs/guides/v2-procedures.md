# Procedure lifecycle (v2 P2.1)

Procedure pages (`type: procedure`) start as `status: draft`. Agents report
each time they run one; enough passing runs propose marking it `verified`.
Nothing changes on the page until someone approves the proposal in the
Console Inbox (or with `brain_confirm`).

## Reporting a run

```json
brain_propose {
  "kind": "procedure_run",
  "uri": "wiki://personal/procedures/restart-n8n",
  "outcome": "pass",          // or "fail"
  "note": "ran on vm-1, healthz 200"   // optional, secrets are redacted
}
```

- Needs the `propose` scope and the page's space.
- One `pass` and one `fail` count per page, per token, per UTC day. A repeat
  returns `"counted": false`.
- Runs are stored in `v2-pages.sqlite3` (table `procedure_runs`).

## Promotion and demotion

| Event | Proposal |
|---|---|
| passing runs since the latest failure reach `BRAIN_PROCEDURE_PROMOTE_AT` (default 3), page not verified | `status: verified`, `verified_count`, `last_verified` |
| a failing run of a `verified` page | `status: needs_review`, `failure_count`, `last_failed` |

No proposal is made while another proposal for the same page is pending.
The token that reported the run that triggered a proposal cannot approve
it (unless it is an admin).

## Ranking

Search multiplies scores by status. New defaults in `[search.status]`:
`verified = 1.2`, `needs_review = 0.6`, `deprecated = 0.2` (with
`active = 1.0`, `draft = 0.8`, `archived = 0.3`, `unknown = 0.9`).

A config that already has its own `[search.status]` table keeps it as is;
add the three lines there to get the new ranking.
