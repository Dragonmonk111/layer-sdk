#!/usr/bin/env python3
"""r6-census-fixtures.py — rung 5: behind/ahead census classification fixtures.

Pure-logic fixture harness for r6-window.py's census classification and merge
semantics. No relay, no keys, no network: feeds synthetic census rows into the
production functions and asserts every classification. Also pins the journal
TIP_RE regex against the real slay3rd log line format observed on mainnet
(validated live against height 15614992 on 2026-12-17).

Exit 0 = all fixtures pass. Any mismatch prints and exits 1.
"""
import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))


def load_window():
    spec = importlib.util.spec_from_file_location("r6_window_mod", os.path.join(HERE, "r6-window.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def load_census_mod():
    spec = importlib.util.spec_from_file_location("r6_census_mod", os.path.join(HERE, "r6-census-report.py"))
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


ANCHOR_H = 15000000
ANCHOR_D = "ab" * 32
FP = "0011223344556677"

VALIDATORS = [
    {"moniker": f"seat{i}", "validator_index": i}
    for i in range(1, 13)
]


def census_row(moniker, height=None, digest=None, fp=FP, seq=1, digest_complete=None):
    row = {"moniker": moniker, "seq": seq, "ts": "2026-12-17T00:00:00Z"}
    if height is not None:
        row["height"] = height
    if digest is not None:
        row["digest"] = digest
    if fp is not None:
        row["sharing_fp16"] = fp
    if digest_complete is not None:
        row["digest_complete"] = digest_complete
    return row


def main():
    win = load_window()
    failures = []

    def check(name, got, want):
        ok = got == want
        print(f"  [{'PASS' if ok else 'FAIL'}] {name}: got={got!r}")
        if not ok:
            print(f"        want={want!r}")
            failures.append(name)

    print("== classification fixtures ==")
    # 1. AT anchor, correct fingerprint -> signer ready
    rows = [census_row("seat1", ANCHOR_H, ANCHOR_D)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("AT correct fp -> status", got["status"], "AT")
    check("AT correct fp -> signer ready", got["bootstrap_signer_ready"], True)

    # 2. AT anchor, no expected fp -> ready regardless
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, "")[0]
    check("AT no expectation -> signer ready", got["bootstrap_signer_ready"], True)

    # 3. BEHIND anchor -> catch-up candidate, not signer
    rows = [census_row("seat1", ANCHOR_H - 100, ANCHOR_D)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("behind -> status", got["status"], "BEHIND")
    check("behind -> gap", got.get("gap"), 100)
    check("behind -> not signer", got["bootstrap_signer_ready"], False)

    # 4. AHEAD of anchor -> dead-end fork risk, NEVER a healthy signer (memory 143)
    rows = [census_row("seat1", ANCHOR_H + 5, ANCHOR_D)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("ahead -> status", got["status"], "AHEAD-DEAD-END-FORK-RISK")
    check("ahead -> not signer", got["bootstrap_signer_ready"], False)

    # 5. At height, wrong digest -> DIGEST-MISMATCH (forked at the anchor itself)
    rows = [census_row("seat1", ANCHOR_H, "cd" * 32)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("wrong digest -> status", got["status"], "DIGEST-MISMATCH")

    # 6. At height, incomplete digest -> UNKNOWN, must not count as AT
    rows = [census_row("seat1", ANCHOR_H, ANCHOR_D[:32], digest_complete=False)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("incomplete digest -> status", got["status"], "UNKNOWN-INCOMPLETE-DIGEST")

    # 7. At height, short digest with no complete flag -> UNKNOWN (16 hex != 64)
    rows = [census_row("seat1", ANCHOR_H, ANCHOR_D[:16])]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("short digest -> status", got["status"], "UNKNOWN-INCOMPLETE-DIGEST")

    # 8. AT but wrong polynomial fingerprint -> not bootstrap-signer-ready
    rows = [census_row("seat1", ANCHOR_H, ANCHOR_D, fp="ffee00ddccbbaa99")]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("wrong fp -> status", got["status"], "AT-WRONG-POLYNOMIAL-OR-UNREPORTED")
    check("wrong fp -> not signer", got["bootstrap_signer_ready"], False)

    # 9. AT but fp unreported -> same refusal (cannot prove correct polynomial)
    rows = [census_row("seat1", ANCHOR_H, ANCHOR_D, fp=None)]
    got = win.classify_census(VALIDATORS[:1], rows, ANCHOR_H, ANCHOR_D, FP)[0]
    check("missing fp -> status", got["status"], "AT-WRONG-POLYNOMIAL-OR-UNREPORTED")

    # 10. No census row at all -> UNKNOWN
    got = win.classify_census(VALIDATORS[:1], [], ANCHOR_H, ANCHOR_D, FP)[0]
    check("no row -> status", got["status"], "UNKNOWN")

    # 11. Quorum arithmetic smoke: exactly the AT+correct-fp seats count as signers
    rows = []
    for i in range(1, 13):
        if i <= 8:
            rows.append(census_row(f"seat{i}", ANCHOR_H, ANCHOR_D))
        elif i <= 10:
            rows.append(census_row(f"seat{i}", ANCHOR_H - 1000, ANCHOR_D))
        elif i == 11:
            rows.append(census_row(f"seat{i}", ANCHOR_H + 7, ANCHOR_D))
        # seat12 reports nothing
    out = win.classify_census(VALIDATORS, rows, ANCHOR_H, ANCHOR_D, FP)
    signers = [x["moniker"] for x in out if x["bootstrap_signer_ready"]]
    check("mixed roster signer count", len(signers), 8)
    statuses = {x["moniker"]: x["status"] for x in out}
    check("mixed seat9 behind", statuses["seat9"], "BEHIND")
    check("mixed seat11 ahead", statuses["seat11"], "AHEAD-DEAD-END-FORK-RISK")
    check("mixed seat12 unknown", statuses["seat12"], "UNKNOWN")

    print("== merge fixtures ==")
    # 12. newer seq wins
    rows = [census_row("seat1", 100, ANCHOR_D, seq=1), census_row("seat1", 200, ANCHOR_D, seq=2)]
    merged = win.merge_census_rows(rows)
    check("newer seq wins", merged[0]["height"], 200)

    # 13. same-seq conflicting digest is hard evidence -> raise
    rows = [census_row("seat1", 100, ANCHOR_D, seq=1), census_row("seat1", 100, "cd" * 32, seq=1)]
    try:
        win.merge_census_rows(rows)
        check("conflict raises", "no-error", "RuntimeError")
    except RuntimeError:
        check("conflict raises", "RuntimeError", "RuntimeError")

    # 14. same-seq identical rows merge quietly (retry double-publish)
    rows = [census_row("seat1", 100, ANCHOR_D, seq=1), census_row("seat1", 100, ANCHOR_D, seq=1)]
    check("identical dupes merge", len(win.merge_census_rows(rows)), 1)

    print("== journal regex fixtures (real slay3rd line format) ==")
    cen = load_census_mod()
    real_line = ("2026-12-17T15:20:01Z INFO slay3rd::finality Block finalized — certificate stored "
                 "height=15614992 app_hash=9f31c2 digest=76104cc861807a4aa0e0cdd867aab93ace0b5da9ad28721278fe75d7649adc33 tx_count=0 exec_ms=11")
    m = cen.TIP_RE.search(real_line)
    check("TIP_RE matches real journal line", bool(m), True)
    if m:
        check("TIP_RE height", int(m.group(1)), 15614992)
        check("TIP_RE digest len64", len(m.group(2)), 64)
    # negative: truncated digest must not match as complete
    bad = "height=100 app_hash=x digest=76104cc8 tx_count=0"
    m2 = cen.TIP_RE.search(bad)
    check("TIP_RE rejects 8-char digest", bool(m2), False)

    print()
    if failures:
        print(f"CENSUS FIXTURES FAIL — {len(failures)} broken: {failures}")
        return 1
    print("CENSUS FIXTURES PASS — classification, merge, and journal regex all pinned")
    return 0


if __name__ == "__main__":
    sys.exit(main())
