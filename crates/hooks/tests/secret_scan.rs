//! End-to-end tests for the pre-push secret scan against real git repos, with a
//! fake gitleaks script so they run where gitleaks is not installed. The fake
//! records its argv, prints the pinned version, and exits as scripted.

use git_hooks::secret_scan::{scan_push_with, PINNED_GITLEAKS_VERSION};
use hook_engine::FindingLevel;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

const ZEROS: &str = "0000000000000000000000000000000000000000";

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn repo() -> tempfile::TempDir {
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q", "-b", "main"]);
    fs::write(d.path().join("a"), "1").unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-qm", "one"]);
    d
}

/// A fake gitleaks. `version` is what `gitleaks version` prints; `exit` and
/// `stderr` are what the scan does. argv of the scan lands in `argv.txt`.
fn fake(dir: &Path, version: &str, exit: i32, stderr: &str) -> String {
    let path = dir.join("fake-gitleaks");
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = version ]; then echo {version}; exit 0; fi\n\
         echo \"$@\" > \"{}/argv.txt\"\necho '{stderr}' >&2\nexit {exit}\n",
        dir.display()
    );
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    path.display().to_string()
}

fn errors(f: &[hook_engine::PolicyFinding]) -> usize {
    f.iter().filter(|f| f.level == FindingLevel::Error).count()
}

#[test]
fn clean_scan_allows_and_scans_only_the_pushed_range() {
    let r = repo();
    let base = git(r.path(), &["rev-parse", "HEAD"]);
    fs::write(r.path().join("b"), "2").unwrap();
    git(r.path(), &["add", "."]);
    git(r.path(), &["commit", "-qm", "two"]);
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(
        tools.path(),
        PINNED_GITLEAKS_VERSION,
        0,
        "INF no leaks found",
    );

    let stdin = format!("refs/heads/main {tip} refs/heads/main {base}\n");
    let f = scan_push_with(
        &bin,
        r.path().to_str().unwrap(),
        Some("origin"),
        Some(&stdin),
    );
    assert_eq!(errors(&f), 0, "{f:?}");
    let argv = fs::read_to_string(tools.path().join("argv.txt")).unwrap();
    assert!(
        argv.contains(&format!("--log-opts {base}..{tip}")),
        "{argv}"
    );
    assert!(argv.contains("--redact"), "{argv}");
}

#[test]
fn new_branch_scans_what_no_remote_has() {
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    git(
        r.path(),
        &["remote", "add", "origin", "https://example.invalid/x.git"],
    );
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(tools.path(), PINNED_GITLEAKS_VERSION, 0, "INF ok");

    let stdin = format!("refs/heads/new {tip} refs/heads/new {ZEROS}\n");
    let f = scan_push_with(
        &bin,
        r.path().to_str().unwrap(),
        Some("origin"),
        Some(&stdin),
    );
    assert_eq!(errors(&f), 0, "{f:?}");
    let argv = fs::read_to_string(tools.path().join("argv.txt")).unwrap();
    assert!(
        argv.contains(&format!("--log-opts {tip} --not --remotes=origin")),
        "{argv}"
    );
}

