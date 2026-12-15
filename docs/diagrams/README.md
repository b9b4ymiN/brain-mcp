# Diagrams

Mermaid sources for the diagrams in the [README](../../README.md). Each
`.mmd` file answers one question and is rendered to a light and a dark SVG
in [`../assets/diagrams/`](../assets/diagrams/) with
[Pele](https://pele.run) (npm package `pele`, MIT).

| Source | Question |
|---|---|
| `00-at-a-glance.mmd` | What is brain-mcp, in one picture? (block diagram) |
| `01-system-overview.mmd` | What talks to what? |
| `02-read-brain-recall.mmd` | How does an agent read? |
| `03-write-propose-confirm.mmd` | How does a write become knowledge? |
| `04-ingest-extract.mmd` | How is a source ingested and turned into claims? |
| `05-session-hook.mmd` | What happens when a Claude Code session ends? |
| `06-consolidation.mmd` | What does the weekly consolidation report do? |
| `07-procedure-lifecycle.mmd` | How does a procedure become verified? |
| `08-what-is-kept-where.mmd` | What is kept where, and why? (block diagram) |

To change a diagram, edit its `.mmd` file and render again:

```bash
cd docs/diagrams
npm ci
node render.mjs
```

`render.mjs` uses GitHub's light and dark colors and a 960 px maximum
width, so wide left-to-right flows turn top-to-bottom. Block diagrams
(`block-beta`) do not accept `accTitle`/`accDescr`, so give them a full
`alt` text in the README instead. Commit the `.mmd`
file and both SVGs together.
