#!/bin/bash
# What a program finds beside the paths it resolved (B101).
x="${BUILD_EXECROOT:-}"
rel() { case "$1" in "$x"/*) echo "EXECROOT/${1#"$x"/}" ;; *) echo "$1" ;; esac; }
echo "probe=${PROBE_NAME:-direct}"
echo "  0=$(rel "$0")"
echo "  readlink_f_0=$(rel "$(readlink -f "$0")")"
for how in bash_source readlink; do
  if [ "$how" = bash_source ]; then d="$(dirname "${BASH_SOURCE[0]}")"; else d="$(dirname "$(readlink -f "$0")")"; fi
  echo "  $how: docs-out=$(cat "$d/docs-out/README.md" 2>/dev/null || echo MISSING)" \
    "plain=$(cat "$d/plain.txt" 2>/dev/null || echo MISSING)" \
    "other=$(cat "$d/other.txt" 2>/dev/null || echo MISSING)" \
    "manifest=$([ -f "$0.runfiles_manifest" ] && echo beside || echo MISSING)"
done
