#!/usr/bin/env python3
"""v2 P1.8 — vector search experiment on the Thai eval set.

Compares, on the same 50 queries:
  lexical  brain_recall's ranking (dumped by the Rust eval test)
  vector   embedding KNN over pages + claims in sqlite-vec
  hybrid   reciprocal rank fusion of the two (K=60, equal weights)

and reports success@5, precision@5, MRR@5 plus embedding time, query
latency, peak RAM and CPU time. Adoption rule from the v2 design doc:
hybrid precision@5 must beat lexical by at least +0.05; Best decides.

Setup (on a machine that can download the model):
  python3 -m venv .venv && . .venv/bin/activate
  pip install sqlite-vec numpy fastembed
  THAI_EVAL_DUMP=/tmp/thai_lex.json cargo test --test v2_p1_1_thai_eval \\
      dump_brain_recall_ranks -- --ignored
  python3 scripts/v2/vector_experiment.py --lexical /tmp/thai_lex.json \\
      --model intfloat/multilingual-e5-small --out vector-report.md

`--embedder hash` uses a character n-gram hashing vector with no model
download. It only checks the plumbing; its numbers say nothing about real
embeddings.
"""
import argparse
import json
import os
import resource
import sqlite3
import statistics
import struct
import time
import zlib

K = 5
RRF_K = 60.0


def load_docs(eval_set):
    docs = []
    for p in eval_set["pages"]:
        docs.append((f"page:{p['slug']}", f"{p['title']}\n{p['body']}"))
    for c in eval_set["claims"]:
        docs.append((f"claim:{c['subject']}|{c['predicate']}", f"{c['subject']} {c['predicate']} {c['value']}"))
    return docs


class HashEmbedder:
    """Character 1-3 gram hashing into `dim` floats (no download)."""

    name = "hash-ngram (plumbing test only)"

    def __init__(self, dim=512):
        self.dim = dim

    def _one(self, text):
        import numpy as np

        v = np.zeros(self.dim, dtype="float32")
        t = text.lower()
        for n in (1, 2, 3):
            for i in range(len(t) - n + 1):
                v[zlib.crc32(t[i : i + n].encode()) % self.dim] += 1.0
        norm = float(np.linalg.norm(v)) or 1.0
        return v / norm

    def passages(self, texts):
        return [self._one(t) for t in texts]

    def queries(self, texts):
        return [self._one(t) for t in texts]


class FastEmbedder:
    def __init__(self, model):
        from fastembed import TextEmbedding

        self.name = model
        self.model = TextEmbedding(model_name=model)
        self.e5 = "e5" in model.lower()

    def passages(self, texts):
        pre = "passage: " if self.e5 else ""
        return list(self.model.embed([pre + t for t in texts]))

    def queries(self, texts):
        pre = "query: " if self.e5 else ""
        return list(self.model.embed([pre + t for t in texts]))


def pack(vec):
    return struct.pack(f"{len(vec)}f", *[float(x) for x in vec])


def metrics(ranked, queries):
    hits = prec = rr = 0.0
    for q in queries:
        # unique keys: two claims can share subject|predicate
        got = list(dict.fromkeys(ranked[q["query"]]))[:K]
        exp = set(q["expected"])
        first = next((i for i, g in enumerate(got) if g in exp), None)
        if first is not None:
            hits += 1
            rr += 1.0 / (first + 1)
        prec += sum(1 for g in got if g in exp) / K
    n = len(queries)
    return hits / n, prec / n, rr / n


