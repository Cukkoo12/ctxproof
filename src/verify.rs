use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use ignore::WalkBuilder;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::model::{CheckKind, Diagnostic, Report, Severity};
use crate::symbols::{ProjectKindFlags, normalize_rel, should_skip_dir};

const RECEIPT_DIR: &str = ".ctxproof";
const RECEIPT_FILE: &str = "receipts.json";
const DEFAULT_MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const STREAM_BUF_SIZE: usize = 64 * 1024;

/// Stored verification proof tied to the repository's exact file-tree fingerprint.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerificationReceipt {
    pub command: Vec<String>,
    pub exit_code: i32,
    pub ok: bool,
    pub fingerprint: String,
    pub unix_seconds: u64,
    pub duration_ms: u64,
    pub compact_output: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ReceiptStore {
    receipts: BTreeMap<String, VerificationReceipt>,
}

/// Computes a deterministic `blake3` fingerprint over all non-ignored files in `root`.
pub fn compute_tree_fingerprint(root: &Path) -> Result<String> {
    let canon_root = std::fs::canonicalize(root)
        .with_context(|| format!("canonicalizing {}", root.display()))?;
    let mut paths = Vec::new();
    let projects = ProjectKindFlags::detect(&canon_root);
    let walker = WalkBuilder::new(&canon_root)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .filter_entry(move |entry| {
            let name = entry.file_name().to_string_lossy();
            !should_skip_dir(name.as_ref(), projects)
        })
        .build();

    for item in walker {
        let Ok(entry) = item else { continue };
        if !entry.file_type().is_some_and(|ft| ft.is_file()) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(&canon_root) {
            paths.push((normalize_rel(rel), entry.path().to_path_buf()));
        }
    }
    paths.sort_by(|a, b| a.0.cmp(&b.0));

    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; STREAM_BUF_SIZE];
    for (rel, abs) in paths {
        let Ok(mut file) = std::fs::File::open(&abs) else {
            continue;
        };
        let mut file_hasher = blake3::Hasher::new();
        let mut total_len = 0u64;
        let mut read_ok = true;
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total_len += n as u64;
                    file_hasher.update(&buf[..n]);
                }
                Err(_) => {
                    read_ok = false;
                    break;
                }
            }
        }
        if !read_ok {
            continue;
        }
        hasher.update(rel.as_bytes());
        hasher.update(&[0]);
        hasher.update(&total_len.to_le_bytes());
        hasher.update(file_hasher.finalize().as_bytes());
    }
    Ok(hasher.finalize().to_hex().to_string())
}

/// Runs a verification command using `.ctxproof.toml` timeout/output limits,
/// distills noisy stdout/stderr for AI context, and records a freshness receipt.
pub fn run_verified(root: &Path, command: &[String]) -> Result<(Report, VerificationReceipt)> {
    let config = Config::load(root).unwrap_or_default();
    let timeout =
        (config.verify.timeout_secs > 0).then(|| Duration::from_secs(config.verify.timeout_secs));
    let max_bytes = if config.verify.max_output_bytes == 0 {
        DEFAULT_MAX_OUTPUT_BYTES
    } else {
        config.verify.max_output_bytes
    };
    run_verified_with_options(root, command, timeout, max_bytes)
}

