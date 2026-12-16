//! The `--[no]batch` startup option (docs/BAZELRC.md, "Batch mode"):
//! bazel-rs never runs a server, so the option changes only what genuine
//! Bazel 9.3.1's console shows differently in batch mode — its server JVM's
//! `-Xverify:none` deprecation line after the client's own messages, the
//! batch `shutdown` warning, and a `--quiet` that no longer reaches the
//! server. Each case of tests/fixtures/startup_batch/reference_receipt.json
//! (captured from genuine by its capture.py) is replayed natively in the
//! receipt's order, in one workspace with one cache, and the consoles are
//! compared line by line after dropping what differs by design.
#![allow(clippy::disallowed_methods)] // test harness: starts processes directly (clippy.toml)

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
include!("support/explicit_modules.rs");

const JVM_WARNING: &str = "OpenJDK 64-Bit Server VM warning: Options -Xverify:none and -noverify were deprecated in JDK 13 and will likely be removed in a future release.";

/// Lines that differ by design: the progress display, the analysis counts
/// (genuine loads its built-in modules' packages; this test runs the
/// explicit-module profile), the elapsed time, the client's lifecycle
/// messages, which the native client never prints (docs/STARTUP_QUIET.md),
/// and native notes.
const DROPPED: &[&str] = &[
    "Computing main repo mapping",
    "Loading:",
    "Analyzing:",
    "INFO: Analyzed target",
    "INFO: Elapsed time",
    "Extracting Bazel installation",
    "Starting local Bazel server",
    // The native default memory cap's announcement.
    "bazel-rs: memory limit defaulted to ",
];

fn receipt() -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/startup_batch/reference_receipt.json");
    serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

/// Whether the case runs in batch mode: the last `--[no]batch` of the rc
/// file's `startup` lines and the command line.
fn batch(case: &Value) -> bool {
    let rc = case["rc"].as_str().unwrap_or_default();
    let mut args: Vec<String> = rc
        .lines()
        .filter_map(|line| line.strip_prefix("startup "))
        .flat_map(|rest| rest.split_whitespace().map(str::to_owned))
        .collect();
    args.extend(strings(&case["startup"]));
    args.iter().fold(false, |batch, arg| match arg.as_str() {
        "--batch" => true,
        "--nobatch" => false,
        _ => batch,
    })
}

/// The compared console lines. Errors are `ERROR: …` in genuine's server
/// and `[FATAL <time> <location>] …` in its client, `bazel-rs: …` natively.
/// In server mode a warm genuine server answers from memory (`1 process:
/// 1 internal.`) where bazel-rs reports its action cache hit: the process
/// summary is not compared there.
fn console(text: &str, ws: &Path, server: bool) -> Vec<String> {
    let text = text.replace(&ws.display().to_string(), "<WS>");
    text.lines()
        .filter(|line| !line.trim().is_empty() && !DROPPED.iter().any(|p| line.starts_with(p)))
        .filter(|line| {
            !(server
                && line.starts_with("INFO: ")
                && line
                    .split(' ')
                    .nth(2)
                    .is_some_and(|w| w.starts_with("process")))
        })
        .map(|line| {
            // `run`'s note: Bazel pretty-prints the path through the
            // convenience symlinks, bazel-rs prints its absolute path
            // (docs/RUNFILES_TREES.md, "Paired capture").
            for kind in ["Running", "Runnable"] {
                for prefix in ["INFO: ", "bazel-rs: "] {
                    if line.starts_with(&format!("{prefix}{kind} command line: ")) {
                        return format!("{kind} command line");
                    }
                }
            }
            if let Some(rest) = line.strip_prefix("bazel-rs: ") {
                return format!("ERROR: {rest}");
            }
            if let Some(rest) = line.strip_prefix("[FATAL ") {
                let (_, message) = rest.split_once("] ").unwrap();
                return format!("ERROR: {message}");
            }
            line.to_owned()
        })
        .collect()
}

fn temp(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in(test_temp::root())
        .unwrap()
}

