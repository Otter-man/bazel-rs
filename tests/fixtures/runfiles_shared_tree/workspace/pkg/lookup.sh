#!/bin/bash
# Starts //pkg:link_tool through its MANIFEST line, as a manifest-based
# runfiles library would (rules_python's, which rules_multirun uses): the
# manifest runfiles.bash picks ($0.runfiles_manifest, else $0.runfiles/MANIFEST).
m="$0.runfiles_manifest"
[ -f "$m" ] || m="$0.runfiles/MANIFEST"
echo "lookup: manifest=${m##*/pkg/lookup}"
target="$(grep '^_main/pkg/link_tool ' "$m" | cut -d' ' -f2-)"
BUILD_EXECROOT="${BUILD_EXECROOT:-}" PROBE_NAME=via_manifest "$target"
