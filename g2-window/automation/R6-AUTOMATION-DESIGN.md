# R6 full-automation design — bounded-by-completion ceremony machinery

Status: design + first implementation scaffold, 2026-12-17. Offline only; **no live-chain or live-relay testing has been performed**.

This document is a copy-and-extend design for round 6. It does not modify the R5 scripts. The implementation files beside it use the `r6-` prefix.

---

## 1. Design target

The operator experience should be:

```bash
python3 r6-agent.py --config r6-seat.json
```

That one command must:

1. check local prerequisites and fail closed with actionable errors;
2. open the sealed relay credential without printing it or writing it to argv, environment, terminal, scrollback, or a plaintext token file;
3. pin the exact ceremony spec before signing anything;
4. perform the seat's DKG role idempotently and resumably;
5. finalize only against a coordinator-frozen canonical dealer-log set;
6. verify the result locally and publish a non-secret success marker;
7. remain alive as a heartbeat/reporting service until explicit completion or abort;
8. survive process/host restarts without re-dealing or corrupting state.

The coordinator experience should be one long-lived command plus explicit hard gates:

```bash
python3 r6-orchestrate.py --config r6-coordinator.json run
```

The coordinator may use policy deadlines to decide when a phase closes, but the agents themselves must not die merely because wall-clock time passed. Completion, abort, or a checkpoint-safe supervisor restart are the normal exits.

R6 is explicitly a **reshare** automation path. Both orchestrator and agents reject a round spec without a valid `previous_output_hex`; this scaffold must never silently become a fresh-deal/key-rotation path for a live chain.

---

## 2. Evidence summary — what R1–R5 actually taught

### 2.1 R1/R2 artifact and distribution failures

From `global_rules.md` lines 463–552 and the root g2-window scripts:

- Serve directories only after auditing them. A near-miss exposed private dealing material because a broad directory was served before inspection.
- Never use broad remote globs. `dealer.seed` lives beside public artifacts; copy named files only.
- Version-stamp regenerated artifacts. Same-name stale files are operationally indistinguishable from current files.
- The ack cutoff is the real attendance deadline, not the cutover window. A silent player who fails to ack before `dkg-log` has their private dealing revealed in dealer logs.
- Build per-operator packages with operator names; do not rely on chat ordering or attachments.
- `dkg-observe` is keys-free and must assert continuity of the threshold public key. `observe.sh` already does this; `dkg-orchestrate.py` only printed a manual reminder at lines 140–142.
- Generate node configs by editing each host's live config, preserving local paths verbatim. R2 proved `/data` defaults are wrong for real seats.
- Sweep stale `keys.json.g2` artifacts before the window; tired operators will otherwise pick the wrong one.
- Coordinator-controlled seats need the same artifacts and checklist as external seats.

### 2.2 R2/R3 cutover failures

From `global_rules.md` lines 553–678 and 1139–1298:

- Choose a deliberate halted apply over an elegant live migration for a key/binary/validator-set change. A longer planned halt is cheaper than a complex live migration.
- Every seat must archive/move `{data_dir}/consensus` on a reshare. Replayed journals are cryptographically indexed by signer position. Re-indexed seats panic; unchanged-index seats can resume old views and poison the mesh.
- Quorum means correct signers at the executed anchor, not process liveness or open TCP ports. A behind seat cannot vote; an ahead seat is on a dead-end fork.
- A notarized-but-never-finalized parent is a permanent wedge class unless all seats stop/purge/start together; partial cleanup is re-infected by gossip.
- Do not add not-yet-bootable joiner peers too early; peer admission is roster-key based and changes are restart-sensitive.
- Config instructions must specify exact table placement. Appending TOML keys at EOF can silently nest them under `[[peers]]`.
- Recovery paths must be rehearsed against the target configuration before the ceremony.

### 2.3 R3 artifact propagation failure

`history_fb2ac1b298f04b26.md` is the deep certified-dead-variant investigation; `global_rules.md` lines 1147–1162 captures the operational lesson: Telegram does not propagate ceremony artifacts reliably. At the end of each collection phase the coordinator must publish one canonical sha256-manifested archive/set, and agents must require it before the next step.

### 2.4 R5 ceremony timeline and failures

Sources: `history_fb0e5c1cd3a54291.md`, `history_e70e241f709a4c75.md`, and memory entries 119–146.

Approximate UTC timeline:

| time | event |
|---|---|
| Dec 12 morning | v2 kit distributed; agents begin dealing. v1 kit had CRLF corruption caused by mixed Windows/Git-Bash packaging paths. |
| Dec 13 ~15:31 | first generation of agents hit the six-hour `wait_for_files` timeout. Restart was safe but human-dependent. |
| Dec 13 ~15:50 | blockpro's dealing completed 11/11; ack phase began. |
| Dec 14 10:35 | `signal-log` published after POSTHUMAN's valid acks completed the ack matrix. |
| Dec 14 10:47 | first `signal-finalize` was published with only 7 logs. R4 threshold was 8/11, so 7 logs could never reconstruct the reshare. `dkg-finalize` and `dkg-observe` both failed with generic errors. |
| Dec 14 10:52 | LuckyStar's 8th log landed; reshare quorum became mathematically possible. |
| Dec 14 ~11:03 onward | operators finalized whenever their agents happened to collect logs. Early finalizers derived 8-log shares; later finalizers derived 10-log shares. Same group key, different share polynomials. |
| Dec 14 12:05 | nominal halt minute; chain did not actually stop then. |
| Dec 14 12:12:58 | final cryptographically certain R4 block: height `14607928`, digest `38ebbe1decd673cfb8187581ed61f1e9d3d42ffc2f9a6a01e5c3507dacb69faf`, certified 8/11. |
| Dec 14 12:33–12:40 | OVH booted with old journal and panicked `replaying notarize from another signer`; wipe procedure confirmed from the R9 runbook and applied. |
| Dec 14 ~13:15–13:32 | Fernn's fingerprint comparison exposed the mixed-polynomial fleet. Canonical set became the frozen complete 10-log set, sharing fingerprint `009257a9968cf686`. |
| Dec 14 ~14:34–15:00 | restart wave healed consensus-layer peer blocks, but only six correct bootstrap incumbents were up; arithmetic prevented 9/12. |
| Dec 14 ~19:25 | post-anchor finality resumed only after out-of-band copy of OVH's quiescent `/data/app` anchor state. Behind seats could not catch up from donor config alone. |

Important R5 conclusions:

1. **`dkg-finalize` is input-set dependent.** The group key check cannot detect different share polynomials. `signal-finalize` must pin exact log names and sha256 hashes. This is memory entries 129 and 145.
2. **The correct cross-seat fingerprint is `sha256(sharing_hex)`, not the whole `bls-share.json` and never `share_hex`.** Individual shares differ by design. Memory entry 130.
3. **Reshare quorum is `max(new quorum, old threshold)`, not an intuitive `2f+1`.** R4 was 8/11; seven logs were mathematically insufficient. Memory entry 120.
4. **All seat configs need state-sync donors, including incumbents.** R5 only shipped donors for home-vb/fernn. Memory entry 141.
5. **Certain catch-up fix is an out-of-band anchor-state tarball**, sha256-pinned and served from a dedicated clean directory. Memory entry 142.
6. **Census must distinguish AT / BEHIND / AHEAD of anchor.** Ahead seats are not healthy bootstrap signers; they are on a dead-end fork. Memory entry 143.
7. **Restart waves clear in-memory consensus-layer peer blocks**, but only if boot logs prove `consensus initialized current_view=1`; operator claims are insufficient. Memory entries 59–63 and 144.

### 2.5 POSTHUMAN / CryptoQ hardening requirements

From `C:\tmp\hardened-r5\README.txt`, `dkg-seal-openssl.py`, `selftest-dummy-token.sh`, and memory entries 95–101/105:

- tokens must never appear in argv, environment, terminal output, scrollback, or plaintext disk files;
- token flow should be opener memory → kernel pipe/file descriptor → agent memory;
- ML-KEM private keys must remain in their native PEM; no key-format conversion/export demand;
- the ML-KEM shared secret should be memory-only (`memfd` on Linux) when OpenSSL is used;
- the agent must use a locally pinned spec file verbatim if present, so the operator verifies what the agent signs; because the relay artifact is the common round namespace, the agent also waits for that artifact and hard-fails if the local pinned bytes differ from what other seats can fetch;
- artifacts ship as pinned, version-stamped archives with `SHA256SUMS`, never as chat paste and never overwritten under the same name;
- handed-out scripts must not contain recursive deletion;
- cross-implementation interop tests are mandatory (kit seal → OpenSSL open, disposable keys);
- unknown key-file schemas must hard-fail; no heuristic seed guessing;
- adversarial operator review is part of the design process, not friction.

Do not misattribute unrelated catches: TLS pin-before-token was blockpro's review catch; share-request dedupe was FFERN's catch.

Implementation note: the scaffold still accepts `token_file`/argv-token escape hatches so the offline rehearsal and incident-recovery paths can run, but those do **not** satisfy the production POSTHUMAN/CryptoQ requirement above. Production intake is opener memory → `token_fd` or sealed blob + ML-KEM PEM.

---

## 3. The six-hour limit — exact location and replacement

### Where it lives

The limit is in `automation/dkg-agent.py` lines 147–168:

```python
def wait_for_files(relay: Relay, needed, what: str, deadline_mins: int = 360):
    ...
    if time.time() - start > deadline_mins * 60:
        raise TimeoutError(f"timed out waiting for {what}")
```

Every DKG phase passes through this helper, so a waiting agent exits after six hours even though its artifacts are resumable. It is not a systemd or external rollout limit. The process is usually launched with `nohup ... &`; there is no automatic restart wrapper in the R5 kit.

### Why it hurt

- Operators launched agents many hours before the window.
- The ceremony itself crossed days because attendance was asynchronous.
- Agents exited silently after six hours; some operators did not notice.
- Restarting was safe but manual, turning human response time into a critical-path dependency.

### Replacement policy

R6 uses **bounded-by-completion**, not a six-hour death clock:

- no per-phase wall-clock timeout in the validator agent by default;
- explicit terminal states: `COMPLETE`, `ABORTED`, or local fatal prerequisite error;
- mutable heartbeat/status artifacts (`heartbeat-<seat>.json`, `agent-state-<seat>.json`) on the R6 relay;
- checkpoint file `r6-state.json` in the workdir, atomically updated, no secrets;
- agents are intended to run under systemd/docker restart supervision; a crash or host reboot resumes from artifacts;
- coordinator policy deadlines may close a phase, but when they do the coordinator publishes an explicit immutable phase signal or abort artifact. Time never silently changes cryptographic inputs;
- optional `--safety-timeout-hours` may be set as a local watchdog, but default is disabled and any timeout exit is checkpoint-safe.

---

## 4. R6 protocol controls

### 4.1 Canonical finalize set

`signal-finalize` becomes a JSON document rather than a presence-only marker:

```json
{
  "signal": "finalize",
  "version": 1,
  "round": 6,
  "published_at": "…",
  "canonical_logs": [
    {"name": "log-<dealer>.json", "sha256": "<64 hex>"}
  ],
  "canonical_set_sha256": "<64 hex>",
  "expected_group_public_key_hex": "<even-length hex>",
  "previous_output_sha256_16": "<16 hex>",
  "policy": "frozen; late logs excluded"
}
```

`canonical_set_sha256` is sha256 over sorted canonical lines:

```text
<filename>:<lowercase sha256 bytes>\n
```

Agent hard gates:

1. no finalize before a valid `signal-finalize` document;
2. download exactly the listed logs into a canonical-set-suffixed `logs-canonical-<hash12>/` input directory;
3. hash-verify every byte;
4. reject extras, missing files, malformed JSON, wrong round, or legacy empty signal files;
5. never finalize from `logs/`, the relay manifest order, or "whatever exists now";
6. if a prior private `bls-share.json` or staged `keys.json.g2` exists, compare its sharing fingerprint and canonical-set checkpoint; wrong/unparseable input is deleted rather than kept as secret-bearing quarantine clutter, because the share is reconstructible only from the pinned canonical inputs;
7. after a verified merge, delete private `bls-share.json` as real GTK instructs. A restart after that point resumes from the already verified staged keys plus checkpointed canonical-set hash rather than requiring the deleted private package;
8. publish `finalized-<seat>.json` containing only non-secret metadata: round, full player key, key prefix, sharing fingerprint, canonical set hash, local verification status. The orchestrator counts completion evidence only from roster-owned markers whose seat/player/round/ok/fingerprint/canonical-set fields parse and match the frozen spec, whose canonical-set hash exactly matches the hash recomputed from `signal-finalize`, and whose sharing fingerprints are mutually consistent; malformed, off-roster, stale-round, failed, or wrong-canonical-set markers remain visible in status but are not quorum evidence.

Coordinator hard gates before publishing `signal-finalize` (the previous-output artifact is mandatory; optional expected-group/required-count operator pins are second factors and may not override it):

0. before any mutating coordinator action, the local spec bytes must byte-match the immutable relay spec artifact that agents pinned (apart from the initial intentional publication path); a local edit after publication is a hard error, not a new input;
1. candidate log count must satisfy `max(previous_output.threshold_required, quorum(current dealer count))`, where `quorum(n)=n-floor((n-1)/3)`;
2. all candidate files are downloaded and byte-hashed;
3. `dkg-observe` must succeed locally against exactly that candidate set;
4. generated group public key must byte-match the prior group key. Because some GTK builds put `threshold_public_key_hex` only in `dkg-output-N.json` rather than copying it into `shared.json`, the orchestrator accepts either public observe artifact but fails closed if neither exposes the key;
5. the actual observe result must not classify any player in commonware's `Output.revealed` set. GTK currently prints that fact only as a stdout note, so the orchestrator parses it as a temporary hard gate; machine-readable reveal metadata is an upstream GTK requirement;
6. the supplied previous-output artifact must bind back to the spec exactly: valid nonnegative lower round, nonempty matching chain id, and `output_hex` equal to the spec's `previous_output_hex`. This prevents an accidental fresh-deal spec or wrong-chain/ambiguous previous artifact from consuming operator time before the continuity failure;
7. the local `--requests` input for observe must be exactly the frozen player roster, and the coordinator must have republished those exact non-secret share-request artifacts for offline players;
8. only after those pass may the immutable signal be written. There is no correction by overwrite; a wrong signal is an abort condition, not a mutable edit.

### 4.2 Phase closing and reveal safety

