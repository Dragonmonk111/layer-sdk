#!/bin/sh
set -eu

echo "=== MitrX GP consultation ==="
amla copilot /demo/consultation.txt --encounter edge-gp-demo --final --audit

echo
echo "=== Radiology bundle ==="
amla radcheck /demo/radiology

echo
echo "=== ED companion ==="
amla edcopilot /demo/ed-stream.jsonl --encounter edge-ed-demo --final --out /out/ed-audit

echo
echo "=== Output digests ==="
sha256sum /out/*
