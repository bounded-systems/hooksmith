//! Pre-push secret scan: run gitleaks over only the commits being pushed.
//!
//! This is the push-time half of the secrets control. The PR-time half is the
//! `code-scan` lane in bounded-systems/ci-workflows, which runs the same pinned
//! gitleaks (v8.30.1) with the same defaults (`--redact`, `--exit-code 2`, the
//! repo's own `.gitleaks.toml`), so a push and a PR give the same answer.
//!
//! It lives in the host crate, not in `hook-engine`, because the engine is pure
//! (no I/O, WASM-portable) and this policy has to spawn `git` and `gitleaks`.
//!
//! Fail closed. Every way the scan can fail to run is an `Error` finding that
//! blocks the push: gitleaks missing, wrong version, a range git cannot
//! resolve, a non-0/2 exit, or any `ERR`/`FTL` line on stderr. The last one
//! matters: gitleaks 8.30.1 exits 0 ("no leaks found") when the underlying
//! `git log` fails, so the exit code alone cannot be trusted.
//!
//! Escape hatch for a false positive: commit the finding's fingerprint to the
//! repo's `.gitleaksignore`. That leaves a reviewable record in the PR. There is
//! deliberately no environment-variable skip.

use hook_engine::{FindingLevel, PolicyFinding};
use std::path::{Path, PathBuf};
use std::process::Command;

/// The gitleaks version the PR lane pins. A push must be scanned by the same one.
pub const PINNED_GITLEAKS_VERSION: &str = "8.30.1";

/// Overrides the gitleaks binary path (tests, or a machine where it is not on PATH).
pub const GITLEAKS_BIN_ENV: &str = "HOOKSMITH_GITLEAKS_BIN";

const ZEROS: &str = "0000000000000000000000000000000000000000";
const RULE: &str = "pre-push/secret-scan";

/// One `git log` range for gitleaks to scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanRange {
    /// The ref being pushed, for messages.
    pub remote_ref: String,
    /// The pushed tip.
    pub local_sha: String,
    /// What the remote already has, when it is a commit we hold locally.
    pub base: Option<String>,
}

/// Parse pre-push stdin (`<local ref> <local sha> <remote ref> <remote sha>`).
/// Deletions push no commits and are skipped. `have` says whether a commit
/// exists locally: a remote sha we do not hold (stale fetch) falls back to the
/// new-branch scan rather than an unresolvable range.
pub fn parse_ranges(stdin: &str, have: impl Fn(&str) -> bool) -> Vec<ScanRange> {
    stdin
        .lines()
        .filter_map(|line| {
            let p: Vec<&str> = line.split_whitespace().collect();
            if p.len() < 4 || p[1] == ZEROS {
                return None;
            }
            let base = (p[3] != ZEROS && have(p[3])).then(|| p[3].to_string());
            Some(ScanRange {
                remote_ref: p[2].to_string(),
                local_sha: p[1].to_string(),
                base,
            })
        })
        .collect()
}

/// The `--log-opts` value for a range. A new branch is scanned as "everything
/// reachable from the tip that no remote-tracking ref already has", which is
/// exactly the commits this push introduces. `remote` is the remote name when it
/// is configured; otherwise (push by URL) all remote-tracking refs are excluded.
pub fn log_opts(range: &ScanRange, remote: Option<&str>) -> String {
    match &range.base {
        Some(base) => format!("{base}..{}", range.local_sha),
        None => match remote {
            Some(r) => format!("{} --not --remotes={r}", range.local_sha),
            None => format!("{} --not --remotes", range.local_sha),
        },
    }
}

fn finding(level: FindingLevel, message: String, suggestion: Option<&str>) -> PolicyFinding {
    PolicyFinding {
        level,
        rule: RULE.to_string(),
        message,
        suggestion: suggestion.map(str::to_string),
        path: None,
    }
}

