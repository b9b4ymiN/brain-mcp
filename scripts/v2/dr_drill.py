#!/usr/bin/env python3
"""v2 P2.6 — disaster-recovery drill and scale check on generated data.

Builds a throwaway deployment in WORKDIR (two spaces, N generated pages in
Thai and English, M confirmed claims), measures brain_recall latency, then
plays a full loss and rebuild:

  backup   : git mirror of each wiki, encrypted `recovery backup` of the
             semantic store, the backup key, config, access file and the v2
             sidecar database (page inbox, procedure runs, token activity)
  disaster : stop the server and delete the deployment (WORKDIR/live only)
  rebuild  : clone the wikis, restore the store, copy files back, rebuild
             the search index, start the server
  verify   : the same queries return the same results, same counts

It never writes outside WORKDIR (HOME points into it, so server logs stay
there too), and refuses a WORKDIR that already exists. On a FAIL it keeps
WORKDIR for inspection. Standard library only.

usage:
  python3 -I scripts/v2/dr_drill.py --bin /path/to/llm-wiki \
      --workdir /tmp/brain-drill --pages 10000 --claims 500 [--port 2950]

Prints a timing table and PASS/FAIL lines; exit code 1 on any FAIL.
"""
import argparse
import hashlib
import json
import os
import random
import secrets
import shutil
import sqlite3
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.request

TOPICS_TH = ["หุ้นปันผล", "ประกันชีวิต", "แผนการเงิน", "การลงทุนระยะยาว", "ภาษีเงินได้",
             "กองทุนรวม", "สุขภาพการเงิน", "เป้าหมายเกษียณ", "งบประมาณบ้าน", "ความเสี่ยงตลาด"]
TOPICS_EN = ["dividend", "insurance", "budget", "retirement", "tax", "fund", "risk",
             "portfolio", "cash flow", "valuation"]
ENTITIES = ["PTT", "SCB", "KBANK", "AOT", "CPALL", "ADVANC", "BDMS", "GULF", "CATL", "TSMC",
            "Allianz", "AIA", "Krungsri", "Acme", "Northwind"]
SENT_TH = ["บันทึกนี้สรุปประเด็นสำคัญของ{t}สำหรับ{e}",
           "ผลค้นหาล่าสุดเกี่ยวกับ{t}แสดงว่า{e}ยังน่าสนใจ",
           "ต้องทบทวน{t}ของ{e}อีกครั้งในไตรมาสหน้า",
           "ลูกค้าถามเรื่อง{t}และอยากเทียบกับ{e}"]
SENT_EN = ["Notes on {t} for {e}, reviewed this quarter.",
           "The {t} view on {e} changed after the last report.",
           "Follow up on {t} with the {e} team next week."]


def log(*a):
    print(*a, flush=True)