#[test]
fn leaks_block_the_push() {
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(
        tools.path(),
        PINNED_GITLEAKS_VERSION,
        2,
        "WRN leaks found: 1",
    );

    let stdin = format!("refs/heads/x {tip} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(&bin, r.path().to_str().unwrap(), None, Some(&stdin));
    assert_eq!(errors(&f), 1);
    assert!(f[0]
        .suggestion
        .as_deref()
        .unwrap()
        .contains(".gitleaksignore"));
}

#[test]
fn missing_gitleaks_fails_closed() {
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let stdin = format!("refs/heads/x {tip} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(
        "/nonexistent/gitleaks",
        r.path().to_str().unwrap(),
        None,
        Some(&stdin),
    );
    assert_eq!(errors(&f), 1);
    assert!(f[0].message.contains("refusing to push unscanned"));
}

#[test]
fn wrong_version_fails_closed() {
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(tools.path(), "8.0.0", 0, "INF ok");
    let stdin = format!("refs/heads/x {tip} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(&bin, r.path().to_str().unwrap(), None, Some(&stdin));
    assert_eq!(errors(&f), 1);
}

#[test]
fn exit_zero_with_an_error_on_stderr_fails_closed() {
    // gitleaks 8.30.1 exits 0 when the underlying git log fails.
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(
        tools.path(),
        PINNED_GITLEAKS_VERSION,
        0,
        "10:00PM ERR [git] fatal: bad revision",
    );
    let stdin = format!("refs/heads/x {tip} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(&bin, r.path().to_str().unwrap(), None, Some(&stdin));
    assert_eq!(errors(&f), 1);
}

#[test]
fn tool_error_exit_fails_closed() {
    let r = repo();
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(tools.path(), PINNED_GITLEAKS_VERSION, 1, "FTL boom");
    let stdin = format!("refs/heads/x {tip} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(&bin, r.path().to_str().unwrap(), None, Some(&stdin));
    assert_eq!(errors(&f), 1);
}

#[test]
fn deleting_a_branch_needs_no_scan_even_without_gitleaks() {
    let r = repo();
    let stdin = format!(
        "(delete) {ZEROS} refs/heads/x {}\n",
        git(r.path(), &["rev-parse", "HEAD"])
    );
    let f = scan_push_with(
        "/nonexistent/gitleaks",
        r.path().to_str().unwrap(),
        None,
        Some(&stdin),
    );
    assert!(f.is_empty());
}

#[test]
fn unresolvable_remote_range_fails_closed_for_a_missing_tip() {
    let r = repo();
    let tools = tempfile::tempdir().unwrap();
    let bin = fake(tools.path(), PINNED_GITLEAKS_VERSION, 0, "INF ok");
    let bogus = "3333333333333333333333333333333333333333";
    let stdin = format!("refs/heads/x {bogus} refs/heads/x {ZEROS}\n");
    let f = scan_push_with(&bin, r.path().to_str().unwrap(), None, Some(&stdin));
    // Not a commit: warned, not silently passed as scanned.
    assert!(f.iter().any(|f| f.level == FindingLevel::Warn));
}

/// Real gitleaks, when installed: a planted token in the pushed commit blocks;
/// the same push passes once its fingerprint is in .gitleaksignore.
#[test]
fn real_gitleaks_blocks_then_ignorefile_allows() {
    let ok = Command::new("gitleaks").arg("version").output();
    let Ok(ok) = ok else {
        eprintln!("gitleaks not installed; skipping the real-binary test");
        return;
    };
    if String::from_utf8_lossy(&ok.stdout)
        .trim()
        .trim_start_matches('v')
        != PINNED_GITLEAKS_VERSION
    {
        eprintln!("gitleaks is not the pinned version; skipping the real-binary test");
        return;
    }
    let r = repo();
    let base = git(r.path(), &["rev-parse", "HEAD"]);
    // Built at runtime so no scanner sees a token in this source file.
    let token = format!("ghp_{}", "R7kP2mQx9ZtL4vB8nW3cYd6HfJ1sAe5UoGiX");
    fs::write(r.path().join("k.txt"), format!("token = \"{token}\"\n")).unwrap();
    git(r.path(), &["add", "."]);
    git(r.path(), &["commit", "-qm", "leak"]);
    let tip = git(r.path(), &["rev-parse", "HEAD"]);
    let stdin = format!("refs/heads/main {tip} refs/heads/main {base}\n");
    let root = r.path().to_str().unwrap();

    let f = scan_push_with("gitleaks", root, None, Some(&stdin));
    assert_eq!(errors(&f), 1, "{f:?}");
    assert!(!f[0].message.contains(&token), "secret must be redacted");

    fs::write(
        r.path().join(".gitleaksignore"),
        format!("{tip}:k.txt:github-pat:1\n"),
    )
    .unwrap();
    git(r.path(), &["add", "."]);
    git(r.path(), &["commit", "-qm", "ignore"]);
    let tip2 = git(r.path(), &["rev-parse", "HEAD"]);
    let stdin = format!("refs/heads/main {tip2} refs/heads/main {base}\n");
    let f = scan_push_with("gitleaks", root, None, Some(&stdin));
    assert_eq!(errors(&f), 0, "{f:?}");
}
