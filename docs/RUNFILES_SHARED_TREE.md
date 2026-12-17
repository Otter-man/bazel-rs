# Runfiles in one shared output tree (B101) — design

Status: **design only, not implemented** (branch `b101-design`). Bug row:
docs/OSS_CORPUS.md B101. Background: docs/RUNFILES_TREES.md ("Native layout
and caching", "Test runfiles (B15)"), docs/INFO.md ("The output tree"),
docs/WORKTREES.md, docs/CACHE_GC.md, docs/HARDLINK_STAGING.md,
docs/ACTION_OUTPUTS.md, docs/REPOSITORY_SIBLING_NAMES.md.

Notation: `<OB>` genuine's output base, `<C>` the native cache, `<state>` a
workspace's native output base `<C>/worktrees/<name>-<hash>`, **X** =
`<state>/execroot/_main` (the native output tree, `bazel-rs info
execution_root`), `<K>` an action key, `<WS>` the workspace.

## 1. The bug

Bazel has ONE output tree per output base, `<OB>/execroot/_main/bazel-out`:
every action writes its outputs there, runfiles trees are symlink farms into
it, runfiles manifests name paths in it, and `bazel run` starts the
executable there. A program therefore finds another generated output
**beside a path it resolved** — `$(dirname "${BASH_SOURCE[0]}")/docs-out`,
`$(dirname "$(readlink -f "$0")")/x`, `/proc/self/exe`'s directory,
`$0.runfiles_manifest`, node resolving a package by its realpath and
looking for its dependencies next to it — whenever that output is in the
tree.

bazel-rs publishes every action's outputs in their own cache entry
`<C>/actions/<K>/outputs/bazel-out/<cfg>/bin/...`. Runfiles manifest
targets, runfiles tree symlinks and the executable `run` starts are paths in
those per-action entries, so the directory of a resolved path holds only that
action's outputs. bwllaming/code's `src/ts/neui/typedoc_copy.sh` (an
`sh_binary` whose `data` is a `js_run_binary` `out_dirs` tree, started by
rules_multirun 0.11.0, whose Python runfiles library resolved it through the
MANIFEST) read `$(dirname "${BASH_SOURCE[0]}")/docs-out/README.md`, found
nothing and wrote an empty reference. The repro's `multi_direct` (§2) shows
the same.

## 2. Observed: genuine 9.3.1 and bazel-rs 0.5.20

Repro (scratch workspace, 2026-12-17; script and logs
`/tmp/opencode/w/b101-repro.sh`, `/tmp/opencode/w/b101-repro-out/{genuine,rs}`;
rules_shell 0.6.1, rules_python 1.7.0, rules_multirun 0.11.0). One package:
`docs` (`declare_directory("docs-out")`), `plain` and `other` (generated
files; `other` is no runfile of anything), and a probe script that prints
`$0`, `BASH_SOURCE`, `readlink -f "$0"`, its cwd and whether
`docs-out/README.md`, `plain.txt`, `other.txt` exist next to `dirname
BASH_SOURCE` and next to `dirname readlink -f $0`. Targets: `typedoc_copy`
(`sh_binary`, data `docs`+`plain`: its executable is a symlink output to the
source), `gen_tool` (a generated executable: a regular file in `bazel-out`),
`manifest_lookup` (`sh_binary` that greps `_main/pkg/typedoc_copy` out of its
MANIFEST and execs the target), `multi_direct` (`multirun(commands =
[":typedoc_copy"])`: multirun.py resolves the command with rules_python's
runfiles library, which is manifest-based whenever `RUNFILES_MANIFEST_FILE`
is set — and multirun's bash launcher sets it), `multi` (the same through a
`command()` wrapper: bash `rlocation`, `RUNFILES_DIR` first), `sh_probe_test`,
`gen_probe_test`. `//pkg:all` was built first, so `other.txt` exists.

| case | genuine 9.3.1 | bazel-rs 0.5.20 |
|---|---|---|
| `run //pkg:typedoc_copy`: `$0` = `BASH_SOURCE` | `<OB>/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/typedoc_copy` (symlink → `<WS>/pkg/probe.sh`) | `<C>/actions/<K tree>/outputs/bazel-out/k8-fastbuild/bin/pkg/typedoc_copy` (the tree entry's hardlink of the script's blob) |
| … siblings of `dirname BASH_SOURCE`: docs-out, plain, other | found, found, found | **missing ×3** |
| … cwd (`pwd` = `pwd -P`) | `<OB>/execroot/_main/bazel-out/…/typedoc_copy.runfiles/_main` | `<C>/actions/<K tree>/outputs/bazel-out/…/typedoc_copy.runfiles/_main` |
| `run //pkg:gen_tool`: siblings of `dirname readlink -f $0` | found ×3 | **missing ×3** |
| `manifest_lookup`: MANIFEST target of `_main/pkg/typedoc_copy` | `<OB>/execroot/_main/bazel-out/…/typedoc_copy`; siblings found ×3 | `<C>/actions/<K symlink>/outputs/bazel-out/…/typedoc_copy`; **missing ×3** |
| `multi_direct` (the ~/code case) | `$0` = `<OB>/execroot/_main/bazel-out/…/typedoc_copy`; found ×3 | `$0` = per-action entry; **missing ×3** |
| `multi` (`command()` wrapper, bash `rlocation`) | `$0` = `…/multi.bash.runfiles/_main/pkg/typedoc_copy`; docs-out, plain found (runfiles), other missing | the same (through the tree entry) |
| `RUNFILES_MANIFEST_FILE` set by runfiles.bash in `multi*` (`$0.runfiles_manifest` if it exists, else `$0.runfiles/MANIFEST`) | `…/multi.bash.runfiles_manifest` | `…/multi.bash.runfiles/MANIFEST`: no `<exe>.runfiles_manifest` beside the tree entry's executable |
| tests: `BASH_SOURCE` (a runfiles path) siblings | found, found, missing (runfiles only) | the same (B15: the test's own execution root) |
| `gen_probe_test`: `readlink -f $0` siblings | resolves into the real `<OB>/execroot`: found ×3 | resolves into the test's execution root: found, found, missing |
| `sh_probe_test`/`typedoc_copy`: `readlink -f $0` | `<WS>/pkg/probe.sh` (missing ×3) | the same under tests and manifest lookups; under `run` the tree entry's hardlink |
| `bazel-bin/pkg/{typedoc_copy,gen_tool}` run directly | found ×3 | found ×3 (X) |
| manifest line, source file | `_main/pkg/probe.sh <WS>/pkg/probe.sh` | identical |
| manifest line, generated file | `_main/pkg/plain.txt <OB>/execroot/_main/bazel-out/k8-fastbuild/bin/pkg/plain.txt` | `_main/pkg/plain.txt <C>/actions/<K>/outputs/bazel-out/k8-fastbuild/bin/pkg/plain.txt` |
| manifest line, tree artifact | ONE line naming the directory, `<OB>/execroot/_main/bazel-out/…/docs-out` | one line, `<C>/actions/<K>/outputs/bazel-out/…/docs-out` |
| runfiles tree links | the same targets as the manifest | the same targets as the manifest |
| `bazel-bin/pkg/` | real files and directories; `typedoc_copy` a symlink to `<WS>/pkg/probe.sh`; `docs-out` a real tree | X: regular outputs hardlinks; `docs-out`, `typedoc_copy` and every `*.runfiles` symlinks into entries |

So the manifests already agree line for line except for the prefix of
generated targets; `run` and every manifest-based lookup miss what Bazel's
shared tree shows; `bazel-bin` paths (X) and tests (their own execution
root) already behave.

## 3. The native layout today

* **Action entries** (docs/HARDLINK_STAGING.md): each action's outputs at
  `<C>/actions/<K>/outputs/<exec path>`, files hardlinked from the CAS
  (`<C>/cas/<sha>-<mode>`), immutable, published by rename, shared by every
  worktree of the cache, collected by age/budget (docs/CACHE_GC.md).
* **The output tree X** (docs/INFO.md, crate::output_tree): per workspace
  (`<state>`, docs/WORKTREES.md). After the graph of every executing
  `build`/`test`/`run` (also after a reported action failure: the succeeded
  results), every output of the request is linked at its exec path: regular
  files as hardlinks (one inode with the entry and the CAS; symlink fallback
  on `EXDEV`/`EMLINK`), tree artifacts and symlink outputs as symlinks to
  the entry, each `<exe>.runfiles` directory as a symlink to the tree
  entry's directory. O(changed) through a record of directory stamps.
  Convenience symlinks (`bazel-bin`, …) point into X. X is never collected;
  `clean` empties it.
* **Runfiles** (docs/RUNFILES_TREES.md): SourceManifestAction
  (`Transform::RunfilesManifest`) and SymlinkTreeAction
  (`Transform::RunfilesTree`) are cached actions. Their targets are the
  inputs' *origins*: the workspace path of a source, the repository store
  path of an external file, the producer entry path of a generated file
  (`run_transform`, `origin`). Their keys frame those origins
  (`frame_runfiles_entries`), so a generated input whose producer key
  changed (any content change) rebuilds the manifest and the whole tree.
  The tree entry also holds a hardlink of the executable next to
  `<exe>.runfiles` (N36), and a hit re-checks the tree's link texts (not
  their targets) and that sibling.
* **`run`**: starts the tree entry's executable sibling; cwd the tree entry's
  `<exe>.runfiles/_main`; `BUILD_EXECROOT` the tree entry's `outputs/`.
* **Tests** (B15): a fresh execution root per test; generated runfiles are
  staged at their exec paths and the runfiles are symlinks to
  `<test execroot>/<exec path>`; no MANIFEST. Not affected by B101.
* **Tools in actions**: their runfiles are staged from the mapping (never
  the tree or the MANIFEST). Not affected.
* **Worktrees**: actions are shared; manifests and trees with a source file
  are per worktree already (their keys hold the workspace path; on ~/code 3
  of 689 oauth2token actions miss in a new worktree, docs/WORKTREES.md).
* **GC soundness** (docs/CACHE_GC.md "Soundness" 2) relies on runfiles
  transforms framing their producers' entry paths: a hit's links name
  entries the same command checked and marked.

## 4. Requirements

* **R1 reachability.** Every path a runfiles lookup yields — a manifest
  target, a tree link, `run`'s `$0`, `/proc/self/exe`, `$0.runfiles_manifest`
  — lies in a directory that holds what Bazel's would: the outputs the
  workspace built (at least this command's), at their exec paths.
* **R2 parity.** Manifest bytes and tree links equal genuine's after
  replacing `<OB>/execroot/_main` by X (sources and generated files; external
  repositories are a separate divergence, §6 phase 4); `run`'s `$0`, cwd and
  `BUILD_EXECROOT` likewise.
* **R3 sharing.** Every action but the runfiles manifests and trees stays
  shared across worktrees.
* **R4 concurrency.** Concurrent commands of one workspace and of several
  worktrees stay safe: no torn tree, and a `run` executes the outputs its
  own build published.
* **R5 GC.** Nothing a running command relies on is collected; programs
  started from X are no less robust than today.
* **R6 cost.** No O(all outputs) work in a no-op build at ~/code scale
  (~60k actions, ~850k output paths, 958 built runfiles trees).
* **R7 migration.** A one-time rebuild of manifests and trees is fine; older
  binaries sharing a cache keep working.

## 5. Options

### (a) X is the runfiles root (recommended)

Runfiles manifests, runfiles tree links and `run` name generated files at
`X/<exec path>` — exactly genuine's `<OB>/execroot/_main/<exec path>` with
the native output base. X already holds every output of the request,
published before `run` execs and before the command ends.

* **Targets**: in `run_transform`, a generated input's origin (below
  `<C>/actions/`) becomes `X.join(destination)` — the destination already is
  the exec path. Sources, external files and unresolved symlinks keep their
  targets.
* **Keys**: the manifest and tree keys frame X once, then per entry the
  runfiles path, the destination and its kind (generated / source origin /
  external origin / unresolved link text / empty) — no producer entry
  paths. A tree is rebuilt when its mapping changes, not when a runfile's
  content changes (X's republication carries the content), as in Bazel,
  whose SymlinkTreeAction and SourceManifestAction depend on paths only.
  The tree entry's executable sibling goes (`run` uses X), so the tree key
  holds no content at all.
* **`run`**: `$0` = `X/<exec path of the executable>`, cwd
  `X/<exe>.runfiles/_main`, `BUILD_EXECROOT` = X (genuine's three values);
  `--run_under=//label` likewise. `<exe>.runfiles_manifest` and
  `<exe>.repo_mapping` are now beside `$0`, so runfiles.bash exports
  genuine's `RUNFILES_MANIFEST_FILE`.
* **Parity**: manifests and tree links byte-identical to genuine's after
  replacing the output base (the repro's lines differ in nothing else).
  The corpus compares manifests by runfiles path only (`oss_corpus.py
  normalize_manifest` drops targets because they "always differ"); with (a)
  it can compare targets after replacing each tool's execution root and
  workspace by tokens (external repository targets excepted). No canary
  compares manifests; `tests/fixtures/runfiles_trees` normalizes the entry
  prefix to `<OUT>` and would normalize X the same way.
* **Concurrency, one workspace**: X is last-writer-wins, as genuine's
  execroot is across sequential commands (genuine never runs two commands of
  one output base at once; bazel-rs does). A program started by `run` sees
  later publications — so does genuine's, which releases the server lock
  when the client execs. What bazel-rs must add is genuine's guarantee
  *before* exec: a per-workspace **publication lock** (`<state>/execroot.lock`,
  flock) held exclusively by `output_tree::publish`, and by `run` from its
  publication until exec (close-on-exec, so the program never holds it);
  another command's publication waits that long (a note after a second). Two
  concurrent builds with different flags that map to the same output
  directory still alternate X's contents (genuine: impossible concurrently,
  the same sequentially).
* **Concurrency, worktrees**: each has its own X and its own manifest/tree
  entries (their keys frame X). Nothing shared changes.
* **GC**: X is never collected. Regular files there are hardlinks and
  survive their entry's collection; tree artifacts, symlink outputs and
  `<exe>.runfiles` are symlinks into entries and dangle after a collection
  until the next build republishes them — exactly today's `bazel-bin`
  behaviour, now also `run`'s (today `run`'s own paths are entries, which
  dangle the same way). Soundness argument 2 changes: a runfiles hit no
  longer names producer entries; its targets are X paths the command
  republishes from entries it checked and marked, and nothing reads a
  runfiles target during the graph (tests and tools stage from the mapping).
* **Cost**: X publication is unchanged (it already links every output of
  every request, O(changed)). Tree and manifest *rebuilds* drop to mapping
  changes: today an edited library rebuilds every tree whose closure it is
  in (N symlinks and a new entry each — each version of a tree stays in the
  cache until collected, N inodes per version); with (a) none. A new
  worktree rebuilds all its trees once (today only those with a source
  path: most of them). A tree with no workspace path (only generated and
  external entries, e.g. a generated executable with generated data) was
  shared across worktrees and no longer is (to be counted on ~/code). The
  lock costs one flock per publication. Expected on ~/code (958 built trees;
  measured in phase 1): no change in a no-op build; fewer tree rebuilds and
  fewer new cache inodes in incremental builds; no new links in X.
* **Migration**: new key framing tags (`runfiles-manifest-x1`,
  `runfiles-tree-x1`): old entries miss once and age out; older binaries keep
  their own keys and entries. Tests that normalize `<C>/actions/<K>/outputs`
  in manifests switch to X.
* **Failure modes**: X's publication can fail (it warns `the output tree
  below execroot/ is incomplete` and goes on); `run` must then fail with
  that error instead of starting a path that may be missing or stale. An X
  entry that fell back to a symlink (`EXDEV`, `EMLINK`) resolves into its
  entry, as `bazel-bin` does today.
* **Not covered**: an action or test that reads manifest *targets* during
  the graph sees X as the previous build published it (genuine's execroot
  is current) — none is known; tests and tools never get a MANIFEST
  natively. `realpath` into a tree artifact or through a symlink output still
  leaves X for the entry (phase 2/3). `--enable_runfiles=no` (manifest-only
  runfiles, the main manifest consumer) is covered: its targets are X's.

### (b) A shared layout inside the cache

One `bazel-out` for every worktree of the cache (`<C>/out/<cfg>/bin/...`)
cannot hold two worktrees' versions of one exec path: unsound with shared
caches. A per-workspace layout inside the cache *is* X (it lives in `<C>`
already), i.e. (a). A per-content layout (a directory per runfiles mapping,
or per request) is (c). A per-command snapshot of X
(`<C>/execroots/<digest of the request's outputs>`) costs O(outputs) per
command. Rejected; nothing remains of (b) but (a) or (c).

### (c) Per-runfiles-tree materialization ("mini execroot")

The manifest action's own entry materializes every generated runfile at its
exec path (`<C>/actions/<K manifest>/outputs/bazel-out/...`: hardlinks of the
blobs, tree artifacts as directories of hardlinks or as symlinks), writes
targets there, and the tree and `run` point there too (the manifest's key is
known when it executes, so it can name its own entry; the tree entry cannot
— its key depends on the manifest).

* **Parity**: targets `<C>/actions/<K>/outputs/bazel-out/...` as today, not
  genuine's shape. Siblings only among the runfiles of the same executable:
  the repro's `other.txt` (built, no runfile) stays missing where genuine
  finds it. Fixes the ~/code case (its sibling is a runfile).
* **Concurrency**: the best: immutable entries, nothing per workspace.
* **GC**: one unit; hardlinks survive.
* **Cost**: one hardlink per generated runfile per manifest *version*
  (plus directories), on top of today's symlinks; and versions keep
  multiplying, because the key still frames every producer (any content
  change rebuilds the materialization). For a rules_js-heavy tree with
  thousands of generated entries rebuilt on every edit, roughly doubles
  today's tree work and inode churn. Sharing across worktrees is kept only
  for trees without source paths (few).
* **Migration**: new entry layout and keys.

### (d) X as Bazel's execroot during the build

Publish into X as each action completes (Bazel writes there directly), so
manifest targets are current for consumers inside the graph too. Puts ~850k
link checks of a cold ~/code build on the critical path (link/unlink ~70 µs,
lstat 5–36 µs on this overlay under 16 jobs, docs/HARDLINK_STAGING.md) and
defeats the stamp record, whose directories settle only after the build.
No consumer needs it (above). Not now; revisit with (a)'s lock if one
appears.

### (e) Runfiles trees built in X (no tree entries)

As genuine: `X/<exe>.runfiles/` is a real directory of links into X, kept
up to date by comparing its MANIFEST (SymlinkTreeHelper's check), under the
publication lock; no tree entries in the shared cache at all. Gives the
physical cwd and `..` from inside the tree genuine gives, and trees that no
collection can touch. Costs a new non-cached transform with its own
up-to-date protocol and a per-workspace copy of every tree (genuine's cost
too; today the trees with a source path are per worktree anyway). A
refinement of (a), not an alternative: phase 3, if measurements or a case
ask for it.

### Comparison

| | (a) X root | (c) mini execroot | (d) X during build | (e) trees in X |
|---|---|---|---|---|
| ~/code case, run, manifest lookups | fixed | fixed | fixed | fixed |
| non-runfile siblings (genuine finds) | yes | no | yes | yes |
| manifest bytes = genuine (modulo output base) | yes | no | yes | yes |
| physical cwd = genuine | no (tree entry) | no | no | yes |
| in-graph readers of manifest targets | previous X | yes | yes | previous X |
| concurrent commands, one workspace | publication lock; like genuine after exec | immune | worse (mid-build) | lock |
| tree rebuilds | mapping changes | every content change | mapping | mapping |
| extra links/inodes | none | +1 hardlink per generated runfile per version | none | trees per workspace |
| change size | small (transforms, keys, run, lock) | medium | large | medium |

## 6. Recommendation and work plan

**(a)**, with the publication lock, in phases; each phase is one branch with
its genuine-captured fixture and the default suite.

**Phase 1 — B101** (the fix):

1. `run_transform` (crate::action): for `RunfilesManifest` and
   `RunfilesTree`, a generated input's target is `X.join(destination)`
   (X = crate::output_tree::execution_root(cache): the workspace's, or the
   explicit `--output_base`'s); sources, external files, unresolved links
   and empty files unchanged. The tree no longer links the executable sibling.
2. Keys (`frame_runfiles_entries` and the tree arm of the key): new tags;
   frame X, then per entry path, destination and kind; source and external
   origins as today (workspace and store paths); no producer paths; no
   sibling. Debug assertion: a runfiles transform's key never reads an
   input's content.
3. `run` (main.rs, crate::engine `RunRunfiles`): executable, cwd and
   `BUILD_EXECROOT` in X; the same for `--run_under=//label`; a failed X
   publication fails the `run`. Check `bind_runfiles_names`
   (docs/REPOSITORY_SIBLING_NAMES.md) still sees the tree (through X's
   link). `run` of a test keeps its own execution root.
4. The publication lock: `<state>/execroot.lock`; `output_tree::publish`
   takes it exclusive; `run` keeps it from its publication until exec
   (O_CLOEXEC); a waiting command prints a note after 1 s. `clean` takes it
   too (it already holds the output base lock exclusive).
5. Verify (and test) that X is published after a reported action failure
   and under `--keep_going` for the succeeded results.
6. Docs: RUNFILES_TREES.md ("Native layout and caching", the `run` bullets,
   the B15 note on `bazel run` and rules_js links), INFO.md (X is also the
   runfiles root), WORKTREES.md (manifests and trees are per worktree),
   CACHE_GC.md (soundness 2, "Running programs"), OSS_CORPUS.md B101.
7. Tests:
   * a genuine 9.3.1 capture `tests/fixtures/runfiles_shared_tree/`
     (capture.py + receipt) of the repro reduced to offline custom rules: a
     symlink-output executable (sh_binary's shape), a generated executable,
     a `declare_directory` and a generated file as data, a built
     non-runfile, a bash manifest-lookup launcher, a runfiles.bash-style
     `RUNFILES_MANIFEST_FILE` choice; recorded per case `$0`, BASH_SOURCE,
     `readlink -f`, cwd, `BUILD_EXECROOT`, sibling reads, manifest bytes, tree
     listing; normalized `<OB>/execroot/_main` and X to `<EXECROOT>`;
     `tests/runfiles_shared_tree.rs` replays it **exactly** (`run`,
     `bazel-bin`, manifest lookup; tests unchanged);
   * one workspace, two commands: a `run` whose program reads a sibling
     while another command publishes a different version of it (a test hook
     pausing between publication and exec) — the run sees its own version;
   * two worktrees sharing a cache, different contents at one exec path:
     each `run` sees its own; trees are per worktree, actions shared;
   * a content-only change of a data dependency: the tree and manifest are
     hits (no rebuild), `run` sees the new content;
   * `clean`, then `run`: republished; GC of the producer entries between two
     runs: hardlinked files survive, symlinked ones are republished;
   * updated normalizers of existing runfiles tests (`<OUT>` from X).
8. Corpus: `normalize_manifest` compares targets with each tool's execution
   root and workspace replaced (external targets normalized away) — an exact
   check where today there is none.
9. ~/code canary (subset per tree, as usual): the gazelle job's
   `typedoc_copy` via multirun reads `docs-out` (revert ~/code's workaround
   only in a private copy); a rules_js `bazel run`; warm no-op and one
   incremental build timed against 0.5.20, with the count of rebuilt
   runfiles trees (`BAZEL_RS_DUMP_ACTIONS`) and the cache's inode growth.

**Phase 2** — symlink outputs in X with genuine's link texts (a source
target's workspace path, a generated target's X path, B15's rule for tests),
so `readlink`/`realpath` of an `actions.symlink` output stay in X; `run`'s
`Running command line:` through the convenience symlinks (PathPrettyPrinter:
`bazel-bin/pkg/b`), closing the `running_line` mismatches of
tests/fixtures/runfiles_trees.

**Phase 3** (only if measured or asked for) — option (e) and/or tree
artifacts as real directories of hardlinks in X: physical cwd parity and
runfiles that no collection can dangle.

**Phase 4** (optional) — `<state>/external/<name>` links to the repository
store, so external targets read `<state>/external/<repo>/...` like genuine's
`<OB>/external/<repo>/...` and manifests become byte-identical modulo the
output base throughout.

## 7. Open questions

* Does anything consume manifest targets inside the graph (an action that
  takes `<exe>.runfiles_manifest` as an input and opens its targets)? None
  known; (a) gives such a reader the previous build's X. Phase 1 adds a
  debug-only audit to the corpus run: actions whose inputs include a
  runfiles manifest.
* How large is the per-worktree cost of trees without source files after
  (a)? Measure on ~/code (trees with no `<WS>` line in their manifest).
* Long-running `run` programs (~/code keeps `k9s`, telepresence) today run
  from immutable entries; with (a) a later build in the same workspace can
  change their runfiles in place, as with genuine. Worth a line in the
  release notes.
