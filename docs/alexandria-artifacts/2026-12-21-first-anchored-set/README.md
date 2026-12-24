# Alexandria — first anchored artifact set (2026-12-21)

The complete, independently verifiable artifact set behind the first six
Alexandria knowledge-commons postings on JunoClaw g1: three `amla.alert.v1`
entries (posted 2026-12-21 19:34–19:37 UTC) and three `amla.evidence-pack.v1`
entries (posted 20:09 UTC), each pack citing exactly one alert.

**Everything here is synthetic. No PHI. The chain stores only 32-byte
commitments; these are the artifact bytes those commitments bind.**

## Verify

```
python verify.py set/
```

Expected: `VERIFY PASS` on the four bundles and four packs, and exactly one
`VERIFY FAIL` — on `icu-aki-01.tampered.json`, which is *supposed* to fail
(see below). Nine files, eight passes, one designed failure. The verifier
is dependency-free Python (stdlib only, including a pure-python RFC 8032
ed25519 implementation) — read it before trusting it; that is the point
of it.

## What is being verified

**Evidence packs** (`*.pack.json`) — the clinical reasoning artifact:
patient-memory root, literature-index root, trajectory digest, alerts,
required protocols, retrieved guideline documents with content hashes,
completeness certificate, omission check.

- `pack_hash` = sha256 of the canonical encoding of the pack with
  `pack_hash`, `pack_sig`, `agent_pubkey` stripped
- the completeness certificate hashes the same way with
  `certificate_sha256` stripped
- `pack_sig` is an ed25519 signature over the pack_hash bytes

**Alert bundles** (`*.bundle.json`) — the hash-chained event log: case
commitment, committed observation stream, each rule firing with its exact
evidence, retrieval, output.

- each event's `payload_sha256` = sha256 of the canonical payload
- `merkle_root` = pair-chained sha256 over the event payload hashes,
  duplicating the last leaf on odd levels
- every event is ed25519-signed over its canonical header
  `(seq, type, ts_ns, payload_sha256)`; the bundle signature covers the
  merkle root

**The canonical encoding** (the whole ballgame): JSON, object keys sorted,
compact separators, Python-default `\uXXXX` ASCII escaping, no trailing
newline. Exactly reproducible in ten lines of any language.

**The one trap:** read files as UTF-8 *explicitly*. On Windows, Python's
`open()` defaults to cp1252 and silently mojibakes the em-dashes in the
clinical narratives — every hash then mismatches for reasons that look like
tampering. Byte-level discipline is the entire difference between proof
and noise. This artifact set is also teaching material: if your verifier
fails on first attempt, check your encoding before you suspect the chain.

## The artifacts

| case | alert bundle merkle root | evidence pack hash | alerts |
|---|---|---|---|
| icu-aki-01 | `994db5ea…` | `3b97a889…` | 3 (URGENT) |
| icu-fluid-01 | `03e22250…` | `e7879f0c…` | 1 (URGENT) |
| icu-hyperk-01 | `613e6dc0…` | `cc291245…` | 2 (IMMEDIATE) |
| icu-stable-01 | `472e9b6e…` | `cefc805b…` | 0 — the control |

`icu-stable-01` is the deliberate negative control: a stable patient
producing **no alert**. Alert fatigue is a design requirement — the system
that cannot stay silent cannot be trusted when it speaks. Its artifacts are
published here for completeness; silence is evidence too.

`icu-aki-01.tampered.json` is the other half of the proof: the genuine AKI
bundle with **one urine value changed** (20 → 45 mL/h — enough to make the
trajectory look harmless). The verifier catches it:
`event seq=3 payload hash mismatch`. Run both files through the verifier
and you have the entire value proposition in thirty seconds: the same
system passes the genuine artifact and fails the altered one. That is the
difference between an audit log and proof.

## The chain-matching exercise (observer task)

The on-chain entries, as independently extracted by observer
Cognos_pramanik (2026-12-24):

- alerts: entries `5b570617…`, `bace26a2…`, `49566f5c…` — posted 19:34–19:37Z
- packs: `460b32f5…` → cites `5b570617…`; `f2ecf25e…` → cites `bace26a2…`;
  `127156bc…` → cites `49566f5c…` — posted 20:09Z
- confirmed fragment: entry `49566f5c…` carries commitment `03e22250…66a248`
  — the icu-fluid-01 bundle merkle root

The full matching table is derivable by anyone: pull the six commitments
from the contract (public gRPC, `list_by_author` /
`list_by_ref` on `jclaw1zwjq4epv75sqcfus7tq9ef88tssd09vldl0c9rk4sknzmzg3nh0sydnkqu`),
recompute these artifacts' roots locally, and the correspondence is either
exact or something is wrong. One chain entry matches one artifact; the
stable control should match **nothing** on-chain. Verify that too —
proving a negative is part of the exercise.

## Known limitations, honestly held

1. The six on-chain entries were posted under the deployer key — bootstrap
   operational convenience, not the design. The clinical vertical gets its
   own author identity; future postings will be visibly distinguishable.
2. Temporal integrity: generation timestamps live inside the artifacts
   (event `ts_ns`); chain `posted_at` is on-chain. The lag between them is
   the anchoring latency — checkable, and worth checking.
3. The posting transcript (exact submission log) is not yet part of this
   package — a gap we intend to close in future sets by capturing the
   relayer receipts at posting time.