/// Runs a verification command with explicit timeout and per-stream output cap.
pub fn run_verified_with_options(
    root: &Path,
    command: &[String],
    timeout: Option<Duration>,
    max_output_bytes: usize,
) -> Result<(Report, VerificationReceipt)> {
    anyhow::ensure!(!command.is_empty(), "command cannot be empty");

    let start = Instant::now();
    let RunOutcome {
        exit_code,
        ok,
        timed_out,
        stdout: stdout_bytes,
        stdout_truncated: stdout_trunc,
        stderr: stderr_bytes,
        stderr_truncated: stderr_trunc,
        output_left_open,
    } = spawn_command_with_limits(root, command, timeout, max_output_bytes)
        .with_context(|| format!("executing verification command `{}`", command.join(" ")))?;
    let duration_ms = start.elapsed().as_millis() as u64;

    let mut combined = format!(
        "{}\n{}",
        String::from_utf8_lossy(&stdout_bytes),
        String::from_utf8_lossy(&stderr_bytes)
    );
    if stdout_trunc || stderr_trunc {
        combined.push_str(&format!(
            "\n[output truncated at {max_output_bytes} bytes per stream]"
        ));
    }
    if output_left_open {
        combined
            .push_str("\n[output may be incomplete: a background process kept stdout/stderr open]");
    }
    if timed_out {
        let secs = timeout.map_or(0.0, |d| d.as_secs_f64());
        combined.push_str(&format!("\nerror: command timed out after {secs:.2}s"));
    }

    let compact_output = distill_command_output(&combined, ok, 40);
    let fingerprint = compute_tree_fingerprint(root)?;
    let unix_seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);

    let receipt = VerificationReceipt {
        command: command.to_vec(),
        exit_code,
        ok,
        fingerprint,
        unix_seconds,
        duration_ms,
        compact_output: compact_output.clone(),
    };
    save_receipt(root, &receipt)?;

    let mut diagnostics = Vec::new();
    if !ok {
        let reason = if timed_out {
            format!(
                "command `{}` timed out after {:.2}s:\n{compact_output}",
                command.join(" "),
                timeout.map_or(0.0, |d| d.as_secs_f64())
            )
        } else {
            format!(
                "command `{}` exited with code {exit_code}:\n{compact_output}",
                command.join(" ")
            )
        };
        diagnostics.push(
            Diagnostic::new(Severity::Error, CheckKind::ProcessError, None, None, reason)
                .with_suggestion("fix the reported errors and re-run `ctxproof verify`"),
        );
    }
    let summary = if ok {
        format!(
            "`{}` passed in {duration_ms} ms (receipt recorded)",
            command.join(" ")
        )
    } else if timed_out {
        format!("`{}` timed out", command.join(" "))
    } else {
        format!("`{}` failed with exit code {exit_code}", command.join(" "))
    };
    Ok((
        Report::from_diagnostics("verify", root.to_path_buf(), summary, diagnostics),
        receipt,
    ))
}

/// How long to keep reading stdout/stderr after the command itself has exited
/// (or was killed) when a leftover background process still holds the pipes open.
const READER_GRACE: Duration = Duration::from_secs(2);

/// Result of one bounded command run.
struct RunOutcome {
    exit_code: i32,
    ok: bool,
    timed_out: bool,
    stdout: Vec<u8>,
    stdout_truncated: bool,
    stderr: Vec<u8>,
    stderr_truncated: bool,
    /// True when a leftover process kept a pipe open past [`READER_GRACE`].
    output_left_open: bool,
}

#[derive(Default)]
struct Capture {
    bytes: Vec<u8>,
    truncated: bool,
}

type SharedCapture = Arc<Mutex<Capture>>;

