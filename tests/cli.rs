use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_ctxproof")
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn end_to_end_docs_diff_verify_claims_and_mcp() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    git(root, &["init"]);
    git(root, &["config", "--local", "user.name", "Test"]);
    git(
        root,
        &["config", "--local", "user.email", "test@example.com"],
    );

    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(
        root.join("Cargo.toml"),
        "[package]\nname = \"sample\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    // Deliberately keep line 1 badly formatted as pre-existing untouched debt.
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn   untouched_bad_fmt(  ) -> i32 { 1 }\npub fn clean_fn() -> i32 { 2 }\n",
    )
    .unwrap();
    std::fs::write(
        root.join("AGENTS.md"),
        "See [lib](src/lib.rs#L1-L2) and `src/missing.rs`.\nRun `cargo test -p sample`.\n",
    )
    .unwrap();
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "init"]);

    // 1. `docs` catches missing path and exits with code 2.
    let bad_docs = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "--format",
            "json",
            "docs",
        ])
        .output()
        .unwrap();
    assert_eq!(bad_docs.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&bad_docs.stdout).unwrap();
    assert_eq!(json["ok"], false);

    // Fix AGENTS.md cleanly; `docs` now exits 0.
    std::fs::write(
        root.join("AGENTS.md"),
        "See [lib](src/lib.rs#L1-L2).\nRun `cargo test -p sample`.\n",
    )
    .unwrap();
    let ok_docs = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "docs"])
        .output()
        .unwrap();
    assert!(
        ok_docs.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_docs.stdout)
    );

    // 2. Clean formatted edit at bottom of src/lib.rs ignores pre-existing line 1 formatting debt.
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn   untouched_bad_fmt(  ) -> i32 { 1 }\npub fn clean_fn() -> i32 { 2 }\npub fn added_fn() -> i32 {\n    3\n}\n",
    )
    .unwrap();
    let ok_diff = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "diff"])
        .output()
        .unwrap();
    assert!(
        ok_diff.status.success(),
        "{}",
        String::from_utf8_lossy(&ok_diff.stdout)
    );
    let diff_stdout = String::from_utf8_lossy(&ok_diff.stdout);
    assert!(
        diff_stdout.contains("ignored 1 untouched formatter hunks"),
        "unexpected diff stdout: {diff_stdout}"
    );

    // 3. Record verification receipt, verify freshness, invalidate on edit, then re-verify.
    let verify_cmd = if cfg!(windows) {
        vec![
            "--root",
            root.to_str().unwrap(),
            "verify",
            "--",
            "cmd",
            "/C",
            "echo ok",
        ]
    } else {
        vec![
            "--root",
            root.to_str().unwrap(),
            "verify",
            "--",
            "sh",
            "-c",
            "echo ok",
        ]
    };
    let v1 = Command::new(bin()).args(&verify_cmd).output().unwrap();
    assert!(
        v1.status.success(),
        "{}",
        String::from_utf8_lossy(&v1.stderr)
    );

    let cited = if cfg!(windows) {
        "Added `fn added_fn` in `src/lib.rs#L3-L5` and ran `cmd /C echo ok`."
    } else {
        "Added `fn added_fn` in `src/lib.rs#L3-L5` and ran `sh -c echo ok`."
    };
    let fresh_claims = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "check-claims",
            "--text",
            cited,
        ])
        .output()
        .unwrap();
    assert!(
        fresh_claims.status.success(),
        "{}",
        String::from_utf8_lossy(&fresh_claims.stdout)
    );

    // Edit file -> receipt becomes stale and check-claims exits with code 2.
    std::fs::write(
        root.join("src/lib.rs"),
        "pub fn   untouched_bad_fmt(  ) -> i32 { 1 }\npub fn clean_fn() -> i32 { 2 }\npub fn added_fn() -> i32 {\n    4\n}\n",
    )
    .unwrap();
    let stale_claims = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "check-claims",
            "--text",
            cited,
        ])
        .output()
        .unwrap();
    assert_eq!(stale_claims.status.code(), Some(2));

    // 4. Test SARIF output format on stale receipt claims check.
    let sarif_out = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "--format",
            "sarif",
            "check-claims",
            "--text",
            cited,
        ])
        .output()
        .unwrap();
    assert_eq!(sarif_out.status.code(), Some(2));
    let sarif_json: serde_json::Value = serde_json::from_slice(&sarif_out.stdout).unwrap();
    assert_eq!(sarif_json["version"], "2.1.0");
    assert!(
        !sarif_json["runs"][0]["results"]
            .as_array()
            .unwrap()
            .is_empty()
    );

    // 5. Test `ctxproof init`, `ctxproof docs --fix`, and `ctxproof map --symbol added_fn --source`.
    let init_out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "init"])
        .output()
        .unwrap();
    assert!(init_out.status.success());
    assert!(root.join(".ctxproof.toml").is_file());

    std::fs::write(
        root.join("AGENTS.md"),
        "Entry: [`added_fn`](src/lib.rs#L1-L1).\n",
    )
    .unwrap();
    let fix_docs = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "docs", "--fix"])
        .output()
        .unwrap();
    assert!(fix_docs.status.success());
    let fixed_agents = std::fs::read_to_string(root.join("AGENTS.md")).unwrap();
    assert!(fixed_agents.contains("src/lib.rs#L3-L5"), "{fixed_agents}");

    let slice_out = Command::new(bin())
        .args([
            "--root",
            &root.to_string_lossy(),
            "map",
            "--symbol",
            "added_fn",
            "--source",
        ])
        .output()
        .unwrap();
    assert!(slice_out.status.success());
    assert!(String::from_utf8_lossy(&slice_out.stdout).contains("pub fn added_fn()"));

    // 6. Spawn real MCP stdio server and verify repo_map + read_symbol + receipt_status.
    let mut mcp = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = mcp.stdin.as_mut().unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}"
        )
        .unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{{\"name\":\"repo_map\",\"arguments\":{{\"filter\":\"added_fn\"}}}}}}"
        )
        .unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\",\"params\":{{\"name\":\"read_symbol\",\"arguments\":{{\"symbol\":\"added_fn\"}}}}}}"
        )
        .unwrap();
        writeln!(
            stdin,
            "{{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"tools/call\",\"params\":{{\"name\":\"receipt_status\",\"arguments\":{{}}}}}}"
        )
        .unwrap();
    }
    let mcp_out = mcp.wait_with_output().unwrap();
    assert!(mcp_out.status.success());
    let stdout = String::from_utf8(mcp_out.stdout).unwrap();
    assert!(stdout.contains("added_fn"));
    assert!(stdout.contains("STALE"));
}