class Drill:
    def __init__(self, args):
        self.bin = os.path.abspath(args.bin)
        self.work = os.path.abspath(args.workdir)
        self.live = os.path.join(self.work, "live")
        self.state = os.path.join(self.live, "state")
        self.config = os.path.join(self.state, "config.toml")
        self.offsite = os.path.join(self.work, "offsite")
        self.port = args.port
        self.pages = args.pages
        self.claims = args.claims
        self.rng = random.Random(args.seed)
        self.proc = None
        self.timings = []
        self.results = []
        self.tokens = {}
        self.env = dict(os.environ)
        self.env.update({
            "BRAIN_MCP_ACCESS_FILE": os.path.join(self.live, "access.toml"),
            "BRAIN_USERNAME": "drill",
            "BRAIN_PASSWORD": secrets.token_urlsafe(18),
            "RUST_LOG": "warn",
            # serve writes logs under $HOME/.llm-wiki/logs and prunes old
            # ones; keep that inside WORKDIR so a drill on a real host never
            # touches the real server's logs
            "HOME": os.path.join(self.work, "home"),
        })
        self.env.pop("BRAIN_MCP_TOKENS", None)
        self.env.pop("LLM_WIKI_CONFIG", None)

    # ── helpers ────────────────────────────────────────────────────────
    def run(self, *argv, cwd=None):
        r = subprocess.run(argv, cwd=cwd, env=self.env, capture_output=True, text=True)
        if r.returncode != 0:
            raise RuntimeError(f"{' '.join(argv[:4])}... failed: {r.stderr.strip()[-400:]}")
        return r.stdout

    def cli(self, *argv):
        return self.run(self.bin, "--config", self.config, *argv)

    def timed(self, name, fn):
        t0 = time.monotonic()
        out = fn()
        secs = time.monotonic() - t0
        self.timings.append((name, secs))
        log(f"  {name}: {secs:.1f}s")
        return out

    def check(self, name, ok, detail=""):
        self.results.append(bool(ok))
        log(("PASS" if ok else "FAIL"), name, "|", str(detail)[:200])

    def rpc(self, token, method, params):
        body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
        req = urllib.request.Request(
            f"http://127.0.0.1:{self.port}/mcp", data=body, method="POST",
            headers={"content-type": "application/json",
                     "accept": "application/json, text/event-stream",
                     "mcp-protocol-version": "2025-06-18",
                     "authorization": f"Bearer {token}"})
        with urllib.request.urlopen(req, timeout=60) as r:
            return json.loads(r.read())

    def call(self, token, tool, args):
        d = self.rpc(token, "tools/call", {"name": tool, "arguments": args})
        if "error" in d:
            raise RuntimeError(f"{tool}: {d['error'].get('message')}")
        text = "".join(c.get("text", "") for c in d["result"].get("content", []))
        if d["result"].get("isError"):
            raise RuntimeError(f"{tool}: {text[:300]}")
        try:
            return json.loads(text)
        except ValueError:
            return text

    # ── server ─────────────────────────────────────────────────────────
    def start(self):
        logf = open(os.path.join(self.work, f"server-{int(time.time())}.log"), "w")
        self.proc = subprocess.Popen(
            [self.bin, "--config", self.config, "serve", "--http", f":{self.port}"],
            env=self.env, stdout=logf, stderr=subprocess.STDOUT,
            # serve also runs an MCP stdio transport and exits when stdin
            # closes, so keep a pipe open for its lifetime
            stdin=subprocess.PIPE)
        deadline = time.monotonic() + 300
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError("server exited; see server-*.log in the workdir")
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{self.port}/ready", timeout=2) as r:
                    if r.status == 200:
                        return
            except (urllib.error.URLError, OSError):
                pass
            time.sleep(0.5)
        raise RuntimeError("server not ready after 5 minutes")

    def stop(self):
        if self.proc and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=30)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait()
        self.proc = None

    # ── build the deployment ───────────────────────────────────────────
    def page(self, i, space):
        t_th, t_en = self.rng.choice(TOPICS_TH), self.rng.choice(TOPICS_EN)
        e = self.rng.choice(ENTITIES)
        body = []
        for _ in range(self.rng.randint(4, 10)):
            if self.rng.random() < 0.6:
                body.append(self.rng.choice(SENT_TH).format(t=t_th, e=e))
            else:
                body.append(self.rng.choice(SENT_EN).format(t=t_en, e=e))
        typ = "procedure" if i % 50 == 0 else "concept"
        title = f"{t_th} {e} {t_en} {i}"
        tags = json.dumps([t_en.replace(" ", "-"), e.lower()])
        return (f"---\ntitle: \"{title}\"\ntype: {typ}\ntags: {tags}\n---\n\n"
                + "\n\n".join(body) + f"\n\nรหัสบันทึก n{i:05d} ใน {space}\n")

    def build(self):
        os.makedirs(self.state)
        for name, default in (("personal", True), ("company", False)):
            argv = ["spaces", "create", os.path.join(self.live, name), "--name", name]
            if default:
                argv.append("--set-default")
            self.cli(*argv)
        self.cli("config", "set", "--global", "index.tokenizer", "en_stem_th")
        # the drill adds hundreds of claims in a burst; the default limit
        # (sources per minute) is meant for agents, not for this
        self.cli("config", "set", "--global", "serve.ingest_max_sources_per_minute", "100000")
        for name in ("personal", "company"):
            os.makedirs(os.path.join(self.live, name, "wiki", "notes"), exist_ok=True)
        for i in range(self.pages):
            space = "company" if i % 10 == 9 else "personal"
            path = os.path.join(self.live, space, "wiki", "notes", f"n{i:05d}.md")
            with open(path, "w", encoding="utf-8") as f:
                f.write(self.page(i, space))
        for name in ("personal", "company"):
            repo = os.path.join(self.live, name)
            self.run("git", "-C", repo, "add", "-A")
            self.run("git", "-C", repo, "-c", "user.name=drill", "-c", "user.email=drill@localhost",
                     "commit", "-q", "-m", f"drill: {self.pages} generated pages")
        lines = ['default_space = "personal"\n', '[[spaces]]\nname = "company"\n']
        for name, scopes, spaces in (("agent", '"read","propose"', '"personal","company"'),
                                     ("approver", '"read","confirm"', '"personal","company"'),
                                     ("admin", '"admin"', '"*"')):
            tok = "bmcp_" + secrets.token_hex(32)
            self.tokens[name] = tok
            sha = hashlib.sha256(tok.encode()).hexdigest()
            lines.append(f'[[tokens]]\nname = "{name}"\nsha256 = "{sha}"\n'
                         f'scopes = [{scopes}]\nspaces = [{spaces}]\n')
        with open(os.path.join(self.live, "access.toml"), "w") as f:
            f.write("\n".join(lines))

    def add_claims(self):
        for i in range(self.claims):
            e = self.rng.choice(ENTITIES)
            space = "company" if i % 10 == 9 else "personal"
            r = self.call(self.tokens["agent"], "brain_propose", {
                "operation_id": f"drill-{i}", "subject": e,
                "predicate": f"{self.rng.choice(TOPICS_EN).replace(' ', '_')}_{i}",
                "value": f"{self.rng.choice(TOPICS_TH)} ค่า {i}",
                "utterance": f"drill claim {i} about {e}", "space": space})
            pid = r.get("proposal_id") if isinstance(r, dict) else None
            if not pid:
                raise RuntimeError(f"no proposal_id in {str(r)[:200]}")
            self.call(self.tokens["approver"], "brain_confirm",
                      {"proposal_id": pid, "decision": "approve"})
        # something that lives only in the v2 sidecar: a queued session
        # summary in the company space (always waits for approval)
        self.call(self.tokens["agent"], "brain_propose", {
            "kind": "session_summary", "space": "company",
            "summary": "drill: session summary that must survive the rebuild"})

    def sidecar_counts(self):
        db = sqlite3.connect(os.path.join(self.state, "v2-pages.sqlite3"))
        try:
            tables = [r[0] for r in db.execute(
                "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' "
                "AND name != 'token_activity' ORDER BY name")]
            return {t: db.execute(f'SELECT COUNT(*) FROM "{t}"').fetchone()[0] for t in tables}
        finally:
            db.close()

    # ── measurements ───────────────────────────────────────────────────
    def queries(self):
        qs = []
        rng = random.Random(7)
        for _ in range(60):
            kind = rng.random()
            if kind < 0.4:
                qs.append(f"{rng.choice(TOPICS_TH)} {rng.choice(ENTITIES)}")
            elif kind < 0.7:
                qs.append(f"{rng.choice(TOPICS_EN)} {rng.choice(ENTITIES)}")
            else:
                qs.append(f"รหัสบันทึก n{rng.randrange(self.pages):05d}")
        return qs

    def recall_snapshot(self, label):
        lat, snap = [], {}
        for q in self.queries():
            t0 = time.monotonic()
            r = self.call(self.tokens["admin"], "brain_recall", {"query": q, "top_k": 10})
            lat.append((time.monotonic() - t0) * 1000)
            hits = r.get("results", []) if isinstance(r, dict) else []
            snap[q] = [("claim:" + str(h["claim_id"])) if h.get("kind") == "claim" and h.get("claim_id")
                       else (h.get("uri") or json.dumps(h, sort_keys=True)[:80])
                       for h in hits]
        with open(os.path.join(self.work, f"recall-{label}.json"), "w") as f:
            json.dump(snap, f, ensure_ascii=False, indent=1)
        lat.sort()
        p50 = statistics.median(lat)
        p95 = lat[int(len(lat) * 0.95) - 1]
        log(f"  recall {label}: n={len(lat)} p50={p50:.0f}ms p95={p95:.0f}ms max={lat[-1]:.0f}ms")
        return snap, p95

    def status(self):
        r = self.call(self.tokens["admin"], "brain_status", {})
        if not isinstance(r, dict) or "active_claims" not in r:
            raise RuntimeError(f"brain_status: unexpected answer {str(r)[:200]}")
        return r

    # ── backup / disaster / rebuild ────────────────────────────────────
    def backup(self):
        os.makedirs(self.offsite)
        for name in ("personal", "company"):
            self.run("git", "clone", "-q", "--mirror", os.path.join(self.live, name),
                     os.path.join(self.offsite, f"{name}.git"))
        out = os.path.join(self.state, "drill-backup")
        self.cli("recovery", "backup", "--output", out, "--format", "json")
        shutil.copytree(out, os.path.join(self.offsite, "semantic-backup"))
        shutil.copy2(os.path.join(self.state, "semantic-store", "backup.key"),
                     os.path.join(self.offsite, "backup.key"))
        shutil.copy2(self.config, os.path.join(self.offsite, "config.toml"))
        shutil.copy2(os.path.join(self.live, "access.toml"), os.path.join(self.offsite, "access.toml"))
        # sidecar: SQLite online backup, safe while the server runs
        src = sqlite3.connect(os.path.join(self.state, "v2-pages.sqlite3"))
        dst = sqlite3.connect(os.path.join(self.offsite, "v2-pages.sqlite3"))
        src.backup(dst)
        dst.close()
        src.close()

    def disaster(self):
        self.stop()
        shutil.rmtree(self.live)

    def rebuild(self):
        os.makedirs(self.state)
        for name in ("personal", "company"):
            self.run("git", "clone", "-q", os.path.join(self.offsite, f"{name}.git"),
                     os.path.join(self.live, name))
        shutil.copy2(os.path.join(self.offsite, "config.toml"), self.config)
        shutil.copy2(os.path.join(self.offsite, "access.toml"), os.path.join(self.live, "access.toml"))
        shutil.copy2(os.path.join(self.offsite, "v2-pages.sqlite3"),
                     os.path.join(self.state, "v2-pages.sqlite3"))
        # `recovery restore` needs a live store to know where it may write,
        # and a clean host has none: start the server once so it creates an
        # empty one, stop it, restore beside it, then swap the two (same
        # parent directory, so the restored marker matches).
        self.start()
        self.stop()
        store = os.path.join(self.state, "semantic-store")
        restored = os.path.join(self.state, "semantic-store-restored")
        self.cli("recovery", "restore", "--backup-dir", os.path.join(self.offsite, "semantic-backup"),
                 "--target-dir", restored, "--key-file", os.path.join(self.offsite, "backup.key"))
        os.rename(store, os.path.join(self.state, "semantic-store-empty"))
        os.rename(restored, store)
        shutil.rmtree(os.path.join(self.state, "semantic-store-empty"))
        shutil.copy2(os.path.join(self.offsite, "backup.key"),
                     os.path.join(self.state, "semantic-store", "backup.key"))

    def reindex(self):
        for name in ("personal", "company"):
            self.cli("--wiki", name, "index", "rebuild")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--workdir", required=True)
    ap.add_argument("--pages", type=int, default=10000)
    ap.add_argument("--claims", type=int, default=500)
    ap.add_argument("--port", type=int, default=2950)
    ap.add_argument("--seed", type=int, default=42)
    ap.add_argument("--keep", action="store_true", help="keep WORKDIR afterwards")
    args = ap.parse_args()
    if os.path.exists(args.workdir):
        sys.exit(f"refusing: {args.workdir} already exists (use a new, empty path)")
    d = Drill(args)
    os.makedirs(os.path.join(d.work, "home"))
    try:
        log(f"build: {d.pages} pages, {d.claims} claims")
        d.timed("generate + commit pages", d.build)
        d.timed("index rebuild (before)", d.reindex)
        d.timed("server start (before)", d.start)
        d.timed(f"add {d.claims} claims", d.add_claims)
        before_status = d.status()
        d.check("all claims are active before the disaster",
                before_status.get("active_claims") == d.claims,
                f"{before_status.get('active_claims')} of {d.claims}")
        before, p95 = d.recall_snapshot("before")
        with_hits = sum(1 for q in before if before[q])
        with_claims = sum(1 for q in before if any(str(x).startswith("claim:") for x in before[q]))
        d.check("recall finds something for most queries", with_hits >= 0.8 * len(before),
                f"{with_hits}/{len(before)} with hits, {with_claims} with a claim")
        d.check("recall returns claims too", with_claims > 0, f"{with_claims} queries")
        d.check("recall p95 <= 500 ms at this size", p95 <= 500, f"p95={p95:.0f}ms")
        before_sidecar = d.sidecar_counts()
        d.timed("backup", d.backup)

        log("disaster: server stopped, deployment deleted")
        d.disaster()
        t0 = time.monotonic()
        d.timed("rebuild: clone + restore + files", d.rebuild)
        d.timed("rebuild: index rebuild", d.reindex)
        d.timed("rebuild: server start", d.start)
        total = time.monotonic() - t0
        d.timings.append(("REBUILD TOTAL", total))
        d.check("rebuild under 30 minutes", total < 1800, f"{total / 60:.1f} min")

        after_status = d.status()
        after, _ = d.recall_snapshot("after")
        same = sum(1 for q in before if before[q] == after.get(q))
        nonempty = sum(1 for q in before if before[q])
        d.check("recall returns the same results after restore", same == len(before),
                f"{same}/{len(before)} queries identical ({nonempty} with hits)")
        after_sidecar = d.sidecar_counts()
        d.check("v2 sidecar (inbox, procedure runs) restored", before_sidecar == after_sidecar
                and sum(before_sidecar.values()) > 0, f"{before_sidecar} -> {after_sidecar}")
        for key in ("active_claims", "schema_version"):
            d.check(f"brain_status {key} unchanged", before_status.get(key) == after_status.get(key),
                    f"{before_status.get(key)} -> {after_status.get(key)}")
    except Exception:
        d.results.append(False)
        raise
    finally:
        d.stop()
        log("\ntimings:")
        for name, secs in d.timings:
            log(f"  {name:38s} {secs:8.1f}s")
        if not args.keep and d.results and all(d.results):
            shutil.rmtree(d.work, ignore_errors=True)
        elif not args.keep:
            log(f"kept {d.work} for inspection (a check failed)")
    ok = all(d.results)
    log("\nRESULT:", "PASS" if ok else "FAIL", f"({sum(d.results)}/{len(d.results)} checks)")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
