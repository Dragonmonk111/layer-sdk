# RC21 bech32 cutover runbook — `juno1…` → `jclaw1…`

*Companion to `AGENTS-DAO-PLAN.md` §3. Status: code shipped in rc21
(binary flip + dual-accept decode). **REVISED 2026-11-28** after the
deployed-contract audit: the redeploy plan is replaced by an app-level
storage-rewrite migration (see §4).*

## 1. What rc21 changes — NOW PHASE-GATED (critical)

- `packages/std/account_id.rs`: `BECH32_PREFIX = "jclaw"`,
  `LEGACY_BECH32_PREFIXES = ["juno", "junoclaw"]`, AND a runtime
  mode flag (`jclaw_mode()`, default OFF).
- **Pre-cutover (flag off): rc21 is EXECUTION-IDENTICAL to rc20** —
  encode `juno` only, decode `juno` only. A `jclaw1`-spelled tx fails
  check_tx/deliver exactly as on rc20; `env.contract.address` and
  `info.sender` render `juno1`. This is mandatory: an ungated encode
  fork app_hash on the first wasm tx in a mixed fleet, and an ungated
  decode lets a crafted `jclaw1` tx split `tx_result`. With the gate,
  seats can roll rc21 at leisure BEFORE the height — zero fork surface.
- **At `BECH32_REENCODE_HEIGHT`:** `set_jclaw_mode(true)` + the §4
  storage rewrite run inside that block's commit. From then on:
  encode `jclaw`, decode all three HRPs → same account bytes.
- Activation paths: the migration block itself; `load_from_storage`
  when the marker is committed (restarts/state-synced joiners);
  `init` for a genesis born at/after the height.
- Tools flipped: tx-sender, bls-relayer (`LAYER_BECH32` only),
  jc-faucet (input accepts all; cooldown keyed on decoded bytes).
  Tools keep their own `jclaw` consts — they may emit `jclaw1`
  senders any time; pre-height the mempool rejects them identically
  to rc20 (retry post-window).

## 2. What survives untouched

- Bank balances, sequences, account records — keyed on raw bytes.
- Consensus, DKG, certs, keys.json — no reshare.
- wasmd-level auth (`Migrate`/`UpdateAdmin`/`ClearAdmin` checks
  compare stored `AccountId` vs sender `AccountId` — byte-equality).
- Historical receipts (`_txres`) — stay `juno1` internally; display
  layer may re-encode, values need not change.

## 3. What breaks (audit-verified, the ONLY breakage class)

Contract-internal `Addr` **string comparisons**:
`info.sender == stored_addr`, `map<&Addr>` keyed on sender strings,
member lists, balance keyspaces. Stored `juno1X` ≠ runtime `jclaw1X`
though the bytes are identical. `addr_validate` preserves the input
spelling (no normalization), so it does NOT save a compare. And there
is **no caller-side workaround**: `info.sender` is derived from the
signature and re-encoded `jclaw1` unconditionally.

**Critical audit finding:** `root` (code 1, genesis) has **no migrate
export** (`.with_migrate` commented, `contracts/root/interface.rs:25`)
and **no wasmd admin** (genesis `admin: ""`). Under the old
redeploy/migrate plan, root's entire privileged surface — Mint,
SuppressClawSubmissions, SetGasParams, and all `SystemMsg` ops
(including force-migrate) — would have been **permanently dead**. This
finding is what forces the approach in §4.

Other un-redeployable-without-loss cases the audit confirmed:
cw20_base balances + cw20_stake stakes are keyed by holder **string**
(no migrate export in cw-plus) → bricked, not re-issuable in place.
moultbook_v0 entries' author compares die (`info.sender != entry.author`)
→ juno1-authored entries frozen forever. seat_attestation has no
migrate and its wasmd admin is the (dead) dao_core. merkle_verifier
no migrate. airdrop-claim merkle leaves hash the bech32 STRING →
juno1-built trees can't be claimed by jclaw1 senders at all.

## 4. The fix: app-level storage rewrite at upgrade (replaces all redeploys)

**Implemented:** `packages/app/src/wasm/bech32_migrate.rs` — hooked in
`finalize_block_impl` (packages/app/src/app.rs, after `begin_block`,
inside the block's TrackingWriter so the rewrite lands in the same
atomic commit as the block — and inside `simulate_finalize_block`
too, which is required so verifiers compute the same post-state).

Mechanics:

- At `BECH32_REENCODE_HEIGHT` (**const = 0/disabled — must be set to
  the announced window height before the rc21 binary is cut**), a
  marker-gated pass iterates the ENTIRE `wasm` namespace
  (`prefixed_read(storage, NAMESPACE_WASM).range(..)`), rewrites every
  checksum-valid `juno1…`/`junoclaw1…` substring → `jclaw1…` in keys
  AND values, writes a `bech32_reencode_v1` marker (app namespace,
  non-sidecar so it's in the state root), logs per-pass stats.
- Why inside the block, not startup: a startup rewrite would change
  app_hash on any seat that restarted early → forks a mixed fleet.
  Inside the block every seat rewrites identical state → identical
  bytes in the same commit → app_hash consistent by construction.
- Every seat running rc21 applies it at the same height regardless
  of restart order; seats still on rc20 at that height simply can't
  execute the block — same as any breaking upgrade.
- Valid length-growth: `juno1`→`jclaw1` (+2 bytes); keys are raw
  bytes, values are serde_json — no length-prefixed strings (audit:
  no bincode values in deployed contracts).
- Covers CONTRACTS table values too (admin fields stored juno1 →
  become jclaw1 — harmless, wasmd compares are byte-typed either way).
- Sidecar namespaces (`_payload`, `_txres`) deliberately excluded —
  they contain signed tx bytes/historical records whose embedded
  strings must stay byte-exact. Bank/auth namespaces are byte-keyed.
- `gov_account` needs no separate handling: it persists only inside
  root's contract config (rewritten) and wasmd admin fields (bytes).

This one pass fixes EVERY contract — root's `gov_address`, cw20
balance keys, moultbook author fields, member maps, sibling-pointer
configs — with **zero redeploys, zero state loss, zero re-seeding**.

## 5. Post-migration verification checklist (was the breakage table)

Each item was confirmed broken pre-rewrite; verify each works after:

| contract | code | what to verify post-migration |
|---|---|---|
| root | 1 | gov execute (e.g. SetGasParams dry) — `gov_address` now jclaw1 |
| hackatom | 2 | release_funds verifier compare |
| airdrop-claim | 3 | claim path — **leaf strings were hashed; entries CANNOT be un-broken by rewrite** (leaves stay juno1-spelled). Merkle tree must be rebuilt over jclaw1 spellings + new root stored — contract action, not storage. |
| light-client | 4 | nothing stored — rides through |
| cw20_base / cw20_stake | 6/7 | balance_of a known holder; staked balance |
| DAO stack (cw4/cw3/core/proposal/voting) | 5–12 | member list returns jclaw1; a vote execute |
| agent_registry / task_ledger / escrow / agent_company | 13–17 | owner↔agent lookup, gated op from member, obligation Confirm |
| moultbook_v0 ("moldbook") | 16 | author can update a juno1-era entry |
| truth_market | 18 | operator SubmitVerdict + FinalizeEpoch |
| skill_registry / marketplace | 19/20 | publisher edit, client compare |
| seat_attestation | 21 | member rotate/unbond compare + cw4 weight query |
| merkle_verifier | 22 | admin store_root |
| probe_registry | 23 | Approve/Reject |
| thought_court / v3 | 24/37 | verifier unbond, committee/votes contains(), admin |
| zk_verifier_prod_r4 | 38 | admin compare |

**Known remaining contract-side issue after the rewrite:**
airdrop-claim's merkle leaves (hashed strings) cannot be rewritten —
the tree itself commits to juno1 spellings. Action: rebuild tree over
jclaw1 + `update_root`, or accept claims keyed to legacy claim path.

## 6. Operational coordination (unchanged, plus ordering now = "at migration")

Already fixed in-tree: jc-status smart-query gate (all 3 HRPs),
jc-explorer search routing, Keplr `bech32Config`, genesis devnet guard
byte-compare, faucet cooldown on decoded bytes, bls-relayer
`--bech32-prefix` reverted (counterparty prefix — `LAYER_BECH32` is
ours), PS scrape regexes, DAO instantiate refuses legacy members,
g1-preflight denylist both spellings, 3 amino sign-doc test strings.

Ordering-sensitive:

- **claw-relay `--member-bindings`** keys must match the form cw4
  STORES — `juno1` until the rewrite lands, `jclaw1` the moment it
  does (the rewrite changes what `list_members` returns instantly).
- **ops literals** (claw-relay service flags, buzz scripts, dao-ui
  contract addrs, seat-roster.json): parse fine either way; flip to
  `jclaw1` post-migration for consistency.
- **cdc-archiver / jc-explorer derived tables**: rows split
  juno1-vs-jclaw1 across the cutover → bump `typed_schema_v` 3→4 in
  the window.
- **Genesis hygiene**: `cw20:` denoms embed contract bech32 spelling —
  regenerate genesis `jclaw1` at next regen.
- **NOT flipped**: IBC counterparty prefixes (juno/osmo/uni-7),
  nostr npub/nsec.
- **claw-checkpoint `--author`**: pass jclaw1 spelling post-migration.
- **tx-sender / ops scripts**: never hand-write `juno1` literals where
  a jclaw1-spelled arg feeds a compare — always post-migration use
  jclaw1 in init/instantiate msgs (a juno1 literal parses but stores
  the old spelling and re-creates the bug).

## 7. Window sequence

1. **Pick the height, THEN cut the binary**: set
   `BECH32_REENCODE_HEIGHT` (bech32_migrate.rs, currently 0=disabled)
   to the announced window height, rebuild, sign manifest. The binary
   is rollout-safe the moment it exists — nothing changes until H.
2. Announce + roll: seats swap to rc21 any time before H — rolling,
   quorum holds, execution is rc20-identical until H.
   **Every seat must be on rc21 before H** (rc20 seats can't execute
   block H — they halt there, same as any breaking upgrade; with
   q=8/11 at most 3 seats may lag).
3. Block H executes the mode flip + rewrite in one commit; all seat
   app_hashes must agree. Run §5 verification — court + cw20
   balance + root gov first (highest blast radius).
4. Ops literal flips + cdc-archiver SCHEMA_V bump.
5. Post-checks: faucet drip to jclaw1, MsgSend juno1→jclaw1,
   court list_attestations, member-seat attestation submit.
6. External comms: display prefix `jclaw1`; `juno1` accepted
   indefinitely (deprecation TBD, never before G5).
7. **g2 genesis lesson (carry forward):** instantiate root WITH a
   wasmd admin AND a migrate export — the g1 mistake is unfixable.

## Rollback note

Encode flip is the only non-localized change. If the rewrite pass
itself misbehaves it runs before any tx executes — halt the fleet at
the window (state untouched pre-marker), fix, re-run. Do NOT roll back
the binary: dual-accept decode is strictly safer than rc20.
