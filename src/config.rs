use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::model::{CheckKind, Diagnostic};

const CONFIG_FILE: &str = ".ctxproof.toml";

/// Optional repository configuration loaded from `.ctxproof.toml`.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    /// Relative paths or trailing-`*` prefix patterns ignored by doc/claim checks.
    pub ignore_paths: Vec<String>,
    /// Command strings or prefixes ignored by doc command validation.
    pub ignore_commands: Vec<String>,
    /// Additional markdown/instruction files to include in `ctxproof docs`.
    pub extra_docs: Vec<String>,
    /// Diagnostic `kind` slugs to suppress (e.g. `leftover-debug`, `conflicting-rule`).
    pub disable_checks: Vec<String>,
    /// Optional explicit Rust edition override for `rustfmt --edition`.
    pub rust_edition: Option<String>,
    /// Per-formatter toggles for `ctxproof diff`.
    pub formatters: FormatterConfig,
    /// Execution limits for `ctxproof verify` and MCP `run_verified`.
    pub verify: VerifyConfig,
}

/// Formatter switches under `[formatters]` in `.ctxproof.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct FormatterConfig {
    pub rustfmt: bool,
    pub ruff: bool,
    pub gofmt: bool,
    pub clang_format: bool,
    pub prettier: bool,
}

impl Default for FormatterConfig {
    fn default() -> Self {
        Self {
            rustfmt: true,
            ruff: true,
            gofmt: true,
            clang_format: true,
            prettier: true,
        }
    }
}

/// Execution limits under `[verify]` in `.ctxproof.toml`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default)]
pub struct VerifyConfig {
    /// Maximum seconds to wait before killing a command (`0` disables timeout).
    pub timeout_secs: u64,
    /// Maximum bytes captured per stream (stdout / stderr) before truncating.
    pub max_output_bytes: usize,
}

impl Default for VerifyConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 300,
            max_output_bytes: 8 * 1024 * 1024,
        }
    }
}

impl Config {
    /// Loads `<root>/.ctxproof.toml` if present, or returns defaults.
    pub fn load(root: &Path) -> Result<Self> {
        let path = root.join(CONFIG_FILE);
        if !path.is_file() {
            return Ok(Self::default());
        }
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading config {}", path.display()))?;
        toml::from_str::<Self>(&text).with_context(|| format!("parsing {}", path.display()))
    }

    /// Writes a default `.ctxproof.toml` if one does not already exist (unless `force` is true).
    pub fn write_starter(root: &Path, force: bool) -> Result<bool> {
        let path = root.join(CONFIG_FILE);
        if path.exists() && !force {
            return Ok(false);
        }
        std::fs::write(&path, STARTER_TOML)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(true)
    }

    /// Ensures `.ctxproof/` is listed in `<root>/.gitignore` when inside a git repository.
    /// Returns `Ok(true)` if modified or created, `Ok(false)` if already present or non-git.
    pub fn ensure_gitignore_entry(root: &Path) -> Result<bool> {
        let gitignore = root.join(".gitignore");
        if !root.join(".git").exists() && !gitignore.is_file() {
            return Ok(false);
        }
        let existing = if gitignore.is_file() {
            std::fs::read_to_string(&gitignore)
                .with_context(|| format!("reading {}", gitignore.display()))?
        } else {
            String::new()
        };
        let already_ignored = existing.lines().any(|line| {
            matches!(
                line.trim(),
                ".ctxproof" | ".ctxproof/" | "/.ctxproof" | "/.ctxproof/"
            )
        });
        if already_ignored {
            return Ok(false);
        }

        let mut updated = existing;
        if !updated.is_empty() && !updated.ends_with('\n') {
            updated.push('\n');
        }
        updated.push_str(".ctxproof/\n");
        std::fs::write(&gitignore, updated)
            .with_context(|| format!("writing {}", gitignore.display()))?;
        Ok(true)
    }