- `signal-ack` may close the dealer-dealing phase only after the coordinator's explicit cutoff or complete roster-dealer coverage. Complete coverage means every recipient ciphertext as well as the public commitment, so a healthy dealer cannot be frozen out mid-upload merely because the public commitment appears first. A dealer is qualified only when its public commitment **and every exact `dealing-priv-<dealer8>-for-<player8>.json` artifact for the frozen player roster** exists and their non-secret metadata is consistent: exact dealer/player full keys plus identical `pub_msg_hex` across the public and per-player artifacts. A bare commitment or malformed/inconsistent public material is not enough to freeze the phase.
- After `signal-ack`, agents collect exactly the complete frozen qualified-dealer cohort. Late or excluded dealer ciphertexts are not added to the GTK input directory, and partial whichever-came-first subsets are not enough.
- `signal-log` must not be automatic on missing acks. Missing acks cause permanent reveals. In the implemented unattended policy the coordinator aborts at the log close rather than silently accepting reveals; `allow_reveals=true` is an explicit exceptional override, not a default.
- The implemented per-player missing-ack safety bound is `(len(players)-1)//3`, the N3f1 `max_faults(n)` for the player set. Exact commonware `2026.3.0` observe/finalize logic counts how many selected dealer logs reveal the same player and marks that player in `Output.revealed` once the count reaches `max_faults+1`. The coordinator therefore refuses a canonical set that would cross the public-reveal classification boundary. This matches the exact implemented commonware rule, but it is not by itself a complete collusion/compromise proof and still deserves cryptographic review before production reliance.
- `signal-log` freezes exact canonical ack artifact names and sha256 hashes per qualified dealer in `canonical_acks`, restricted to roster player prefixes. Before freezing, the coordinator parses each candidate's non-secret schema metadata and requires exact full-key player/dealer roster matches plus valid even-length `ack_hex`; malformed or roster-inconsistent candidates are recorded as invalid and treated as missing acks/reveal inputs rather than being fed to GTK. Dealers download those exact frozen bytes; late acks are never incorporated. This schema gate does not prove the embedded signature valid, so cryptographically invalid-but-well-formed acks remain a GTK panic/availability hazard until upstream ack isolation lands.
- A seat that is silent before spec freeze must be omitted from both dealers and players. A seat that goes silent after dealing cannot be removed from that round's player set by scripting alone: the safe automated choices are complete the ack matrix, explicitly accept the permanent reveal risk, or abort and reissue a corrected spec. "Who makes it, makes it" therefore has to be enforced primarily at spec freeze/attendance commitment time, not by pretending a player can be deleted mid-round.
- Agents regenerate partial ack output from a clean local directory keyed by a hash of exact private-dealing inputs. Because real GTK currently panics on an undecryptable/malformed private dealing instead of isolating that complaint, the agent invokes `dkg-ack` once per exact ciphertext in a temporary single-file input directory; a decode/parse failure becomes a missing ack/reveal case for that dealer only, while tool/system failures still abort. The checkpointed invalid-input list is also excluded from the canonical `dkg-finalize` private-dealing directory, because replaying the same malformed file would panic before `Player.finalize` could use the dealer-log public reveal. Zero valid acks before close are fatal locally, while zero valid acks after authoritative close are meaningful input to the reveal process.
- Once `signal-ack` or `signal-log` exists, its qualified/excluded dealer list is authoritative. Orchestrator code must not recompute eligibility from late artifacts and thereby recreate the partial-set race.

### 4.3 Dealing restart determinism reality

Real GTK dealer plaintexts are deterministic under `dealer.seed`, but the default recipient-sealed ciphertexts also contain random ephemeral X25519/nonce material. Consequently a restarted `dkg-deal` can reproduce the same public commitment while producing different ciphertext bytes. That is incompatible with naive immutable-relay resume if a process dies between GTK file generation and upload.

The implemented agent therefore:

1. pre-creates absent `dealer.seed` itself as exactly 32 random bytes in a restrictive atomic file, rather than letting GTK create a secret file under a loose umask;
2. reconciles exact local artifact bytes with relay bytes before regenerating anything;
3. treats conflicting local/relay bytes as input-drift evidence and fails closed;
4. downloads already-published ciphertexts back into the local dealing directory when local copies are missing;
5. regenerates into a temporary sibling with the same `dealer.seed`, verifies that the public commitment is unchanged, and adopts only missing ciphertext files;
6. uploads only exact expected artifact names, never arbitrary extra `dealing-*` files;
7. refuses to reuse a checkpoint/workdir across different rounds;
8. deletes `dealer.seed` after successful log publication, after authoritative dealer exclusion, or on abort.

This is still a workaround around GTK's non-atomic direct JSON writes and randomized envelope bytes. The cleaner upstream fix is atomic artifact writes plus deterministic encryption randomness derived from `dealer.seed`/recipient/input transcript.

Restart survival here means process restart or host reboot with the workdir intact. `dealer.seed` must never be uploaded or broadly backed up; therefore total disk/host loss before `dkg-log` is loss of that dealer for the round. The cryptographic dealer floor and redundant dealer count are the mitigation, not secret replication.

### 4.4 Relay trust and write roles

R5's relay correctly treats artifacts as public/sealed and uses write-once immutability (`relay-server.py` lines 80–98). But every bearer token had the same write power. R6 adds role scoping:

- coordinator token(s): may write only scoped control artifacts (`dkg-info-rN.json`, `signal-*`, `round-control-*`, `node-toml-*`, `anchor*`, `window-*`, `ceremony-*` and related prefixes) plus the exact self-attested share-request inputs consumed to build the spec; arbitrary unscoped coordinator writes are rejected;
- seat tokens: may write only exact owned participant artifact shapes (`share-request-*`, `dealing-*`, `ack-*`, `log-*`, `finalized-*`, `heartbeat-*`, `agent-state-*`, `census-*`, `apply-report-*`); unscoped arbitrary names are rejected rather than silently admitted;
- seat labels are mandatory ed25519 prefixes/full keys. The relay enforces artifact ownership encoded in participant filenames (for example seat A cannot write seat B's ack/log/finalized/census artifact), including against coordinator tokens. The single deliberate exception is coordinator republication of self-attested public `share-request-*` inputs already consumed to build the spec;
- immutable artifacts remain write-once. Identical re-PUT succeeds; conflicting bytes return 409;
- mutable status artifacts may overwrite only with a monotonically increasing `seq` or `ts`;
- write decisions and atomic rename are serialized under a lock so concurrent first-writers cannot last-replace-wins around the write-once check;
- startup fails closed if the served directory already contains likely key material (`keys.json*`, `dealer.seed`, `bls-share.json`, PEM/key files), reducing the chance of repeating the dangerous “serve a working directory” operational mistake;
- write attribution continues to use token hash prefixes only, never token values;
- TLS pinning remains mandatory before any bearer token is sent;
- each round requires a fresh relay room/store. Generic public names such as `shared.json` and `dkg-output-N.json` are write-once and are not safely distinguishable across independent rounds in one long-lived room;
- artifact namespaces fail closed on ambiguity: round specs reject 8-hex prefix collisions across the union of dealer/player keys, coordinator publication requires `dkg-info.json`/`dkg-info-r*.json` spec names, and window plans must use the `window-plan-*.json` shape that both the relay ACL and cutover resolver understand.

This is not a secrecy boundary. It is a blast-radius reduction for lost/misused seat tokens and prevents a non-coordinator token from releasing phases.

### 4.5 Service lifecycle and checkpointing

Validator agent states:

```text
PRECHECK → REGISTER → DEAL → COLLECT_DEALINGS → ACK →
WAIT_SIGNAL_LOG → PUBLISH_LOG (dealers) → WAIT_FINALIZE_SIGNAL →
FETCH_CANONICAL_LOGS → FINALIZE → VERIFY → REPORT → IDLE_WINDOW →
COMPLETE | ABORTED
```

Checkpoint contents are non-secret: state name, artifact hashes, canonical set hash, sharing fingerprint prefix, heartbeat sequence, last error class. It never contains token, seeds, private dealings, `dealer.seed`, `share_hex`, or key material. On POSIX the agent hard-fails if the input `keys.json` is group/other-readable, creates staged keys/`dealer.seed`/the pre-finalize `bls-share.json` output path with restrictive mode `0600`, and refuses checkpoint keys with secret-like names.

Heartbeat contents are non-secret: seat key prefix, state, seq, timestamp, agent version, and canonical/sharing fingerprint prefixes once known. They carry no private paths beyond optional operator-supplied labels. Mutable heartbeat/census/apply-report artifacts are monotonic by sequence, with one relay-sequence recovery path for lost local checkpoint state.

### 4.6 Quorum and late-join policy decision

R6 should not pretend the validator set can dynamically shrink inside a frozen round. Once `dkg-info` is published, the player roster and validator indices are cryptographic inputs. The safe policy is:

- before spec freeze: omit silent/unready seats entirely; they remain observers or join a later reshare;
- after spec freeze: the roster is fixed. A missing player can only be handled by the protocol's ack/reveal rules, explicit coordinator acceptance of that risk, or abort/reissue;
- first-block bootstrap quorum is the new roster's correct-signer quorum (`n - floor((n-1)/3)` by default), counted only among seats with executable AT-anchor state and the expected sharing fingerprint;
- there is no automated "start with fewer because only these are ready" mode. If correct signers are below quorum, the safe automated action is wait/recover or abort; changing roster membership requires a new reshare spec/round, not reuse of the same round artifacts;
- joiners included in the roster but still catching up can use state-sync donor tomls after bootstrap. Observers are a read-only operational path, not a substitute for validator membership;
- the current census planner is intentionally conservative and counts only reported executable AT-anchor seats. A brand-new stateless joiner may in fact be able to state-sync directly at the anchor even though it has no AT-anchor consensus height to report. The scaffold does not yet model that distinction; bootstrap arithmetic for expansion rosters remains an open operational-semantics review item.

### 4.7 Cutover/window direction

Implementation in this scaffold is deliberately conservative, but the design requirements are clear:

1. in-protocol halt-at-height is the correct long-term primitive; until then the coordinator must use cryptographic finality evidence rather than planned wall-clock or self-reported tips alone;
2. anchor selection must require threshold-certificate evidence: after enough seats halt, no higher block can exist; use highest certified height+digest and cross-seat digest parity;
3. pre-cutover census classifies seats AT / BEHIND / AHEAD / UNKNOWN and correct-signer-ready / not-ready. Only AT-anchor canonical incumbents count for first-block quorum;
4. every node.toml ships `[state_sync]` donors, not only joiners; for a halted-chain anchor the planner emits `halted_chain_anchor = true` by default and records that policy explicitly;
5. configs must be generated from each host's live toml or an operator-supplied path map. Refuse silent `/data` defaults in production mode;
6. journal archive is mandatory and verified by boot evidence (`consensus initialized current_view=1`), not operator assertion;
7. publish an anchor-state tarball metadata artifact from hour zero; serving directory must be dedicated and audited;
8. the restart wave is part of the planned procedure if any stale-view/poisoning traffic occurred, because peer blocks clear only on the blocking node's restart;
9. post-start success metric is correct-signer quorum and finalized post-anchor blocks, never peer count, process liveness, or bitmap presence alone. Coordinator completion counts only `apply-report-<seat>.json` artifacts whose filename seat is in the new player roster and whose report body matches that same seat, in addition to anchor digest/height and expected sharing fingerprint;
10. validator-side apply automation is split into two immutable control artifacts: `window-halt` only stops/parks the old process; `window-start` pins anchor height+digest and plan sha256 before keys/config/journal mutation and start. This avoids guessing the anchor before the halt has actually happened. The coordinator refuses `window-halt` until ceremony-complete or equivalent quorum/one-polynomial/one-canonical-set evidence exists, apart from an explicit emergency `allow_early_halt` override;
11. because the exact node.toml bytes depend on that post-halt anchor, their hash cannot be pre-pinned before the halt. The implemented trust chain is instead: `window-start` pins the window-plan sha256 → the cutover agent downloads the unique matching public `window-plan-*.json` artifact → the plan pins this seat's exact toml artifact name and sha256 → the agent downloads/verifies those bytes. The coordinator enforces that relay-safe plan artifact shape and refuses to publish `window-start` unless the exact plan bytes are retrievable on the relay (or supplied as `--plan-file` for publication) **and** every artifact entry in that plan is already present on the relay with the exact pinned hash, so neither a missing plan nor a missing node.toml can strand already-stopped validators. Local `require_plan_sha256`/toml hash pins remain optional second factors when an operator can supply them, but unattended mode currently trusts the immutable coordinator artifact as the root pin. End-to-end signed control artifacts are still required to make that root independent of relay coordinator-token possession;
12. after the observe hard gate passes, the coordinator preserves the public `shared.json` and `dkg-output-*` observe outputs on the immutable relay. The next round's `--previous` must not exist only as a coordinator-local file.

### 4.8 Real GTK schema facts verified from source

These facts were cross-checked against `tools/generate-testnet-keys/src/main.rs` rather than inferred from old artifacts:

- `dkg-info` writes exactly the round-spec fields `chain_id`, `round`, `dealers`, `players`, and optional `previous_output_hex`; it does **not** directly carry `threshold_public_key_hex` or `threshold_required` (main.rs lines 1277–1286).
- `dkg-output-N.json` carries `chain_id`, `round`, `output_hex`, `threshold_public_key_hex`, `threshold_required`, and `threshold_total`; `dkg-info --previous` consumes `output_hex` and requires the new round to be greater (lines 1014–1021 and 1269–1275).
- `dkg-observe` writes public `shared.json` and `dkg-output-N.json`; `shared.json` includes the threshold fields plus validators ordered by sorted ed25519 key (lines 1179–1225 and 1735–1765). Because validator indices are assigned after sorting the **entire** `--requests` directory, the directory must contain exactly the frozen player roster. An extra off-roster request is not harmless noise: it can shift indices in generated share packages. The coordinator republishes the exact non-secret request set used to construct the spec, and both coordinator validation and agents filter downloaded requests by full ed25519 key before invoking GTK.
- real `bls-share.json` is a `BlsSharePackage` with `validator_index`, `share_index`, `ed25519_public_hex`, `sharing_hex`, `share_hex`, `threshold_public_key_hex`, `threshold_required`, `threshold_total`, `validator_public_keys`, and optional `validator_mayo_public_keys` (lines 1667–1683). `share_hex` is the private per-validator share and is distinct from the common public polynomial `sharing_hex`.
- real `finalize` verifies the private share's public half against the sharing polynomial before merging `bls_private_hex`, `bls_public_hex`, threshold fields, `sharing_hex`, and `share_hex` into `keys.json` (lines 853–883).
- commonware ed25519 private-key encoding is exactly a 32-byte seed. `strict_ed25519_seed()` therefore rejects both heuristic truncation and expanded/concatenated key guesses.
- default `dealing-priv-*` files are recipient-sealed X25519/XChaCha20-Poly1305 envelopes with scheme `x25519-xchacha20poly1305-v1`; plaintext private dealings are legacy/interop only (lines 1037–1130 and 1375–1403).
- `dkg-ack` exits successfully even with zero acks; complaints/absence are inputs to the reveal phase, not a local CLI failure (lines 1437–1491).
- `dealer.seed` is exactly 32 raw bytes, is created if absent, makes dealer plaintext generation deterministic, must survive until `dkg-log`, and then must be deleted (lines 1343–1357, 1404–1410, and 1512–1529).
- exact `commonware-cryptography-2026.3.0` source was inspected in the local Cargo registry cache, rather than relying on newer online docs. `Info::new` rejects resharing dealers that are not previous players and rejects a dealer count below the previous output quorum (`dkg.rs` lines 619–644); `required_commitments` is exactly `max(N3f1::quorum(current_dealer_count), previous_output.quorum())` (lines 545–553); selection takes the first valid dealer logs in deterministic key order until that required count (lines 1356–1399); reshared group-key continuity is enforced during interpolation (lines 1445–1463); a player is classified revealed when the count of selected logs revealing that player reaches `max_faults(player_count)+1` (lines 1413–1435). N3f1 itself is `f=(n-1)//3`, `quorum=n-f` (`commonware-utils-2026.3.0/src/faults.rs` lines 53–95).

The fake GTK shim does **not** reproduce the cryptographic attestation/ciphertext/signature encodings or real dealer-log selection/validation. It now emits a simplified reveal-count note for control-plane hard-gate rehearsal, but its purpose remains control-plane rehearsal only.

---

## 5. Implementation map in this directory

| file | purpose | status |
|---|---|---|
| `r6-agent.py` | single-command validator DKG agent; mandatory spec pin by default; hardened secret intake/file permissions; exact-artifact dealing/ack/log resume; exact frozen request roster; canonical finalize with invalid-ciphertext reveal fallback; heartbeat/checkpoint; no six-hour death clock; optional GTK hash pin | implemented, offline/static only; not yet syntax-executed |
| `r6-orchestrate.py` | coordinator state machine; pinned TLS; exact request/schema-valid ack/log canonicalization; previous-output/spec binding; reshare-only spec validation; complete-and-consistent dealing qualification; canonical finalize publication with observe/key/reveal-classification hard gates; deterministic abort policy; quorum/round/canonical-set/polynomial-validated completion; finalization-gated window-halt; window-start exact-plan/artifact-closure preflight; status/window-control commands | implemented, offline/static only; not yet syntax-executed |
| `r6-relay-server.py` | copy-and-extend relay: role/ownership-scoped exact participant writes, scoped coordinator control writes, mutable monotonic status artifacts, immutable protocol artifacts, serialized write-once decisions, startup refusal to serve directories containing obvious key material | implemented, offline/static only; not yet syntax-executed |
| `r6-window.py` | conservative cutover planner: census schema/fetch, noninteractive mode, donor/path/halted-anchor hard gates, correct-signer quorum arithmetic, versioned artifacts | implemented as scaffold |
| `r6-census-report.py` | non-secret operator-side height/digest/fingerprint reporter; can publish monotonic `census-<seat>.json` without reading `keys.json` | implemented as scaffold |
| `r6-cutover-agent.py` | validator-side coordinated halt/apply/start scaffold: two-signal control, post-halt plan/toml resolution by hash, checkpointed pre-mutation backup hashes for crash-resume, journal move-aside, boot-evidence gate | implemented as scaffold; never rehearsed |
| `r6-fake-gtk.py` | deterministic-control-plane non-cryptographic GTK CLI shim; approximate schemas plus simplified reveal-note emulation, with explicit dummy attestation/ciphertext/signature/encoding/selection caveat | implemented, unexecuted |
| `r6-rehearse.sh` | fresh-workspace 12-seat offline rehearsal: relay ACLs, phase signals, canonical finalize, restart injection, fingerprint/key continuity, planner fixture; intended to run under both fake shim and real pinned GTK | implemented, unexecuted |
| `r6-agent.example.json` | non-secret operator config template | implemented |
| `r6-orchestrator.example.json` | non-secret coordinator config template | implemented |
| `r6-census.example.json` | non-secret census reporter template | implemented |
| `r6-cutover.example.json` | non-secret cutover agent template | implemented |
| `R6-AUTOMATION-DESIGN.md` | this document | implemented |

Intentionally not implemented yet:

- signed control artifacts. Role-scoped relay tokens reduce misuse, but signals are not yet end-to-end signed by a coordinator ed25519 key. That is the next hardening step;
- systemd unit generation/installation. The agents are service-shaped but units must be reviewed per host;
- automatic anchor-state tarball distribution beyond metadata/checklist planning;
- canonical R6 GTK binary selection/hash publication. Both agents support `require_gtk_sha256`, but no canonical R6 hash exists yet;
- a dealer-side pre-upload validity proof for the OVH/R4 dealing-generation bug. Hash pinning prevents known-bad binary drift only after a known-good hash exists; it does not root-cause or prove correctness of a new binary;
- in-protocol halt-at-height and in-protocol rotation, which are chain-binary work rather than ceremony-script work.

---

## 6. Validation requirements before any live use

Minimum offline gates:

1. `python3 -m py_compile r6-agent.py r6-orchestrate.py r6-relay-server.py r6-window.py r6-census-report.py r6-cutover-agent.py r6-fake-gtk.py` plus `bash -n r6-rehearse.sh`;
2. disposable-key seal/open roundtrip, with negative wrong-key test;
3. `bash r6-rehearse.sh` and `REHEARSE_RESTART=1 bash r6-rehearse.sh` using the 12-seat fake GTK control-plane shim, then the same driver with the real pinned GTK binary, proving:
   - no premature finalize before canonical signal;
   - legacy/empty `signal-finalize` is rejected;
   - exact canonical files are fetched and hashed;
   - late dealing/log artifacts cannot change the frozen qualified/canonical sets;
   - a coordinator-qualified dealer cannot be frozen on a public commitment while a recipient ciphertext is absent, and inconsistent `pub_msg_hex`/roster metadata excludes that dealer before close;
   - exact frozen canonical acks, not late acks, are the dealer log inputs;
   - an off-roster or missing share-request causes a hard failure before observe/finalize rather than shifted validator indices;
   - one malformed dealer ciphertext does not prevent acks to other valid dealers, and the malformed ciphertext is omitted from finalization so the public-reveal fallback can run;
   - a malformed/roster-inconsistent ack artifact is excluded before canonical freezing and counted as a missing ack rather than crashing `dkg-log`;
   - an observe output with a nonempty commonware `Output.revealed` set is rejected even when the group key is continuous (currently parsed from GTK's stdout note because GTK does not encode it in machine-readable JSON);
   - kill/restart during the window between GTK artifact generation and upload does not conflict with immutable ciphertext/log bytes or silently produce partial acks;
   - conflicting finalized fingerprints are visible in coordinator status;
   - restart/resume does not re-deal and does not conflict on finalized markers;
   - private `bls-share.json` and `dealer.seed` are absent after successful completion;
4. R6 relay ACL test: seat token cannot write `signal-finalize` or any unscoped artifact; coordinator token can write control artifacts; heartbeat/census/apply-report overwrite requires monotonic sequence; seat A cannot overwrite seat B's owned participant artifact; a coordinator cannot forge seat evidence other than republishing exact share-request inputs; concurrent conflicting first-PUTs cannot replace one another;
5. census fixtures proving AT / BEHIND / AHEAD / DIGEST-MISMATCH / UNKNOWN-INCOMPLETE-DIGEST classification;
6. cutover-agent dry run plus copied-state rehearsal proving stop verification, versioned backups, move-aside rather than deletion, hash-pinned apply, crash/resume even when interruption happens after key/toml mutation, and `current_view=1` boot evidence;
7. window-start negative tests proving the coordinator refuses a plan hash whose exact plan bytes are absent, a plan with an empty/malformed artifact closure, and a plan referencing missing/hash-mismatched node.toml artifacts;
8. package verification by extracting the exact relay-served bytes, not the staging copy.

Live rehearsal gates:

1. full devnet ceremony with the real pinned GTK binary after the fake control-plane rehearsal passes;
2. forced process kill/host reboot mid-phase;
3. late dealer log after finalize signal — must be ignored by policy;
4. stale journal negative test — boot must be rejected unless archived;
5. behind/ahead census fixtures;
6. cutover dry run against copied validator-state fixtures, never production first.

---

## 7. Explicit non-goals for this scaffold

- It does not make coordinator policy trustless. The coordinator still orchestrates the ceremony. It makes the coordinator's inputs and outputs deterministic, auditable, and hard-gated.
- It does not hide public DKG artifacts; the relay threat model remains an untrusted mailbox with signed/sealed protocol artifacts.
- It does not solve human attendance socially. It removes human response time from the agent critical path and makes late joining an explicit safe path.
- It does not modify R5 files or claim production readiness without rehearsal.

---

## 8. Open questions requiring explicit review

1. **Reveal compromise semantics.** Exact `commonware-cryptography-2026.3.0` source confirms reconstruction mechanics: every dealer log contains an ack-or-reveal result for every player, and `Player.finalize` uses the player's private dealing when present or the public reveal otherwise (`dkg.rs` lines 1290–1295, 1369–1389, and 1655–1674). Thus reconstruction sufficiency is not the remaining mystery. The implemented per-player missing-ack bound also matches the N3f1 `max_faults`/`Output.revealed` classification rule, but the broader collusion/compromise meaning of one or more public reveals — especially under asynchrony — still needs explicit cryptographic review before production reliance.
2. **Expansion bootstrap arithmetic.** A stateless new joiner can potentially state-sync at the anchor even though it has no AT-anchor height to census-report. Current planner conservatively counts only reported AT-anchor seats; decide how to represent and verify stateless-joiner readiness.
3. **Anchor evidence format.** Exact threshold-certificate evidence/bundle format and observer fallback semantics remain unresolved.
4. **Signed coordinator artifacts.** Relay role scoping is not end-to-end coordinator authentication. Signals/plans still need signatures verifiable before use.
5. **GTK upstream fixes.** Atomic JSON artifact writes, deterministic recipient-envelope randomness, machine-readable `Output.revealed` metadata in observe JSON, per-file complaint isolation in `dkg-ack`, and non-panicking invalid-ack handling in `dkg-log` would remove much of the agent's crash-resume/adversarial-input workaround complexity. The OVH/R4 invalid-dealing root cause also remains unresolved.
6. **Real log/census evidence regexes.** `r6-census-report.py`'s log-tail regex must be tested against actual slay3rd log lines; explicit operator height/digest input is the reliable fallback.
7. **Cleanup outside this scaffold.** The temporary R5 HTTP server on OVH port 8443 still requires separate operational cleanup.
