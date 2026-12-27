#!/bin/sh
set -eu

SRC="${AMLA_BACKUP_SOURCE:-/out}"
DEST="${AMLA_BACKUP_DEST:-/backup}"
RECIPIENT="${AMLA_BACKUP_RECIPIENT:-}"
SIGNING_KEY="${AMLA_BACKUP_SIGNING_KEY:-}"
ALLOW_DEMO="${AMLA_ALLOW_SAME_FILESYSTEM_DEMO:-0}"

if [ -z "$RECIPIENT" ]; then
    echo "AMLA_BACKUP_RECIPIENT (age public recipient) is required" >&2
    exit 2
fi
if [ -z "$SIGNING_KEY" ] || [ ! -f "$SIGNING_KEY" ]; then
    echo "AMLA_BACKUP_SIGNING_KEY must point to the backup signing key" >&2
    exit 2
fi
if [ ! -d "$SRC" ]; then
    echo "backup source does not exist: $SRC" >&2
    exit 2
fi
mkdir -p "$DEST"
SRC_REAL=$(readlink -f "$SRC")
DEST_REAL=$(readlink -f "$DEST")
if [ "$SRC_REAL" = "$DEST_REAL" ]; then
    echo "source and destination are the same directory; this is not a backup" >&2
    exit 2
fi
SRC_DEV=$(stat -c '%d' "$SRC_REAL")
DEST_DEV=$(stat -c '%d' "$DEST_REAL")
if [ "$SRC_DEV" = "$DEST_DEV" ]; then
    if [ "$ALLOW_DEMO" != "1" ]; then
        echo "source and destination share one filesystem/device; refusing to call this a backup" >&2
        echo "mount independent storage or use AMLA_ALLOW_SAME_FILESYSTEM_DEMO=1 only for synthetic harness testing" >&2
        exit 2
    fi
    echo "WARNING: same-filesystem test copy; NOT a backup and NOT redundant" >&2
fi

set -- "$SRC"/*
if [ ! -e "$1" ]; then
    echo "no evidence files to back up" >&2
    exit 2
fi

STAGE=$(mktemp -d)
trap 'rm -rf "$STAGE"' EXIT HUP INT TERM
ROOT="$STAGE/root"
mkdir -p "$ROOT/payload"
cp -a "$SRC"/. "$ROOT/payload/"
BAD=$(find "$ROOT/payload" \( -type l -o -type b -o -type c -o -type p -o -type s \) -print -quit)
if [ -n "$BAD" ]; then
    echo "evidence source contains a symlink or non-regular file: $BAD" >&2
    exit 2
fi
(
    cd "$ROOT/payload"
    find . -type f -print0 | sort -z | xargs -0 sha256sum > "$ROOT/manifest.sha256"
)
tar -C "$ROOT" -cf "$STAGE/evidence.tar" .
amla sign-file "$STAGE/evidence.tar" --key "$SIGNING_KEY" --out "$STAGE/evidence.tar.sig.json" >/dev/null

TS=$(date -u +%Y%m%dT%H%M%SZ)
NAME="amla-evidence-$TS.tar.age"
OUT="$DEST/$NAME"
if [ -e "$OUT" ] || [ -e "$OUT.sig.json" ]; then
    echo "backup already exists: $OUT" >&2
    exit 2
fi
TMP="$DEST/.amla-evidence-$TS.$$.tmp"
age -r "$RECIPIENT" -o "$TMP" "$STAGE/evidence.tar"
mv "$TMP" "$OUT"
mv "$STAGE/evidence.tar.sig.json" "$OUT.sig.json"
(
    cd "$DEST"
    sha256sum "$NAME" > "$NAME.sha256"
)
echo "encrypted evidence archive created: $OUT"
echo "archive signature written: $OUT.sig.json"
echo "restore identity is not required for backup and must never be stored with the archive"
