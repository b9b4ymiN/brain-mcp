# P1.8 — vector experiment (report)

Status: harness done; **real-model numbers still to be run on the VM**.

## What exists

- `scripts/v2/vector_experiment.py` embeds the eval pages and claims, stores
  them in `sqlite-vec`, and compares lexical (`brain_recall`), vector-only
  and hybrid (RRF, K=60) on the same 50 Thai queries. It prints
  success@5, precision@5, MRR@5, model load and embed time, query p50/p95,
  peak RAM and CPU time, and checks the adoption rule.
- `cargo test --test v2_p1_1_thai_eval dump_brain_recall_ranks -- --ignored`
  writes the lexical ranking it fuses against (`THAI_EVAL_DUMP=path`).
- `make vector-experiment` runs both (needs `pip install sqlite-vec numpy fastembed`).

## What was run in the build environment (Dec 12, 2026)

The model host (huggingface.co) is blocked from the build environment, so
no real embedding model could be downloaded. The pipeline was checked end
to end with `--embedder hash` (character n-gram hashing, no model):

| mode | success@5 | precision@5 | MRR@5 |
|---|---|---|---|
| lexical (brain_recall) | 1.00 | 0.228 | 0.977 |
| vector only (hash, plumbing test) | 0.94 | 0.196 | 0.847 |
| hybrid RRF (hash) | 1.00 | 0.224 | 0.967 |

The hash numbers say nothing about real embeddings.

## What the numbers already show

On this eval set lexical search is at the ceiling: 0.228 is the best
possible precision@5 (most queries have one right answer, so 1/5 per
query), and success@5 is 1.00. **No vector model can reach the +0.05
adoption rule on this set.** The set tests Thai word splitting, not
meaning (synonyms, paraphrase, English↔Thai).

## Recommendation

Do not adopt vector search yet (blueprint principle: measure first).
Next steps, in order:

1. Build eval v2 from real brain data with meaning-based queries
   (e.g. "เงินปันผล" ↔ "dividend", "ลดต้นทุน" for a page about cost
   cutting that never uses those words), 50+ queries.
2. On the VM, run the script with `intfloat/multilingual-e5-small`
   (~470 MB, CPU only) and, if RAM allows, `BAAI/bge-m3`.
3. Adopt only if hybrid precision@5 beats lexical by ≥ 0.05 on eval v2
   and the RAM/latency fit the VM. Best decides.
