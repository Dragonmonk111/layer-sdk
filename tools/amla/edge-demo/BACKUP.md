# Evidence backup and restore policy

## Non-negotiable definitions

- RAID is availability. It protects service continuity during a disk failure; it is not backup.
- A copy on the same device or filesystem is not backup and is not redundant.
- Chain commitments can prove that evidence changed or is missing. They cannot restore evidence.
- A backup that has never been restored successfully is an assumption, not a verified backup.

## Required target: 3-2-1-1-0

A production deployment must map this target to institution-approved infrastructure:

1. **Three copies** of the evidence payload.
2. **Two independent failure domains** — separate hardware, power, storage, and administrative boundaries where practical.
3. **One offsite copy**, encrypted and governed under the institution's approved arrangements.
4. **One offline or immutable copy** — offline media or an appropriately governed immutable/object-locked repository.
5. **Zero unverified restore errors** through integrity checks at creation and scheduled restore exercises.

RAID may sit underneath the primary or secondary store for availability, but it never substitutes for any of these copies.

## Retention classes

Exact intervals require institutional policy and legal/clinical review; the engine does not prescribe them.

| Class | Examples | Retention approach |
|---|---|---|
| Ephemeral source material | Raw audio and temporary transcription windows | Shortest approved lifetime; destruction must be deliberate and attested |
| Encounter evidence | Reports, observations, protocol state, citations, local evidence packs | Versioned encrypted backup under the approved clinical-record schedule |
| Verdicts and audits | Bells, clinician responses, edits, final audit, restore manifests | Longer evidentiary schedule with immutable/offline copy |
| Chain commitments | Hashes and provenance anchors | Not payload backup; retain independently as integrity evidence only |

Deletion from a live device must not silently delete every backup. Retention expiry and legal-erasure workflows must be explicit across all copies.

## Keys, encryption and authenticity

The harness uses `age` public-key encryption. Backup creation needs only a public recipient. The private identity is required only for restore and must be held separately from the evidence source and all backup copies.

Encryption alone is not authenticity: a public recipient lets anyone create a correctly encrypted replacement archive. The complete plaintext archive — payload plus manifest — is therefore signed with the device's Ed25519 backup-signing key before encryption, and the small signature sidecar travels beside the encrypted archive. Restore verification decrypts, verifies the archive signature before extraction, and requires the corresponding public key to be supplied independently; the public key embedded in the sidecar is only a consistency check and is never the trust root.

- Never place the private age identity or backup-signing key in `./out`, `./backup`, the image, Git, logs or command output.
- Store the operational restore identity under approved key management with its own recovery procedure.
- Protect the backup-signing key on the evidence device or institutional key service. Pin the verification public key in the recovery environment and protect its integrity; it is public but must not be replaceable by an attacker.
- Key rotation and identity loss are design events: loss of every authorized age identity means encrypted evidence cannot be restored. Signing-key rotation must carry an explicit verified-key handover.
- Backup filenames must not contain patient identifiers.

## RPO, RTO and restore verification

- **RPO** is the maximum tolerable evidence loss measured in time. Set it from the encounter/event ingestion interval and the institution's clinical-risk assessment.
- **RTO** is the maximum tolerable time to restore service. Measure a complete restore on the actual N100/NAS and network, not from vendor throughput claims.
- Verify source-file digests inside every encrypted archive at creation.
- Run scheduled sample restores and full disaster-recovery exercises required by the SLA. Record duration, integrity result, operator and any failure.
- Production targets remain unfilled until measured: `RPO = ____`, `RTO = ____`, `last successful full restore = ____`.

## Harness commands

The included commands exercise archive creation and independent restore verification. They operate on the flat evidence files produced by the demo. The adjacent `.sha256` file is only an unauthenticated bitrot/checksum convenience; it is not a trust root. Authenticity comes from the Ed25519 sidecar verified against the independently supplied public key.

Generate a test age identity and backup-signing key. Both are written to the Git-ignored `./keys` directory, never to the backup destination:

```sh
docker compose run --rm --entrypoint age-keygen edge-demo -o /keys/identity.txt
docker compose run --rm --entrypoint age-keygen edge-demo -y /keys/identity.txt
docker compose run --rm --entrypoint sh edge-demo -c \
  'od -An -N32 -tx1 /dev/urandom | tr -d " \\n" > /keys/backup-signing.key && chmod 600 /keys/backup-signing.key'
docker compose run --rm --entrypoint amla edge-demo pubkey --key /keys/backup-signing.key
```

The second command prints the age public recipient; the last command prints the 64-character hex Ed25519 verification key. Set both secrets/values in the shell, then create an archive:

```sh
export AMLA_BACKUP_RECIPIENT='age1...replace-with-real-recipient...'
export AMLA_BACKUP_VERIFY_KEY='64-hex-chars-from-pubkey-command'
docker compose run --rm \
  -e AMLA_BACKUP_RECIPIENT \
  -e AMLA_BACKUP_SIGNING_KEY=/keys/backup-signing.key \
  -e AMLA_ALLOW_SAME_FILESYSTEM_DEMO=1 \
  --entrypoint backup-evidence edge-demo
```

`./backup` and `./out` are normally on the same filesystem. The override exists solely to test the harness with synthetic data and prints a loud warning. It is not a backup. Omit the override in any real deployment; the command refuses same-filesystem destinations by default. Mount independent storage at `/backup` and keep the identity outside it.

Verify a restore into the empty `./restore` directory:

```sh
docker compose run --rm \
  -e AMLA_BACKUP_IDENTITY=/keys/identity.txt \
  -e AMLA_BACKUP_VERIFY_KEY \
  --entrypoint verify-restore edge-demo \
  /backup/amla-evidence-YYYYMMDDTHHMMSSZ.tar.age /restore
```

Success means the archive decrypted, the complete archive verified against the independently trusted Ed25519 key before extraction, and every restored file matched its SHA-256 manifest entry. The command refuses a nonempty restore destination rather than overwriting evidence.