    /// Installs a POSIX `pre-commit` git hook running `ctxproof check`.
    /// Returns `Ok(Some(path))` if written, or `Ok(None)` if not a git repo or hook exists without `force`.
    pub fn write_git_pre_commit_hook(root: &Path, force: bool) -> Result<Option<PathBuf>> {
        let hook_path = match Command::new("git")
            .args(["rev-parse", "--git-path", "hooks/pre-commit"])
            .current_dir(root)
            .output()
        {
            Ok(out) if out.status.success() => {
                let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
                if raw.is_empty() {
                    return Ok(None);
                }
                let p = PathBuf::from(raw);
                if p.is_absolute() { p } else { root.join(p) }
            }
            _ if root.join(".git").is_dir() => root.join(".git/hooks/pre-commit"),
            _ => return Ok(None),
        };
        if hook_path.exists() && !force {
            return Ok(None);
        }
        if let Some(parent) = hook_path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        std::fs::write(&hook_path, GIT_PRE_COMMIT_HOOK)
            .with_context(|| format!("writing {}", hook_path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&hook_path)?.permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&hook_path, perms)?;
        }
        Ok(Some(hook_path))
    }

    /// True if `rel_path` matches any entry in `ignore_paths`.
    #[must_use]
    pub fn is_path_ignored(&self, rel_path: &str) -> bool {
        let norm = rel_path.replace('\\', "/");
        self.ignore_paths
            .iter()
            .any(|pat| glob_prefix_match(pat, &norm))
    }

    /// True if an entire directory can safely be pruned during walking (only for `dir/**` patterns).
    #[must_use]
    pub fn is_dir_ignored(&self, rel_dir: &str) -> bool {
        let norm = rel_dir.trim_end_matches('/').replace('\\', "/");
        self.ignore_paths.iter().any(|pat| {
            let p = pat.trim().replace('\\', "/");
            if let Some(prefix) = p.strip_suffix("/**")
                && !prefix.contains(['*', '?'])
            {
                return norm == prefix || norm.starts_with(&format!("{prefix}/"));
            }
            false
        })
    }

    /// True if `cmd` matches any entry in `ignore_commands`.
    #[must_use]
    pub fn is_command_ignored(&self, cmd: &str) -> bool {
        let norm = cmd.trim();
        self.ignore_commands
            .iter()
            .any(|pat| glob_prefix_match(pat, norm))
    }

    /// Filters diagnostics according to `disable_checks` and `ignore_paths`.
    #[must_use]
    pub fn filter_diagnostics(&self, diagnostics: Vec<Diagnostic>) -> Vec<Diagnostic> {
        diagnostics
            .into_iter()
            .filter(|d| {
                let kind_slug = check_kind_slug(d.kind);
                if self
                    .disable_checks
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(kind_slug))
                {
                    return false;
                }
                if let Some(f) = &d.file
                    && self.is_path_ignored(&f.to_string_lossy())
                {
                    return false;
                }
                true
            })
            .collect()
    }
}

/// Returns the kebab-case slug matching `CheckKind` JSON serialization.
#[must_use]
pub fn check_kind_slug(kind: CheckKind) -> &'static str {
    match kind {
        CheckKind::MissingPath => "missing-path",
        CheckKind::BrokenLineRange => "broken-line-range",
        CheckKind::MissingSymbol => "missing-symbol",
        CheckKind::BrokenCommand => "broken-command",
        CheckKind::ConflictingRule => "conflicting-rule",
        CheckKind::DiffFormatting => "diff-formatting",
        CheckKind::LeftoverDebug => "leftover-debug",
        CheckKind::SecretLeak => "secret-leak",
        CheckKind::StaleReceipt => "stale-receipt",
        CheckKind::UnverifiedClaim => "unverified-claim",
        CheckKind::ProcessError => "process-error",
    }
}

fn glob_prefix_match(pattern: &str, value: &str) -> bool {
    let pat = pattern.trim().replace('\\', "/");
    let val = value.trim().replace('\\', "/");
    if pat.is_empty() {
        return false;
    }
    if let Some(prefix) = pat.strip_suffix("/**")
        && !prefix.contains(['*', '?'])
    {
        return val == prefix || val.starts_with(&format!("{prefix}/"));
    }
    glob_match(&pat, &val)
}

