# AMLA N100 edge demonstration

Engineering demonstration for an x86_64 N100-class mini PC or NAS running Linux and Docker. All included encounters are synthetic. No patient data, chain connection, cloud API, ASR service or EHR connection is used.

## Run

```sh
cd tools/amla/edge-demo
docker compose build
docker compose run --rm edge-demo
```

The build compiles the AMLA crate and runs its complete Rust test suite before creating the runtime image. Building requires internet access for the base images and Rust crates. The demo container itself has `network_mode: "none"`; runtime verification does not require network access.

Outputs appear in `./out`:

- `consultation-audit.json` and `consultation-audit.html` — MitrX coverage-of-record audit and clinician-readable visualizer
- `consultation-evidence.json` — final guideline retrieval surface
- `ed-audit.json` — ED event/snapshot/bell audit verified by full replay

The radiology demonstration prints cross-document contradictions and interval arithmetic to stdout.

## Test with local data

Replace files under `./demo` only with data you are authorised to use. The demo directory mounts read-only; outputs mount separately at `./out`. Do not place real patient records in Git or send them with this package.

The commands can also be run individually inside the container:

```sh
docker compose run --rm --entrypoint amla edge-demo \
  copilot /demo/consultation.txt --encounter local-demo --final --audit

docker compose run --rm --entrypoint amla edge-demo \
  radcheck /demo/radiology

docker compose run --rm --entrypoint amla edge-demo \
  edcopilot /demo/ed-stream.jsonl --encounter local-ed --final --out /out/ed-audit
```


## Backup and restore verification

The package now includes an `age`-encrypted backup harness plus the full 3-2-1-1-0 deployment policy in `BACKUP.md`. RAID is availability, not backup. The backup command refuses same-filesystem destinations by default and signs the complete plaintext archive with the device's Ed25519 key before encryption; the restore command decrypts into an empty directory, verifies that signature against an independently supplied public key before extraction, and checks every restored file against the SHA-256 manifest. See `BACKUP.md` for key handling, retention classes, RPO/RTO measurement and test commands.

## Scope

This is a reproducible verification harness, not a managed clinical product. It does not include production EHR adapters, a light client, device identity, secure fleet updates, retention management, high availability or an SLA. Those belong to the next engineering phase. N100 performance and storage behaviour must be measured on the target device rather than assumed.

The product's recurring costs — support, updates, monitoring, backup, retention and incident response — are first-class deployment requirements, not an afterthought.
