# Adjudication as a Consensus Duty

*Design note — 2026-11-28. Status: proposal for rc21+.*

## 1. What we have today (app-layer, works, but is a ceremony)

The Z3 transcript path proved itself live on 2026-11-28: four
verifier seats re-executed a MedAgentBench grade and the court
resolved the attestation `fraudulent`, slashing the bond. But the
mechanics are out-of-protocol:

- Seats run `endorser.py` — a daemon *beside* the node that polls
  `list_attestations`, fetches the witness bundle, recomputes,
  signs via `transcript-runner`, and returns the endorsement as a
  MsgSend **memo** to a resolver address.
- `resolver.py` scans finalized block payloads for those memos and,
  at quorum, submits one `resolve_with_transcript` contract execute
  carrying every collected sig.

Everything about it works, and everything about it is optional:
opt-in daemon, an externally published dispute index, a coordinator
running the resolver. If nobody runs these processes, disputes
never settle. That is a ceremony — automated, but still a ceremony.

## 2. What we want (protocol-layer)

**Endorsement becomes a validator duty, like voting.** The chain
checks itself because that's what the chain does — no sidecar, no
index publisher, no resolver, no human message anywhere.

The key observation that makes this natural for us: a validator
node already sees every attestation at the moment it *executes* the
block containing it. Discovery is free — the state machine is the
trigger. The whole flow becomes:

```
block N:   anchor_attestation executes → attestation enters pending
node:      finalize hook notices pending dispute → fetches witness
           (digest-bound URI, untrusted channel) → verifies
           merkle_root == attestation_id → runs the registered
           deterministic grader for program_id → signs transcript
           digest with seat MAYO key → queues EndorsementOp
block N+1: proposers include pending EndorsementOps in payloads
           (same lane as txs)
execution: app validates each op (registered verifier, sig over the
           canonical transcript digest, dedupe) and ACCUMULATES them
           in `_endorse/<aid>` sidecar state
block N+k: the commit carrying the quorum-th endorsement resolves
           the attestation in the same state transition — the
           verdict is consensus output, not a later tx
```

## 3. Components

### 3.1 `EndorsementOp` — new lane in BlockPayload

```rust
struct EndorsementOp {
    attestation_id: String,      // = witness merkle_root
    transcript_digest: [u8; 32], // what was signed
    output: bool,                // the seat's recomputed verdict
    verifier: String,            // juno1 addr, registered on-chain
    mayo_sig: Vec<u8>,           // ~4.9KB MAYO-2 sig
}
```

`BlockPayload` gains `endorsements: Vec<EndorsementOp>` — a wire
change, so it lands behind a payload-version tag exactly like the
cert envelope precedent (`0x00` legacy, `0x01` hybrid). rc21 picks
the activation height; pre-activation payloads decode with an empty
lane.

Proposers include ops their own endorser produced (each seat's op
enters via that seat's proposals — censorship-resistant per-seat:
no seat depends on another to carry its verdict), plus relayed ops
held in a small pending pool (gossiped like txs, deduped by
(attestation_id, verifier)).

### 3.2 Node endorser executor (off-consensus side work)

A task inside the node (NOT inside state-machine execution — the
heavy parts stay off the deterministic path):

1. **Trigger**: finalize hook emits attestation_ids that entered
   pending/challenged in that block.
2. **Witness fetch**: URI from the anchor's `bundle_uri` claim (new
   optional field — see 3.4). Digest-bound: fetched bytes are
   hashed; mismatch = refuse + log, never sign.
3. **Recompute**: run the program registered for `program_id` (3.3)
   over the witness. Pure function, deterministic — different seats
   MUST get the same output or the check is broken, not the seats.
4. **Sign**: transcript-runner-equivalent MAYO signing over
   `transcript_digest(attestation_id, transcript)` — same digest
   construction the contract verifies today (contract.rs:1139).
5. **Emit**: queue the EndorsementOp for the node's next proposal /
   gossip round.

Non-determinism is confined to *when* a seat produces its op, never
*whether* the op is valid — validation in-step is pure signature +
registry check.

### 3.3 Program registry — what the VM actually runs

`program_id` maps to a curated, versioned entry:

```rust
enum ProgramSpec {
    Builtin(&'static str),  // curated tag, e.g. "medagentbench_refsol_task3.v1"
    Wasm([u8; 32]),         // sha256 of a registered deterministic module
}
```

- `Builtin`: hardcoded graders (our current refsol mirrors). Curated
  by governance; each is a pure function over witness bytes.
- `Wasm`: deterministic executor — no host I/O, no clock, no rng —
  running a registered module. This is where our deterministic-VM
  work pays rent: the grader is a wasm program whose output is
  consensus-reproducible by construction.
