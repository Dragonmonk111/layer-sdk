# UPGRADE-CONTINUITY.md — zero-interruption upgrades before mainnet

Status: design v1 (2026-12-28). Trigger: user directive after the automated
ceremony crossover cost a ~day-long halt plus hours of degraded cadence on
recovery. Framing, verbatim: "the automation chain crossover and the upgrade
should be instantaneous — real-world work minimally intervened, or a
continuous chain and then a changeover." Tracked as a first-class
pre-mainnet blocker alongside the RC23 key-protection/ceremony gates.

## 1. Why this is a product requirement, not an ops nicety

The clinical verification tenant is being sold to hospitals as
infrastructure. A hospital's verification layer cannot tell a clinical
governance committee "the chain was upgrading" as the reason a Tuesday's
evidence has no timely anchors. More importantly, the trust model inverts:
we ask institutions to verify rather than trust — and then we present them
a network that disappears for a day when its operators rehearse a ceremony.
Web2-integrated services grade us on continuity, not on cryptographic
pedigree. This document is the engineering answer.

## 2. The honest anatomy of why halts exist today

The halt is not one decision — it is four independent constraints stacked:

1. **Static validator set at epoch 0.** There is no in-protocol rotation
   (R9 runbook). A set change is a fresh threshold polynomial dealt
   offline, new keys.json per seat, and a coordinated restart. The
   consensus itself has no concept of "the next committee."
2. **Consensus journals are indexed by signer position.** Reshares
   re-index the sorted Ed25519 order, so old journals replay as
   wrong-signer traffic — which both panics replay AND poisons peers
   (consensus-invalid traffic earns 4h peer blocks). Archival/wipe at
   reshare is mandatory, and CONSENSUS_EPOCH is hardcoded `Epoch::new(0)`
   — every reshare restarts with empty journals under the same
   identity+epoch, the exact configuration upstream warns against
   (RC17 P1).
3. **Non-atomic halts diverge.** Seats land at different executed heights;
   restart_anchor exists to give them a shared parent. Computing,
   distributing and later stripping the anchor is manual ceremony work.
4. **Recovery cadence is a separate failure from the halt itself.** The
   measured anatomy of slow recovery: dead leader slots cost ~4.5s per
   nullified view (2/12 dead => 613–732ms mean cadence; 1/12 =>
   260–500ms; 0/12 => 120–160ms — R5/Dec-17 measurements); 4h peer
   blocks isolate seats that emitted stale-index votes; behind seats
   catch up only as fast as donor state-sync allows; and config defects
   (missing [state_sync], stale restart_anchor) convert minutes into
   days. The day-long R-ceremony cost was mostly items in THIS bucket —
   the halt mechanics themselves passed in minutes.

## 3. Not all upgrades are the same upgrade

The continuity answer differs by class. Conflating them is how "the
upgrade took a day" becomes accepted wisdom when only one class genuinely
requires a halt at all.

| Class | Examples | Halt required today? |
|---|---|---|
| A — binary-only, wire-compatible | performance fixes, observability, state-root incrementalization, exec-path fixes | NO — yet we treat them as halting events because there is no rolling procedure |
| B — validator set change | reshares, seat adds/retires | YES, architecturally (epoch-0 static set) |
| C — consensus-incompatible protocol change | epoch introduction, certified-parent fix (M1/M2), the junoclaw-g1 -> junoclaw-c1 chain-ID step | YES — genuinely unavoidable, must be compressed |

The immediate insight: **most of what we ship is class A.** RC17's P0
items (incremental state root, instrumentation) are all class A. We have
been paying class-C prices for class-A work.

## 4. The four-layer continuity design

### Layer 1 — eliminate unnecessary halts: rolling upgrades for class A

With quorum-sized margin in the validator set, seats can upgrade one at a
time while finality continues, IF the wire format and consensus semantics
are unchanged. Requirements:

- **Wire-compatibility discipline, stated as policy.** Every release is
  explicitly classed A/B/C in its release notes. Class A means: identical
  vote/certificate formats, identical consensus logic, identical state
  semantics. A release that cannot honestly be classed A is not rolled —
  it goes through the ceremony path.
- **Leader-aware ordering.** A seat mid-upgrade is a dead leader for its
  slots (~4.5s nullify penalty each). Upgrade sequence minimizes
  consecutive affected leader slots; each seat returns to tip before the
  next begins. Expected cost: brief cadence elevation toward the
  260–500ms band per seat swap — visible, not fatal, and measured.
- **Canary-first, always.** The home-vb canary already exists for exactly
  this. Rule: no fleet seat takes a binary the canary has not run at tip
  for a defined soak window.
- **Rollback artifact pinned.** The previous binary + sha256 is staged on
  every seat before the rollout starts. Rollback is a binary swap, not a
  rebuild — the no-builds-on-live-validators rule already enforces the
  artifact supply chain.
- **Verification before claims.** Whether two specific versions are
  ACTUALLY wire-compatible is a rehearsal fact, not a hope: the r9-class
  devnet runs the mixed-version fleet before any production rolling
  upgrade. Divergent-anything = the release is reclassed.

### Layer 2 — compress the necessary halts: sub-hour ceremony engineering

Classes B and C still halt. The day-long cost is not inherent — it was
the sum of manual steps, config defects, and unplanned recovery. The
compression levers, each grounded in a documented incident:

- **Epoch-partitioned journals** (already in RC17 P1 scope): bump
  CONSENSUS_EPOCH at every reshare. Journals become per-epoch by
  construction — no manual archival step, no stale-index replay traffic,
  and the 4h peer-block cascade mostly evaporates because old-epoch
  votes are trivially distinguishable from current ones.
