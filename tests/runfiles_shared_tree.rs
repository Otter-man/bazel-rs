//! B101 (docs/RUNFILES_SHARED_TREE.md, phase 1): runfiles manifests name a
//! published output at its exec path in the workspace's output tree X
//! (`<state>/execroot/_main`, genuine's `<output_base>/execroot/_main`), and
//! `run` starts the executable there, so a program finds the other outputs
//! beside a path it resolved — `dirname BASH_SOURCE`, `dirname readlink -f
//! $0`, a manifest lookup (rules_multirun's) — as under Bazel.
//!
//! `runs_and_manifests_match_genuine` replays
//! tests/fixtures/runfiles_shared_tree/reference_receipt.json (genuine 9.3.1,
//! its capture.py) exactly; the other tests are native: the publication lock
//! between `run`'s last publication and its exec, workspaces sharing a cache,
//! `clean` then `run`.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};
include!("support/explicit_modules.rs");
include!("support/module_archives.rs");

fn fixture() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/runfiles_shared_tree")
}

fn copy_tree(from: &Path, to: &Path) {
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            fs::create_dir_all(&target).unwrap();
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A copy of the fixture workspace with a private HOME and TMPDIR; the
/// cache is given per command (workspaces may share one).
struct Workspace {
    _root: tempfile::TempDir,
    ws: PathBuf,
    home: PathBuf,
    tmp: PathBuf,
}

impl Workspace {
    fn new() -> Self {
        let root = tempfile::Builder::new()
            .prefix("runfiles-shared-tree-")
            .tempdir_in(test_temp::root())
            .unwrap();
        let base = fs::canonicalize(root.path()).unwrap();
        let ws = base.join("ws");
        fs::create_dir_all(&ws).unwrap();
        copy_tree(&fixture().join("workspace"), &ws);
        let (home, tmp) = (base.join("home"), base.join("tmp"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&tmp).unwrap();
        Self {
            _root: root,
            ws,
            home,
            tmp,
        }
    }

    fn file(&self, name: &str, text: &str) {
        let path = self.ws.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn command(&self, cache: &Path, args: &[&str]) -> Command {
        self.command_in(cache, &with_explicit_modules(args))
    }

    /// The default profile (the built-in modules, from the offline fixture
    /// registry and the seeded archives): exec-configuration data needs
    /// `@bazel_tools`' host platform.
    fn builtin(&self, cache: &Path, args: &[&str]) -> Output {
        seed_module_archives(cache, TOOLCHAIN_CLOSURE_ARCHIVES);
        let mut args = with_builtin_registry(args);
        args.push("--repository_disable_download".to_owned());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let output = self.command_in(cache, &args).output().unwrap();
        assert_ne!(output.status.code(), Some(124), "timed out: {args:?}");
        output
    }

    fn command_in(&self, cache: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(TIMEOUT);
        command
            .args(["--kill-after=5s", "600s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--ignore_all_rc_files"])
            .arg(format!("--cache-dir={}", cache.display()))
            .args(args)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &self.home)
            .env("TMPDIR", &self.tmp)
            .env("BAZEL_RS_MAX_MEMORY_MB", "4096")
            .current_dir(&self.ws);
        command
    }

    fn run(&self, cache: &Path, args: &[&str]) -> Output {
        let output = self.command(cache, args).output().unwrap();
        assert_ne!(output.status.code(), Some(124), "timed out: {args:?}");
        output
    }

    fn ok(&self, cache: &Path, args: &[&str]) -> String {
        let output = self.run(cache, args);
        assert!(output.status.success(), "{args:?}: {}", stderr(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn execution_root(&self, cache: &Path) -> PathBuf {
        PathBuf::from(self.ok(cache, &["info", "execution_root"]).trim())
    }
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

#[test]
fn runs_and_manifests_match_genuine() {
    let receipt: Value = serde_json::from_str(
        &fs::read_to_string(fixture().join("reference_receipt.json")).unwrap(),
    )
    .unwrap();
    let ws = Workspace::new();
    let cache = ws.tmp.join("cache");
    let build = ws.builtin(&cache, &["build", "--lockfile_mode=off", "//pkg:all"]);
    assert!(build.status.success(), "{}", stderr(&build));
    let x = ws.execution_root(&cache);
    let normalize = |text: &str| {
        text.replace(&x.display().to_string(), "<EXECROOT>")
            .replace(&ws.ws.display().to_string(), "<WS>")
    };
    let mut failures = Vec::new();
    assert_eq!(
        receipt["schema"],
        "runfiles-shared-tree-reference-receipt/v2"
    );
    for (name, expected) in receipt["runs"].as_object().unwrap() {
        let mut args = vec!["run", "--lockfile_mode=off"];
        args.extend(
            expected["args"]
                .as_array()
                .unwrap()
                .iter()
                .map(|arg| arg.as_str().unwrap()),
        );
        let output = ws.builtin(&cache, &args);
        let stdout = normalize(&String::from_utf8_lossy(&output.stdout));
        if output.status.code() != expected["exit_code"].as_i64().map(|code| code as i32)
            || stdout != expected["stdout"].as_str().unwrap()
        {
            failures.push(format!(
                "run {name}: exit {:?}\n  genuine:\n{}\n  native:\n{stdout}\n{}",
                output.status.code(),
                expected["stdout"].as_str().unwrap(),
                stderr(&output)
            ));
        }
    }
    for (name, expected) in receipt["manifests"].as_object().unwrap() {
        let path = x.join("bazel-out/k8-fastbuild/bin").join(name);
        let text = normalize(&fs::read_to_string(&path).unwrap());
        if text != expected.as_str().unwrap() {
            failures.push(format!(
                "{name}:\n  genuine:\n{}\n  native:\n{text}",
                expected.as_str().unwrap()
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A tool whose runfile `val.txt` holds `--action_env=V=...`: two commands
/// with different values write different contents at one exec path (the
/// option is in the action key, not in the output directory's name).
const CONC_DEFS: &str = r#"def _val(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    ctx.actions.run_shell(
        outputs = [out],
        command = "echo \"$V\" > " + out.path,
        use_default_shell_env = True,
    )
    return [DefaultInfo(files = depset([out]))]

val = rule(implementation = _val)
"#;

const CONC_BUILD: &str = r#"load("//pkg:defs.bzl", "gen_exe")
load(":defs.bzl", "val")

val(name = "val")

gen_exe(name = "tool", src = "tool.sh", data = [":val"])
"#;

const CONC_TOOL: &str = "#!/bin/bash\ncat \"$(dirname \"$0\")/val.txt\"\n";

fn conc(ws: &Workspace) {
    ws.file("conc/defs.bzl", CONC_DEFS);
    ws.file("conc/BUILD.bazel", CONC_BUILD);
    ws.file("conc/tool.sh", CONC_TOOL);
}

fn wait_for(path: &Path) {
    let start = Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed() < Duration::from_secs(300),
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// `run` with the test hook BAZEL_RS_TEST_RUN_PAUSE=<dir>: after its build
/// it writes `<dir>/waiting` and waits for `<dir>/go`, links its outputs
/// again under the publication lock, writes `<dir>/locked` and waits for
/// `<dir>/release` before it execs.
fn paused_run(ws: &Workspace, cache: &Path, pause: &Path, action_env: &str) -> Child {
    fs::create_dir_all(pause).unwrap();
    ws.command(
        cache,
        &["run", &format!("--action_env={action_env}"), "//conc:tool"],
    )
    .env("BAZEL_RS_TEST_RUN_PAUSE", pause)
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap()
}

#[test]
fn run_links_its_own_outputs_again_and_holds_them_until_exec() {
    let ws = Workspace::new();
    conc(&ws);
    let cache = ws.tmp.join("cache");
    let x = ws.execution_root(&cache);
    let val = x.join("bazel-out/k8-fastbuild/bin/conc/val.txt");
    // Another command publishes another version between the run's build and
    // its exec: the run puts its own back.
    let pause = ws.tmp.join("pause");
    let run = paused_run(&ws, &cache, &pause, "V=one");
    // The run built and published (its first publication), then waits.
    wait_for(&pause.join("waiting"));
    assert_eq!(fs::read_to_string(&val).unwrap(), "one\n");
    ws.ok(&cache, &["build", "--action_env=V=two", "//conc:tool"]);
    assert_eq!(fs::read_to_string(&val).unwrap(), "two\n");
    fs::write(pause.join("go"), "").unwrap();
    wait_for(&pause.join("locked"));
    assert_eq!(fs::read_to_string(&val).unwrap(), "one\n");
    fs::write(pause.join("release"), "").unwrap();
    let run = run.wait_with_output().unwrap();
    assert!(run.status.success(), "{}", stderr(&run));
    assert_eq!(String::from_utf8_lossy(&run.stdout), "one\n");
    // While a run holds the lock (between its last publication and its
    // exec), another command's publication waits, and says so after a
    // second. (What the program reads once both go on is a race, as in
    // genuine after its client execs.)
    let pause = ws.tmp.join("pause2");
    let run = paused_run(&ws, &cache, &pause, "V=one");
    wait_for(&pause.join("waiting"));
    fs::write(pause.join("go"), "").unwrap();
    wait_for(&pause.join("locked"));
    let mut other = ws
        .command(&cache, &["build", "--action_env=V=three", "//conc:tool"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_millis(2500));
    assert_eq!(
        other.try_wait().unwrap(),
        None,
        "the other build did not wait"
    );
    assert_eq!(fs::read_to_string(&val).unwrap(), "one\n");
    fs::write(pause.join("release"), "").unwrap();
    let run = run.wait_with_output().unwrap();
    assert!(run.status.success(), "{}", stderr(&run));
    let other = other.wait_with_output().unwrap();
    assert!(other.status.success(), "{}", stderr(&other));
    assert!(
        stderr(&other).contains(
            "bazel-rs: waiting for another command of this workspace to finish linking its output tree"
        ),
        "{}",
        stderr(&other)
    );
    assert_eq!(fs::read_to_string(&val).unwrap(), "three\n");
}

/// Two workspaces sharing one cache (git worktrees do, docs/WORKTREES.md):
/// each manifest names its own output tree, each `run` reads its own
/// version.
#[test]
fn workspaces_sharing_a_cache_name_their_own_output_trees() {
    let (a, b) = (Workspace::new(), Workspace::new());
    conc(&a);
    conc(&b);
    let cache = a.tmp.join("shared-cache");
    let (xa, xb) = (a.execution_root(&cache), b.execution_root(&cache));
    assert_ne!(xa, xb);
    assert_eq!(
        a.ok(&cache, &["run", "--action_env=V=a", "//conc:tool"]),
        "a\n"
    );
    assert_eq!(
        b.ok(&cache, &["run", "--action_env=V=b", "//conc:tool"]),
        "b\n"
    );
    assert_eq!(
        a.ok(&cache, &["run", "--action_env=V=a", "//conc:tool"]),
        "a\n"
    );
    let manifest = |x: &Path| {
        fs::read_to_string(x.join("bazel-out/k8-fastbuild/bin/conc/tool.runfiles_manifest"))
            .unwrap()
    };
    let (ma, mb) = (manifest(&xa), manifest(&xb));
    assert!(
        ma.contains(&format!("_main/conc/val.txt {}/bazel-out/", xa.display())),
        "{ma}"
    );
    assert!(
        mb.contains(&format!("_main/conc/val.txt {}/bazel-out/", xb.display())),
        "{mb}"
    );
}

/// After its last publication `run` checks that the output tree holds its
/// own executable: another command's file there (here put in place while
/// the run waits after the relink, as a relink whose source was collected
/// would leave it) fails the run with an error; the program never starts.
#[test]
fn a_run_never_starts_another_commands_program() {
    let ws = Workspace::new();
    conc(&ws);
    let cache = ws.tmp.join("cache");
    let x = ws.execution_root(&cache);
    let tool = x.join("bazel-out/k8-fastbuild/bin/conc/tool");
    let pause = ws.tmp.join("pause");
    let run = paused_run(&ws, &cache, &pause, "V=one");
    wait_for(&pause.join("waiting"));
    fs::write(pause.join("go"), "").unwrap();
    wait_for(&pause.join("locked"));
    fs::remove_file(&tool).unwrap();
    fs::write(&tool, "#!/bin/sh\necho another-commands-program\n").unwrap();
    fs::set_permissions(&tool, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    fs::write(pause.join("release"), "").unwrap();
    let run = run.wait_with_output().unwrap();
    assert_eq!(run.status.code(), Some(1), "{}", stderr(&run));
    assert!(
        run.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&run.stdout)
    );
    assert!(
        stderr(&run).contains("cannot run: the output tree does not hold this run's executable"),
        "{}",
        stderr(&run)
    );
    // The next run links its own again.
    assert_eq!(
        ws.ok(&cache, &["run", "--action_env=V=one", "//conc:tool"]),
        "one\n"
    );
}

const NESTED: &str = r#"#!/bin/bash
# A program that builds in its own workspace while `run` started it.
cd "$BUILD_WORKSPACE_DIRECTORY" || exit 1
"$NESTED_BAZEL_RS" --ignore_all_rc_files --cache-dir="$NESTED_CACHE" build --experimental-builtin-modules=false //pkg:plain > nested.log 2>&1 && echo nested-build-ok
"#;

/// A program started by `run` that runs `bazel-rs build` in the same
/// workspace: the publication lock was released by the exec (and the output
/// base and cache locks are shared), so the nested build neither waits nor
/// hangs.
#[test]
fn a_run_program_can_build_in_its_own_workspace() {
    let ws = Workspace::new();
    conc(&ws);
    ws.file("conc/nested.sh", NESTED);
    ws.file(
        "conc/BUILD.bazel",
        &format!("{CONC_BUILD}\ngen_exe(name = \"nested\", src = \"nested.sh\")\n"),
    );
    let cache = ws.tmp.join("cache");
    let output = Command::new(TIMEOUT)
        .args(["--kill-after=5s", "120s", env!("CARGO_BIN_EXE_bazel-rs")])
        .args(["--ignore_all_rc_files"])
        .arg(format!("--cache-dir={}", cache.display()))
        .args(with_explicit_modules(&["run", "//conc:nested"]))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", &ws.home)
        .env("TMPDIR", &ws.tmp)
        .env("BAZEL_RS_MAX_MEMORY_MB", "4096")
        .env("NESTED_BAZEL_RS", env!("CARGO_BIN_EXE_bazel-rs"))
        .env("NESTED_CACHE", &cache)
        .current_dir(&ws.ws)
        .output()
        .unwrap();
    assert_ne!(output.status.code(), Some(124), "the nested build hung");
    let log = fs::read_to_string(ws.ws.join("nested.log")).unwrap_or_default();
    assert!(output.status.success(), "{}\n{log}", stderr(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "nested-build-ok\n",
        "{log}"
    );
    assert!(!log.contains("waiting for another command"), "{log}");
}

/// `clean` empties the output tree; the next `run` publishes it again (its
/// manifest is a cache hit naming the same paths).
#[test]
fn clean_then_run_finds_the_siblings_again() {
    let ws = Workspace::new();
    let cache = ws.tmp.join("cache");
    let first = ws.ok(&cache, &["run", "//pkg:gen_tool"]);
    assert!(
        first.contains("bash_source: docs-out=docs-readme plain=plain-generated"),
        "{first}"
    );
    ws.ok(&cache, &["clean"]);
    let x = ws.execution_root(&cache);
    assert!(!x.join("bazel-out").exists());
    let again = ws.ok(&cache, &["run", "//pkg:gen_tool"]);
    assert!(
        again.contains("bash_source: docs-out=docs-readme plain=plain-generated"),
        "{again}"
    );
    assert!(
        again.contains("readlink: docs-out=docs-readme plain=plain-generated"),
        "{again}"
    );
}

const AUDIT_DEFS: &str = r#"def _lines(ctx):
    out = ctx.actions.declare_file(ctx.label.name + ".txt")
    manifest = ctx.attr.tool[DefaultInfo].files_to_run.runfiles_manifest
    ctx.actions.run_shell(
        outputs = [out],
        inputs = [manifest],
        command = "cut -d' ' -f1 %s > %s" % (manifest.path, out.path),
        mnemonic = "ManifestLines",
    )
    return [DefaultInfo(files = depset([out]))]

lines = rule(implementation = _lines, attrs = {"tool": attr.label(executable = True, cfg = "target")})
"#;

/// The B101 audit: BAZEL_RS_AUDIT_MANIFEST_READERS=1 lists every spawn that
/// takes a runfiles manifest as an input (whose targets are output tree
/// paths linked after the graph); a tool's own runfiles never are.
#[test]
fn the_manifest_reader_audit_lists_spawns_taking_a_manifest() {
    let ws = Workspace::new();
    ws.file("audit/defs.bzl", AUDIT_DEFS);
    ws.file(
        "audit/BUILD.bazel",
        "load(\":defs.bzl\", \"lines\")\nlines(name = \"lines\", tool = \"//pkg:gen_tool\")\n",
    );
    let cache = ws.tmp.join("cache");
    let output = ws
        .command(&cache, &["build", "//audit:lines", "//pkg:gen_tool"])
        .env("BAZEL_RS_AUDIT_MANIFEST_READERS", "1")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let audit: Vec<String> = stderr(&output)
        .lines()
        .filter(|line| line.starts_with("bazel-rs: audit: "))
        .map(str::to_owned)
        .collect();
    assert_eq!(
        audit,
        [
            "bazel-rs: audit: action //audit:lines#0 (ManifestLines) takes the runfiles manifest bazel-out/k8-fastbuild/bin/pkg/gen_tool.runfiles/MANIFEST as an input"
        ],
        "{}",
        stderr(&output)
    );
    assert_eq!(
        fs::read_to_string(
            ws.execution_root(&cache)
                .join("bazel-out/k8-fastbuild/bin/audit/lines.txt")
        )
        .unwrap(),
        "_main/pkg/docs-out\n_main/pkg/gen_tool\n_main/pkg/plain.txt\n_main/pkg/probe.sh\n_repo_mapping\n"
    );
}
