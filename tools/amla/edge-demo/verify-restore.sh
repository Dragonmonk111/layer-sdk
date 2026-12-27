#!/bin/sh
set -eu

ARCHIVE="${1:-}"
DEST="${2:-/restore}"
IDENTITY="${AMLA_BACKUP_IDENTITY:-}"
VERIFY_KEY="${AMLA_BACKUP_VERIFY_KEY:-}"

if [ -z "$ARCHIVE" ] || [ ! -f "$ARCHIVE" ]; then
    echo "usage: verify-restore /backup/amla-evidence-....tar.age /restore" >&2
    exit 2
fi
if [ -z "$IDENTITY" ] || [ ! -f "$IDENTITY" ]; then
    echo "AMLA_BACKUP_IDENTITY must point to the separately held age identity" >&2
    exit 2
fi
if [ -z "$VERIFY_KEY" ]; then
    echo "AMLA_BACKUP_VERIFY_KEY must contain the independently trusted backup public key" >&2
    exit 2
fi
mkdir -p "$DEST"
if [ "$(find "$DEST" -mindepth 1 -maxdepth 1 ! -name .gitkeep -print -quit)" ]; then
    echo "restore destination must be empty; refusing to overwrite evidence" >&2
    exit 2
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT HUP INT TERM
mkdir "$STAGE/unpacked"
SIG="${AMLA_BACKUP_SIGNATURE:-$ARCHIVE.sig.json}"
if [ ! -f "$SIG" ]; then
    echo "archive signature sidecar not found: $SIG" >&2
    exit 2
fi
age -d -i "$IDENTITY" -o "$STAGE/archive.tar" "$ARCHIVE"
amla verify-file "$STAGE/archive.tar" --sig "$SIG" --pubkey "$VERIFY_KEY"
tar -xf "$STAGE/archive.tar" -C "$STAGE/unpacked"
if [ ! -f "$STAGE/unpacked/manifest.sha256" ]; then
    echo "archive has no integrity manifest" >&2
    exit 2
fi
(
    cd "$STAGE/unpacked/payload"
    sha256sum -c ../manifest.sha256
)
cp -R "$STAGE/unpacked/payload/." "$DEST/"
echo "RESTORE VERIFIED: signed archive decrypted and payload matches every source digest"