#[test]
fn init_writes_config_gitignore_and_prints_agent_rule() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init"]);

    let init_out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "init"])
        .output()
        .unwrap();
    assert!(init_out.status.success());
    let stdout = String::from_utf8_lossy(&init_out.stdout);
    assert!(stdout.contains("repo_map"));
    assert!(stdout.contains("run_verified"));
    assert!(root.join(".ctxproof.toml").is_file());
    let gitignore = std::fs::read_to_string(root.join(".gitignore")).unwrap();
    assert!(gitignore.lines().any(|l| l.trim() == ".ctxproof/"));
}

#[test]
fn init_git_hook_installs_pre_commit_and_prints_claude_hook() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init"]);

    let init_out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "init", "--git-hook"])
        .output()
        .unwrap();
    assert!(init_out.status.success());
    let stdout = String::from_utf8_lossy(&init_out.stdout);
    assert!(stdout.contains("\"Stop\""), "{stdout}");
    let hook = root.join(".git/hooks/pre-commit");
    assert!(hook.is_file());
    let body = std::fs::read_to_string(&hook).unwrap();
    assert!(body.contains("exec ctxproof check"), "{body}");
}

#[test]
fn hook_mode_sends_failing_report_to_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init"]);
    // Unformatted Rust makes `diff` fail via rustfmt.
    std::fs::write(root.join("app.rs"), "fn main(){let x=1;}\n").unwrap();

    let out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "diff", "--hook"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("[FAIL]"), "{stderr}");
    assert!(stderr.contains("app.rs"), "{stderr}");
    assert!(
        String::from_utf8_lossy(&out.stdout).trim().is_empty(),
        "stdout should stay empty in hook mode"
    );

    // Without --hook the report stays on stdout.
    let plain = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "diff"])
        .output()
        .unwrap();
    assert_eq!(plain.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&plain.stdout).contains("[FAIL]"));
    assert!(String::from_utf8_lossy(&plain.stderr).trim().is_empty());
}

#[cfg(unix)]
#[test]
fn diff_reports_missing_prettier_and_clang_format() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init"]);
    std::fs::write(root.join(".prettierrc"), "{}\n").unwrap();
    std::fs::write(root.join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
    std::fs::write(root.join("app.js"), "export const a = 1;\n").unwrap();
    std::fs::write(root.join("main.c"), "int main(void) { return 0; }\n").unwrap();

    // PATH holds only `git`, so prettier and clang-format cannot be found.
    let tools = tempfile::tempdir().unwrap();
    let git_path = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|d| d.join("git"))
        .find(|p| p.is_file())
        .expect("git on PATH");
    std::os::unix::fs::symlink(git_path, tools.path().join("git")).unwrap();

    let out = Command::new(bin())
        .args(["--root", &root.to_string_lossy(), "diff"])
        .env("PATH", tools.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("unavailable:"), "{stdout}");
    assert!(stdout.contains("clang-format"), "{stdout}");
    assert!(stdout.contains("prettier"), "{stdout}");
}