fn spawn_command_with_limits(
    root: &Path,
    command: &[String],
    timeout: Option<Duration>,
    max_output_bytes: usize,
) -> std::io::Result<RunOutcome> {
    let mut cmd = if command.len() == 1 && command[0].contains(' ') {
        if cfg!(windows) {
            let mut c = Command::new("cmd");
            c.args(["/C", &command[0]]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", &command[0]]);
            c
        }
    } else {
        let program = resolve_program(&command[0]);
        let mut c = Command::new(program);
        c.args(&command[1..]);
        c
    };

    // Verification commands are non-interactive: never let them read the
    // terminal or (in MCP mode) the JSON-RPC stream on our stdin.
    cmd.current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    process_tree::prepare(&mut cmd);
    let mut child = cmd.spawn()?;
    // Tracks the command and every process it starts, so a timeout can stop them all.
    let tree = process_tree::attach(&child);

    let (out_buf, out_handle) = spawn_reader(child.stdout.take(), max_output_bytes);
    let (err_buf, err_handle) = spawn_reader(child.stderr.take(), max_output_bytes);

    let start = Instant::now();
    let mut timed_out = false;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if let Some(limit) = timeout
            && start.elapsed() >= limit
        {
            timed_out = true;
            match &tree {
                Some(tree) => tree.kill_all(),
                None => {
                    let _ = child.kill();
                }
            }
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(15));
    };
    if let Some(tree) = tree {
        tree.release(timed_out);
    }

    // Grandchildren that outlive the command can keep the pipes open; read
    // what arrives during a short grace period instead of blocking forever.
    let deadline = Instant::now() + READER_GRACE;
    while !(out_handle.is_finished() && err_handle.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let output_left_open = !(out_handle.is_finished() && err_handle.is_finished());
    if out_handle.is_finished() {
        let _ = out_handle.join();
    }
    if err_handle.is_finished() {
        let _ = err_handle.join();
    }
    let (stdout, stdout_truncated) = take_capture(&out_buf);
    let (stderr, stderr_truncated) = take_capture(&err_buf);

    let exit_code = if timed_out {
        -1
    } else {
        status.code().unwrap_or(-1)
    };
    let ok = !timed_out && status.success();
    Ok(RunOutcome {
        exit_code,
        ok,
        timed_out,
        stdout,
        stdout_truncated,
        stderr,
        stderr_truncated,
        output_left_open,
    })
}

fn spawn_reader<R: Read + Send + 'static>(
    reader: Option<R>,
    cap: usize,
) -> (SharedCapture, std::thread::JoinHandle<()>) {
    let buf: SharedCapture = Arc::default();
    let sink = Arc::clone(&buf);
    let handle = std::thread::spawn(move || {
        if let Some(r) = reader {
            read_capped(r, cap, &sink);
        }
    });
    (buf, handle)
}

fn take_capture(buf: &SharedCapture) -> (Vec<u8>, bool) {
    let mut guard = buf
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    (std::mem::take(&mut guard.bytes), guard.truncated)
}

fn read_capped<R: Read>(mut reader: R, cap: usize, sink: &Mutex<Capture>) {
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut cap_state = sink
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let room = cap.saturating_sub(cap_state.bytes.len());
                let take = room.min(n);
                cap_state.bytes.extend_from_slice(&buf[..take]);
                if take < n {
                    cap_state.truncated = true;
                }
            }
        }
    }
}

/// Keeps track of a verification command and every process it starts, so that a
/// timeout stops the whole tree instead of only the direct child.
///
/// - Unix: the command runs in its own process group; the group is killed on
///   timeout, and Ctrl+C / SIGTERM / SIGHUP sent to ctxproof are forwarded to it.
/// - Windows: the command runs in a Job Object with kill-on-close, so the job is
///   terminated on timeout and also if ctxproof itself dies mid-run.
#[cfg(unix)]
mod process_tree {
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    /// Process group of the command currently running, for signal forwarding.
    static ACTIVE_PGID: AtomicI32 = AtomicI32::new(0);

    pub(super) struct Tree {
        pgid: i32,
    }

    pub(super) fn prepare(cmd: &mut Command) {
        cmd.process_group(0);
    }

    pub(super) fn attach(child: &Child) -> Option<Tree> {
        let pgid = i32::try_from(child.id()).ok()?;
        install_signal_forwarding();
        ACTIVE_PGID.store(pgid, Ordering::SeqCst);
        Some(Tree { pgid })
    }

    impl Tree {
        pub(super) fn kill_all(&self) {
            // SAFETY: plain FFI call; a negative pid addresses the process group.
            unsafe {
                libc::kill(-self.pgid, libc::SIGKILL);
            }
        }

        /// Stops tracking the group. Processes the command left running after
        /// a normal exit are left alone, as before.
        pub(super) fn release(self, _timed_out: bool) {}
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = ACTIVE_PGID.compare_exchange(self.pgid, 0, Ordering::SeqCst, Ordering::SeqCst);
        }
    }

    fn install_signal_forwarding() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            let handler = forward_signal as extern "C" fn(libc::c_int) as libc::sighandler_t;
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                // SAFETY: installs an async-signal-safe handler; an ignored
                // signal (e.g. under `nohup`) is put back to ignored.
                unsafe {
                    if libc::signal(sig, handler) == libc::SIG_IGN {
                        libc::signal(sig, libc::SIG_IGN);
                    }
                }
            }
        });
    }

    extern "C" fn forward_signal(sig: libc::c_int) {
        let pgid = ACTIVE_PGID.load(Ordering::SeqCst);
        // SAFETY: only async-signal-safe calls (kill, signal, raise).
        unsafe {
            if pgid > 0 {
                libc::kill(-pgid, sig);
            }
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }
}

