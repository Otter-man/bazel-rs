#!/usr/bin/env python3
"""Capture tests/fixtures/startup_batch/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

The `--[no]batch` startup option (docs/BAZELRC.md, "Batch mode"). Every case
runs, in the order below, in ONE scratch copy of the tiny workspace below with
one private output user root, HOME and TMPDIR (`env -i`, plus the case's
variables), so the action cache state of a case is the previous cases'. A
case may set the workspace `.bazelrc` (removed otherwise). The receipt keeps
each case's exit code, stdout and stderr with the scratch paths replaced
(`<WS>`, `<ROOT>`), the elapsed and critical path times replaced by `<T>` and
a `[FATAL ...]` timestamp by `<TIME>`. The server-mode cases come last and the
last one shuts the server down. tests/startup_batch.rs replays the cases
natively and compares the consoles.
"""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys

MODULE = 'module(name = "batchws")\n'
BUILD = '''load(":defs.bzl", "exe")

genrule(
    name = "x",
    outs = ["x.txt"],
    cmd = "echo x > $@",
)

exe(name = "tool")
'''
DEFS = '''SCRIPT = """#!/bin/bash
echo ran
for name in RUNFILES_DIR CLIENT_UNSET RUN_SET FROM_TARGET ONLY_RUN BUILD_WORKSPACE_DIRECTORY; do
  echo "$name=$(printenv "$name" || echo '<unset>')"
done
"""

def _exe(ctx):
    out = ctx.actions.declare_file(ctx.label.name)
    ctx.actions.write(out, SCRIPT, is_executable = True)
    return [
        DefaultInfo(executable = out),
        RunEnvironmentInfo(environment = {"FROM_TARGET": "target"}),
    ]

exe = rule(implementation = _exe, executable = True)
'''

# `run`: client variables that collide with the run environment.
RUN_ENV = {'RUNFILES_DIR': '/client/runfiles', 'CLIENT_UNSET': 'client', 'RUN_SET': 'client',
           'FROM_TARGET': 'client'}
RUN = ['run', '--run_env=RUN_SET=run', '--run_env==CLIENT_UNSET', '--run_env=ONLY_RUN=run']

# (name, rc file content or None, startup options, command and arguments,
#  extra client environment)
CASES = [
    ('batch_version', None, ['--batch'], ['version'], {}),
    ('batch_help', None, ['--batch'], ['help'], {}),
    ('batch_build', None, ['--batch'], ['build', '//:x'], {}),
    ('batch_build_again', None, ['--batch'], ['build', '//:x'], {}),
    ('batch_quiet_build', None, ['--batch', '--quiet'], ['build', '//:x'], {}),
    ('batch_ignored_rc_warnings', None,
     ['--ignore_all_rc_files', '--bazelrc=x', '--batch'], ['build', '//:x'], {}),
    ('batch_quiet_ignored_rc_warnings', None,
     ['--ignore_all_rc_files', '--bazelrc=x', '--batch', '--quiet'], ['build', '//:x'], {}),
    ('batch_rc_option_error', 'build --zzqqxx_not_an_option\n', ['--batch'],
     ['build', '//:x'], {}),
    ('rc_startup_batch', 'startup --batch\n', [], ['build', '//:x'], {}),
    ('rc_startup_nobatch_command_line_batch', 'startup --nobatch\n', ['--batch'],
     ['build', '//:x'], {}),
    ('batch_unknown_startup_option', None, ['--batch', '--bogus'], ['build', '//:x'], {}),
    ('batch_shutdown', None, ['--batch'], ['shutdown'], {}),
    ('batch_quiet_shutdown', None, ['--batch', '--quiet'], ['shutdown'], {}),
    ('batch_run', None, ['--batch'], RUN + ['//:tool'], RUN_ENV),
    ('batch_norun', None, ['--batch'], RUN + ['--norun', '//:tool'], RUN_ENV),
    # Server mode from here on (the first one starts the server).
    ('nobatch_build', None, ['--nobatch'], ['build', '//:x'], {}),
    ('batch_then_nobatch_build', None, ['--batch', '--nobatch'], ['build', '//:x'], {}),
    ('nobatch_run', None, ['--nobatch'], RUN + ['//:tool'], RUN_ENV),
    ('nobatch_norun', None, ['--nobatch'], RUN + ['--norun', '//:tool'], RUN_ENV),
    ('nobatch_version', None, ['--nobatch'], ['version'], {}),
    ('server_shutdown', None, [], ['shutdown'], {}),
]


