#!/usr/bin/env python3
"""Capture tests/fixtures/runfiles_shared_tree/reference_receipt.json with genuine Bazel.

Usage: capture.py --bazel /path/to/bazel-9.3.1 --scratch DIR > reference_receipt.json

B101 (docs/RUNFILES_SHARED_TREE.md): a fresh copy of workspace/ is built
(`//pkg:all`, so `other.txt` exists without being a runfile), then each run
of RUNS: `//pkg:link_tool` (an executable that is a symlink output,
sh_binary's shape), `//pkg:gen_tool` (a generated executable),
`//pkg:lookup` (starts link_tool through its MANIFEST line, as a
manifest-based runfiles library does), `//pkg:extra_tool` (a root symlink
and data built in the exec configuration), the generated file target
`//pkg:gen_script.sh` (no runfiles), `//pkg:gen_tool` under
`--run_under=//pkg:runner`, `//pkg:execroot` (prints BUILD_EXECROOT) and
`@ext//:tool` (another repository's executable: the empty `_main/.runfile`).
pkg/probe.sh prints its `$0`, `readlink -f "$0"` and what it finds beside
`dirname BASH_SOURCE` and beside `dirname readlink -f $0`. The receipt keeps
those lines and the runfiles manifests of MANIFESTS (exec paths below
`bazel-out/k8-fastbuild/bin`), with the execution root
(`<output_base>/execroot/_main`) as `<EXECROOT>` and the workspace as
`<WS>`. One private output user root, HOME and TMPDIR (`env -i`), `--batch`,
no rc files; use a fresh --scratch. tests/runfiles_shared_tree.rs replays it.
"""

import argparse
import hashlib
import json
import os
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
# (row, run arguments)
RUNS = [
    ('link_tool', ['//pkg:link_tool']),
    ('gen_tool', ['//pkg:gen_tool']),
    ('lookup', ['//pkg:lookup']),
    ('extra_tool', ['//pkg:extra_tool']),
    ('gen_script_file', ['//pkg:gen_script.sh']),
    ('run_under', ['--run_under=//pkg:runner', '//pkg:gen_tool']),
    ('execroot', ['//pkg:execroot']),
    ('ext_tool', ['@ext//:tool']),
]
MANIFESTS = [
    'pkg/link_tool.runfiles_manifest',
    'pkg/gen_tool.runfiles_manifest',
    'pkg/lookup.runfiles_manifest',
    'pkg/extra_tool.runfiles_manifest',
    'external/ext+/tool.runfiles_manifest',
]


def remove(path):
    """rmtree of a scratch whose output trees are read-only directories."""
    for root, dirs, _ in os.walk(path):
        for name in dirs:
            child = os.path.join(root, name)
            if not os.path.islink(child):
                os.chmod(child, 0o755)
    shutil.rmtree(path)


def sha256(path):
    with open(path, 'rb') as f:
        return hashlib.sha256(f.read()).hexdigest()


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument('--bazel', required=True)
    parser.add_argument('--scratch', required=True)
    args = parser.parse_args()
    scratch = os.path.abspath(args.scratch)
    if os.path.exists(scratch):
        remove(scratch)
    ws = os.path.join(scratch, 'ws')
    shutil.copytree(os.path.join(HERE, 'workspace'), ws, symlinks=True)
    root, home, tmp = (os.path.join(scratch, name) for name in ('root', 'home', 'tmp'))
    for path in (root, home, tmp):
        os.makedirs(path)
    ws = os.path.realpath(ws)
    env = {'PATH': '/usr/bin:/bin', 'HOME': home, 'TMPDIR': tmp}
    for name in ('http_proxy', 'https_proxy', 'HTTP_PROXY', 'HTTPS_PROXY', 'no_proxy', 'NO_PROXY'):
        if name in os.environ:
            env[name] = os.environ[name]
    startup = [args.bazel, '--batch', '--ignore_all_rc_files', '--output_user_root=' + root,
               '--host_jvm_args=-Xmx2g']

    def bazel(*argv):
        return subprocess.run([*startup, *argv], cwd=ws, env=env, capture_output=True, text=True,
                              timeout=1200)

    build = bazel('build', '--lockfile_mode=off', '//pkg:all')
    if build.returncode != 0:
        sys.exit('build failed:\n' + build.stderr)
    execroot = bazel('info', 'execution_root').stdout.strip()

    def normalize(text):
        return text.replace(execroot, '<EXECROOT>').replace(ws, '<WS>')

    runs = {}
    for name, run_args in RUNS:
        result = bazel('run', '--lockfile_mode=off', *run_args)
        runs[name] = {'args': run_args, 'exit_code': result.returncode,
                      'stdout': normalize(result.stdout)}
    manifests = {}
    for name in MANIFESTS:
        path = os.path.join(execroot, 'bazel-out/k8-fastbuild/bin', name)
        with open(path, encoding='utf-8') as f:
            manifests[name] = normalize(f.read())
    bazel('shutdown')
    real = os.path.realpath(args.bazel)
    receipt = {
        'schema': 'runfiles-shared-tree-reference-receipt/v2',
        'purpose': 'Genuine Bazel 9.3.1: what run (also of a file target and under --run_under), a manifest lookup and readlink -f find beside the paths they resolve, BUILD_EXECROOT, and the runfiles manifests (sources, generated files, a tree artifact, a root symlink, exec-configuration data, the empty _main/.runfile) (B101), replayed by tests/runfiles_shared_tree.rs.',
        'reference': {
            'binary': os.path.basename(real),
            'sha256': sha256(real),
            'startup': '--batch --ignore_all_rc_files --output_user_root=<private> --host_jvm_args=-Xmx2g',
            'flags': '--lockfile_mode=off',
            'env': 'env -i PATH=/usr/bin:/bin, private HOME and TMPDIR (proxy variables kept)',
        },
        'script': 'tests/fixtures/runfiles_shared_tree/capture.py',
        'script_sha256': sha256(os.path.abspath(__file__)),
        'runs': runs,
        'manifests': manifests,
    }
    json.dump(receipt, sys.stdout, indent=1, sort_keys=False)
    sys.stdout.write('\n')


if __name__ == '__main__':
    main()
