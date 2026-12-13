use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use regex::Regex;
use serde_json::Value;
use uuid::Uuid;

struct TempDirGuard(PathBuf);

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn collect_dir_files(root: &Path, dir: &Path, out: &mut BTreeSet<String>) {
    if !dir.is_dir() {
        return;
    }
    let entries = fs::read_dir(dir).expect("failed to read directory during hygiene walk");
    for entry in entries {
        let entry = entry.expect("failed to read directory entry");
        let path = entry.path();
        if path.is_dir() {
            let name = entry.file_name();
            if name == "target" || name == ".git" {
                continue;
            }
            collect_dir_files(root, &path, out);
        } else if path.is_file() {
            let rel = path
                .strip_prefix(root)
                .expect("walked path must be under repo root")
                .to_string_lossy()
                .replace('\\', "/");
            out.insert(rel);
        }
    }
}

fn collect_repo_files(repo_root: &Path) -> BTreeSet<String> {
    let mut files = BTreeSet::new();

    if repo_root.join(".git").exists() {
        let out = Command::new("git")
            .arg("ls-files")
            .current_dir(repo_root)
            .output()
            .expect("failed to execute git ls-files");
        assert!(
            out.status.success(),
            "git ls-files failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if repo_root.join(trimmed).is_file() {
                files.insert(trimmed.replace('\\', "/"));
            }
        }
    }

    for subdir in ["src", "tests", "docs", "deploy", ".github", ".agents"] {
        collect_dir_files(repo_root, &repo_root.join(subdir), &mut files);
    }

    files
}

fn build_forbidden_patterns() -> Vec<(&'static str, Regex)> {
    let specs: Vec<(&'static str, String)> = vec![
        (
            "PKB task/note ID",
            r"(?i)\b(?:zotmcp|task|brain|pkb|note|memo|inbox)[-_][0-9a-f]{8}\b".to_string(),
        ),
        (
            "internal PKB URL",
            concat!("(?i)(?:https?://p", "kb(?::\\d+)?|\\bp", "kb://)").to_string(),
        ),
        (
            "session/conversation UUID",
            r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b".to_string(),
        ),
        (
            "private domain",
            concat!(
                "(?i)(?:su",
                "zor\\.",
                "com|o",
                "tel\\.su",
                "zor|https?://[a-z0-9.-]+\\.(?:internal|local)\\b)"
            )
            .to_string(),
        ),
        (
            "internal crew/agent/legacy framework identifier",
            concat!(
                "(?i)(?:\\b(?:academic",
                "ops|ao",
                "ps|ao",
                "ps[-_]?pr[-_]?bot|pole",
                "cat|face[-_ ]i",
                "da|sub[-_ ]i",
                "da|but",
                "ter",
                "milk)\\b|\\bc",
                "rew:[a-z0-9_-]+)"
            )
            .to_string(),
        ),
        (
            "personal workstation path",
            concat!("(?:/", "ho", "me/|/", "Use", "rs/)[A-Za-z0-9._-]+").to_string(),
        ),
        (
            "hardcoded cloud bucket or project registry",
            concat!(
                "(?i)(?:\\bgs://[A-Za-z0-9._-]+|pkg\\.dev/[A-Za-z0-9._-]+/[A-Za-z0-9._-]+|pro",
                "social-(?:443205|dev))"
            )
            .to_string(),
        ),
    ];

    specs
        .into_iter()
        .map(|(label, pat)| {
            let re = Regex::new(&pat).expect("hygiene regex must compile");
            (label, re)
        })
        .collect()
}

