"""An executable of another repository: its runfiles hold nothing below
`_main`, so the manifest gets the empty `_main/.runfile`."""

SCRIPT = """#!/bin/sh
x="${BUILD_EXECROOT:-}"
echo "ext: 0=${0#"$x"/}"
"""

def _ext_tool(ctx):
    exe = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(exe, SCRIPT, is_executable = True)
    return [DefaultInfo(executable = exe)]

ext_tool = rule(implementation = _ext_tool, executable = True)