fn blocked(message: String, suggestion: &str) -> PolicyFinding {
    finding(FindingLevel::Error, message, Some(suggestion))
}

fn git(root: &Path, args: &[&str]) -> Option<std::process::Output> {
    Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .ok()
}

fn git_ok(root: &Path, args: &[&str]) -> bool {
    git(root, args).is_some_and(|o| o.status.success())
}

/// Scan every commit this push introduces. Returns findings; any `Error` blocks.
///
/// `remote` is git's first pre-push argument (remote name or URL).
pub fn scan_push(repo_root: &str, remote: Option<&str>, stdin: Option<&str>) -> Vec<PolicyFinding> {
    let bin = std::env::var(GITLEAKS_BIN_ENV).unwrap_or_else(|_| "gitleaks".to_string());
    scan_push_with(&bin, repo_root, remote, stdin)
}

/// [`scan_push`] with an explicit gitleaks binary.
pub fn scan_push_with(
    bin: &str,
    repo_root: &str,
    remote: Option<&str>,
    stdin: Option<&str>,
) -> Vec<PolicyFinding> {
    let Some(stdin) = stdin else {
        return Vec::new();
    };
    let root = match git(Path::new(repo_root), &["rev-parse", "--show-toplevel"]) {
        Some(o) if o.status.success() => {
            PathBuf::from(String::from_utf8_lossy(&o.stdout).trim().to_string())
        }
        _ => {
            return vec![blocked(
                format!("cannot resolve the repository at {repo_root}; refusing to push unscanned"),
                "Run the push from inside the repository",
            )]
        }
    };

    let ranges = parse_ranges(stdin, |sha| {
        git_ok(&root, &["cat-file", "-e", &format!("{sha}^{{commit}}")])
    });
    if ranges.is_empty() {
        return Vec::new();
    }

    if let Some(f) = check_gitleaks(bin) {
        return vec![f];
    }

    let remote_name =
        remote.filter(|r| git_ok(&root, &["config", "--get", &format!("remote.{r}.url")]));
    let config = root.join(".gitleaks.toml");

    let mut out = Vec::new();
    for range in &ranges {
        // A tip that is not a commit (e.g. a tag on a blob) has nothing to scan.
        if !git_ok(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{}^{{commit}}", range.local_sha),
            ],
        ) {
            out.push(finding(
                FindingLevel::Warn,
                format!(
                    "{} does not point at a commit; nothing to scan",
                    range.remote_ref
                ),
                None,
            ));
            continue;
        }
        let opts = log_opts(range, remote_name);
        // Resolve the range ourselves first: see the module docs on exit code 0.
        let mut rl: Vec<&str> = vec!["rev-list", "--quiet"];
        rl.extend(opts.split_whitespace());
        if !git_ok(&root, &rl) {
            out.push(blocked(
                format!(
                    "cannot resolve commits to scan for {} ({opts}); refusing to push unscanned",
                    range.remote_ref
                ),
                "Fetch the remote and retry",
            ));
            continue;
        }
        out.extend(run_gitleaks(bin, &root, &config, &opts, &range.remote_ref));
    }
    out
}

/// The whole pre-push verdict: the engine's policies plus the secret scan.
/// Both the `pre-push` hook binary and `hooksmith evaluate --hook pre-push` call this.
pub fn evaluate_pre_push(
    args: &[String],
    stdin: Option<&str>,
    env: &[(String, String)],
    repo_root: &str,
) -> hook_engine::EvalResult {
    let mut result = hook_engine::evaluate_impl_raw("pre-push", args, stdin, env, repo_root);
    let mut findings = std::mem::take(&mut result.findings);
    findings.extend(scan_push(
        repo_root,
        args.first().map(String::as_str),
        stdin,
    ));
    hook_engine::finalize("pre-push", findings)
}