fn scan_text(
    label: &str,
    text: &str,
    patterns: &[(&'static str, Regex)],
    findings: &mut Vec<String>,
) {
    for (idx, line) in text.lines().enumerate() {
        for (kind, re) in patterns {
            if let Some(m) = re.find(line) {
                findings.push(format!(
                    "{label}:{} matched {kind} ({:?})",
                    idx + 1,
                    m.as_str()
                ));
            }
        }
    }
}

#[test]
fn repo_public_hygiene_and_zero_legacy_python() {
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = collect_repo_files(repo_root);
    assert!(
        !files.is_empty(),
        "expected non-empty repository file set under {}",
        repo_root.display()
    );

    let mut legacy_hits = Vec::new();
    for rel in &files {
        let p = Path::new(rel);
        let ext = p.extension().and_then(|s| s.to_str()).unwrap_or("");
        let name = p.file_name().and_then(|s| s.to_str()).unwrap_or("");

        let is_legacy_ext = matches!(ext, "py" | "pyc" | "pyo" | "pyd" | "ipynb");
        let is_legacy_name = matches!(
            name,
            "pyproject.toml"
                | "uv.lock"
                | "setup.py"
                | "setup.cfg"
                | "requirements.txt"
                | "Pipfile"
                | ".pre-commit-config.yaml"
                | "dprint.json"
        );
        let is_legacy_dir = rel.starts_with("scripts/")
            || rel.starts_with("src/zotmcp/")
            || rel.starts_with("src/tests/")
            || rel.starts_with("examples/")
            || rel.starts_with("templates/")
            || rel.starts_with("data/sessions/")
            || rel.contains("__pycache__")
            || rel.contains(".pytest_cache")
            || rel.contains(".venv");

        if is_legacy_ext || is_legacy_name || is_legacy_dir {
            legacy_hits.push(rel.clone());
        }
    }
    assert!(
        legacy_hits.is_empty(),
        "legacy Python/config files still present: {legacy_hits:#?}"
    );

    let patterns = build_forbidden_patterns();
    let mut hygiene_findings = Vec::new();

    for rel in &files {
        let full_path = repo_root.join(rel);
        let Ok(bytes) = fs::read(&full_path) else {
            continue;
        };
        let Ok(content) = String::from_utf8(bytes) else {
            continue;
        };
        scan_text(rel, &content, &patterns, &mut hygiene_findings);
    }

    if repo_root.join(".git").exists() {
        let branch_out = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "HEAD"])
            .current_dir(repo_root)
            .output()
            .expect("failed to inspect current git branch");
        assert!(branch_out.status.success(), "git rev-parse failed");
        let branch = String::from_utf8_lossy(&branch_out.stdout);
        scan_text(
            "git-branch",
            branch.trim(),
            &patterns,
            &mut hygiene_findings,
        );

        let base_exists = Command::new("git")
            .args(["cat-file", "-e", "a73ef59^{commit}"])
            .current_dir(repo_root)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);

        let mut log_cmd = Command::new("git");
        log_cmd.arg("log").current_dir(repo_root);
        if base_exists {
            log_cmd.arg("a73ef59..HEAD");
        } else {
            log_cmd.args(["-n", "20"]);
        }
        log_cmd.arg("--format=%H %B");

        let log_out = log_cmd.output().expect("failed to execute git log");
        assert!(
            log_out.status.success(),
            "git log failed: {}",
            String::from_utf8_lossy(&log_out.stderr)
        );
        let log_text = String::from_utf8_lossy(&log_out.stdout);
        scan_text("git-log", &log_text, &patterns, &mut hygiene_findings);
    }

    assert!(
        hygiene_findings.is_empty(),
        "public repository hygiene violations detected:\n{}",
        hygiene_findings.join("\n")
    );
}

#[test]
fn stdio_transport_stdout_jsonrpc_purity() {
    let tmp_dir = env::temp_dir().join(format!("zotmcp-stdio-purity-{}", Uuid::new_v4()));
    fs::create_dir_all(&tmp_dir).expect("failed to create temp dir");
    let _guard = TempDirGuard(tmp_dir.clone());

    let db_path = tmp_dir.join("zotmcp.db");
    let vectors_path = tmp_dir.join("vectors.sq8");

    let mut child = Command::new(env!("CARGO_BIN_EXE_zotmcp"))
        .args(["serve", "--transport", "stdio"])
        .env("RUST_LOG", "info")
        .env("ZOTMCP_DB_PATH", &db_path)
        .env("ZOTMCP_VECTORS_PATH", &vectors_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn zotmcp stdio server");

    {
        let mut stdin = child.stdin.take().expect("stdin handle must be piped");
        let requests = [
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "server/discover",
                "params": {}
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "initialize",
                "params": {
                    "protocolVersion": "2026-07-28",
                    "capabilities": {},
                    "clientInfo": {
                        "name": "stdio-purity-test",
                        "version": "2.0.0"
                    }
                }
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/list",
                "params": {}
            }),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "library_status",
                    "arguments": {}
                }
            }),
        ];
        for req in requests {
            writeln!(stdin, "{req}").expect("failed to write JSON-RPC request to stdin");
        }
        stdin.flush().expect("failed to flush stdin");
    }

    let output = child
        .wait_with_output()
        .expect("failed to wait for zotmcp stdio child");
    let stderr_text = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "zotmcp stdio server exited with {:?}\nstderr:\n{}",
        output.status.code(),
        stderr_text
    );

    let stdout_text =
        String::from_utf8(output.stdout).expect("stdout must be valid UTF-8 JSON-RPC");
    let non_empty_lines: Vec<&str> = stdout_text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();

    assert!(
        non_empty_lines.len() >= 4,
        "expected at least 4 JSON-RPC responses on stdout, got {}:\n{}",
        non_empty_lines.len(),
        stdout_text
    );

    let mut seen_ids = BTreeSet::new();
    for (idx, line) in non_empty_lines.iter().enumerate() {
        let parsed: Value = serde_json::from_str(line).unwrap_or_else(|err| {
            panic!(
                "stdout line {} is not valid JSON ({err}): {line:?}",
                idx + 1
            )
        });
        assert_eq!(
            parsed.get("jsonrpc").and_then(Value::as_str),
            Some("2.0"),
            "stdout line {} missing jsonrpc 2.0: {parsed}",
            idx + 1
        );
        if let Some(id) = parsed.get("id").and_then(Value::as_u64) {
            assert!(
                parsed.get("result").is_some() && parsed.get("error").is_none(),
                "request id {id} returned unexpected JSON-RPC error or missing result: {parsed}"
            );
            seen_ids.insert(id);
        }
    }

    for expected_id in [1_u64, 2, 3, 4] {
        assert!(
            seen_ids.contains(&expected_id),
            "missing JSON-RPC response for id {expected_id} in stdout:\n{stdout_text}"
        );
    }
}