- **Automated anchor computation.** The census preflight already
  classifies seats by executed tip + digest; the anchor is the max.
  Script it end to end: collect, verify agreement, inject into configs,
  and — critically — strip it post-ceremony (the R5 vestigial-anchor
  footgun) as an automated step, not a checklist hope.
- **Quorum-first restart ordering.** Bring up the anchor-holding seats
  and the fastest seats first: leader slots come alive immediately and
  cadence recovers in minutes rather than drifting for hours. Behind
  seats join through state-sync in parallel — they are redundancy, not
  the critical path.
- **Pre-staged donor paths.** state_sync donor reachability verified in
  both directions BEFORE the window opens (already checklist law; make
  the automation enforce it, not check it).
- **Measured time budgets as gates.** Each rehearsal records wall-clock
  per phase. Target for class B: halt-to-finality under 15 minutes,
  cadence recovery to sub-200ms within 30. A ceremony that misses budget
  in rehearsal does not get a production window.

### Layer 3 — make residual halts irrelevant: the edge continuity contract

Even a perfect execution of layers 1–2 leaves nonzero chain downtime
across a year. The layer that actually protects hospitals is this one,
because it removes the chain from the clinical critical path entirely —
and it is already the architectural posture, but today it is an
aspiration rather than a tested guarantee:

- **The clinical path never blocks on the chain.** Verification is local;
  anchoring is asynchronous. Commitments queue at the edge and drain when
  the chain returns. This is written into the hospital-facing documents
  (RAJEEV-TECHNICAL-REQUIREMENTS: "Nothing in the clinical path blocks
  on us") — mainnet readiness requires it to be PROVEN, not written.
- **Define the anchor-lag SLO.** Honest shape: anchors may lag up to X
  hours during network degradation without any clinical impact; beyond
  that the degradation is visible-but-not-clinical (evidence is still
  locally signed and hash-chained — the chain adds public timing proof,
  not integrity).
- **Queue-drain as a tested drill.** The N100 measurement matrix already
  includes network-outage queue drain. Extend: a 24h-chain-outage drill
  where the edge continues full clinical verification and drains cleanly
  on restoration. Pass/fail, measured, repeated before mainnet.
- **Anchor lag as a first-class metric.** jc-status already watches
  finality; the edge should report anchor lag the same way, so a
  degraded chain is an ops event with a number, not a surprise.

### Layer 4 — the end state: in-protocol reconfiguration

The correct final answer is that class-B halts stop existing: the
validator set becomes chain state, and set changes finalize as ordinary
transactions at epoch boundaries with no halt at all. Notes:

- Upstream is moving toward epoch-aware APIs (RC17 P1 tracks this); the
  epoch-bump work in RC17 is the first step on the same path.
- This is heavy consensus engineering and must NOT be rushed ahead of
  the certified-parent fix (RC18) — reconfiguration built on a wedging
  consensus is a faster way to wedge. Sequence: RC17/RC18 correctness
  first, reconfiguration design after.
- The junoclaw-g1 -> junoclaw-c1 chain-ID step at the mainnet
  declaration is the LAST class-C event that should ever need a
  coordinated halt. Everything after it should be class A or in-protocol.

## 5. What this means for the mainnet gates

Proposed acceptance gates, all measurable, added to the RC23 track:

1. **Rolling-upgrade drill (class A):** a wire-compatible binary rolls
   across the fleet with zero finality interruption; cadence and cert
   bitmaps logged as evidence.
2. **Reshare drill (class B):** halt-to-finality <= 15 minutes;
   sub-200ms cadence within 30 minutes of restart; zero config-defect
   findings in the 24h post-ceremony census.
3. **Edge-continuity drill:** 24h complete chain outage simulated; the
   clinical verification loop continues without degradation; queue
   drains fully on restoration; anchor-lag metrics captured.
4. **Chain-ID migration rehearsal (the g1 -> c1 step):** full dress
   rehearsal on copied validator state — this is the one class-C event
   mainnet actually schedules.

## 6. Explicit non-goals and honest caveats

- This does not promise zero downtime. It promises: no downtime for the
  common case (class A), minutes not days for the rare case (class B),
  clinical indifference to all of it (layer 3), and a protocol end-state
  where the rare case disappears (layer 4).
- Rolling upgrades multiply the mixed-version surface. The discipline
  that makes them safe (honest release classing + devnet mixed-version
  rehearsal) is process, and process fails exactly when people are
  hurried. The canary-first rule is the enforcement mechanism — treat
  skipping it as a ceremony-grade violation.
- The 4h peer-block cascade is mitigated, not eliminated, until
  epoch-partitioned journals land. Until then the restart-ordering and
  archival automation carry the weight.

## 7. Open questions

1. Upstream epoch-aware API status — what exactly lands and when? The
   reconfiguration design cannot be written against a moving target.
2. Is there a wire-compatibility test harness shape we should standardize
   (two-version devnet matrix as CI)? Cheap version: the r9 rehearsal
   harness with mixed binary versions per seat.
3. Leader-aware upgrade ordering needs the leader-schedule math — is the
   leader rotation deterministic enough to plan slot-optimal ordering,
   or is empirically-timed sequencing (upgrade when the seat just passed
   its slot) the honest answer?
4. Should anchor lag surface in the light-client observer path too, so
   external observers (Sashi-class) can independently attest "the chain
   was degraded but continuous" vs "the chain halted"? The observer
   journal already records what the machine accepted — the degradation
   evidence may already be free.
