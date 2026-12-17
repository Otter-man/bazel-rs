#!/bin/bash
# A --run_under runner: where it was started, then the program.
x="${BUILD_EXECROOT:-}"
case "$0" in "$x"/*) r="EXECROOT/${0#"$x"/}" ;; *) r="$0" ;; esac
echo "runner: 0=$r"
exec "$@"