/// `None` when `bin` is the pinned gitleaks; otherwise the blocking finding.
fn check_gitleaks(bin: &str) -> Option<PolicyFinding> {
    let out = match Command::new(bin).arg("version").output() {
        Ok(o) => o,
        Err(e) => {
            return Some(blocked(
                format!("gitleaks ({bin}) could not be run: {e}; refusing to push unscanned"),
                &format!("Install gitleaks v{PINNED_GITLEAKS_VERSION} (the version the PR code-scan lane pins)"),
            ))
        }
    };
    let got = String::from_utf8_lossy(&out.stdout);
    let got = got.trim().trim_start_matches('v');
    if !out.status.success() || got != PINNED_GITLEAKS_VERSION {
        return Some(blocked(
            format!("gitleaks is '{got}', the pinned version is {PINNED_GITLEAKS_VERSION}; refusing to push unscanned"),
            &format!("Install gitleaks v{PINNED_GITLEAKS_VERSION} so a push and a PR give the same answer"),
        ));
    }
    None
}

fn run_gitleaks(
    bin: &str,
    root: &Path,
    config: &Path,
    opts: &str,
    remote_ref: &str,
) -> Vec<PolicyFinding> {
    let mut cmd = Command::new(bin);
    cmd.args([
        "git",
        "--no-banner",
        "--redact",
        "--verbose",
        "--exit-code",
        "2",
        "--log-opts",
        opts,
    ])
    .arg("--gitleaks-ignore-path")
    .arg(root);
    if config.is_file() {
        cmd.arg("--config").arg(config);
    }
    cmd.arg(root);
    let out = match cmd.output() {
        Ok(o) => o,
        Err(e) => {
            return vec![blocked(
                format!("gitleaks failed to start: {e}; refusing to push unscanned"),
                "Check the gitleaks install",
            )]
        }
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let code = out.status.code();
    let tool_error = stderr
        .lines()
        .any(|l| l.contains(" ERR ") || l.contains(" FTL "));

    match code {
        Some(2) => {
            // Findings are already redacted by --redact.
            let report: String = stdout.lines().chain(stderr.lines()).filter(|l| !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
            vec![blocked(
                format!("gitleaks found secret(s) in the commits pushed to {remote_ref}:\n{report}"),
                "Remove the secret, rotate it, and rewrite the commit. For a false positive, add its Fingerprint to .gitleaksignore and commit that file",
            )]
        }
        Some(0) if !tool_error => Vec::new(),
        _ => vec![blocked(
            format!("gitleaks did not complete cleanly (exit {code:?}) for {remote_ref}; refusing to push unscanned:\n{}", stderr.trim()),
            "Fix the gitleaks error above and retry",
        )],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "1111111111111111111111111111111111111111";
    const B: &str = "2222222222222222222222222222222222222222";

    #[test]
    fn update_ranges_from_remote_sha_when_held() {
        let r = parse_ranges(&format!("refs/heads/x {A} refs/heads/x {B}\n"), |_| true);
        assert_eq!(r.len(), 1);
        assert_eq!(log_opts(&r[0], Some("origin")), format!("{B}..{A}"));
    }

    #[test]
    fn new_branch_excludes_what_the_remote_has() {
        let r = parse_ranges(&format!("refs/heads/x {A} refs/heads/x {ZEROS}\n"), |_| {
            true
        });
        assert_eq!(
            log_opts(&r[0], Some("origin")),
            format!("{A} --not --remotes=origin")
        );
        assert_eq!(log_opts(&r[0], None), format!("{A} --not --remotes"));
    }

    #[test]
    fn unknown_remote_sha_falls_back_to_new_branch_scan() {
        let r = parse_ranges(&format!("refs/heads/x {A} refs/heads/x {B}\n"), |_| false);
        assert_eq!(r[0].base, None);
    }

    #[test]
    fn deletes_and_short_lines_are_skipped() {
        let s = format!("(delete) {ZEROS} refs/heads/x {B}\nbogus\n");
        assert!(parse_ranges(&s, |_| true).is_empty());
    }
}