#[test]
fn batch_consoles_match_genuine() {
    let receipt = receipt();
    let ws_dir = temp("startup-batch-");
    let state = temp("startup-batch-state-");
    let ws = ws_dir.path().to_path_buf();
    for (name, content) in receipt["workspace"].as_object().unwrap() {
        fs::write(ws.join(name), content.as_str().unwrap()).unwrap();
    }
    let home = state.path().join("home");
    let tmp = state.path().join("tmp");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&tmp).unwrap();
    let cache: PathBuf = state.path().join("cache");
    let mut failures = Vec::new();
    for case in receipt["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let rc_path = ws.join(".bazelrc");
        match case["rc"].as_str() {
            Some(rc) => fs::write(&rc_path, rc).unwrap(),
            None => {
                let _ = fs::remove_file(&rc_path);
            }
        }
        let command = strings(&case["command"]);
        let output = Command::new(TIMEOUT)
            .args(["--kill-after=5s", "600s", env!("CARGO_BIN_EXE_bazel-rs")])
            .args(["--nosystem_rc", "--nohome_rc"])
            .arg(format!("--cache-dir={}", cache.display()))
            .args(strings(&case["startup"]))
            .args(&command)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", &home)
            .env("TMPDIR", &tmp)
            .envs(
                case["env"]
                    .as_object()
                    .unwrap()
                    .iter()
                    .map(|(name, value)| (name, value.as_str().unwrap())),
            )
            .current_dir(&ws)
            .explicit_modules()
            .output()
            .unwrap();
        assert_ne!(output.status.code(), Some(124), "{name}: timed out");
        let stdout =
            String::from_utf8_lossy(&output.stdout).replace(&ws.display().to_string(), "<WS>");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let server = !batch(case);
        let expected = console(case["stderr"].as_str().unwrap(), &ws, server);
        let actual = console(&stderr, &ws, server);
        if expected != actual {
            failures.push(format!(
                "{name}: stderr\n  genuine: {expected:#?}\n  native:  {actual:#?}\n  raw native stderr:\n{stderr}"
            ));
        }
        // `version` and `help` print bazel-rs's own text (README.md).
        if !matches!(command[0].as_str(), "version" | "help")
            && stdout != case["stdout"].as_str().unwrap()
        {
            failures.push(format!("{name}: stdout {stdout:?}"));
        }
        if output.status.code() != case["exit_code"].as_i64().map(|code| code as i32) {
            failures.push(format!(
                "{name}: exit {:?}, genuine {}\n{stderr}",
                output.status.code(),
                case["exit_code"]
            ));
        }
        // The batch server's line is never dropped: exactly once in batch
        // mode (unless the client fails first), never otherwise.
        let jvm = stderr.lines().filter(|line| *line == JVM_WARNING).count();
        let genuine_jvm = case["stderr"]
            .as_str()
            .unwrap()
            .lines()
            .filter(|line| *line == JVM_WARNING)
            .count();
        if jvm != genuine_jvm {
            failures.push(format!("{name}: {jvm} JVM lines, genuine {genuine_jvm}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

#[test]
fn the_receipt_covers_batch_and_server_mode() {
    let receipt = receipt();
    let cases = receipt["cases"].as_array().unwrap();
    assert_eq!(receipt["schema"], "startup-batch-reference-receipt/v1");
    assert!(cases.iter().any(batch) && cases.iter().any(|case| !batch(case)));
    // Genuine: the line comes right after the client's messages, before
    // anything the command itself prints, and a quiet batch build is loud.
    let stderr = |name: &str| {
        cases.iter().find(|case| case["name"] == name).unwrap()["stderr"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(stderr("batch_ignored_rc_warnings").starts_with(&format!(
        "WARNING: Value of --bazelrc is ignored, since --ignore_all_rc_files is on.\n{JVM_WARNING}\n"
    )));
    assert!(stderr("batch_quiet_build").contains("INFO: Build completed successfully"));
    assert!(!stderr("nobatch_build").contains(JVM_WARNING));
}