fn glob_match(pattern: &str, value: &str) -> bool {
    let p = pattern.as_bytes();
    let v = value.as_bytes();
    let (mut pi, mut vi) = (0usize, 0usize);
    let (mut star_pi, mut star_vi) = (None, 0usize);
    while vi < v.len() {
        if pi < p.len() && (p[pi] == v[vi] || p[pi] == b'?') {
            pi += 1;
            vi += 1;
        } else if pi < p.len() && p[pi] == b'*' {
            star_pi = Some(pi);
            star_vi = vi;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_vi += 1;
            vi = star_vi;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == b'*' {
        pi += 1;
    }
    pi == p.len()
}

/// Starter `.ctxproof.toml` template generated by `ctxproof init`.
pub const STARTER_TOML: &str = r#"# ctxproof repository configuration

# Paths or glob patterns (`*`, `?`, `/**`) to ignore during doc and diff checks:
ignore_paths = []

# Documented commands to skip during validation:
ignore_commands = []

# Extra markdown/instruction files beyond AGENTS.md/CLAUDE.md/SKILL.md/README.md/docs/:
extra_docs = []

# Diagnostic kinds to suppress (e.g. "leftover-debug", "conflicting-rule", "missing-symbol"):
disable_checks = []

# Optional override for `rustfmt --edition`:
# rust_edition = "2024"

[formatters]
rustfmt = true
ruff = true
gofmt = true
clang_format = true
prettier = true

[verify]
timeout_secs = 300
max_output_bytes = 8388608
"#;

/// POSIX `pre-commit` hook installed by `ctxproof init --git-hook`.
pub const GIT_PRE_COMMIT_HOOK: &str =
    "#!/bin/sh\n# Installed by ctxproof init --git-hook\nexec ctxproof check\n";

/// Ready-to-paste Claude Code `Stop` hook snippet enforcing `ctxproof diff` before finishing.
/// `--hook` sends a failing report to stderr, which Claude Code feeds back to the agent.
pub const CLAUDE_HOOK_SNIPPET: &str = r#"{
  "hooks": {
    "Stop": [
      {
        "hooks": [
          { "type": "command", "command": "ctxproof diff --hook" }
        ]
      }
    ]
  }
}"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_and_filters_config_patterns() {
        let dir = tempfile::tempdir().unwrap();
        assert!(Config::write_starter(dir.path(), false).unwrap());
        assert!(!Config::write_starter(dir.path(), false).unwrap());

        std::fs::write(
            dir.path().join(CONFIG_FILE),
            r#"
ignore_paths = ["examples/**", "fixtures/*", "*|.gd", "scenes/*/visual.tscn"]
ignore_commands = ["cargo xtask *"]
disable_checks = ["leftover-debug"]
"#,
        )
        .unwrap();

        let cfg = Config::load(dir.path()).unwrap();
        assert!(cfg.is_path_ignored("examples/demo/main.rs"));
        assert!(cfg.is_path_ignored("fixtures/a.py"));
        assert!(cfg.is_path_ignored("scenes/ui/map/map_screen.tscn|.gd"));
        assert!(cfg.is_path_ignored("scenes/player/visual.tscn"));
        assert!(!cfg.is_path_ignored("src/lib.rs"));
        assert!(cfg.is_command_ignored("cargo xtask bench"));

        let diags = vec![
            Diagnostic::new(
                crate::model::Severity::Warning,
                CheckKind::LeftoverDebug,
                None,
                None,
                "dbg",
            ),
            Diagnostic::new(
                crate::model::Severity::Error,
                CheckKind::MissingPath,
                Some("examples/a.rs".into()),
                None,
                "ignored path",
            ),
            Diagnostic::new(
                crate::model::Severity::Error,
                CheckKind::MissingPath,
                Some("src/missing.rs".into()),
                None,
                "kept",
            ),
        ];
        let filtered = cfg.filter_diagnostics(diags);
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].message, "kept");
    }

    #[test]
    fn ensure_gitignore_entry_is_idempotent_and_skips_non_git() {
        let non_git = tempfile::tempdir().unwrap();
        assert!(!Config::ensure_gitignore_entry(non_git.path()).unwrap());
        assert!(!non_git.path().join(".gitignore").exists());

        let git_repo = tempfile::tempdir().unwrap();
        std::fs::create_dir(git_repo.path().join(".git")).unwrap();
        std::fs::write(git_repo.path().join(".gitignore"), "target/").unwrap();
        assert!(Config::ensure_gitignore_entry(git_repo.path()).unwrap());
        assert!(!Config::ensure_gitignore_entry(git_repo.path()).unwrap());

        let text = std::fs::read_to_string(git_repo.path().join(".gitignore")).unwrap();
        assert_eq!(text, "target/\n.ctxproof/\n");
    }

    #[test]
    fn write_git_pre_commit_hook_respects_force_and_skips_non_git() {
        let non_git = tempfile::tempdir().unwrap();
        assert_eq!(
            Config::write_git_pre_commit_hook(non_git.path(), false).unwrap(),
            None
        );

        let git_repo = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(git_repo.path().join(".git/hooks")).unwrap();
        let hook = Config::write_git_pre_commit_hook(git_repo.path(), false)
            .unwrap()
            .expect("should write hook");
        assert!(hook.is_file());
        assert_eq!(
            Config::write_git_pre_commit_hook(git_repo.path(), false).unwrap(),
            None
        );
        std::fs::write(&hook, "#!/bin/sh\necho custom\n").unwrap();
        assert!(
            Config::write_git_pre_commit_hook(git_repo.path(), true)
                .unwrap()
                .is_some()
        );
        let body = std::fs::read_to_string(&hook).unwrap();
        assert!(body.contains("exec ctxproof check"));
    }

    #[test]
    fn is_dir_ignored_only_prunes_recursive_glob_prefixes() {
        let cfg = Config {
            ignore_paths: vec!["examples/**".into(), "scenes/*/visual.tscn".into()],
            ..Config::default()
        };
        assert!(cfg.is_dir_ignored("examples"));
        assert!(cfg.is_dir_ignored("examples/sub"));
        assert!(!cfg.is_dir_ignored("scenes"));
        assert!(!cfg.is_dir_ignored("scenes/player"));
    }
}
