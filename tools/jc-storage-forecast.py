#!/usr/bin/env python3
"""jc-storage-forecast — RC22 storage growth model for a JunoClaw node dir.

Answers, per node: where the bytes live (journals/state/logs/other),
how much is filesystem-allocation slack (one-file-per-payload tax),
per-block cost, measured daily growth, and day/month/year projections.

Run on the node: python3 jc-storage-forecast.py /mnt/extdrive/junoclaw-node [--height N]
Keeps .jc-storage-history.json in the target dir for true growth deltas.
"""
import json, os, sys, time

# Order matters: first match wins, "logs" LAST — journal segments are named
# seg-*.log inside journals/ and must not classify as logs. Mirrored by the
# native census in app/slay3rd/src/storage_census.rs.
BUCKETS = [
    ('finality', ('finality', 'certs', 'certificates')),
    ('journals', ('journal', 'journals', 'blobs')),
    ('state', ('state', 'rocks', 'db', 'app')),
    ('logs', ('log', 'logs', '.log', 'guard.log')),
]
HISTORY_NAME = '.jc-storage-history.json'


def classify(relpath, name):
    low = relpath.lower()
    for bucket, keys in BUCKETS:
        if any(k in low for k in keys):
            return bucket
    return 'other'


def walk(root):
    """Return (bucket -> (apparent_bytes, disk_bytes)), file count."""
    out = {}
    nfiles = 0
    for dirpath, _dirs, files in os.walk(root):
        for name in files:
            if name == HISTORY_NAME:
                continue
            p = os.path.join(dirpath, name)
            try:
                st = os.stat(p)
            except OSError:
                continue
            bucket = classify(os.path.relpath(p, root), name)
            a, d = out.get(bucket, (0, 0))
            # st_blocks*512 = real disk usage on unix (fs allocation incl slack)
            disk = st.st_blocks * 512 if hasattr(st, 'st_blocks') else st.st_size
            out[bucket] = (a + st.st_size, d + disk)
            nfiles += 1
    return out, nfiles


def main():
    root = sys.argv[1] if len(sys.argv) > 1 else '.'
    height = None
    if '--height' in sys.argv:
        height = int(sys.argv[sys.argv.index('--height') + 1])
    root = os.path.abspath(root)
    now = time.time()

    usage, nfiles = walk(root)
    total_apparent = sum(a for a, _ in usage.values())
    total_disk = sum(d for _, d in usage.values())

    hist_path = os.path.join(root, HISTORY_NAME)
    prev = None
    if os.path.exists(hist_path):
        try:
            prev = json.load(open(hist_path))
        except Exception:
            prev = None
    json.dump({'ts': now, 'disk': total_disk, 'height': height},
              open(hist_path, 'w'))

    print(f'== jc-storage-forecast: {root}')
    print(f'files: {nfiles:,}')
    for bucket in sorted(usage, key=lambda b: -usage[b][1]):
        a, d = usage[bucket]
        print(f'  {bucket:10s} apparent {a/2**30:8.2f} GiB   on-disk {d/2**30:8.2f} GiB')
    print(f'  {"TOTAL":10s} apparent {total_apparent/2**30:8.2f} GiB   on-disk {total_disk/2**30:8.2f} GiB')
    if total_apparent:
        slack = (total_disk - total_apparent) / total_apparent * 100
        print(f'  fs-allocation slack: {slack:.1f}% (one-file-per-payload tax)')

    if height:
        per_block = total_disk / height
        print(f'\nper-block on-disk: {per_block:.1f} bytes (height {height:,})')
        # mainnet cadence ~0.25s/block -> ~345k blocks/day; allow override
        bpd = float(os.environ.get('JC_BLOCKS_PER_DAY', '345600'))
        print(f'projections at {bpd:,.0f} blocks/day:')
        print(f'  +day:    {per_block*bpd/2**30:.1f} GiB')
        print(f'  +30d:    {per_block*bpd*30/2**30:.1f} GiB')
        print(f'  +365d:   {per_block*bpd*365/2**30:.2f} GiB ({per_block*bpd*365/2**40:.2f} TiB)')

    if prev and prev.get('disk') and now - prev['ts'] > 60:
        dt_days = (now - prev['ts']) / 86400
        growth = (total_disk - prev['disk']) / 2**30 / dt_days
        print(f'\nmeasured growth since last run ({dt_days*24:.2f}h ago): {growth:+.2f} GiB/day')
        if growth > 0:
            print(f'  at this rate: +30d {growth*30:.0f} GiB, +365d {growth*365/1024:.2f} TiB')


if __name__ == '__main__':
    main()