def sha256(path):
    with open(path, 'rb') as f:
        return hashlib.sha256(f.read()).hexdigest()


def normalize(text, ws, root):
    text = text.replace(ws, '<WS>').replace(root, '<ROOT>')
    text = re.sub(r'Elapsed time: [0-9.]+s, Critical Path: [0-9.]+s',
                  'Elapsed time: <T>s, Critical Path: <T>s', text)
    return re.sub(r'\[FATAL [0-9:.]+ ', '[FATAL <TIME> ', text)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        shutil.rmtree(scratch)
    ws, root = os.path.join(scratch, 'ws'), os.path.join(scratch, 'root')
    home, tmp = os.path.join(scratch, 'home'), os.path.join(scratch, 'tmp')
    for path in (ws, root, home, tmp):
        os.makedirs(path)
    for name, content in (('MODULE.bazel', MODULE), ('BUILD.bazel', BUILD), ('defs.bzl', DEFS)):
        with open(os.path.join(ws, name), 'w') as f:
            f.write(content)
    ws, root = os.path.realpath(ws), os.path.realpath(root)
    # Capture-only startup options: no system/home rc file, a private output
    # user root, a bounded server lifetime and heap.
    common = ['--nosystem_rc', '--nohome_rc', '--output_user_root=' + root, '--max_idle_secs=120',
              '--host_jvm_args=-Xmx2g']
    cases = []
    for name, rc, startup, command, extra in CASES:
        rc_path = os.path.join(ws, '.bazelrc')
        if rc is None:
            if os.path.exists(rc_path):
                os.remove(rc_path)
        else:
            with open(rc_path, 'w') as f:
                f.write(rc)
        env = {'PATH': '/usr/bin:/bin', 'HOME': home, 'TMPDIR': tmp, **extra}
        result = subprocess.run([args.bazel, *common, *startup, *command], cwd=ws, env=env,
                                capture_output=True, text=True, timeout=600)
        cases.append({
            'name': name,
            'rc': rc,
            'startup': startup,
            'command': command,
            'env': extra,
            'exit_code': result.returncode,
            'stdout': normalize(result.stdout, ws, root),
            'stderr': normalize(result.stderr, ws, root),
        })
    real = os.path.realpath(args.bazel)
    receipt = {
        'schema': 'startup-batch-reference-receipt/v1',
        'purpose': 'Genuine Bazel 9.3.1 consoles of the --[no]batch startup option, replayed by tests/startup_batch.rs.',
        'reference': {
            'binary': os.path.basename(real),
            'sha256': sha256(real),
            'startup': ' '.join(['--nosystem_rc', '--nohome_rc', '--output_user_root=<ROOT>',
                                 '--max_idle_secs=120', '--host_jvm_args=-Xmx2g'])
            + ' (capture only), then the case startup options',
            'env': 'env -i PATH=/usr/bin:/bin, private HOME and TMPDIR, plus the case env',
        },
        'script': 'tests/fixtures/startup_batch/capture.py',
        'script_sha256': sha256(os.path.abspath(__file__)),
        'workspace': {'MODULE.bazel': MODULE, 'BUILD.bazel': BUILD, 'defs.bzl': DEFS},
        'cases': cases,
    }
    json.dump(receipt, sys.stdout, indent=1, sort_keys=False)
    sys.stdout.write('\n')


if __name__ == '__main__':
    main()