- **Explicitly NOT in registry**: anything that needs network,
  wall-clock, a live FHIR server, or an LLM judge. Those checks are
  honest non-citizens of the consensus-adjudicable set — Physician-
  Bench's 234/670 LLM-judged checkpoints are the canonical example.
  They can still settle via the app-layer path or a pinned-judge
  program admitted by governance with the caveat recorded.

### 3.4 Witness transport + the anchor claim

`anchor_attestation` gains an optional `bundle_uri` claim field
(string ≤ 1KB). The court stores it verbatim; it is a pointer, not
evidence — evidence is the merkle root. Any transport works: git
raw, IPFS, static HTTP. Nodes fetch, hash, verify; a bad or
unreachable URI produces *abstention*, not a signature. Abstention
is recorded in `_endorse/` too — visible, honest, and diagnosable.

### 3.5 Settlement — reuse the contract, not a parallel path

Ops do NOT settle individually. The app accumulates them per
attestation in sidecar state (`_endorse/<aid>` = list of
{verifier, sig_hex, output} + abstentions). When a block's commit
brings distinct-verifier count ≥ `transcript_quorum` (read from
court state), the app issues ONE internal
`resolve_with_transcript` contract execute with the full set —
identical validation path to today's manual flow (contract.rs:1123-
1161: sig verify vs on-chain MAYO keys, dedupe, quorum, verdict,
`machine_resolve` → bond return or slash). The verdict lands in the
same commit. Nothing about the contract changes.

Why sidecar, not a tx: endorsements as normal txs re-enter the
mempool/proposal path — including the re-inclusion bug we're fixing
in the same release. A dedicated lane keeps adjudication traffic
out of the user-tx mempool entirely.

## 4. Threat model

| Attack | Defense |
|---|---|
| Fake/malicious bundle URI | Digest check before anything: merkle_root must equal the on-chain attestation_id. A lying index yields abstention, never a signature. |
| Seat signs what it didn't recompute | Same invariant as today: the op's sig covers the canonical transcript digest; the seat's own tooling refuses on mismatch. Social + slashing deterrence remains. |
| Proposer censors a seat's op | Each seat's op rides its OWN proposals (byzantine-seat share bounds worst-case delay); memo fallback stays as escape hatch. |
| Sybil endorsers | Bonded registered verifier set only — contract-side check unchanged. |
| Non-deterministic grader sneaks in | Registry is governance-curated; only pure-fn specs admissible. Two seats disagreeing on output = the program is broken, evidence for removal, not seat fault. |
| Replay of an old endorsement | Op keyed (attestation_id, verifier); sig binds attestation+digest — cannot be redirected to another dispute. |

## 5. Honest limits

- **Env-dependent checks** (FHIR post-state without disclosure,
  external services) stay non-adjudicable until env pinning lands
  (container digest + fixture hash in claims). PhysicianBench's
  answer is witness post-state disclosure — same registry, richer
  witness format.
- **LLM-judged checkpoints** are never consensus-adjudicable —
  non-deterministic by nature. Pinned-judge approximations are an
  app-layer option with the caveat printed.
- **Witness availability** is the only real off-chain dependency.
  The digest binds content, not availability — a fully private
  dispute can't settle. Acceptable: adjudication is for public
  claims.
- **Latency**: verdict lands in ~(quorum × proposal-interval)
  blocks after the anchor — minutes, not the current hours of
  ceremony.

## 6. Milestones (rc21 track)

1. rc21 (this window): `_txres` keep-first + anti-reinclusion fix
   (independent — see memory #119/#121); `bundle_uri` claim field.
2. rc21+r1: payload v2 tag + `EndorsementOp` lane decode/encode +
   app-side `_endorse` accumulator + internal resolve execute.
3. rc21+r2: node endorser executor (finalize hook, witness fetch,
   builtin program eval, MAYO sign, op gossip).
4. Then: program registry governance flow; witness post-state
   disclosure format for env-dependent families; memo+resolver
   path kept as fallback until the lane is proven in production.

## 7. Why this is the product

Every other settlement system treats adjudication as a service that
*uses* the chain. This makes adjudication a duty *of* the chain:
validators don't get messaged — the state machine itself notices a
claim, checks the evidence, and writes the verdict into the next
blocks it produces. For agent benchmarks specifically, that's the
missing primitive: a leaderboard claim stops being marketing and
becomes a bonded, re-executable, self-settling assertion.

First demonstrated with humans doing each step by hand
(2026-11-28, attestation `1b226878…` → fraudulent). This doc is
the removal of the humans.