#[cfg(windows)]
mod process_tree {
    use std::os::windows::io::AsRawHandle;
    use std::process::{Child, Command};

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject,
    };

    pub(super) struct Tree {
        job: HANDLE,
    }

    pub(super) fn prepare(_cmd: &mut Command) {}

    pub(super) fn attach(child: &Child) -> Option<Tree> {
        // SAFETY: plain Win32 calls on handles we own; failures fall back to
        // killing only the direct child.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let tree = Tree { job };
            if !tree.set_kill_on_close(true) {
                return None;
            }
            if AssignProcessToJobObject(job, child.as_raw_handle() as HANDLE) == 0 {
                return None;
            }
            Some(tree)
        }
    }

    impl Tree {
        fn set_kill_on_close(&self, on: bool) -> bool {
            // SAFETY: `info` is a zeroed, correctly sized struct for this class.
            unsafe {
                let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
                if on {
                    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
                }
                SetInformationJobObject(
                    self.job,
                    JobObjectExtendedLimitInformation,
                    (&raw const info).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                ) != 0
            }
        }

        pub(super) fn kill_all(&self) {
            // SAFETY: valid job handle owned by `self`.
            unsafe {
                TerminateJobObject(self.job, 1);
            }
        }

        /// Stops tracking the job. After a normal exit, kill-on-close is
        /// turned off first so processes the command left running are kept,
        /// matching Unix behaviour.
        pub(super) fn release(self, timed_out: bool) {
            if !timed_out {
                self.set_kill_on_close(false);
            }
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            // SAFETY: closes the job handle exactly once.
            unsafe {
                CloseHandle(self.job);
            }
        }
    }
}

/// Resolves bare executable names on Windows via `PATHEXT` so `.cmd`/`.bat` shims
/// (such as `npm`, `pnpm`, `yarn`, `prettier`) execute cleanly without `CreateProcess` errors.
pub(crate) fn resolve_program(program: &str) -> OsString {
    if cfg!(windows) {
        let path_var = std::env::var_os("PATH").unwrap_or_default();
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        if let Some(found) = resolve_program_in_path(program, &path_var, &pathext) {
            return found.into_os_string();
        }
    }
    OsString::from(program)
}

