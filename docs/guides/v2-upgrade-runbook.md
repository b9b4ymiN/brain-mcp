# Store upgrade runbook (v2 P2.4, includes Task 22)

The semantic store on disk has a schema version. This binary needs **v6**.
A store left at an older version is refused by the server (the `brain_*`
tools stay off) until you upgrade it:

| From | Step | What changes |
|---|---|---|
| v3 → v4 | Task 22, entity identity reform | one entity per subject instead of one per (domain, subject); aliases folded onto the survivor |
| v4 → v5 | claim search index | adds the FTS5 index used by `brain_recall` |
| v5 → v6 | v2 spaces | adds the space column; existing claims become `personal` |

`llm-wiki recovery upgrade` with no `--from`/`--to` now does every step
in one run, one version at a time. Before this change it planned only one
step, so a v3 store needed `--to 4`, `--to 5`, `--to 6` by hand.

Every step is reversible, except that the v3 → v4 merge cannot be split
back apart (rollback brings back the domain column, not the separate
entities). Rolling back v6 → v5 is refused once any claim sits in a space
other than `personal`; use the backup then.

## Two things to know first

1. **The store only opens at its own path.** The store marker records its
   parent directory (`allowed_parent`), and a copy in another directory is
   refused ("marker does not match capability"). The July Task 22 plan
   rehearsed on a copy in `/tmp`; that does not work. Rehearse at the same
   path, as below.
2. **A relative `--config` used to break every `recovery` command** with
   "root must be a direct child of allowed parent". This series fixes that;
   with an older binary, pass an absolute path.

## Docker (the setup in docker-compose.yml)

Inside the container the store is always `/data/semantic-store`, so a
copy of `./data` mounted at `/data` in a throwaway container opens fine.

```bash
cd <folder with docker-compose.yml>
IMAGE=ghcr.io/b9b4ymin/brain-mcp:<new tag>   # or a tag you built locally

# Every step below runs the NEW image. `docker compose exec brain ...`
# would run the binary that is already running (the old one), which does
# not know the v5 -> v6 step.
run_new() {
  docker run --rm \
    -e LLM_WIKI_CONFIG=/data/config.toml \
    -v "$PWD/$1:/data" \
    -v "$PWD/config/config.toml:/data/config.toml:ro" \
    "$IMAGE" "${@:2}"
}

# 0. See where you are (changes no data; it may create empty index
#    folders, so run it while the server is stopped if you want no writes at all)
run_new data recovery upgrade --dry-run

# 1. Stop the server
docker compose stop brain

# 2. Back up: a plain copy, and an encrypted one.
#    The backup command only writes under /data (the store's own parent),
#    so write it there and copy it out afterwards.
sudo cp -a data data.pre-v6
STAMP=$(date +%Y%m%d-%H%M)
run_new data recovery backup --output /data/pre-v6-$STAMP --format json
sudo mv data/pre-v6-$STAMP backups/

# 3. Rehearse on a copy, same path inside a throwaway container
sudo cp -a data data-rehearsal
run_new data-rehearsal recovery upgrade
# expect: Applied v3 -> v4, v4 -> v5, v5 -> v6 (or fewer if you are past v3)

# 4. Upgrade for real
run_new data recovery upgrade

# 5. Point compose at the new image and start
#    (set `image:` in docker-compose.yml to $IMAGE, or `docker tag "$IMAGE" brain:v0.11-watcher-fix`)
docker compose up -d brain
```

Then call `brain_status` with an admin token: `schema_version` should be
6 and `active_claims` the same as before step 1. If `sqlite3` is on the
host, these should match the rehearsal:

```bash
sqlite3 data/semantic-store/semantic.sqlite3 "SELECT COUNT(*) FROM claim_status;"
sqlite3 data/semantic-store/semantic.sqlite3 \
  "SELECT canonical_subject, COUNT(*) FROM entities GROUP BY canonical_subject HAVING COUNT(*) > 1;"
# second query: no rows
```

Remove `data-rehearsal` afterwards.

If the volume mounts or the container name differ on your VM, adjust the
paths; the only rule is that the store sits at the same path it was
created at.

## Without Docker

```bash
llm-wiki --config /abs/path/config.toml recovery upgrade --dry-run
# stop the server
cp -a <state_dir> <state_dir>.pre-v6           # same parent directory
llm-wiki --config /abs/path/config.toml recovery upgrade
# start the server, check brain_status as above
```

## If something goes wrong

- **A step fails:** the run stops there. Steps before it stay applied and
  the marker shows the last good version. Fix the cause and run again; it
  carries on from there.
- **Undo one step:** `llm-wiki recovery upgrade --rollback` (from the
  current version back one). Repeat for more.
- **Undo everything:** stop the server, then put the copy back:
  `mv data data.failed && mv data.pre-v6 data` (Docker) or the same with
  `<state_dir>`. The copy opens because it is back at its own path.

## What was tested here (scratch data, not your store)

- Automated test: a real store with 6 claims rolled back to v3 with the
  shipped rollback plans, one subject split across two domains the way the
  old code stored it, then upgraded in one call: same 6 claims and events,
  one entity per subject, every claim readable, second run does nothing.
  A failing step stops the chain with the earlier step still applied and
  rollable back.
- The CLI on a scratch deployment: rolled back v6 → v3 three times, then a
  plain `recovery upgrade` took it to v6 with the same claims and events.
- Not tested: your real store, the Docker commands above (no Docker here),
  and how many entities your store merges. `recovery backup` refusing a
  path outside the store's parent was seen on the CLI here, which is why
  step 2 writes under `/data` first.