def rrf(*lists):
    score = {}
    for lst in lists:
        for rank, key in enumerate(lst):
            score[key] = score.get(key, 0.0) + 1.0 / (RRF_K + rank + 1)
    return [k for k, _ in sorted(score.items(), key=lambda kv: -kv[1])]


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--eval", default="evals/thai/thai_eval_v1.json")
    ap.add_argument("--lexical", required=True, help="JSON from dump_brain_recall_ranks")
    ap.add_argument("--embedder", choices=["fastembed", "hash"], default="fastembed")
    ap.add_argument("--model", default="intfloat/multilingual-e5-small")
    ap.add_argument("--db", default=":memory:")
    ap.add_argument("--out", default=None)
    args = ap.parse_args()

    import sqlite_vec

    eval_set = json.load(open(args.eval, encoding="utf-8"))
    lexical = json.load(open(args.lexical, encoding="utf-8"))
    queries = eval_set["queries"]
    docs = load_docs(eval_set)

    cpu0 = time.process_time()
    t0 = time.perf_counter()
    emb = HashEmbedder() if args.embedder == "hash" else FastEmbedder(args.model)
    load_s = time.perf_counter() - t0

    t0 = time.perf_counter()
    vecs = emb.passages([d[1] for d in docs])
    embed_s = time.perf_counter() - t0
    dim = len(vecs[0])

    db = sqlite3.connect(args.db)
    db.enable_load_extension(True)
    sqlite_vec.load(db)
    db.enable_load_extension(False)
    db.execute(f"create virtual table v using vec0(embedding float[{dim}])")
    keys = [d[0] for d in docs]
    for i, v in enumerate(vecs):
        db.execute("insert into v(rowid, embedding) values (?, ?)", (i, pack(v)))
    db.commit()

    vector, latencies = {}, []
    for q in queries:
        t = time.perf_counter()
        qv = emb.queries([q["query"]])[0]
        rows = db.execute(
            "select rowid from v where embedding match ? and k = 20 order by distance", (pack(qv),)
        ).fetchall()
        latencies.append((time.perf_counter() - t) * 1000)
        vector[q["query"]] = [keys[r[0]] for r in rows]
    hybrid = {q["query"]: rrf(lexical[q["query"]], vector[q["query"]]) for q in queries}

    cpu_s = time.process_time() - cpu0
    peak_mb = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1024
    lat = sorted(latencies)
    p95 = lat[int(0.95 * (len(lat) - 1))]

    max_p = sum(min(K, len(q["expected"])) for q in queries) / K / len(queries)
    rows = [("lexical (brain_recall)", metrics(lexical, queries)),
            ("vector only", metrics(vector, queries)),
            ("hybrid RRF", metrics(hybrid, queries))]
    lex_p, hyb_p = rows[0][1][1], rows[2][1][1]
    verdict = "meets" if hyb_p >= lex_p + 0.05 else "does not meet"

    lines = [
        "# v2 P1.8 vector experiment",
        "",
        f"- eval: {args.eval} ({len(queries)} queries, {len(docs)} documents)",
        f"- embedder: {emb.name} (dim {dim})",
        f"- best possible precision@5 on this set: {max_p:.3f} (most queries have one right answer)",
        "",
        "| mode | success@5 | precision@5 | MRR@5 |",
        "|---|---|---|---|",
    ]
    for label, (s, p, m) in rows:
        lines.append(f"| {label} | {s:.2f} | {p:.3f} | {m:.3f} |")
    lines += [
        "",
        f"- model load {load_s:.1f}s, embed {len(docs)} docs {embed_s:.2f}s "
        f"({1000 * embed_s / len(docs):.1f} ms/doc)",
        f"- query (embed + KNN) p50 {statistics.median(lat):.1f} ms, p95 {p95:.1f} ms",
        f"- peak RSS {peak_mb:.0f} MB, CPU time {cpu_s:.1f}s",
        "",
        f"Adoption rule (hybrid precision@5 ≥ lexical + 0.05): **{verdict}** "
        f"({hyb_p:.3f} vs {lex_p:.3f}). Best decides.",
    ]
    misses = [q["query"] for q in queries if not set(vector[q["query"]][:K]) & set(q["expected"])]
    if misses:
        lines += ["", f"Vector-only misses ({len(misses)}): " + ", ".join(misses[:20])]
    report = "\n".join(lines) + "\n"
    print(report)
    if args.out:
        open(args.out, "w", encoding="utf-8").write(report)


if __name__ == "__main__":
    main()