fn resolve_program_in_path(
    program: &str,
    path_var: &std::ffi::OsStr,
    pathext: &str,
) -> Option<PathBuf> {
    if program.contains(['/', '\\', ':']) || Path::new(program).extension().is_some() {
        return None;
    }
    let exts: Vec<&str> = pathext
        .split(';')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    for dir in std::env::split_paths(path_var) {
        for ext in &exts {
            let candidate = dir.join(format!("{program}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
            let lower = dir.join(format!("{program}{}", ext.to_ascii_lowercase()));
            if lower.is_file() {
                return Some(lower);
            }
        }
        let exact = dir.join(program);
        if exact.is_file() {
            return Some(exact);
        }
    }
    None
}

/// Checks whether stored receipts match the current repository fingerprint.
pub fn inspect_receipts(root: &Path) -> Result<Vec<(VerificationReceipt, bool)>> {
    let store = load_store(root)?;
    if store.receipts.is_empty() {
        return Ok(Vec::new());
    }
    let current = compute_tree_fingerprint(root)?;
    Ok(store
        .receipts
        .into_values()
        .map(|r| {
            let fresh = r.fingerprint == current;
            (r, fresh)
        })
        .collect())
}

/// Compresses noisy test/compiler logs into only errors, failures, panics, and summary lines.
#[must_use]
pub fn distill_command_output(raw: &str, succeeded: bool, max_lines: usize) -> String {
    let lines: Vec<&str> = raw
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return String::new();
    }

    let mut picked = Vec::new();
    for line in &lines {
        let lower = line.to_ascii_lowercase();
        let is_signal = if succeeded {
            lower.contains("test result:")
                || lower.starts_with("passed")
                || lower.starts_with("warning:")
                || lower.contains("files ok")
        } else {
            lower.contains("error")
                || lower.contains("failed")
                || lower.contains("panicked at")
                || lower.contains("assertion")
                || lower.contains("test result:")
                || line.trim_start().starts_with("-->")
                || line.trim_start().starts_with("left:")
                || line.trim_start().starts_with("right:")
        };
        if is_signal {
            picked.push(*line);
        }
    }

    if picked.is_empty() {
        let start = lines.len().saturating_sub(max_lines.min(12));
        return lines[start..].join("\n");
    }
    if picked.len() > max_lines {
        let omitted = picked.len() - max_lines;
        let mut head: Vec<String> = picked[..max_lines]
            .iter()
            .map(|s| (*s).to_owned())
            .collect();
        head.push(format!("... ({omitted} more signal lines omitted)"));
        head.join("\n")
    } else {
        picked.join("\n")
    }
}

fn receipt_path(root: &Path) -> PathBuf {
    root.join(RECEIPT_DIR).join(RECEIPT_FILE)
}

fn load_store(root: &Path) -> Result<ReceiptStore> {
    let path = receipt_path(root);
    if !path.is_file() {
        return Ok(ReceiptStore::default());
    }
    let text = std::fs::read_to_string(&path)
        .with_context(|| format!("reading receipts from {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing receipts from {}", path.display()))
}

fn save_receipt(root: &Path, receipt: &VerificationReceipt) -> Result<()> {
    let dir = root.join(RECEIPT_DIR);
    std::fs::create_dir_all(&dir)?;
    let gi = dir.join(".gitignore");
    if !gi.exists() {
        let _ = std::fs::write(&gi, "*\n");
    }

    let mut store = load_store(root)?;
    store
        .receipts
        .insert(receipt.command.join(" "), receipt.clone());
    let json = serde_json::to_string_pretty(&store)?;
    std::fs::write(dir.join(RECEIPT_FILE), json)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_becomes_stale_when_a_source_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("lib.rs");
        std::fs::write(&src, "pub fn a() -> i32 { 1 }\n").unwrap();

        let cmd = if cfg!(windows) {
            vec!["cmd".into(), "/C".into(), "echo ok".into()]
        } else {
            vec!["sh".into(), "-c".into(), "echo ok".into()]
        };
        let (report, _) = run_verified(dir.path(), &cmd).unwrap();
        assert!(report.ok);

        let before = inspect_receipts(dir.path()).unwrap();
        assert_eq!(before.len(), 1);
        assert!(before[0].1, "receipt must be fresh before editing files");

        std::fs::write(&src, "pub fn a() -> i32 { 2 }\n").unwrap();
        let after = inspect_receipts(dir.path()).unwrap();
        assert!(!after[0].1, "receipt must become stale after file change");
    }

    #[test]
    fn distills_noisy_test_output_to_signal_lines() {
        let noisy = "\
test a ... ok
test b ... ok
thread 'c' panicked at src/lib.rs:42:5:
assertion `left == right` failed
  left: 1
 right: 2
test c ... FAILED
test result: FAILED. 2 passed; 1 failed; 0 ignored
";
        let distilled = distill_command_output(noisy, false, 20);
        assert!(!distilled.contains("test a ... ok"));
        assert!(distilled.contains("panicked at src/lib.rs:42:5"));
        assert!(distilled.contains("left: 1"));
        assert!(distilled.contains("test result: FAILED"));
    }

    #[test]
    fn corrupt_receipts_json_returns_error_instead_of_silent_wipe() {
        let dir = tempfile::tempdir().unwrap();
        let rc_dir = dir.path().join(RECEIPT_DIR);
        std::fs::create_dir_all(&rc_dir).unwrap();
        let rc_file = rc_dir.join(RECEIPT_FILE);
        std::fs::write(&rc_file, "{ not valid json").unwrap();

        let err = inspect_receipts(dir.path()).unwrap_err();
        assert!(err.to_string().contains("parsing receipts"), "{err:#}");
        assert_eq!(
            std::fs::read_to_string(&rc_file).unwrap(),
            "{ not valid json"
        );
    }

    #[test]
    fn enforces_timeout_and_output_cap() {
        let dir = tempfile::tempdir().unwrap();
        let slow_cmd = if cfg!(windows) {
            vec![
                "powershell".into(),
                "-NoProfile".into(),
                "-Command".into(),
                "Start-Sleep -Seconds 5".into(),
            ]
        } else {
            vec!["sleep".into(), "5".into()]
        };
        let (report, receipt) = run_verified_with_options(
            dir.path(),
            &slow_cmd,
            Some(Duration::from_millis(250)),
            1024,
        )
        .unwrap();
        assert!(!report.ok);
        assert!(!receipt.ok);
        assert!(
            report.summary.contains("timed out") || report.render_text().contains("timed out"),
            "{}",
            report.render_text()
        );

        let noisy_cmd = if cfg!(windows) {
            vec![
                "cmd".into(),
                "/C".into(),
                "for /L %i in (1,1,50) do @echo 0123456789abcdef".into(),
            ]
        } else {
            vec![
                "sh".into(),
                "-c".into(),
                "for i in $(seq 1 50); do echo 0123456789abcdef; done".into(),
            ]
        };
        let (cap_report, cap_receipt) =
            run_verified_with_options(dir.path(), &noisy_cmd, Some(Duration::from_secs(5)), 64)
                .unwrap();
        assert!(cap_report.ok);
        assert!(
            cap_receipt.compact_output.contains("truncated"),
            "{}",
            cap_receipt.compact_output
        );
    }

    #[test]
    fn timeout_stops_grandchildren_holding_the_pipes() {
        let dir = tempfile::tempdir().unwrap();
        // The direct child (shell) starts a grandchild that keeps stdout open.
        let cmd: Vec<String> = if cfg!(windows) {
            vec![
                "cmd".into(),
                "/C".into(),
                "powershell -NoProfile -Command Start-Sleep -Seconds 30".into(),
            ]
        } else {
            vec!["sh".into(), "-c".into(), "sleep 30 | cat".into()]
        };
        let started = Instant::now();
        let (report, receipt) =
            run_verified_with_options(dir.path(), &cmd, Some(Duration::from_millis(500)), 1024)
                .unwrap();
        let elapsed = started.elapsed();
        assert!(!receipt.ok);
        assert!(report.render_text().contains("timed out"));
        assert!(
            elapsed < Duration::from_secs(10),
            "timeout should stop the whole process tree, took {elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_background_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let cmd = vec!["sh".to_owned(), "-c".to_owned(), script];
        let (_, receipt) =
            run_verified_with_options(dir.path(), &cmd, Some(Duration::from_millis(500)), 1024)
                .unwrap();
        assert!(!receipt.ok);
        let pid = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .to_owned();
        // Give the kernel a moment to reap, then check the grandchild is gone.
        let mut alive = true;
        for _ in 0..50 {
            // Gone, or a zombie waiting to be reaped, counts as stopped.
            let stat = Command::new("ps")
                .args(["-o", "stat=", "-p", &pid])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .unwrap_or_default();
            alive = !stat.is_empty() && !stat.starts_with('Z');
            if !alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!alive, "grandchild {pid} survived the timeout");
    }

    #[test]
    fn resolves_windows_cmd_shim_in_path() {
        let dir = tempfile::tempdir().unwrap();
        let shim = dir.path().join("fakepm.cmd");
        std::fs::write(&shim, "@echo ok\r\n").unwrap();
        let path_var = std::env::join_paths([dir.path()]).unwrap();
        let resolved = resolve_program_in_path("fakepm", &path_var, ".COM;.EXE;.BAT;.CMD")
            .expect("should resolve .cmd shim");
        assert!(
            resolved
                .to_string_lossy()
                .eq_ignore_ascii_case(&shim.to_string_lossy()),
            "resolved={resolved:?}, expected={shim:?}"
        );
    }
}
