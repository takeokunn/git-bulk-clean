//! git-bulk-clean — parallel Git repository maintenance CLI/daemon.
//!
//! Built entirely on the standard library, no dependency crate. The code
//! favours making illegal states unrepresentable: repository kinds, target
//! shells, and the worker count are modelled as dedicated types rather than
//! raw `bool`/`String`/`usize`. Unsafe code is denied everywhere except one
//! narrow, audited FFI island in "── signal handling ──" that calls libc
//! directly to stop child processes on SIGTERM/SIGINT.

// `deny`, not `forbid`: forbid cannot be overridden by any inner `allow`, and
// stopping child processes on SIGTERM/SIGINT needs a narrow, explicitly
// audited FFI island (see "── signal handling ──") to call libc's signal,
// kill, setpgid, and _exit. Everywhere else in the crate, unsafe code is
// still a hard compile error.
#![deny(unsafe_code)]

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::num::NonZeroUsize;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ── constants ────────────────────────────────────────────────────────────────

const DEFAULT_WORKERS: NonZeroUsize = NonZeroUsize::new(5).unwrap();
const DEFAULT_REFLOG_EXPIRE: &str = "30.days.ago";
const DEFAULT_INTERVAL_SECS: u64 = 86400;
const MAX_WORKERS: NonZeroUsize = NonZeroUsize::new(256).unwrap();
// A worktree whose last commit is older than this, or that is already merged
// into the mainline, is a stale-worktree deletion candidate once it has also
// seen no creation or git activity for this long.
const WORKTREE_IDLE_THRESHOLD_SECS: u64 = 3 * 24 * 60 * 60;
const JJ_MIN_MINOR_VERSION: u64 = 38;
// lsof normally lists every process's working directory in well under a
// second; past this it is assumed hung and the scan fails closed.
#[cfg(target_os = "macos")]
const LSOF_TIMEOUT: Duration = Duration::from_secs(30);
const VERSION: &str = env!("CARGO_PKG_VERSION");
const DANGEROUS_GIT_ENV: [&str; 30] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_EXEC_PATH",
    "GIT_SSH",
    "GIT_SSH_COMMAND",
    // Shapes the arguments passed to whatever SSH command is configured
    // (OpenSSH vs. plink/tortoiseplink flag conventions); left set, it can
    // make git reinterpret the plain "ssh" invocation forced by
    // core.sshCommand=ssh above as a different variant's argument syntax.
    "GIT_SSH_VARIANT",
    // core.gitProxy routes all network traffic through an arbitrary command.
    // Per git-config(1), GIT_PROXY_COMMAND overrides that config setting
    // unconditionally — unlike credential.helper, there is no config layer
    // that can neutralize it, only env_remove.
    "GIT_PROXY_COMMAND",
    // GIT_TERMINAL_PROMPT=0 (set below) only suppresses the terminal fallback;
    // an inherited askpass program still runs and can hand a credential to an
    // unattended fetch, so all three askpass vectors are stripped alongside it.
    "GIT_ASKPASS",
    "SSH_ASKPASS",
    "SSH_ASKPASS_REQUIRE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    // The GIT_TRACE* family writes protocol dumps, packet contents, and
    // pack-access logs to a file path taken directly from the environment;
    // a parent-controlled path can exfiltrate credential-bearing transport
    // data or overwrite an arbitrary file the process can write to.
    "GIT_TRACE",
    "GIT_TRACE2",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_TRACE_CURL",
    "GIT_TRACE_CURL_NO_DATA",
    "GIT_TRACE_PACKET",
    "GIT_TRACE_PACK_ACCESS",
    "GIT_TRACE_PERFORMANCE",
    "GIT_TRACE_SETUP",
    "GIT_TRACE_SHALLOW",
];

// ── target shells ─────────────────────────────────────────────────────────────

/// A shell for which completion scripts can be generated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shell {
    Bash,
    Zsh,
    Fish,
}

impl Shell {
    /// Every supported shell, in a stable order for help/error text.
    const ALL: [Shell; 3] = [Shell::Bash, Shell::Zsh, Shell::Fish];

    /// The lowercase name used on the command line and in completion output.
    fn as_str(self) -> &'static str {
        match self {
            Shell::Bash => "bash",
            Shell::Zsh => "zsh",
            Shell::Fish => "fish",
        }
    }

    /// Parse a `--generate-completions` argument into a [`Shell`].
    fn parse(arg: &str) -> Result<Shell, String> {
        Shell::ALL
            .into_iter()
            .find(|s| s.as_str() == arg)
            .ok_or_else(|| {
                let names = Shell::ALL.map(Shell::as_str).join(", ");
                format!("unknown shell {arg:?}; supported: {names}")
            })
    }

    /// The static completion script emitted for this shell.
    fn completion_script(self) -> &'static str {
        match self {
            Shell::Bash => COMPLETION_BASH,
            Shell::Zsh => COMPLETION_ZSH,
            Shell::Fish => COMPLETION_FISH,
        }
    }
}

// ── repository kind ───────────────────────────────────────────────────────────

/// Whether a repository has a working tree (`Normal`) or not (`Bare`).
///
/// Phases that require a working tree (worktree prune, submodules, branch
/// pruning) are skipped for [`RepoKind::Bare`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepoKind {
    Normal,
    Bare,
}

impl RepoKind {
    fn from_is_bare(is_bare: bool) -> Self {
        if is_bare {
            RepoKind::Bare
        } else {
            RepoKind::Normal
        }
    }

    fn is_bare(self) -> bool {
        matches!(self, RepoKind::Bare)
    }

    /// Short label used by `--list` output (`norm` / `bare`).
    fn label(self) -> &'static str {
        match self {
            RepoKind::Normal => "norm",
            RepoKind::Bare => "bare",
        }
    }
}

// ── shell completions ─────────────────────────────────────────────────────────

const COMPLETION_BASH: &str = r#"# bash completion for git-bulk-clean

_git_bulk_clean() {
    local cur prev
    _init_completion 2>/dev/null || {
        cur="${COMP_WORDS[COMP_CWORD]}"
        prev="${COMP_WORDS[COMP_CWORD-1]}"
    }

    if [[ "${prev}" == "--generate-completions" ]]; then
        COMPREPLY=($(compgen -W "bash zsh fish" -- "${cur}"))
        return 0
    fi

    COMPREPLY=($(compgen -W "
        --daemon
        --dry-run
        --list
        --version
        -V
        --help
        -h
        --generate-completions
    " -- "${cur}"))
}

complete -F _git_bulk_clean git-bulk-clean
"#;

const COMPLETION_ZSH: &str = r#"#compdef git-bulk-clean

_git_bulk_clean() {
    local -a opts
    opts=(
        '--daemon[loop forever, sleeping MAINTENANCE_INTERVAL between cycles]'
        '--dry-run[skip mutating Git and jj commands; read-only detection still runs]'
        '--list[print discovered repositories and exit]'
        '--version[print version and exit]'
        '-V[print version and exit]'
        '--help[print this help and exit]'
        '-h[print this help and exit]'
        '--generate-completions[print shell completion script]:shell:(bash zsh fish)'
    )

    _arguments -s $opts
}

_git_bulk_clean "$@"
"#;

const COMPLETION_FISH: &str = r#"# fish completion for git-bulk-clean

complete -c git-bulk-clean -f

complete -c git-bulk-clean -l daemon                -d 'Loop forever, sleeping MAINTENANCE_INTERVAL between cycles'
complete -c git-bulk-clean -l dry-run               -d 'Skip mutating Git and jj commands; read-only detection still runs'
complete -c git-bulk-clean -l list                  -d 'Print discovered repositories and exit'
complete -c git-bulk-clean -l version               -d 'Print version and exit'
complete -c git-bulk-clean -s V                     -d 'Print version and exit'
complete -c git-bulk-clean -l help                  -d 'Print this help and exit'
complete -c git-bulk-clean -s h                     -d 'Print this help and exit'
complete -c git-bulk-clean -l generate-completions  -r -a 'bash zsh fish' -d 'Print shell completion script for given shell'
"#;

// ── config ───────────────────────────────────────────────────────────────────

struct Config {
    repos: Vec<String>,
    ghq_enable: bool,
    reflog_expire: String,
    aggressive: bool,
    interval_secs: u64,
    num_workers: NonZeroUsize,
    skip_submodules: bool,
    skip_lfs: bool,
    prune_tags: bool,
    prune_branches: bool,
    prune_worktrees: bool,
    protected_branches: Vec<String>,
    credential_helpers: bool,
}

impl Config {
    fn from_env() -> Self {
        Self::from_vars(|k| env::var(k))
    }

    fn from_vars<F>(get: F) -> Self
    where
        F: Fn(&str) -> Result<String, env::VarError>,
    {
        let repos = get("MAINTENANCE_REPOS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();

        Config {
            repos,
            ghq_enable: bool_var(&get, "MAINTENANCE_GHQ_ENABLE", false),
            reflog_expire: {
                let v = get("MAINTENANCE_REFLOG_EXPIRE")
                    .unwrap_or_else(|_| DEFAULT_REFLOG_EXPIRE.to_string());
                if is_valid_reflog_expire(&v) {
                    v
                } else {
                    eprintln!(
                        "[git-bulk-clean] warning: MAINTENANCE_REFLOG_EXPIRE {:?} rejected (dangerous value), using default",
                        v
                    );
                    DEFAULT_REFLOG_EXPIRE.to_string()
                }
            },
            aggressive: bool_var(&get, "MAINTENANCE_AGGRESSIVE", false),
            // 0 would make the daemon loop without sleeping; treat it as invalid
            interval_secs: get("MAINTENANCE_INTERVAL")
                .ok()
                .and_then(|v| v.trim().parse().ok())
                .filter(|&v| v > 0)
                .unwrap_or(DEFAULT_INTERVAL_SECS),
            num_workers: get("MAINTENANCE_WORKERS")
                .ok()
                .and_then(|v| v.trim().parse::<NonZeroUsize>().ok())
                .map(|n| n.min(MAX_WORKERS))
                .unwrap_or(DEFAULT_WORKERS),
            skip_submodules: bool_var(&get, "MAINTENANCE_SKIP_SUBMODULES", false),
            skip_lfs: bool_var(&get, "MAINTENANCE_SKIP_LFS", false),
            prune_tags: bool_var(&get, "MAINTENANCE_PRUNE_TAGS", false),
            prune_branches: bool_var(&get, "MAINTENANCE_PRUNE_BRANCHES", false),
            prune_worktrees: bool_var(&get, "MAINTENANCE_PRUNE_WORKTREES", false),
            protected_branches: get("MAINTENANCE_PROTECTED_BRANCHES")
                .unwrap_or_default()
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            credential_helpers: bool_var(&get, "MAINTENANCE_CREDENTIAL_HELPERS", false),
        }
    }
}

fn bool_var<F>(get: &F, key: &str, default: bool) -> bool
where
    F: Fn(&str) -> Result<String, env::VarError>,
{
    get(key)
        .map(|v| v.trim().eq_ignore_ascii_case("true"))
        .unwrap_or(default)
}

fn is_valid_reflog_expire(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() {
        return false;
    }
    // "never" safely disables expiry (git parses these case-insensitively)
    if v.eq_ignore_ascii_case("never") {
        return true;
    }
    // "now" and "all" expire everything immediately — dangerous
    if v.eq_ignore_ascii_case("now") || v.eq_ignore_ascii_case("all") {
        return false;
    }
    // Allow alphanumeric, '.', '-', space: covers "30.days.ago", "YYYY-MM-DD", "90 days ago"
    v.chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == ' ')
}

// Subset of Config needed by the cleanup pipeline. Shared across workers via Arc.
struct CleanOptions {
    reflog_expire: String,
    aggressive: bool,
    skip_submodules: bool,
    skip_lfs: bool,
    prune_tags: bool,
    prune_branches: bool,
    prune_worktrees: bool,
    protected_branches: Vec<String>,
    credential_helpers: bool,
}

impl CleanOptions {
    fn from_config(cfg: &Config) -> Self {
        CleanOptions {
            reflog_expire: cfg.reflog_expire.clone(),
            aggressive: cfg.aggressive,
            skip_submodules: cfg.skip_submodules,
            skip_lfs: cfg.skip_lfs,
            prune_tags: cfg.prune_tags,
            prune_branches: cfg.prune_branches,
            prune_worktrees: cfg.prune_worktrees,
            protected_branches: cfg.protected_branches.clone(),
            credential_helpers: cfg.credential_helpers,
        }
    }
}

// ── logging ──────────────────────────────────────────────────────────────────

fn format_timestamp(secs: u64) -> String {
    let (h, m, s) = ((secs % 86400) / 3600, (secs % 3600) / 60, secs % 60);
    format!("{h:02}:{m:02}:{s:02}")
}

fn log(msg: &str) {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    eprintln!("[git-bulk-clean {}] {msg}", format_timestamp(secs));
}

fn sanitize_for_log(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

// ── repo collection ──────────────────────────────────────────────────────────

struct RepoInfo {
    path: String,
    kind: RepoKind,
    common_dir: String,
}

fn ghq_repos() -> Result<Vec<String>, String> {
    let output = Command::new("ghq")
        .args(["list", "-p"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("failed to run ghq list -p: {error}"))?;
    if !output.status.success() {
        return Err(format!("ghq list -p exited with {}", output.status));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

// Returns None if `dir` is not a git repository. A single git call covers the
// validity check, the bare/normal distinction, and the canonical git dir used
// to deduplicate repos reached via different spellings (trailing slash,
// symlink, subdirectory of a working tree).
fn probe_repo(dir: &str) -> Option<(RepoKind, String, String)> {
    let canonical_path = std::fs::canonicalize(dir).ok()?;
    if !canonical_path.is_dir() {
        return None;
    }
    let canonical_path = canonical_path.to_string_lossy().into_owned();

    let mut command = hardened_git_command();
    with_git_config(&mut command, &[("core.hooksPath", "/dev/null")]);
    command
        .args([
            "rev-parse",
            "--is-bare-repository",
            "--absolute-git-dir",
            "--path-format=absolute",
            "--git-common-dir",
        ])
        .current_dir(&canonical_path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .and_then(|s| {
            // The common dir identifies linked worktrees that share objects and locks.
            let mut lines = s.lines();
            let is_bare = lines.next()?.trim() == "true";
            let _git_dir = lines.next()?;
            let common_dir = lines.next()?.trim().to_string();
            Some((RepoKind::from_is_bare(is_bare), common_dir, canonical_path))
        })
}

fn configured_paths(cfg: &Config) -> Result<Vec<String>, String> {
    let mut seen: HashSet<String> = cfg.repos.iter().cloned().collect();
    if cfg.ghq_enable {
        seen.extend(ghq_repos()?);
    }
    let mut paths: Vec<String> = seen.into_iter().collect();
    paths.sort();
    Ok(paths)
}

fn collect_repos(cfg: &Config) -> Result<Vec<RepoInfo>, String> {
    // Sort before deduplication so which spelling of a duplicate survives is
    // deterministic, and the final list stays ordered by path.
    let candidates = configured_paths(cfg)?;

    let candidates = Arc::new(candidates);
    let next = Arc::new(AtomicUsize::new(0));
    let worker_count = cfg.num_workers.get().min(candidates.len());
    let handles: Vec<_> = (0..worker_count)
        .map(|_| {
            let candidates = Arc::clone(&candidates);
            let next = Arc::clone(&next);
            thread::spawn(move || {
                let mut found = Vec::new();
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(path) = candidates.get(index) else {
                        break;
                    };
                    if let Some((kind, git_dir, path)) = probe_repo(path) {
                        found.push((
                            index,
                            git_dir.clone(),
                            RepoInfo {
                                path,
                                kind,
                                common_dir: git_dir,
                            },
                        ));
                    }
                }
                found
            })
        })
        .collect();

    let mut probed = Vec::new();
    let mut panicked = 0;
    for handle in handles {
        match handle.join() {
            Ok(found) => probed.extend(found),
            Err(_) => panicked += 1,
        }
    }
    if panicked > 0 {
        return Err(format!(
            "{panicked} repository discovery worker thread(s) panicked"
        ));
    }
    probed.sort_by_key(|(index, _, _)| *index);

    let mut seen_git_dirs: HashSet<String> = HashSet::new();
    let mut repos: Vec<RepoInfo> = Vec::new();
    for (_, git_dir, repo) in probed {
        // Two workers running gc on the same repo concurrently fight over
        // git's locks, so drop paths that resolve to an already-seen git dir.
        if seen_git_dirs.insert(git_dir) {
            repos.push(repo);
        }
    }
    Ok(repos)
}

// ── git command helpers ───────────────────────────────────────────────────────

fn hardened_git_command() -> Command {
    let mut command = Command::new("git");
    for key in DANGEROUS_GIT_ENV {
        command.env_remove(key);
    }
    command.env("GIT_TERMINAL_PROMPT", "0");
    command
}

// Renders `entries` as the GIT_CONFIG_COUNT/KEY_n/VALUE_n triples git reads
// as its highest-priority config layer, overriding every file-based source.
fn with_git_config(command: &mut Command, entries: &[(&str, &str)]) {
    command.env("GIT_CONFIG_COUNT", entries.len().to_string());
    for (index, (key, value)) in entries.iter().enumerate() {
        command
            .env(format!("GIT_CONFIG_KEY_{index}"), key)
            .env(format!("GIT_CONFIG_VALUE_{index}"), value);
    }
}

fn maintenance_git_command(credential_helpers: bool) -> Command {
    let mut command = hardened_git_command();
    let mut entries = vec![("core.hooksPath", "/dev/null")];
    if !credential_helpers {
        // An empty entry at this (last) config layer resets the helper list
        // accumulated from every config file, so no helper can prompt, open a
        // keychain dialog, or hand a token to an unattended fetch.
        entries.push(("credential.helper", ""));
    }
    entries.extend([
        ("core.fsmonitor", "false"),
        ("core.sshCommand", "ssh"),
        ("protocol.ext.allow", "never"),
    ]);
    with_git_config(&mut command, &entries);
    command
}

fn git(dir: &str, args: &[&str]) -> bool {
    git_with(dir, args, false)
}

// Only the phases that talk to a remote (fetch, lfs prune) pass `true`; local
// phases never need a credential and keep the helper reset.
fn git_with(dir: &str, args: &[&str], credential_helpers: bool) -> bool {
    match maintenance_git_command(credential_helpers)
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
    {
        Ok(o) if o.status.success() => true,
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr);
            let msg = msg.trim();
            if !msg.is_empty() {
                log(&format!(
                    "{}: `git {}` — {}",
                    sanitize_for_log(dir),
                    args.join(" "),
                    sanitize_for_log(msg)
                ));
            }
            false
        }
        Err(e) => {
            log(&format!(
                "{}: `git {}` — {e}",
                sanitize_for_log(dir),
                args.join(" ")
            ));
            false
        }
    }
}

// ── repo feature detection ────────────────────────────────────────────────────

fn has_submodules(dir: &str) -> bool {
    Path::new(dir).join(".gitmodules").exists()
}

fn has_lfs(dir: &str) -> bool {
    // filter.lfs.clean is set iff git-lfs was ever initialised in this repo
    let mut command = hardened_git_command();
    with_git_config(&mut command, &[("core.hooksPath", "/dev/null")]);
    command
        .args(["config", "--local", "--get-regexp", "filter\\.lfs\\."])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// ── cleanup phases ────────────────────────────────────────────────────────────

fn phase_fetch(dir: &str, prune_tags: bool, credential_helpers: bool) -> bool {
    // --prune-tags removes local tags absent from the remote — including tags
    // the user created and never pushed — so it stays opt-in.
    if prune_tags {
        git_with(
            dir,
            &["fetch", "--all", "--prune", "--prune-tags"],
            credential_helpers,
        )
    } else {
        git_with(dir, &["fetch", "--all", "--prune"], credential_helpers)
    }
}

fn phase_refs(dir: &str, kind: RepoKind, reflog_expire: &str) -> bool {
    let ok = git(dir, &["pack-refs", "--all"]);
    let ok = if kind.is_bare() {
        ok
    } else {
        ok & git(dir, &["worktree", "prune"])
    };
    let ok = ok
        & git(
            dir,
            &[
                "reflog",
                "expire",
                &format!("--expire={reflog_expire}"),
                "--all",
            ],
        );
    let ok = ok & git(dir, &["rerere", "gc"]);
    ok & git(dir, &["notes", "prune"])
}

fn local_branch_exists(dir: &str, name: &str) -> bool {
    // Fully qualified so a tag with the same name cannot shadow the branch
    let mut command = hardened_git_command();
    with_git_config(&mut command, &[("core.hooksPath", "/dev/null")]);
    command
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

// Returns None when no mainline can be determined; branch pruning is skipped
// then instead of failing every cycle against a nonexistent branch.
fn detect_mainline(dir: &str) -> Option<String> {
    // Try origin's default branch via symbolic-ref (e.g. "origin/main" → "main")
    let mut command = hardened_git_command();
    with_git_config(&mut command, &[("core.hooksPath", "/dev/null")]);
    let out = command
        .args(["symbolic-ref", "--short", "refs/remotes/origin/HEAD"])
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    if let Ok(o) = out {
        if o.status.success() {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            // "origin/main" → "main"
            let branch = match s.split_once('/') {
                Some((_, b)) => b.to_string(),
                None => s,
            };
            // A name starting with '-' would be parsed as a flag downstream
            if !branch.is_empty() && !branch.starts_with('-') {
                return Some(branch);
            }
        }
    }
    // Fallback: "main", then "master" — but only if the branch actually exists
    ["main", "master"]
        .into_iter()
        .find(|name| local_branch_exists(dir, name))
        .map(str::to_string)
}

fn phase_branches(dir: &str, protected_branches: &[String]) -> bool {
    let Some(mainline) = detect_mainline(dir) else {
        log(&format!(
            "{}: no mainline branch found; skipping branch pruning",
            sanitize_for_log(dir)
        ));
        return true;
    };
    // `false`: local branch listing never talks to a remote, but using the
    // same fully hardened command as fetch/push removes the divergence
    // between "read-only local" and "remote-touching" git invocations.
    let out = maintenance_git_command(false)
        .args(["branch", "--merged", &mainline])
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output();
    let out = match out {
        Ok(o) if o.status.success() => o,
        Ok(o) => {
            let msg = String::from_utf8_lossy(&o.stderr);
            let msg = msg.trim();
            if !msg.is_empty() {
                log(&format!(
                    "{}: `git branch --merged {}` — {}",
                    sanitize_for_log(dir),
                    sanitize_for_log(&mainline),
                    sanitize_for_log(msg)
                ));
            }
            return false;
        }
        Err(e) => {
            log(&format!(
                "{}: `git branch --merged {}` — {e}",
                sanitize_for_log(dir),
                sanitize_for_log(&mainline)
            ));
            return false;
        }
    };
    let candidates: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        // '*' marks the checked-out branch and '+' one checked out in another
        // worktree — git refuses to delete either, so skip both up front
        .filter(|l| !l.starts_with('*') && !l.starts_with('+'))
        .map(|l| l.trim().to_string())
        .filter(|b| {
            !b.is_empty()
                && !b.starts_with('(') // skip "(HEAD detached at ...)"
                && !b.starts_with('-') // never let a ref name be parsed as a flag
                && b != &mainline
                && !protected_branches.contains(b)
        })
        .collect();
    if candidates.is_empty() {
        true
    } else {
        // "--" so no branch name can ever be interpreted as an option
        let mut args = vec!["branch", "-d", "--"];
        args.extend(candidates.iter().map(|s| s.as_str()));
        git(dir, &args)
    }
}

// Run a read-only Git command with repository hooks and fsmonitor disabled.
// GIT_OPTIONAL_LOCKS=0 keeps commands such as `git status` from refreshing
// the index as a side effect, which matters for dry-run.
fn git_read_output(dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    let mut command = hardened_git_command();
    with_git_config(
        &mut command,
        &[("core.hooksPath", "/dev/null"), ("core.fsmonitor", "false")],
    );
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(args)
        .current_dir(dir)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitWorktreeEntry {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
    prunable: bool,
    bare: bool,
    detached: bool,
    is_primary: bool,
}

#[derive(Clone, Debug)]
struct GitWorktreeList {
    entries: Vec<GitWorktreeEntry>,
    primary: PathBuf,
    manager_dir: PathBuf,
    common_dir: PathBuf,
}

#[derive(Default)]
struct GitWorktreeBuilder {
    path: Option<PathBuf>,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
    prunable: bool,
    bare: bool,
    detached: bool,
}

impl GitWorktreeBuilder {
    fn is_empty(&self) -> bool {
        self.path.is_none()
            && self.head.is_none()
            && self.branch.is_none()
            && !self.locked
            && !self.prunable
            && !self.bare
            && !self.detached
    }

    fn build(self, is_primary: bool) -> Result<GitWorktreeEntry, String> {
        let path = self
            .path
            .ok_or_else(|| "worktree record has no worktree path".to_string())?;
        if !path.is_absolute() {
            return Err(format!(
                "worktree path is not absolute: {}",
                path.to_string_lossy()
            ));
        }
        Ok(GitWorktreeEntry {
            path,
            head: self.head,
            branch: self.branch,
            locked: self.locked,
            prunable: self.prunable,
            bare: self.bare,
            detached: self.detached,
            is_primary,
        })
    }
}

// `git worktree list --porcelain -z` is parsed as NUL-separated fields. A
// malformed or non-UTF-8 record fails the whole listing instead of silently
// dropping an entry, so an ambiguous path can never become a removal target.
fn list_git_worktrees(dir: &Path) -> Result<GitWorktreeList, String> {
    let common = git_read_output(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    if !common.status.success() {
        return Err(format!(
            "git rev-parse --git-common-dir failed: {}",
            String::from_utf8_lossy(&common.stderr).trim()
        ));
    }
    let common =
        String::from_utf8(common.stdout).map_err(|_| "git common dir is not UTF-8".to_string())?;
    let common = trim_line_end(&common);
    if common.is_empty() {
        return Err("git common dir is empty".to_string());
    }
    let common_dir = std::fs::canonicalize(common)
        .map_err(|error| format!("cannot resolve git common dir {common:?}: {error}"))?;

    let output = git_read_output(dir, &["worktree", "list", "--porcelain", "-z"])?;
    if !output.status.success() {
        return Err(format!(
            "git worktree list failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if output.stdout.is_empty() {
        return Err("git worktree list returned no entries".to_string());
    }

    let mut entries: Vec<GitWorktreeEntry> = Vec::new();
    let mut builder = GitWorktreeBuilder::default();
    let mut finished_record = false;
    for token in output.stdout.split(|byte| *byte == 0) {
        if token.is_empty() {
            if builder.is_empty() {
                if !finished_record {
                    return Err("git worktree list returned an empty record".to_string());
                }
                continue;
            }
            let entry = builder.build(entries.is_empty())?;
            builder = GitWorktreeBuilder::default();
            entries.push(entry);
            finished_record = true;
            continue;
        }
        finished_record = false;
        let text = std::str::from_utf8(token)
            .map_err(|_| "git worktree list returned a non-UTF-8 field".to_string())?;
        if let Some(path) = text.strip_prefix("worktree ") {
            if builder.path.is_some() {
                return Err("worktree record repeats its path".to_string());
            }
            if path.is_empty() {
                return Err("worktree record has an empty path".to_string());
            }
            builder.path = Some(PathBuf::from(path));
        } else if builder.path.is_none() {
            return Err("worktree record starts without a worktree line".to_string());
        } else if let Some(head) = text.strip_prefix("HEAD ") {
            if builder.head.is_some() || head.is_empty() {
                return Err("worktree record has an invalid HEAD field".to_string());
            }
            builder.head = Some(head.to_string());
        } else if let Some(branch) = text.strip_prefix("branch ") {
            if builder.branch.is_some()
                || !branch.starts_with("refs/heads/")
                || branch.len() <= "refs/heads/".len()
            {
                return Err(format!("unexpected worktree branch field {branch:?}"));
            }
            builder.branch = Some(branch["refs/heads/".len()..].to_string());
        } else if text == "detached" {
            builder.detached = true;
        } else if text == "bare" {
            builder.bare = true;
        } else if text == "locked" || text.starts_with("locked ") {
            builder.locked = true;
        } else if text == "prunable" || text.starts_with("prunable ") {
            builder.prunable = true;
        } else {
            return Err(format!("unknown worktree list field {text:?}"));
        }
    }
    if !builder.is_empty() {
        let entry = builder.build(entries.is_empty())?;
        entries.push(entry);
    }
    if entries.is_empty() {
        return Err("git worktree list returned no entries".to_string());
    }
    let mut seen = HashSet::new();
    for entry in &entries {
        if !seen.insert(entry.path.clone()) {
            return Err(format!(
                "git worktree list repeats path {}",
                entry.path.to_string_lossy()
            ));
        }
    }
    let primary = entries[0].path.clone();
    let manager_dir = if primary.exists() {
        primary.clone()
    } else {
        dir.to_path_buf()
    };
    Ok(GitWorktreeList {
        entries,
        primary,
        manager_dir,
        common_dir,
    })
}

fn worktree_is_merged(wt: &Path, mainline: &str) -> bool {
    let Ok(output) = git_read_output(wt, &["merge-base", "--is-ancestor", "HEAD", mainline]) else {
        return false;
    };
    output.status.success()
}

// A worktree with no reachable commit (an unborn HEAD) is never idle — an
// unparseable timestamp must not be mistaken for staleness.
fn worktree_is_idle(wt: &Path) -> bool {
    let Ok(output) = git_read_output(wt, &["log", "-1", "--format=%ct", "HEAD"]) else {
        return false;
    };
    if !output.status.success() {
        return false;
    }
    let Ok(commit_secs) = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse::<u64>()
    else {
        return false;
    };
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(commit_secs);
    now_secs.saturating_sub(commit_secs) > WORKTREE_IDLE_THRESHOLD_SECS
}

fn git_head_published(wt: &Path) -> Result<bool, String> {
    let head = git_read_output(wt, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])?;
    if !head.status.success() {
        return Ok(false);
    }
    let head =
        std::str::from_utf8(&head.stdout).map_err(|_| "git HEAD is not UTF-8".to_string())?;
    if !head.trim().bytes().all(|byte| byte.is_ascii_hexdigit()) || head.trim().is_empty() {
        return Err("git HEAD did not resolve to a commit id".to_string());
    }
    let remotes = git_read_output(wt, &["remote"])?;
    if !remotes.status.success() {
        return Err(format!(
            "git remote failed: {}",
            String::from_utf8_lossy(&remotes.stderr).trim()
        ));
    }
    let remotes = std::str::from_utf8(&remotes.stdout)
        .map_err(|_| "git remote output is not UTF-8".to_string())?;
    let remotes: Vec<&str> = remotes
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    for remote in &remotes {
        if remote.starts_with('-')
            || remote
                .chars()
                .any(|ch| ch.is_control() || ch.is_whitespace())
        {
            return Err(format!("ambiguous git remote name {remote:?}"));
        }
    }
    let refs = git_read_output(
        wt,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)",
            "--contains",
            "HEAD",
            "refs/remotes/",
        ],
    )?;
    if !refs.status.success() {
        return Err(format!(
            "git for-each-ref failed: {}",
            String::from_utf8_lossy(&refs.stderr).trim()
        ));
    }
    let refs = std::str::from_utf8(&refs.stdout)
        .map_err(|_| "git remote refs are not UTF-8".to_string())?;
    Ok(refs.lines().any(|line| {
        let Some((name, symbolic)) = line.split_once('\0') else {
            return false;
        };
        symbolic.is_empty()
            && remotes.iter().any(|remote| {
                name.strip_prefix("refs/remotes/")
                    .and_then(|name| name.strip_prefix(remote))
                    .is_some_and(|suffix| suffix.starts_with('/') && suffix.len() > 1)
            })
    }))
}

fn git_remote_fingerprint(wt: &Path) -> String {
    let head = git_read_output(wt, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
        .unwrap_or_else(|| "unresolved".to_string());
    let remotes = git_read_output(wt, &["remote"])
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_else(|| "<remote-error>".to_string());
    let refs = git_read_output(
        wt,
        &[
            "for-each-ref",
            "--format=%(refname)%00%(symref)%00%(objectname)",
            "refs/remotes/",
        ],
    )
    .ok()
    .filter(|output| output.status.success())
    .map(|output| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(|line| line.split('\0').collect::<Vec<_>>().join(":"))
            .collect::<Vec<_>>()
            .join("\n")
    })
    .unwrap_or_else(|| "<refs-error>".to_string());
    format!("{head}\n{remotes}\n{refs}")
}

// Working directories of the processes this user can inspect: a shell, an
// editor, or a coding agent sitting in a worktree marks it as in use. None
// when they cannot be listed.
#[cfg(target_os = "linux")]
fn process_cwds() -> Option<Vec<PathBuf>> {
    let entries = std::fs::read_dir("/proc").ok()?;
    let cwds: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|entry| {
            entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.bytes().all(|b| b.is_ascii_digit()))
        })
        // Other users' processes are unreadable and are skipped.
        .filter_map(|entry| std::fs::read_link(entry.path().join("cwd")).ok())
        .collect();
    // This process's own entry is always readable, so an empty list means
    // /proc is not the procfs it appears to be.
    (!cwds.is_empty()).then_some(cwds)
}

#[cfg(target_os = "macos")]
fn process_cwds() -> Option<Vec<PathBuf>> {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    use std::io::Read;

    // An absolute path: the Nix wrapper's PATH does not contain lsof, and a
    // PATH lookup would run whichever binary the environment puts first.
    let mut child = Command::new("/usr/sbin/lsof")
        .args(["-a", "-d", "cwd", "-F", "n", "-w"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    // Read on another thread: the listing outgrows a pipe buffer, and lsof
    // blocks on a full pipe and would never exit. A hung lsof (a stuck
    // network mount) is killed rather than stalling this worker forever.
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.read_to_end(&mut bytes).map(|_| bytes)
    });
    let deadline = Instant::now() + LSOF_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let stdout = reader.join().ok()?.ok()?;
    let cwds: Vec<PathBuf> = stdout
        .split(|&b| b == b'\n')
        .filter_map(|line| line.strip_prefix(b"n"))
        .map(|path| PathBuf::from(OsStr::from_bytes(path)))
        .collect();
    // lsof always reports this process's own cwd, so an empty list means it
    // failed whatever its exit status.
    (!cwds.is_empty()).then_some(cwds)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_cwds() -> Option<Vec<PathBuf>> {
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RemoveReason {
    Merged,
    Idle,
}

impl RemoveReason {
    fn as_str(self) -> &'static str {
        match self {
            RemoveReason::Merged => "merged into mainline",
            RemoveReason::Idle => "idle 3+ days",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum KeepReason {
    Identity,
    Protected,
    Locked,
    InUse,
    Recent,
    Unpublished,
    NonemptyCommit,
    DirtyFiles,
    InspectionFailed,
}

impl KeepReason {
    fn as_str(self) -> &'static str {
        match self {
            KeepReason::Identity => "identity",
            KeepReason::Protected => "protected",
            KeepReason::Locked => "locked",
            KeepReason::InUse => "in_use",
            KeepReason::Recent => "recent",
            KeepReason::Unpublished => "unpublished",
            KeepReason::NonemptyCommit => "nonempty_commit",
            KeepReason::DirtyFiles => "dirty_files",
            KeepReason::InspectionFailed => "inspection_failed",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KeepDetail {
    reason: KeepReason,
    detail: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Management {
    Git,
    Jj,
    Both,
}

impl Management {
    fn label(self) -> &'static str {
        match self {
            Management::Git => "git",
            Management::Jj => "jj",
            Management::Both => "jj, also git",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct GitCandidateInfo {
    common_dir: PathBuf,
    manager_dir: PathBuf,
    primary_path: PathBuf,
    raw_path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
    prunable: bool,
    is_primary: bool,
    mainline: Option<String>,
    remove_reason: RemoveReason,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct JjCandidateInfo {
    shared_repo: PathBuf,
    shared_repo_dev_ino: Option<(u64, u64)>,
    manager_root: PathBuf,
    name: String,
    raw_root: PathBuf,
    target_commit: String,
    op_id: String,
}

#[derive(Clone, Debug)]
struct WorktreeCandidate {
    path: PathBuf,
    dev_ino: Option<(u64, u64)>,
    git: Option<GitCandidateInfo>,
    jj: Option<JjCandidateInfo>,
    discovery_reasons: Vec<KeepDetail>,
}

impl WorktreeCandidate {
    fn management(&self) -> Management {
        match (&self.git, &self.jj) {
            (Some(_), Some(_)) => Management::Both,
            (Some(_), None) => Management::Git,
            (None, Some(_)) => Management::Jj,
            (None, None) => Management::Git,
        }
    }

    fn log_prefix(&self) -> &Path {
        if let Some(git) = &self.git {
            return &git.manager_dir;
        }
        if let Some(jj) = &self.jj {
            return &jj.manager_root;
        }
        &self.path
    }
}

struct Fingerprint(u64);

impl Fingerprint {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_str(&mut self, value: &str) {
        self.write(value.as_bytes());
        self.write(&[0]);
    }

    fn write_path(&mut self, path: &Path) {
        self.write(path.as_os_str().as_bytes());
        self.write(&[0]);
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn age_is_recent(modified: SystemTime) -> bool {
    let threshold = Duration::from_secs(WORKTREE_IDLE_THRESHOLD_SECS);
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age <= threshold,
        // A modification time in the future is treated as recent, never old.
        Err(_) => true,
    }
}

fn modified_stamp(modified: SystemTime) -> (u64, u32) {
    modified
        .duration_since(UNIX_EPOCH)
        .map(|duration| (duration.as_secs(), duration.subsec_nanos()))
        .unwrap_or((0, 0))
}

fn trim_line_end(text: &str) -> &str {
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.strip_suffix('\r').unwrap_or(text)
}

fn check_admin_files(paths: &[PathBuf]) -> Result<(bool, u64), String> {
    let mut recent = false;
    let mut fingerprint = Fingerprint::new();
    for path in paths {
        let metadata = std::fs::symlink_metadata(path)
            .map_err(|error| format!("cannot read admin file {}: {error}", path.display()))?;
        if !metadata.file_type().is_file() {
            return Err(format!(
                "admin path is not a regular file: {}",
                path.display()
            ));
        }
        let modified = metadata
            .modified()
            .map_err(|error| format!("cannot read mtime of {}: {error}", path.display()))?;
        if age_is_recent(modified) {
            recent = true;
        }
        fingerprint.write_path(path);
        let (secs, nanos) = modified_stamp(modified);
        fingerprint.write_str(&format!("{secs}:{nanos}"));
    }
    Ok((recent, fingerprint.finish()))
}

fn git_admin_dir(wt: &Path) -> Result<PathBuf, String> {
    let output = git_read_output(wt, &["rev-parse", "--absolute-git-dir"])?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse --absolute-git-dir failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let path = trim_line_end(
        std::str::from_utf8(&output.stdout)
            .map_err(|_| "git admin dir is not UTF-8".to_string())?,
    );
    if path.is_empty() {
        return Err("git admin dir is empty".to_string());
    }
    std::fs::canonicalize(path)
        .map_err(|error| format!("cannot resolve git admin dir {path:?}: {error}"))
}

fn git_admin_files(wt: &Path) -> Result<Vec<PathBuf>, String> {
    let admin = git_admin_dir(wt)?;
    Ok(["gitdir", "HEAD", "index"]
        .into_iter()
        .map(|name| admin.join(name))
        .collect())
}

fn jj_admin_files(root: &Path) -> Vec<PathBuf> {
    let jj = root.join(".jj");
    vec![
        jj.join("repo"),
        jj.join("working_copy").join("checkout"),
        jj.join("working_copy").join("tree_state"),
        jj.join("working_copy").join("type"),
    ]
}

#[derive(Clone, Debug)]
enum RealKind {
    File { executable: bool },
    Symlink { target: Vec<u8> },
    Other,
}

#[derive(Clone, Debug)]
struct RealEntry {
    kind: RealKind,
    stamp: (u64, u32),
    size: u64,
}

#[derive(Clone, Debug, Default)]
struct RealTree {
    entries: BTreeMap<PathBuf, RealEntry>,
    dirs: BTreeMap<PathBuf, (u64, u32)>,
    recent: bool,
    issues: Vec<String>,
    fingerprint: u64,
}

fn relative_path_under_admin(path: &Path, names: &[&str]) -> bool {
    path.components()
        .next()
        .is_some_and(|component| match component {
            std::path::Component::Normal(name) => {
                names.iter().any(|name_| OsStr::new(name_) == name)
            }
            _ => false,
        })
}

fn scan_real_tree(root: &Path, excluded_names: &BTreeSet<OsString>) -> RealTree {
    let mut tree = RealTree::default();
    let mut fingerprint = Fingerprint::new();
    let root_meta = match std::fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(error) => {
            tree.issues.push(format!(
                "cannot inspect directory {}: {error}",
                root.display()
            ));
            tree.fingerprint = fingerprint.finish();
            return tree;
        }
    };
    if !root_meta.file_type().is_dir() {
        tree.issues
            .push(format!("{} is not a directory", root.display()));
        tree.fingerprint = fingerprint.finish();
        return tree;
    }
    let root_dev = root_meta.dev();
    let root_modified = root_meta.modified().ok();
    if let Some(modified) = root_modified {
        if age_is_recent(modified) {
            tree.recent = true;
        }
        fingerprint.write_path(root);
        let (secs, nanos) = modified_stamp(modified);
        fingerprint.write_str(&format!("{secs}:{nanos}"));
    } else {
        tree.recent = true;
        tree.issues
            .push(format!("cannot read directory mtime of {}", root.display()));
    }
    let mut stack: Vec<(PathBuf, PathBuf)> = vec![(root.to_path_buf(), PathBuf::new())];
    while let Some((abs_dir, rel_dir)) = stack.pop() {
        let entries = match std::fs::read_dir(&abs_dir) {
            Ok(entries) => entries,
            Err(error) => {
                tree.issues.push(format!(
                    "cannot read directory {}: {error}",
                    sanitize_for_log(&rel_dir.to_string_lossy())
                ));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tree.issues.push(format!(
                        "cannot read an entry in {}: {error}",
                        sanitize_for_log(&rel_dir.to_string_lossy())
                    ));
                    continue;
                }
            };
            let name = entry.file_name();
            let rel = if rel_dir.as_os_str().is_empty() {
                PathBuf::from(&name)
            } else {
                rel_dir.join(&name)
            };
            let abs = entry.path();
            let metadata = match std::fs::symlink_metadata(&abs) {
                Ok(metadata) => metadata,
                Err(error) => {
                    tree.issues.push(format!(
                        "cannot inspect {}: {error}",
                        sanitize_for_log(&rel.to_string_lossy())
                    ));
                    continue;
                }
            };
            let is_git = name == OsStr::new(".git");
            let is_jj = name == OsStr::new(".jj");
            if rel_dir.as_os_str().is_empty() && excluded_names.contains(&name) {
                continue;
            }
            if is_git || is_jj {
                tree.issues.push(format!(
                    "unknown nested checkout at {}",
                    sanitize_for_log(&rel.to_string_lossy())
                ));
                continue;
            }
            if metadata.dev() != root_dev {
                tree.issues.push(format!(
                    "path is on a different filesystem: {}",
                    sanitize_for_log(&rel.to_string_lossy())
                ));
                continue;
            }
            let modified = match metadata.modified() {
                Ok(modified) => modified,
                Err(error) => {
                    tree.recent = true;
                    tree.issues.push(format!(
                        "cannot read mtime of {}: {error}",
                        sanitize_for_log(&rel.to_string_lossy())
                    ));
                    continue;
                }
            };
            if age_is_recent(modified) {
                tree.recent = true;
            }
            let stamp = modified_stamp(modified);
            let file_type = metadata.file_type();
            if file_type.is_dir() {
                tree.dirs.insert(rel.clone(), stamp);
                stack.push((abs, rel));
            } else if file_type.is_symlink() {
                match std::fs::read_link(&abs) {
                    Ok(target) => {
                        tree.entries.insert(
                            rel,
                            RealEntry {
                                kind: RealKind::Symlink {
                                    target: target.as_os_str().as_bytes().to_vec(),
                                },
                                stamp,
                                size: metadata.len(),
                            },
                        );
                    }
                    Err(error) => {
                        tree.issues.push(format!(
                            "cannot read symlink {}: {error}",
                            sanitize_for_log(&rel.to_string_lossy())
                        ));
                    }
                }
            } else if file_type.is_file() {
                tree.entries.insert(
                    rel,
                    RealEntry {
                        kind: RealKind::File {
                            executable: metadata.mode() & 0o111 != 0,
                        },
                        stamp,
                        size: metadata.len(),
                    },
                );
            } else {
                tree.issues.push(format!(
                    "unsupported file type at {}",
                    sanitize_for_log(&rel.to_string_lossy())
                ));
                tree.entries.insert(
                    rel,
                    RealEntry {
                        kind: RealKind::Other,
                        stamp,
                        size: metadata.len(),
                    },
                );
            }
        }
    }
    for (rel, stamp) in &tree.dirs {
        fingerprint.write_str("dir");
        fingerprint.write_path(rel);
        fingerprint.write_str(&format!("{}:{}", stamp.0, stamp.1));
    }
    for (rel, entry) in &tree.entries {
        fingerprint.write_str("entry");
        fingerprint.write_path(rel);
        fingerprint.write_str(&format!(
            "{}:{}:{}",
            entry.stamp.0, entry.stamp.1, entry.size
        ));
        match &entry.kind {
            RealKind::File { executable } => {
                fingerprint.write_str(if *executable { "file:x" } else { "file:-" });
            }
            RealKind::Symlink { target } => {
                fingerprint.write_str("symlink");
                fingerprint.write(target);
                fingerprint.write(&[0]);
            }
            RealKind::Other => fingerprint.write_str("other"),
        }
    }
    tree.fingerprint = fingerprint.finish();
    tree
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum GitTreeKind {
    File { executable: bool },
    Symlink,
    Submodule,
}

#[derive(Clone, Debug)]
struct GitTreeItem {
    oid: String,
    kind: GitTreeKind,
}

#[derive(Clone, Debug, Default)]
struct JjTreeCheck {
    dirty: Vec<String>,
    inspection: Vec<String>,
}

fn is_hex_id(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_hex_commit(value: &str) -> bool {
    (value.len() == 40 || value.len() == 64) && is_hex_id(value)
}

fn git_backend_command(git_dir: &Path) -> Command {
    let mut command = hardened_git_command();
    with_git_config(
        &mut command,
        &[("core.hooksPath", "/dev/null"), ("core.fsmonitor", "false")],
    );
    command
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("--no-optional-locks")
        .arg("--git-dir")
        .arg(git_dir)
        .current_dir(git_dir);
    command
}

fn git_backend_output(git_dir: &Path, args: &[&str]) -> Result<std::process::Output, String> {
    git_backend_command(git_dir)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("failed to run git {}: {error}", args.join(" ")))
}

fn git_commit_tree(git_dir: &Path, commit: &str) -> Result<String, String> {
    if !is_hex_commit(commit) {
        return Err(format!("invalid commit id {commit:?}"));
    }
    let output = git_backend_output(
        git_dir,
        &["rev-parse", "--verify", &format!("{commit}^{{tree}}")],
    )?;
    if !output.status.success() {
        return Err(format!(
            "git rev-parse tree failed for {commit}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let tree = std::str::from_utf8(&output.stdout)
        .map_err(|_| "git tree id is not UTF-8".to_string())?
        .trim()
        .to_string();
    if !is_hex_id(&tree) {
        return Err(format!("git tree id is invalid: {tree:?}"));
    }
    Ok(tree)
}

fn read_git_tree(git_dir: &Path, commit: &str) -> Result<BTreeMap<PathBuf, GitTreeItem>, String> {
    if !is_hex_commit(commit) {
        return Err(format!("invalid commit id {commit:?}"));
    }
    let output = git_backend_output(git_dir, &["ls-tree", "-r", "-z", "--full-tree", commit])?;
    if !output.status.success() {
        return Err(format!(
            "git ls-tree failed for {commit}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() {
        return Err(format!(
            "git ls-tree wrote to stderr: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut entries = BTreeMap::new();
    for token in output.stdout.split(|byte| *byte == 0) {
        if token.is_empty() {
            continue;
        }
        let Some(tab) = token.iter().position(|byte| *byte == b'\t') else {
            return Err("git ls-tree entry has no path separator".to_string());
        };
        let meta = std::str::from_utf8(&token[..tab])
            .map_err(|_| "git ls-tree metadata is not UTF-8".to_string())?;
        let parts: Vec<&str> = meta.split_whitespace().collect();
        if parts.len() != 3 {
            return Err(format!("unexpected git ls-tree metadata {meta:?}"));
        }
        let (mode, object_type, oid) = (parts[0], parts[1], parts[2]);
        if !is_hex_id(oid) {
            return Err(format!("invalid git object id {oid:?}"));
        }
        let kind = match (mode, object_type) {
            ("100644", "blob") => GitTreeKind::File { executable: false },
            ("100755", "blob") => GitTreeKind::File { executable: true },
            ("120000", "blob") => GitTreeKind::Symlink,
            ("160000", "commit") => GitTreeKind::Submodule,
            _ => {
                return Err(format!(
                    "unsupported tree entry mode {mode} object {object_type}"
                ));
            }
        };
        let path_bytes = &token[tab + 1..];
        if path_bytes.is_empty() || path_bytes[0] == b'/' {
            return Err("git tree path is not relative".to_string());
        }
        if path_bytes
            .split(|byte| *byte == b'/')
            .any(|part| part.is_empty() || part == b"." || part == b"..")
        {
            return Err("git tree path has an ambiguous component".to_string());
        }
        let path = PathBuf::from(OsString::from_vec(path_bytes.to_vec()));
        if entries
            .insert(
                path,
                GitTreeItem {
                    oid: oid.to_string(),
                    kind,
                },
            )
            .is_some()
        {
            return Err("git tree repeats a path".to_string());
        }
    }
    Ok(entries)
}

fn read_git_blobs(git_dir: &Path, oids: &[String]) -> Result<HashMap<String, Vec<u8>>, String> {
    let mut unique: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for oid in oids {
        if seen.insert(oid.clone()) {
            unique.push(oid.clone());
        }
    }
    if unique.is_empty() {
        return Ok(HashMap::new());
    }
    let mut input = String::new();
    for oid in &unique {
        if !is_hex_id(oid) {
            return Err(format!("invalid git blob id {oid:?}"));
        }
        input.push_str(oid);
        input.push('\n');
    }
    let mut child = git_backend_command(git_dir)
        .args(["cat-file", "--batch"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start git cat-file: {error}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "git cat-file has no stdin".to_string())?;
    let writer = thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child
        .wait_with_output()
        .map_err(|error| format!("git cat-file failed: {error}"))?;
    match writer.join() {
        Ok(Ok(())) => {}
        Ok(Err(error)) => return Err(format!("failed to write git cat-file input: {error}")),
        Err(_) => return Err("git cat-file stdin writer panicked".to_string()),
    }
    if !output.status.success() {
        return Err(format!(
            "git cat-file failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() {
        return Err(format!(
            "git cat-file wrote to stderr: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut blobs = HashMap::new();
    let mut pos = 0usize;
    for oid in &unique {
        let rest = &output.stdout[pos..];
        let Some(newline) = rest.iter().position(|byte| *byte == b'\n') else {
            return Err("git cat-file output ended before a header".to_string());
        };
        let header = std::str::from_utf8(&rest[..newline])
            .map_err(|_| "git cat-file header is not UTF-8".to_string())?;
        let parts: Vec<&str> = header.split_whitespace().collect();
        if parts.len() != 3 || parts[0] != oid || parts[1] != "blob" {
            return Err(format!("unexpected git cat-file header {header:?}"));
        }
        let size: usize = parts[2]
            .parse()
            .map_err(|_| format!("invalid git blob size in {header:?}"))?;
        let start = pos + newline + 1;
        let end = start
            .checked_add(size)
            .ok_or_else(|| "git blob size overflow".to_string())?;
        if end > output.stdout.len() {
            return Err("git cat-file content is truncated".to_string());
        }
        blobs.insert(oid.clone(), output.stdout[start..end].to_vec());
        if output.stdout.get(end) != Some(&b'\n') {
            return Err("git cat-file content is not newline terminated".to_string());
        }
        pos = end + 1;
    }
    if pos != output.stdout.len() {
        return Err("git cat-file returned unexpected trailing output".to_string());
    }
    Ok(blobs)
}

fn git_filter_configured(wt: &Path) -> Result<bool, String> {
    let output = git_read_output(wt, &["config", "--local", "--get-regexp", "^filter\\."])?;
    if output.status.success() {
        if !output.stdout.is_empty() {
            return Ok(true);
        }
    } else if output.status.code() != Some(1) {
        return Err(format!(
            "git config failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut attributes = vec![wt.join(".gitattributes")];
    if let Ok(admin) = git_admin_dir(wt) {
        attributes.push(admin.join("info").join("attributes"));
    }
    for path in attributes {
        if let Ok(text) = std::fs::read_to_string(&path) {
            if text.lines().any(|line| {
                let line = line.trim();
                !line.starts_with('#') && line.contains("filter=")
            }) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// Git status hides paths marked assume-unchanged or skip-worktree, so it
// cannot prove that a tracked worktree file still matches its index entry.
// Only the ordinary "H" tag is safe; every other index flag (or an unreadable
// index listing) holds removal.
fn git_index_flags_clear(wt: &Path) -> Result<(), String> {
    let output = git_read_output(wt, &["ls-files", "-v", "-z"])?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files -v -z failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() {
        return Err(format!(
            "git ls-files -v -z wrote to stderr: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    for token in output.stdout.split(|byte| *byte == 0) {
        if token.is_empty() {
            continue;
        }
        if token.len() < 3 || token[1] != b' ' {
            return Err("git ls-files -v -z returned a malformed record".to_string());
        }
        let tag = token[0];
        let path = &token[2..];
        if path.is_empty() {
            return Err("git ls-files -v -z returned an empty path".to_string());
        }
        let path = sanitize_for_log(&String::from_utf8_lossy(path));
        match tag {
            b'H' => {}
            b'S' => {
                return Err(format!(
                    "git index path {path} is marked skip-worktree (tag S)"
                ));
            }
            tag if tag.is_ascii_lowercase() => {
                return Err(format!(
                    "git index path {path} is marked assume-unchanged or skip-worktree (tag {})",
                    char::from(tag)
                ));
            }
            tag => {
                return Err(format!(
                    "git index path {path} has unsupported index flag {}",
                    char::from(tag)
                ));
            }
        }
    }
    Ok(())
}

fn git_status_dirty(wt: &Path, ignore_jj_admin: bool) -> Result<Vec<String>, String> {
    if git_filter_configured(wt)? {
        return Err("git filter configuration prevents verifying worktree contents".to_string());
    }
    git_index_flags_clear(wt)?;
    let output = git_read_output(
        wt,
        &[
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignored=matching",
        ],
    )?;
    if !output.status.success() {
        return Err(format!(
            "git status failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let mut dirty = Vec::new();
    let mut tokens = output.stdout.split(|byte| *byte == 0);
    while let Some(token) = tokens.next() {
        if token.is_empty() {
            continue;
        }
        if token.len() < 4 || token[2] != b' ' {
            return Err("git status returned a malformed record".to_string());
        }
        let status = &token[..2];
        let path_bytes = &token[3..];
        let path = PathBuf::from(OsString::from_vec(path_bytes.to_vec()));
        let admin = relative_path_under_admin(
            &path,
            if ignore_jj_admin {
                &[".git", ".jj"]
            } else {
                &[".git"]
            },
        );
        if !admin {
            dirty.push(format!(
                "{} {}",
                String::from_utf8_lossy(status),
                sanitize_for_log(&path.to_string_lossy())
            ));
        }
        if status.iter().any(|byte| *byte == b'R' || *byte == b'C') {
            let Some(original) = tokens.next() else {
                return Err("git status rename record is truncated".to_string());
            };
            let original_path = PathBuf::from(OsString::from_vec(original.to_vec()));
            let original_admin = relative_path_under_admin(
                &original_path,
                if ignore_jj_admin {
                    &[".git", ".jj"]
                } else {
                    &[".git"]
                },
            );
            if !original_admin {
                dirty.push(format!(
                    "{} {}",
                    String::from_utf8_lossy(status),
                    sanitize_for_log(&original_path.to_string_lossy())
                ));
            }
        }
    }
    Ok(dirty)
}

const JJ_WORKSPACE_TEMPLATE: &str =
    r#"json(name) ++ "\0" ++ if(root, root, "") ++ "\0" ++ target.commit_id() ++ "\0""#;
const JJ_COMMIT_TEMPLATE: &str = r#"commit_id ++ "\0" ++ parents.map(|p| p.commit_id()).join(" ") ++ "\0" ++ json(description) ++ "\0" ++ conflict ++ "\0" ++ local_bookmarks.len() ++ "\0" ++ remote_bookmarks.len() ++ "\0" ++ tags.len() ++ "\0" ++ working_copies.len() ++ "\0""#;

fn jj_base_command() -> Command {
    let mut command = Command::new("jj");
    command.arg("--no-pager").arg("--color=never");
    command
}

fn jj_output(root: &Path, op: Option<&str>, args: &[&str]) -> Result<std::process::Output, String> {
    let mut command = jj_base_command();
    command
        .arg("--repository")
        .arg(root)
        .arg("--ignore-working-copy");
    if let Some(op) = op {
        command.arg(format!("--at-op={op}"));
    }
    command
        .args(args)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| format!("failed to run jj {}: {error}", args.join(" ")))
}

fn jj_stderr_is_known_warning(stderr: &[u8]) -> bool {
    let text = String::from_utf8_lossy(stderr);
    text.lines().all(|line| {
        line == "Warning: Per-repo config not found. Generating an empty one."
            || line
                == "Per-repo config is stored in the same directory as your user config for security reasons."
            || line
                == "If you work across multiple computers, you may want to keep your user config directory in sync."
    })
}

fn jj_checked_output(root: &Path, op: Option<&str>, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = jj_output(root, op, args)?;
    if !output.status.success() {
        return Err(format!(
            "jj {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() && !jj_stderr_is_known_warning(&output.stderr) {
        return Err(format!(
            "jj {} wrote to stderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(output.stdout)
}

fn jj_version_supported() -> Result<(), String> {
    let output = Command::new("jj")
        .arg("--version")
        .output()
        .map_err(|error| format!("failed to run jj --version: {error}"))?;
    if !output.status.success() {
        return Err(format!("jj --version exited with {}", output.status));
    }
    if !output.stderr.is_empty() && !jj_stderr_is_known_warning(&output.stderr) {
        return Err(format!(
            "jj --version wrote to stderr: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "jj --version output is not UTF-8".to_string())?;
    let version = text
        .split_whitespace()
        .nth(1)
        .ok_or_else(|| format!("cannot parse jj version from {text:?}"))?;
    let mut numbers = version.split('.');
    let major: u64 = numbers
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("cannot parse jj version {version:?}"))?;
    let minor: u64 = numbers
        .next()
        .and_then(|value| value.parse().ok())
        .ok_or_else(|| format!("cannot parse jj version {version:?}"))?;
    if major > 0 || minor >= JJ_MIN_MINOR_VERSION {
        Ok(())
    } else {
        Err(format!(
            "jj version {version} is older than 0.{JJ_MIN_MINOR_VERSION}"
        ))
    }
}

fn parse_json_string(input: &str) -> Result<String, String> {
    let bytes = input.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' || bytes[bytes.len() - 1] != b'"' {
        return Err(format!("not a JSON string: {input:?}"));
    }
    let inner = &input[1..input.len() - 1];
    let mut chars = inner.chars();
    let mut parsed = String::new();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            if ch == '"' {
                return Err("unescaped quote in JSON string".to_string());
            }
            parsed.push(ch);
            continue;
        }
        let escaped = chars
            .next()
            .ok_or_else(|| "truncated JSON escape".to_string())?;
        match escaped {
            '"' => parsed.push('"'),
            '\\' => parsed.push('\\'),
            '/' => parsed.push('/'),
            'b' => parsed.push('\u{0008}'),
            'f' => parsed.push('\u{000c}'),
            'n' => parsed.push('\n'),
            'r' => parsed.push('\r'),
            't' => parsed.push('\t'),
            'u' => {
                let mut code = 0u32;
                for _ in 0..4 {
                    let digit = chars
                        .next()
                        .and_then(|ch| ch.to_digit(16))
                        .ok_or_else(|| "invalid JSON unicode escape".to_string())?;
                    code = code * 16 + digit;
                }
                if (0xD800..=0xDBFF).contains(&code) {
                    if chars.next() != Some('\\') || chars.next() != Some('u') {
                        return Err("JSON surrogate pair is incomplete".to_string());
                    }
                    let mut low = 0u32;
                    for _ in 0..4 {
                        let digit = chars
                            .next()
                            .and_then(|ch| ch.to_digit(16))
                            .ok_or_else(|| "invalid JSON unicode escape".to_string())?;
                        low = low * 16 + digit;
                    }
                    if !(0xDC00..=0xDFFF).contains(&low) {
                        return Err("JSON surrogate pair is invalid".to_string());
                    }
                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                }
                let scalar =
                    char::from_u32(code).ok_or_else(|| "JSON code point is invalid".to_string())?;
                parsed.push(scalar);
            }
            other => return Err(format!("unknown JSON escape \\{other}")),
        }
    }
    Ok(parsed)
}

fn parse_boolean(text: &str, name: &str) -> Result<bool, String> {
    match text {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(format!("unexpected {name} value {other:?}")),
    }
}

#[derive(Clone, Debug)]
struct JjWorkspaceEntry {
    name: String,
    root: PathBuf,
    target_commit: String,
}

fn parse_jj_workspaces(stdout: &[u8]) -> Result<Vec<JjWorkspaceEntry>, String> {
    let tokens: Vec<&[u8]> = stdout.split(|byte| *byte == 0).collect();
    let mut entries = Vec::new();
    let mut seen_names = HashSet::new();
    let mut index = 0usize;
    loop {
        if tokens[index..].iter().all(|token| token.is_empty()) {
            break;
        }
        if index + 3 > tokens.len() {
            return Err("jj workspace list returned a truncated record".to_string());
        }
        let name = std::str::from_utf8(tokens[index])
            .map_err(|_| "jj workspace name is not UTF-8".to_string())?;
        let name = parse_json_string(name)?;
        if name.is_empty() || name.contains('\0') {
            return Err("jj workspace name is empty or contains NUL".to_string());
        }
        if !seen_names.insert(name.clone()) {
            return Err(format!("jj workspace list repeats name {name:?}"));
        }
        let root = std::str::from_utf8(tokens[index + 1])
            .map_err(|_| "jj workspace root is not UTF-8".to_string())?;
        let target = std::str::from_utf8(tokens[index + 2])
            .map_err(|_| "jj workspace target commit is not UTF-8".to_string())?;
        if !is_hex_commit(target) {
            return Err(format!("jj workspace has invalid target commit {target:?}"));
        }
        entries.push(JjWorkspaceEntry {
            name,
            root: if root.is_empty() {
                PathBuf::new()
            } else {
                PathBuf::from(root)
            },
            target_commit: target.to_string(),
        });
        index += 3;
    }
    if entries.is_empty() {
        return Err("jj workspace list returned no workspaces".to_string());
    }
    Ok(entries)
}

fn query_jj_workspaces(
    manager_root: &Path,
    op: Option<&str>,
) -> Result<Vec<JjWorkspaceEntry>, String> {
    let stdout = jj_checked_output(
        manager_root,
        op,
        &["workspace", "list", "-T", JJ_WORKSPACE_TEMPLATE],
    )?;
    parse_jj_workspaces(&stdout)
}

fn jj_current_operation(root: &Path) -> Result<String, String> {
    let stdout = jj_checked_output(
        root,
        Some("@"),
        &["op", "log", "-n", "1", "--no-graph", "-T", "id"],
    )?;
    let op = std::str::from_utf8(&stdout)
        .map_err(|_| "jj operation id is not UTF-8".to_string())?
        .trim()
        .to_string();
    if !is_hex_id(&op) || op.len() < 16 {
        return Err(format!("jj operation id is invalid: {op:?}"));
    }
    Ok(op)
}

fn jj_op_heads(shared_repo: &Path) -> Result<Vec<String>, String> {
    let dir = shared_repo.join("op_heads").join("heads");
    let entries = std::fs::read_dir(&dir)
        .map_err(|error| format!("cannot read jj operation heads {}: {error}", dir.display()))?;
    let mut heads = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("cannot read a jj operation head: {error}"))?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "jj operation head name is not UTF-8".to_string())?;
        if !is_hex_id(&name) {
            return Err(format!("unexpected jj operation head entry {name:?}"));
        }
        let file_type = entry
            .file_type()
            .map_err(|error| format!("cannot inspect jj operation head {name:?}: {error}"))?;
        if !file_type.is_file() {
            return Err(format!("jj operation head {name:?} is not a file"));
        }
        heads.push(name);
    }
    heads.sort();
    Ok(heads)
}

fn jj_pin_operation(manager_root: &Path, shared_repo: &Path) -> Result<String, String> {
    let op = jj_current_operation(manager_root)?;
    let heads = jj_op_heads(shared_repo)?;
    if heads.len() != 1 {
        return Err(format!("jj repository has {} operation heads", heads.len()));
    }
    if heads[0] != op {
        return Err(format!(
            "jj operation head {} does not match current operation {op}",
            heads[0]
        ));
    }
    Ok(op)
}

struct JjLocation {
    shared_repo: PathBuf,
    manager_root: PathBuf,
    is_main: bool,
}

fn resolve_jj_shared_repo(root: &Path) -> Result<JjLocation, String> {
    let root = std::fs::canonicalize(root).map_err(|error| {
        format!(
            "cannot resolve jj workspace root {}: {error}",
            root.display()
        )
    })?;
    let jj_dir = root.join(".jj");
    let jj_meta = std::fs::symlink_metadata(&jj_dir)
        .map_err(|error| format!("cannot read {}: {error}", jj_dir.display()))?;
    if !jj_meta.file_type().is_dir() {
        return Err(format!("{} is not a directory", jj_dir.display()));
    }
    let repo_entry = jj_dir.join("repo");
    let repo_meta = std::fs::symlink_metadata(&repo_entry)
        .map_err(|error| format!("cannot read {}: {error}", repo_entry.display()))?;
    if repo_meta.file_type().is_dir() {
        let shared_repo = std::fs::canonicalize(&repo_entry)
            .map_err(|error| format!("cannot resolve {}: {error}", repo_entry.display()))?;
        return Ok(JjLocation {
            shared_repo,
            manager_root: root,
            is_main: true,
        });
    }
    if !repo_meta.file_type().is_file() {
        return Err(format!(
            "{} is not a file or directory",
            repo_entry.display()
        ));
    }
    let target = std::fs::read_to_string(&repo_entry)
        .map_err(|error| format!("cannot read {}: {error}", repo_entry.display()))?;
    let target = trim_line_end(&target);
    if target.is_empty() || target.contains('\0') {
        return Err(format!("{} is empty", repo_entry.display()));
    }
    let candidate = jj_dir.join(target);
    let shared_repo = std::fs::canonicalize(&candidate)
        .map_err(|error| format!("cannot resolve {}: {error}", candidate.display()))?;
    if !shared_repo.is_dir() {
        return Err(format!("{} is not a directory", shared_repo.display()));
    }
    let manager_root = shared_repo
        .parent()
        .filter(|parent| parent.file_name() == Some(OsStr::new(".jj")))
        .and_then(|parent| parent.parent())
        .ok_or_else(|| {
            format!(
                "unexpected jj shared repository path {}",
                shared_repo.display()
            )
        })?
        .to_path_buf();
    let manager_repo = manager_root.join(".jj").join("repo");
    let manager_meta = std::fs::symlink_metadata(&manager_repo)
        .map_err(|error| format!("cannot read {}: {error}", manager_repo.display()))?;
    if !manager_meta.file_type().is_dir()
        || std::fs::canonicalize(&manager_repo).ok().as_deref() != Some(shared_repo.as_path())
    {
        return Err(format!(
            "shared jj repository {} has no main workspace",
            shared_repo.display()
        ));
    }
    Ok(JjLocation {
        shared_repo,
        manager_root,
        is_main: false,
    })
}

fn jj_workspace_root_by_name(manager_root: &Path, op: &str, name: &str) -> Result<PathBuf, String> {
    let stdout = jj_checked_output(
        manager_root,
        Some(op),
        &["workspace", "root", &format!("--name={name}")],
    )?;
    let text = trim_line_end(
        std::str::from_utf8(&stdout).map_err(|_| "jj workspace root is not UTF-8".to_string())?,
    );
    if text.is_empty() {
        return Err("jj workspace root is empty".to_string());
    }
    std::fs::canonicalize(text)
        .map_err(|error| format!("cannot resolve workspace root {text:?}: {error}"))
}

fn jj_current_workspace_root(root: &Path, op: &str) -> Result<PathBuf, String> {
    let stdout = jj_checked_output(root, Some(op), &["workspace", "root"])?;
    let text = trim_line_end(
        std::str::from_utf8(&stdout).map_err(|_| "jj workspace root is not UTF-8".to_string())?,
    );
    if text.is_empty() {
        return Err("jj workspace root is empty".to_string());
    }
    let path = std::fs::canonicalize(text)
        .map_err(|error| format!("cannot resolve workspace root {text:?}: {error}"))?;
    if !path.is_dir() {
        return Err(format!("jj workspace root is not a directory: {path:?}"));
    }
    Ok(path)
}

fn jj_git_root(manager_root: &Path, op: Option<&str>) -> Result<PathBuf, String> {
    let output = jj_output(manager_root, op, &["git", "root"])?;
    if !output.status.success() {
        return Err(format!(
            "jj git root failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !output.stderr.is_empty() && !jj_stderr_is_known_warning(&output.stderr) {
        return Err(format!(
            "jj git root wrote to stderr: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let text = trim_line_end(
        std::str::from_utf8(&output.stdout).map_err(|_| "jj git root is not UTF-8".to_string())?,
    );
    if text.is_empty() {
        return Err("jj git root is empty".to_string());
    }
    let path = std::fs::canonicalize(text)
        .map_err(|error| format!("cannot resolve jj git root {text:?}: {error}"))?;
    if !path.is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    Ok(path)
}

fn jj_backend_git_dir(shared_repo: &Path) -> Result<PathBuf, String> {
    let store = shared_repo.join("store");
    let target_path = store.join("git_target");
    let target = std::fs::read_to_string(&target_path)
        .map_err(|error| format!("cannot read {}: {error}", target_path.display()))?;
    let target = trim_line_end(&target);
    if target.is_empty() || target.contains('\0') {
        return Err(format!("{} is empty", target_path.display()));
    }
    let git_dir = std::fs::canonicalize(store.join(target))
        .map_err(|error| format!("cannot resolve jj git backend {target:?}: {error}"))?;
    if !git_dir.is_dir() {
        return Err(format!("{} is not a directory", git_dir.display()));
    }
    Ok(git_dir)
}

fn jj_lock_present(root: &Path, shared_repo: &Path) -> Result<bool, String> {
    let candidates = [
        root.join(".jj").join("working_copy.lock"),
        root.join(".jj").join("working_copy").join("lock"),
        root.join(".jj").join("working_copy").join(".lock"),
        root.join(".jj").join("lock"),
        shared_repo.join("index").join(".lock"),
        shared_repo.join("store").join("lock"),
    ];
    for path in candidates {
        match std::fs::symlink_metadata(&path) {
            Ok(_) => return Ok(true),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!("cannot check lock {}: {error}", path.display()));
            }
        }
    }
    Ok(false)
}

fn jj_remote_bookmarks_conflicted(manager_root: &Path, op: &str) -> Result<bool, String> {
    let stdout = jj_checked_output(
        manager_root,
        Some(op),
        &[
            "log",
            "--no-graph",
            "-r",
            "remote_bookmarks()",
            "-T",
            r#"remote_bookmarks.map(|b| if(b.conflict(), "1", "0")).join("") ++ "\n""#,
        ],
    )?;
    Ok(stdout.contains(&b'1'))
}

fn jj_commit_published(manager_root: &Path, op: &str, commit: &str) -> Result<bool, String> {
    if !is_hex_commit(commit) {
        return Err(format!("invalid commit id {commit:?}"));
    }
    let revset = format!("{commit} & ::remote_bookmarks()");
    let stdout = jj_checked_output(
        manager_root,
        Some(op),
        &["log", "--no-graph", "-r", &revset, "-T", "commit_id"],
    )?;
    let text = std::str::from_utf8(&stdout)
        .map_err(|_| "jj publication query is not UTF-8".to_string())?;
    let lines: Vec<&str> = text.split_whitespace().collect();
    if lines.is_empty() {
        return Ok(false);
    }
    if lines.iter().any(|line| *line != commit) {
        return Err(format!(
            "jj publication query returned unexpected commits {lines:?}"
        ));
    }
    Ok(true)
}

#[derive(Clone, Debug)]
struct JjCommitInfo {
    commit_id: String,
    parents: Vec<String>,
    description: String,
    conflict: bool,
    local_bookmark_count: usize,
    remote_bookmark_count: usize,
    tag_count: usize,
    working_copy_count: usize,
}

fn jj_commit_info(manager_root: &Path, op: &str, commit: &str) -> Result<JjCommitInfo, String> {
    if !is_hex_commit(commit) {
        return Err(format!("invalid commit id {commit:?}"));
    }
    let stdout = jj_checked_output(
        manager_root,
        Some(op),
        &["log", "--no-graph", "-r", commit, "-T", JJ_COMMIT_TEMPLATE],
    )?;
    let tokens: Vec<&[u8]> = stdout.split(|byte| *byte == 0).collect();
    if tokens.len() < 8 || tokens[8..].iter().any(|token| !token.is_empty()) {
        return Err("jj commit template returned an unexpected record".to_string());
    }
    let field = |index: usize| -> Result<&str, String> {
        std::str::from_utf8(tokens[index])
            .map_err(|_| "jj commit template field is not UTF-8".to_string())
    };
    let commit_id = field(0)?.to_string();
    if commit_id != commit {
        return Err(format!(
            "jj commit template returned {commit_id} for {commit}"
        ));
    }
    let parents_text = field(1)?;
    let parents: Vec<String> = parents_text
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if !parents.iter().all(|parent| is_hex_commit(parent)) {
        return Err("jj commit template has an invalid parent id".to_string());
    }
    let description = parse_json_string(field(2)?)?;
    let conflict = parse_boolean(field(3)?, "commit conflict")?;
    let count = |index: usize, name: &str| -> Result<usize, String> {
        field(index)?
            .parse()
            .map_err(|_| format!("invalid {name} count in jj commit template"))
    };
    Ok(JjCommitInfo {
        commit_id,
        parents,
        description,
        conflict,
        local_bookmark_count: count(4, "local bookmark")?,
        remote_bookmark_count: count(5, "remote bookmark")?,
        tag_count: count(6, "tag")?,
        working_copy_count: count(7, "working copy")?,
    })
}

fn compare_jj_tree(
    root: &Path,
    git_dir: &Path,
    commit: &str,
    excluded: &BTreeSet<OsString>,
) -> JjTreeCheck {
    let mut check = JjTreeCheck::default();
    let entries = match read_git_tree(git_dir, commit) {
        Ok(entries) => entries,
        Err(error) => {
            check.inspection.push(error);
            return check;
        }
    };
    if entries
        .values()
        .any(|item| matches!(item.kind, GitTreeKind::Submodule))
    {
        check
            .dirty
            .push("saved tree contains a submodule".to_string());
        return check;
    }
    let oids: Vec<String> = entries
        .values()
        .filter(|item| !matches!(item.kind, GitTreeKind::Submodule))
        .map(|item| item.oid.clone())
        .collect();
    let blobs = match read_git_blobs(git_dir, &oids) {
        Ok(blobs) => blobs,
        Err(error) => {
            check.inspection.push(error);
            return check;
        }
    };
    let real = scan_real_tree(root, excluded);
    check.inspection.extend(real.issues.clone());
    let mut expected_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    for rel in entries.keys() {
        let mut parent = rel.parent();
        while let Some(dir) = parent {
            if dir.as_os_str().is_empty() {
                break;
            }
            expected_dirs.insert(dir.to_path_buf());
            parent = dir.parent();
        }
    }
    for rel in real.dirs.keys() {
        if !expected_dirs.contains(rel) {
            check.dirty.push(format!(
                "extra directory {}",
                sanitize_for_log(&rel.to_string_lossy())
            ));
        }
    }
    for rel in real.entries.keys() {
        if !entries.contains_key(rel) {
            check.dirty.push(format!(
                "extra file {}",
                sanitize_for_log(&rel.to_string_lossy())
            ));
        }
    }
    for (rel, item) in &entries {
        let display = sanitize_for_log(&rel.to_string_lossy());
        let Some(real_entry) = real.entries.get(rel) else {
            check.dirty.push(format!("missing file {display}"));
            continue;
        };
        match &item.kind {
            GitTreeKind::Submodule => {}
            GitTreeKind::Symlink => match &real_entry.kind {
                RealKind::Symlink { target } => {
                    let Some(expected) = blobs.get(&item.oid) else {
                        check
                            .inspection
                            .push(format!("missing saved content for {display}"));
                        continue;
                    };
                    if target != expected {
                        check
                            .dirty
                            .push(format!("symlink target changed: {display}"));
                    }
                }
                _ => check.dirty.push(format!("file type changed: {display}")),
            },
            GitTreeKind::File { executable } => match &real_entry.kind {
                RealKind::File { executable: actual } => {
                    if executable != actual {
                        check
                            .dirty
                            .push(format!("executable bit changed: {display}"));
                        continue;
                    }
                    let Some(expected) = blobs.get(&item.oid) else {
                        check
                            .inspection
                            .push(format!("missing saved content for {display}"));
                        continue;
                    };
                    let path = root.join(rel);
                    let metadata = match std::fs::symlink_metadata(&path) {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            check
                                .inspection
                                .push(format!("cannot inspect {display}: {error}"));
                            continue;
                        }
                    };
                    if !metadata.file_type().is_file() {
                        check.dirty.push(format!("file type changed: {display}"));
                        continue;
                    }
                    match std::fs::read(&path) {
                        Ok(actual) => {
                            if &actual != expected {
                                check.dirty.push(format!("file content changed: {display}"));
                            }
                        }
                        Err(error) => {
                            check
                                .inspection
                                .push(format!("cannot read {display}: {error}"));
                        }
                    }
                }
                _ => check.dirty.push(format!("file type changed: {display}")),
            },
        }
    }
    check
}

fn find_jj_workspace_root(path: &Path) -> Option<PathBuf> {
    let mut current = std::fs::canonicalize(path).ok()?;
    if !current.is_dir() {
        current = current.parent()?.to_path_buf();
    }
    loop {
        let jj = current.join(".jj");
        if std::fs::symlink_metadata(&jj).is_ok_and(|meta| meta.file_type().is_dir()) {
            return Some(current);
        }
        current = current.parent()?.to_path_buf();
    }
}

fn ghq_root_all() -> Result<Vec<PathBuf>, String> {
    let output = Command::new("ghq")
        .args(["root", "--all"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .map_err(|error| format!("failed to run ghq root --all: {error}"))?;
    if !output.status.success() {
        return Err(format!("ghq root --all exited with {}", output.status));
    }
    let text = String::from_utf8(output.stdout)
        .map_err(|_| "ghq root --all output is not UTF-8".to_string())?;
    let roots: Vec<PathBuf> = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .collect();
    if roots.is_empty() {
        return Err("ghq root --all returned no roots".to_string());
    }
    Ok(roots)
}

fn inspect_worktrees_dir(dir: &Path, found: &mut Vec<PathBuf>, issues: &mut Vec<String>) {
    let worktrees = dir.join(".worktrees");
    let metadata = match std::fs::symlink_metadata(&worktrees) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(error) => {
            issues.push(format!("cannot inspect {}: {error}", worktrees.display()));
            return;
        }
    };
    if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
        return;
    }
    let entries = match std::fs::read_dir(&worktrees) {
        Ok(entries) => entries,
        Err(error) => {
            issues.push(format!("cannot read {}: {error}", worktrees.display()));
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                issues.push(format!(
                    "cannot read an entry in {}: {error}",
                    worktrees.display()
                ));
                continue;
            }
        };
        let child = entry.path();
        let meta = match std::fs::symlink_metadata(&child) {
            Ok(meta) => meta,
            Err(error) => {
                issues.push(format!("cannot inspect {}: {error}", child.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            continue;
        }
        let jj = child.join(".jj");
        if std::fs::symlink_metadata(&jj).is_ok_and(|meta| meta.file_type().is_dir()) {
            found.push(child);
        }
    }
}

fn scan_ghq_roots(roots: &[PathBuf]) -> (Vec<PathBuf>, Vec<String>) {
    let mut found = Vec::new();
    let mut issues = Vec::new();
    let skipped = [
        ".git",
        ".jj",
        ".hg",
        ".svn",
        "node_modules",
        "target",
        ".worktrees",
    ];
    for root in roots {
        let metadata = match std::fs::symlink_metadata(root) {
            Ok(metadata) => metadata,
            Err(error) => {
                issues.push(format!(
                    "cannot inspect ghq root {}: {error}",
                    root.display()
                ));
                continue;
            }
        };
        if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
            issues.push(format!("ghq root is not a directory: {}", root.display()));
            continue;
        }
        let mut stack: Vec<(PathBuf, usize)> = vec![(root.clone(), 0)];
        while let Some((dir, depth)) = stack.pop() {
            let has_jj = std::fs::symlink_metadata(dir.join(".jj"))
                .is_ok_and(|meta| meta.file_type().is_dir());
            let has_git = std::fs::symlink_metadata(dir.join(".git")).is_ok();
            if has_jj {
                found.push(dir.clone());
            }
            if has_jj || has_git {
                inspect_worktrees_dir(&dir, &mut found, &mut issues);
                continue;
            }
            if depth >= 16 {
                issues.push(format!("ghq scan depth limit reached at {}", dir.display()));
                continue;
            }
            let entries = match std::fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(error) => {
                    issues.push(format!("cannot read directory {}: {error}", dir.display()));
                    continue;
                }
            };
            for entry in entries {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        issues.push(format!(
                            "cannot read an entry in {}: {error}",
                            dir.display()
                        ));
                        continue;
                    }
                };
                let name = entry.file_name();
                if name.to_str().is_some_and(|name| skipped.contains(&name)) {
                    continue;
                }
                let child = entry.path();
                let meta = match std::fs::symlink_metadata(&child) {
                    Ok(meta) => meta,
                    Err(error) => {
                        issues.push(format!("cannot inspect {}: {error}", child.display()));
                        continue;
                    }
                };
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    stack.push((child, depth + 1));
                }
            }
        }
    }
    found.sort();
    found.dedup();
    (found, issues)
}

struct CandidateSeed {
    path: PathBuf,
    git: Option<GitCandidateInfo>,
    jj: Option<JjCandidateInfo>,
    reasons: Vec<KeepDetail>,
}

struct Discovery {
    candidates: Vec<WorktreeCandidate>,
    unidentified: Vec<(PathBuf, String)>,
    incomplete: bool,
}

fn discover_worktrees(cfg: &Config, repos: &[RepoInfo]) -> Discovery {
    let mut discovery = Discovery {
        candidates: Vec::new(),
        unidentified: Vec::new(),
        incomplete: false,
    };
    let mut seeds: Vec<CandidateSeed> = Vec::new();
    let mut protected_roots: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut known_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut git_common_seen: HashSet<PathBuf> = HashSet::new();
    let mut git_entry_roots: BTreeSet<PathBuf> = BTreeSet::new();

    for repo in repos {
        let repo_path = Path::new(&repo.path);
        let list = match list_git_worktrees(repo_path) {
            Ok(list) => list,
            Err(error) => {
                log(&format!(
                    "worktree discovery: {}: {error}",
                    sanitize_for_log(&repo.path)
                ));
                discovery.incomplete = true;
                continue;
            }
        };
        if !git_common_seen.insert(list.common_dir.clone()) {
            continue;
        }
        let mainline = list.manager_dir.to_str().and_then(detect_mainline);
        let mut seen_canonical = BTreeSet::new();
        for entry in &list.entries {
            let canonical = match std::fs::canonicalize(&entry.path) {
                Ok(path) => path,
                Err(error) => {
                    discovery.unidentified.push((
                        entry.path.clone(),
                        format!("git worktree path cannot be resolved: {error}"),
                    ));
                    discovery.incomplete = true;
                    continue;
                }
            };
            if !seen_canonical.insert(canonical.clone()) {
                discovery
                    .unidentified
                    .push((canonical.clone(), "duplicate git worktree path".to_string()));
                discovery.incomplete = true;
                continue;
            }
            known_roots.insert(canonical.clone());
            git_entry_roots.insert(canonical.clone());
            if entry.is_primary {
                protected_roots
                    .entry(canonical.clone())
                    .or_insert_with(|| "git primary worktree".to_string());
                continue;
            }
            let remove_reason = if mainline
                .as_deref()
                .is_some_and(|mainline| worktree_is_merged(&canonical, mainline))
            {
                Some(RemoveReason::Merged)
            } else if worktree_is_idle(&canonical) {
                Some(RemoveReason::Idle)
            } else {
                None
            };
            let Some(remove_reason) = remove_reason else {
                continue;
            };
            let mut reasons = Vec::new();
            if std::fs::symlink_metadata(&entry.path)
                .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "git worktree path is a symlink".to_string(),
                });
            }
            if entry.prunable {
                reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "git worktree registration is prunable".to_string(),
                });
            }
            seeds.push(CandidateSeed {
                path: canonical,
                git: Some(GitCandidateInfo {
                    common_dir: list.common_dir.clone(),
                    manager_dir: list.manager_dir.clone(),
                    primary_path: list.primary.clone(),
                    raw_path: entry.path.clone(),
                    head: entry.head.clone(),
                    branch: entry.branch.clone(),
                    locked: entry.locked,
                    prunable: entry.prunable,
                    is_primary: entry.is_primary,
                    mainline: mainline.clone(),
                    remove_reason,
                }),
                jj: None,
                reasons,
            });
        }
    }

    let mut jj_roots: BTreeSet<PathBuf> = BTreeSet::new();
    let mut source_paths: Vec<String> = match configured_paths(cfg) {
        Ok(paths) => paths,
        Err(error) => {
            log(&format!("worktree discovery: {error}"));
            discovery.incomplete = true;
            cfg.repos.clone()
        }
    };
    source_paths.sort();
    let mut scope_roots: BTreeSet<PathBuf> = BTreeSet::new();
    for path in &source_paths {
        let path = Path::new(path);
        scope_roots.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        if let Some(root) = find_jj_workspace_root(path) {
            jj_roots.insert(root);
        }
    }
    for root in &git_entry_roots {
        if std::fs::symlink_metadata(root.join(".jj")).is_ok_and(|meta| meta.file_type().is_dir()) {
            jj_roots.insert(root.clone());
        }
    }
    if cfg.ghq_enable {
        match ghq_root_all() {
            Ok(roots) => {
                for root in &roots {
                    scope_roots
                        .insert(std::fs::canonicalize(root).unwrap_or_else(|_| root.clone()));
                }
                let (found, issues) = scan_ghq_roots(&roots);
                for issue in issues {
                    log(&format!("worktree discovery: {}", sanitize_for_log(&issue)));
                    discovery.incomplete = true;
                }
                jj_roots.extend(found);
            }
            Err(error) => {
                log(&format!("worktree discovery: {error}"));
                discovery.incomplete = true;
            }
        }
    }

    let mut jj_groups: BTreeMap<PathBuf, (PathBuf, Vec<PathBuf>)> = BTreeMap::new();
    for root in jj_roots {
        match resolve_jj_shared_repo(&root) {
            Ok(location) => {
                let group = jj_groups
                    .entry(location.shared_repo.clone())
                    .or_insert_with(|| (location.manager_root.clone(), Vec::new()));
                if group.0 != location.manager_root {
                    log(&format!(
                        "worktree discovery: conflicting main workspace for {}",
                        sanitize_for_log(&location.shared_repo.to_string_lossy())
                    ));
                    discovery.incomplete = true;
                }
                group.1.push(root);
            }
            Err(error) => {
                log(&format!(
                    "worktree discovery: {}: {error}",
                    sanitize_for_log(&root.to_string_lossy())
                ));
                discovery.incomplete = true;
            }
        }
    }

    if !jj_groups.is_empty() {
        match jj_version_supported() {
            Ok(()) => {}
            Err(error) => {
                log(&format!("worktree discovery: {error}"));
                discovery.incomplete = true;
                jj_groups.clear();
            }
        }
    }

    for (shared_repo, (manager_root, discovered_roots)) in jj_groups {
        scope_roots.insert(manager_root.clone());
        let manager_repo = manager_root.join(".jj").join("repo");
        if !std::fs::symlink_metadata(&manager_repo).is_ok_and(|meta| meta.file_type().is_dir()) {
            log(&format!(
                "worktree discovery: jj main workspace is missing: {}",
                sanitize_for_log(&manager_root.to_string_lossy())
            ));
            discovery.incomplete = true;
            continue;
        }
        let shared_identity = match directory_identity(&shared_repo, "jj shared repository") {
            Ok(identity) => Some(identity),
            Err(error) => {
                log(&format!(
                    "worktree discovery: {}: {error}",
                    sanitize_for_log(&shared_repo.to_string_lossy())
                ));
                discovery.incomplete = true;
                None
            }
        };
        let op = match jj_pin_operation(&manager_root, &shared_repo) {
            Ok(op) => op,
            Err(error) => {
                log(&format!(
                    "worktree discovery: {}: {error}",
                    sanitize_for_log(&manager_root.to_string_lossy())
                ));
                discovery.incomplete = true;
                continue;
            }
        };
        let workspaces = match query_jj_workspaces(&manager_root, Some(&op)) {
            Ok(workspaces) => workspaces,
            Err(error) => {
                log(&format!(
                    "worktree discovery: {}: {error}",
                    sanitize_for_log(&manager_root.to_string_lossy())
                ));
                discovery.incomplete = true;
                continue;
            }
        };
        let backend = jj_backend_git_dir(&shared_repo);
        let git_root = jj_git_root(&manager_root, Some(&op));
        let mut seen_workspace_roots: HashSet<PathBuf> = HashSet::new();
        for entry in workspaces {
            if entry.root.as_os_str().is_empty() {
                discovery.unidentified.push((
                    PathBuf::from(&entry.name),
                    "jj workspace registration has no root path".to_string(),
                ));
                discovery.incomplete = true;
                continue;
            }
            let canonical = match std::fs::canonicalize(&entry.root) {
                Ok(path) => path,
                Err(error) => {
                    discovery.unidentified.push((
                        entry.root.clone(),
                        format!("jj workspace root cannot be resolved: {error}"),
                    ));
                    discovery.incomplete = true;
                    continue;
                }
            };
            if !seen_workspace_roots.insert(canonical.clone()) {
                discovery.unidentified.push((
                    canonical.clone(),
                    format!("jj workspace {} repeats a root path", entry.name),
                ));
                discovery.incomplete = true;
                continue;
            }
            known_roots.insert(canonical.clone());
            let location = resolve_jj_shared_repo(&canonical);
            let is_main = canonical == manager_root
                || location.as_ref().is_ok_and(|location| location.is_main);
            let is_default = entry.name == "default";
            if is_default || is_main {
                protected_roots.entry(canonical.clone()).or_insert_with(|| {
                    if is_default {
                        "jj default workspace".to_string()
                    } else {
                        "jj main workspace".to_string()
                    }
                });
                continue;
            }
            let mut reasons = Vec::new();
            if !scope_roots.iter().any(|root| canonical.starts_with(root)) {
                reasons.push(KeepDetail {
                    reason: KeepReason::Protected,
                    detail: "jj workspace root is outside the configured scope".to_string(),
                });
            }
            if canonical != entry.root {
                reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "jj workspace root is not canonical or uses a symlink".to_string(),
                });
            }
            match &location {
                Ok(location) if location.shared_repo == shared_repo => {}
                Ok(_) => reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "jj workspace points at a different shared repository".to_string(),
                }),
                Err(error) => reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: format!("jj workspace location is invalid: {error}"),
                }),
            }
            match jj_workspace_root_by_name(&manager_root, &op, &entry.name) {
                Ok(reverse) if reverse == canonical => {}
                Ok(_) => reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "jj workspace reverse lookup returned another path".to_string(),
                }),
                Err(error) => reasons.push(KeepDetail {
                    reason: KeepReason::InspectionFailed,
                    detail: format!("jj workspace reverse lookup failed: {error}"),
                }),
            }
            match jj_current_workspace_root(&canonical, &op) {
                Ok(current) if current == canonical => {}
                Ok(_) => reasons.push(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "jj workspace current root does not match".to_string(),
                }),
                Err(error) => reasons.push(KeepDetail {
                    reason: KeepReason::InspectionFailed,
                    detail: format!("jj workspace current root check failed: {error}"),
                }),
            }
            if let Err(error) = &backend {
                reasons.push(KeepDetail {
                    reason: KeepReason::InspectionFailed,
                    detail: format!("jj git backend is unreadable: {error}"),
                });
            }
            if let Err(error) = &git_root {
                reasons.push(KeepDetail {
                    reason: KeepReason::InspectionFailed,
                    detail: format!("jj git root is unavailable: {error}"),
                });
            }
            if shared_identity.is_none() {
                reasons.push(KeepDetail {
                    reason: KeepReason::InspectionFailed,
                    detail: "jj shared repository identity is unavailable".to_string(),
                });
            }
            if reasons
                .iter()
                .any(|reason| reason.reason == KeepReason::InspectionFailed)
            {
                discovery.incomplete = true;
            }
            let _ = discovered_roots;
            seeds.push(CandidateSeed {
                path: canonical.clone(),
                git: None,
                jj: Some(JjCandidateInfo {
                    shared_repo: shared_repo.clone(),
                    shared_repo_dev_ino: shared_identity,
                    manager_root: manager_root.clone(),
                    name: entry.name.clone(),
                    raw_root: entry.root.clone(),
                    target_commit: entry.target_commit.clone(),
                    op_id: op.clone(),
                }),
                reasons,
            });
        }
    }

    let mut grouped: BTreeMap<PathBuf, Vec<CandidateSeed>> = BTreeMap::new();
    for seed in seeds {
        grouped.entry(seed.path.clone()).or_default().push(seed);
    }
    let mut candidates = Vec::new();
    for (path, group) in grouped {
        let git_count = group.iter().filter(|seed| seed.git.is_some()).count();
        let jj_count = group.iter().filter(|seed| seed.jj.is_some()).count();
        if git_count > 1 || jj_count > 1 {
            discovery
                .unidentified
                .push((path, "duplicate registration for the same path".to_string()));
            discovery.incomplete = true;
            continue;
        }
        let mut git = None;
        let mut jj = None;
        let mut reasons = Vec::new();
        for seed in group {
            if let Some(value) = seed.git {
                git = Some(value);
            }
            if let Some(value) = seed.jj {
                jj = Some(value);
            }
            reasons.extend(seed.reasons);
        }
        let dev_ino = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => Some((metadata.dev(), metadata.ino())),
            Err(error) => {
                discovery
                    .unidentified
                    .push((path, format!("candidate path cannot be inspected: {error}")));
                discovery.incomplete = true;
                continue;
            }
        };
        candidates.push(WorktreeCandidate {
            path,
            dev_ino,
            git,
            jj,
            discovery_reasons: reasons,
        });
    }
    let mut inode_paths: HashMap<(u64, u64), PathBuf> = HashMap::new();
    let mut excluded: HashSet<PathBuf> = HashSet::new();
    for candidate in &candidates {
        if let Some(inode) = candidate.dev_ino {
            if let Some(previous) = inode_paths.insert(inode, candidate.path.clone()) {
                discovery.unidentified.push((
                    previous.clone(),
                    "another candidate has the same device and inode".to_string(),
                ));
                discovery.unidentified.push((
                    candidate.path.clone(),
                    "another candidate has the same device and inode".to_string(),
                ));
                discovery.incomplete = true;
                excluded.insert(previous);
                excluded.insert(candidate.path.clone());
            }
        }
    }
    candidates.retain(|candidate| !excluded.contains(&candidate.path));
    let mut additions: Vec<(usize, KeepDetail)> = Vec::new();
    for (index, candidate) in candidates.iter().enumerate() {
        if let Some(detail) = protected_roots.get(&candidate.path) {
            additions.push((
                index,
                KeepDetail {
                    reason: KeepReason::Protected,
                    detail: detail.clone(),
                },
            ));
        }
        for known in &known_roots {
            if known != &candidate.path && known.starts_with(&candidate.path) {
                additions.push((
                    index,
                    KeepDetail {
                        reason: KeepReason::Identity,
                        detail: "contains another registered checkout or workspace".to_string(),
                    },
                ));
                if let Some(nested) = candidates.iter().position(|other| &other.path == known) {
                    additions.push((
                        nested,
                        KeepDetail {
                            reason: KeepReason::Identity,
                            detail: "nested inside another worktree candidate".to_string(),
                        },
                    ));
                }
            }
        }
    }
    for (index, detail) in additions {
        candidates[index].discovery_reasons.push(detail);
    }
    discovery.candidates = candidates;
    discovery
}

struct AssessCtx<'a> {
    protected_branches: &'a [String],
    fetch_results: &'a HashMap<PathBuf, bool>,
    live_fetch: bool,
    cwds: Option<&'a [PathBuf]>,
}

enum Decision {
    Remove(Option<RemoveReason>),
    Keep(KeepDetail),
}

struct Assessment {
    decision: Decision,
    snapshot: Option<u64>,
}

fn path_in_use(path: &Path, cwds: &[PathBuf]) -> bool {
    let Ok(resolved) = std::fs::canonicalize(path) else {
        return false;
    };
    cwds.iter().any(|cwd| cwd.starts_with(&resolved))
}

fn assess_candidate(candidate: &WorktreeCandidate, ctx: &AssessCtx<'_>) -> Assessment {
    let mut issues: Vec<String> = Vec::new();
    if let Some(hard) = candidate
        .discovery_reasons
        .iter()
        .filter(|reason| matches!(reason.reason, KeepReason::Identity | KeepReason::Protected))
        .min_by_key(|reason| reason.reason)
    {
        return Assessment {
            decision: Decision::Keep(hard.clone()),
            snapshot: None,
        };
    }
    for reason in &candidate.discovery_reasons {
        if reason.reason == KeepReason::InspectionFailed {
            issues.push(reason.detail.clone());
        }
    }
    let metadata = match std::fs::symlink_metadata(&candidate.path) {
        Ok(metadata) => metadata,
        Err(error) => {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: format!("candidate path cannot be inspected: {error}"),
                }),
                snapshot: None,
            };
        }
    };
    if !metadata.file_type().is_dir() {
        return Assessment {
            decision: Decision::Keep(KeepDetail {
                reason: KeepReason::Identity,
                detail: "candidate path is not a directory".to_string(),
            }),
            snapshot: None,
        };
    }
    if candidate.dev_ino != Some((metadata.dev(), metadata.ino())) {
        return Assessment {
            decision: Decision::Keep(KeepDetail {
                reason: KeepReason::Identity,
                detail: "candidate path identity changed".to_string(),
            }),
            snapshot: None,
        };
    }
    if let (Some(git), Some(jj)) = (&candidate.git, &candidate.jj) {
        match jj_git_root(&jj.manager_root, Some(&jj.op_id)) {
            Ok(root) if root == git.common_dir => {}
            Ok(root) => {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::Identity,
                        detail: format!(
                            "jj git root {} does not match git common dir {}",
                            sanitize_for_log(&root.to_string_lossy()),
                            sanitize_for_log(&git.common_dir.to_string_lossy())
                        ),
                    }),
                    snapshot: None,
                };
            }
            Err(error) => issues.push(format!("jj git root check failed: {error}")),
        }
    }
    if let Some(git) = &candidate.git {
        if git.is_primary {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::Protected,
                    detail: "git primary worktree".to_string(),
                }),
                snapshot: None,
            };
        }
        if let Some(branch) = &git.branch {
            if ctx.protected_branches.contains(branch)
                || git.mainline.as_deref() == Some(branch.as_str())
            {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::Protected,
                        detail: format!("protected branch {branch}"),
                    }),
                    snapshot: None,
                };
            }
        }
    }
    if let Some(jj) = &candidate.jj {
        if jj.name == "default" {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::Protected,
                    detail: "jj default workspace".to_string(),
                }),
                snapshot: None,
            };
        }
    }
    if let Some(git) = &candidate.git {
        if git.prunable {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::Identity,
                    detail: "git worktree registration is prunable".to_string(),
                }),
                snapshot: None,
            };
        }
        if git.locked {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::Locked,
                    detail: "git worktree is locked".to_string(),
                }),
                snapshot: None,
            };
        }
    }
    if let Some(jj) = &candidate.jj {
        match jj_lock_present(&candidate.path, &jj.shared_repo) {
            Ok(true) => {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::Locked,
                        detail: "jj workspace is locked".to_string(),
                    }),
                    snapshot: None,
                };
            }
            Ok(false) => {}
            Err(error) => issues.push(error),
        }
    }
    match ctx.cwds {
        None => issues.push("cannot list process working directories".to_string()),
        Some(cwds) => {
            if path_in_use(&candidate.path, cwds) {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::InUse,
                        detail: "a running process has its working directory in it".to_string(),
                    }),
                    snapshot: None,
                };
            }
        }
    }

    let mut excluded: BTreeSet<OsString> = BTreeSet::new();
    if candidate.git.is_some() {
        excluded.insert(OsString::from(".git"));
    }
    if candidate.jj.is_some() {
        excluded.insert(OsString::from(".jj"));
    }
    let mut git_admin_fp = None;
    let mut jj_admin_fp = None;
    if candidate.git.is_some() {
        match git_admin_files(&candidate.path) {
            Ok(files) => match check_admin_files(&files) {
                Ok((recent, fingerprint)) => {
                    git_admin_fp = Some(fingerprint);
                    if recent {
                        return Assessment {
                            decision: Decision::Keep(KeepDetail {
                                reason: KeepReason::Recent,
                                detail: "git worktree admin files were modified within 3 days"
                                    .to_string(),
                            }),
                            snapshot: None,
                        };
                    }
                }
                Err(error) => issues.push(error),
            },
            Err(error) => issues.push(error),
        }
    }
    if candidate.jj.is_some() {
        match check_admin_files(&jj_admin_files(&candidate.path)) {
            Ok((recent, fingerprint)) => {
                jj_admin_fp = Some(fingerprint);
                if recent {
                    return Assessment {
                        decision: Decision::Keep(KeepDetail {
                            reason: KeepReason::Recent,
                            detail: "jj workspace admin files were modified within 3 days"
                                .to_string(),
                        }),
                        snapshot: None,
                    };
                }
            }
            Err(error) => issues.push(error),
        }
    }
    let tree = scan_real_tree(&candidate.path, &excluded);
    if tree.recent {
        return Assessment {
            decision: Decision::Keep(KeepDetail {
                reason: KeepReason::Recent,
                detail: "files were modified within 3 days".to_string(),
            }),
            snapshot: None,
        };
    }
    if let Some(issue) = tree.issues.first() {
        issues.push(issue.clone());
    }

    let mut git_remote_fp = String::new();
    if let Some(git) = &candidate.git {
        if ctx.live_fetch {
            match ctx.fetch_results.get(&git.common_dir) {
                Some(true) => {}
                Some(false) => issues.push(format!(
                    "fetch failed for repository {}",
                    sanitize_for_log(&git.common_dir.to_string_lossy())
                )),
                None => issues.push(format!(
                    "fetch status is unknown for repository {}",
                    sanitize_for_log(&git.common_dir.to_string_lossy())
                )),
            }
        }
        git_remote_fp = git_remote_fingerprint(&candidate.path);
        match git_head_published(&candidate.path) {
            Ok(true) => {}
            Ok(false) => {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::Unpublished,
                        detail: "HEAD is not reachable from a configured remote-tracking ref"
                            .to_string(),
                    }),
                    snapshot: None,
                };
            }
            Err(error) => issues.push(format!("git publication check failed: {error}")),
        }
    }

    let mut jj_info: Option<JjCommitInfo> = None;
    let mut jj_published: Option<bool> = None;
    let mut jj_parent_published: Option<bool> = None;
    let mut jj_tree_pair: Option<(String, Option<String>)> = None;
    let mut jj_backend: Option<PathBuf> = None;
    if let Some(jj) = &candidate.jj {
        let op = jj.op_id.clone();
        let target = jj.target_commit.clone();
        jj_backend = match jj_backend_git_dir(&jj.shared_repo) {
            Ok(path) => Some(path),
            Err(error) => {
                issues.push(format!("jj git backend: {error}"));
                None
            }
        };
        let info = match jj_commit_info(&jj.manager_root, &op, &target) {
            Ok(info) => Some(info),
            Err(error) => {
                issues.push(format!("jj commit inspection failed: {error}"));
                None
            }
        };
        jj_info = info.clone();
        match jj_remote_bookmarks_conflicted(&jj.manager_root, &op) {
            Ok(true) => issues.push("conflicted remote bookmark in jj repository".to_string()),
            Ok(false) => {}
            Err(error) => issues.push(format!("jj remote bookmark check failed: {error}")),
        }
        let published = match jj_commit_published(&jj.manager_root, &op, &target) {
            Ok(value) => Some(value),
            Err(error) => {
                issues.push(format!("jj publication check failed: {error}"));
                None
            }
        };
        jj_published = published;
        if published == Some(false) {
            let mut exception = true;
            let mut detail = "workspace target is not published".to_string();
            if let Some(info) = &info {
                if info.parents.len() != 1 {
                    exception = false;
                    detail =
                        "unpublished workspace target does not have exactly one parent".to_string();
                } else if info.conflict {
                    exception = false;
                    detail = "unpublished workspace target has conflicts".to_string();
                } else if !info.description.trim().is_empty() {
                    exception = false;
                    detail = "unpublished empty commit has a description".to_string();
                } else if info.local_bookmark_count + info.remote_bookmark_count + info.tag_count
                    != 0
                {
                    exception = false;
                    detail = "unpublished workspace target has explicit refs".to_string();
                } else if info.working_copy_count != 1 {
                    exception = false;
                    detail = "unpublished workspace target is used by multiple working copies"
                        .to_string();
                } else if let Some(backend) = &jj_backend {
                    match (
                        git_commit_tree(backend, &info.commit_id),
                        git_commit_tree(backend, &info.parents[0]),
                    ) {
                        (Ok(tree), Ok(parent_tree)) => {
                            jj_tree_pair = Some((tree.clone(), Some(parent_tree.clone())));
                            if tree != parent_tree {
                                exception = false;
                                detail = "@ differs from parent".to_string();
                            } else {
                                match jj_commit_published(&jj.manager_root, &op, &info.parents[0]) {
                                    Ok(true) => {}
                                    Ok(false) => {
                                        exception = false;
                                        detail = "parent is not published".to_string();
                                    }
                                    Err(error) => {
                                        issues.push(format!(
                                            "jj parent publication check failed: {error}"
                                        ));
                                        exception = false;
                                    }
                                }
                            }
                        }
                        (Err(error), _) | (_, Err(error)) => {
                            issues.push(format!("jj tree inspection failed: {error}"));
                            exception = false;
                        }
                    }
                } else {
                    exception = false;
                }
            } else {
                exception = false;
            }
            if exception {
                jj_parent_published = Some(true);
            } else {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::Unpublished,
                        detail,
                    }),
                    snapshot: None,
                };
            }
        }
    }

    if let Some(info) = &jj_info {
        if info.parents.len() != 1 {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::NonemptyCommit,
                    detail: "workspace target does not have exactly one parent".to_string(),
                }),
                snapshot: None,
            };
        }
        if info.conflict {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::NonemptyCommit,
                    detail: "workspace target has conflicts".to_string(),
                }),
                snapshot: None,
            };
        }
        if let Some(backend) = &jj_backend {
            let pair = match &jj_tree_pair {
                Some(pair) => Some(pair.clone()),
                None => match (
                    git_commit_tree(backend, &info.commit_id),
                    git_commit_tree(backend, &info.parents[0]),
                ) {
                    (Ok(tree), Ok(parent_tree)) => Some((tree, Some(parent_tree))),
                    (Err(error), _) | (_, Err(error)) => {
                        issues.push(format!("jj tree inspection failed: {error}"));
                        None
                    }
                },
            };
            if let Some((tree, parent_tree)) = pair {
                if let Some(parent_tree) = &parent_tree {
                    if !tree.is_empty() && &tree != parent_tree {
                        let detail = if jj_published == Some(true) {
                            "published @ differs from parent"
                        } else {
                            "@ differs from parent"
                        };
                        return Assessment {
                            decision: Decision::Keep(KeepDetail {
                                reason: KeepReason::NonemptyCommit,
                                detail: detail.to_string(),
                            }),
                            snapshot: None,
                        };
                    }
                }
                jj_tree_pair = Some((tree, parent_tree));
            }
        }
        if !info.description.trim().is_empty() {
            return Assessment {
                decision: Decision::Keep(KeepDetail {
                    reason: KeepReason::NonemptyCommit,
                    detail: "workspace target has a description".to_string(),
                }),
                snapshot: None,
            };
        }
    }

    if candidate.git.is_some() {
        match git_status_dirty(&candidate.path, candidate.jj.is_some()) {
            Ok(dirty) => {
                if let Some(first) = dirty.first() {
                    return Assessment {
                        decision: Decision::Keep(KeepDetail {
                            reason: KeepReason::DirtyFiles,
                            detail: format!("git status is not clean: {first}"),
                        }),
                        snapshot: None,
                    };
                }
            }
            Err(error) => issues.push(format!("git status inspection failed: {error}")),
        }
    }
    if let Some(jj) = &candidate.jj {
        if let Some(backend) = &jj_backend {
            let check = compare_jj_tree(&candidate.path, backend, &jj.target_commit, &excluded);
            if let Some(first) = check.dirty.first() {
                return Assessment {
                    decision: Decision::Keep(KeepDetail {
                        reason: KeepReason::DirtyFiles,
                        detail: first.clone(),
                    }),
                    snapshot: None,
                };
            }
            issues.extend(check.inspection);
        }
    }
    if let Some(first) = issues.into_iter().next() {
        return Assessment {
            decision: Decision::Keep(KeepDetail {
                reason: KeepReason::InspectionFailed,
                detail: first,
            }),
            snapshot: None,
        };
    }

    let mut fingerprint = Fingerprint::new();
    fingerprint.write_path(&candidate.path);
    if let Some((dev, ino)) = candidate.dev_ino {
        fingerprint.write_str(&format!("{dev}:{ino}"));
    }
    if let Some(git) = &candidate.git {
        fingerprint.write_str(&format!(
            "git:{}:{}:{:?}:{:?}:{}:{}:{:?}:{}",
            git.common_dir.to_string_lossy(),
            git.raw_path.to_string_lossy(),
            git.branch,
            git.head,
            git.locked,
            git.is_primary,
            git.mainline,
            git.remove_reason.as_str()
        ));
    }
    fingerprint.write_str(&git_remote_fp);
    if let Some(admin) = git_admin_fp {
        fingerprint.write_str(&admin.to_string());
    }
    if let Some(jj) = &candidate.jj {
        fingerprint.write_str(&format!(
            "jj:{}:{}:{}:{}",
            jj.shared_repo.to_string_lossy(),
            jj.manager_root.to_string_lossy(),
            jj.name,
            jj.target_commit
        ));
        fingerprint.write_str(&format!("{:?}", jj.shared_repo_dev_ino));
    }
    if let Some(admin) = jj_admin_fp {
        fingerprint.write_str(&admin.to_string());
    }
    if let Some(info) = &jj_info {
        fingerprint.write_str(&format!(
            "{:?}:{:?}:{:?}:{}:{}:{}:{}",
            info.parents,
            info.description,
            info.conflict,
            info.local_bookmark_count,
            info.remote_bookmark_count,
            info.tag_count,
            info.working_copy_count
        ));
    }
    if let Some(published) = jj_published {
        fingerprint.write_str(&format!("published:{published}"));
    }
    if let Some(published) = jj_parent_published {
        fingerprint.write_str(&format!("parent-published:{published}"));
    }
    if let Some((tree, parent_tree)) = &jj_tree_pair {
        fingerprint.write_str(tree);
        if let Some(parent_tree) = parent_tree {
            fingerprint.write_str(parent_tree);
        }
    }
    fingerprint.write_str(&tree.fingerprint.to_string());
    Assessment {
        decision: Decision::Remove(candidate.git.as_ref().map(|git| git.remove_reason)),
        snapshot: Some(fingerprint.finish()),
    }
}

fn log_keep(candidate: &WorktreeCandidate, detail: &KeepDetail, dry_run: bool) {
    let management = candidate.management().label();
    if dry_run {
        log(&format!(
            "  (dry-run) keep worktree {} ({}, reason={}: {})",
            sanitize_for_log(&candidate.path.to_string_lossy()),
            management,
            detail.reason.as_str(),
            sanitize_for_log(&detail.detail)
        ));
    } else {
        log(&format!(
            "{}: kept worktree {} ({}, reason={}: {})",
            sanitize_for_log(&candidate.log_prefix().to_string_lossy()),
            sanitize_for_log(&candidate.path.to_string_lossy()),
            management,
            detail.reason.as_str(),
            sanitize_for_log(&detail.detail)
        ));
    }
}

fn log_dry_run_removal(candidate: &WorktreeCandidate, reason: Option<RemoveReason>) {
    if let Some(jj) = &candidate.jj {
        log(&format!(
            "  (dry-run) jj workspace forget {}; remove directory {} ({})",
            sanitize_for_log(&jj.name),
            sanitize_for_log(&candidate.path.to_string_lossy()),
            candidate.management().label()
        ));
    } else if let Some(reason) = reason {
        log(&format!(
            "  (dry-run) git worktree remove -- {} ({})",
            sanitize_for_log(&candidate.path.to_string_lossy()),
            reason.as_str()
        ));
    }
}

fn log_removed(candidate: &WorktreeCandidate, reason: Option<RemoveReason>) {
    log(&format!(
        "{}: removed worktree {} ({})",
        sanitize_for_log(&candidate.log_prefix().to_string_lossy()),
        sanitize_for_log(&candidate.path.to_string_lossy()),
        if candidate.jj.is_some() {
            candidate.management().label()
        } else {
            reason.unwrap_or(RemoveReason::Idle).as_str()
        }
    ));
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExecState {
    Removed,
    Failed,
    Unknown,
    Partial,
}

fn log_exec_state(candidate: &WorktreeCandidate, state: ExecState, detail: &str) {
    let management = candidate.management().label();
    let path = sanitize_for_log(&candidate.path.to_string_lossy());
    let prefix = sanitize_for_log(&candidate.log_prefix().to_string_lossy());
    match state {
        ExecState::Removed => {}
        ExecState::Failed => log(&format!(
            "{prefix}: failed worktree {path} ({management}; {})",
            sanitize_for_log(detail)
        )),
        ExecState::Unknown => log(&format!(
            "{prefix}: unknown worktree {path} ({management}; {}; manual check required)",
            sanitize_for_log(detail)
        )),
        ExecState::Partial => log(&format!(
            "{prefix}: partial worktree {path} ({management}; {}; manual check required)",
            sanitize_for_log(detail)
        )),
    }
}

fn refresh_git_part(candidate: &WorktreeCandidate) -> Result<Option<GitCandidateInfo>, KeepDetail> {
    let Some(old) = &candidate.git else {
        return Ok(None);
    };
    let list = list_git_worktrees(&old.manager_dir).map_err(|error| KeepDetail {
        reason: KeepReason::InspectionFailed,
        detail: format!("git worktree list failed during recheck: {error}"),
    })?;
    let found = list
        .entries
        .iter()
        .find(|entry| {
            entry.path == old.raw_path
                || std::fs::canonicalize(&entry.path).ok().as_deref()
                    == Some(candidate.path.as_path())
        })
        .cloned();
    let Some(entry) = found else {
        return Err(KeepDetail {
            reason: KeepReason::Identity,
            detail: "git worktree registration disappeared".to_string(),
        });
    };
    if entry.is_primary {
        return Err(KeepDetail {
            reason: KeepReason::Protected,
            detail: "git worktree is now the primary worktree".to_string(),
        });
    }
    let mainline = list.manager_dir.to_str().and_then(detect_mainline);
    let remove_reason = if mainline
        .as_deref()
        .is_some_and(|mainline| worktree_is_merged(&candidate.path, mainline))
    {
        Some(RemoveReason::Merged)
    } else if worktree_is_idle(&candidate.path) {
        Some(RemoveReason::Idle)
    } else {
        None
    };
    let Some(remove_reason) = remove_reason else {
        return Err(KeepDetail {
            reason: KeepReason::InspectionFailed,
            detail: "git worktree is no longer a pruning candidate".to_string(),
        });
    };
    Ok(Some(GitCandidateInfo {
        common_dir: list.common_dir,
        manager_dir: list.manager_dir,
        primary_path: list.primary,
        raw_path: entry.path,
        head: entry.head,
        branch: entry.branch,
        locked: entry.locked,
        prunable: entry.prunable,
        is_primary: entry.is_primary,
        mainline,
        remove_reason,
    }))
}

fn refresh_jj_part(
    candidate: &WorktreeCandidate,
    expected_op: &str,
) -> Result<Option<JjCandidateInfo>, KeepDetail> {
    let Some(old) = &candidate.jj else {
        return Ok(None);
    };
    match resolve_jj_shared_repo(&candidate.path) {
        Ok(location) if location.shared_repo == old.shared_repo => {}
        Ok(_) => {
            return Err(KeepDetail {
                reason: KeepReason::Identity,
                detail: "jj workspace shared repository changed".to_string(),
            });
        }
        Err(error) => {
            return Err(KeepDetail {
                reason: KeepReason::Identity,
                detail: format!("jj workspace location changed: {error}"),
            });
        }
    }
    let Some(expected_shared) = old.shared_repo_dev_ino else {
        return Err(KeepDetail {
            reason: KeepReason::InspectionFailed,
            detail: "jj shared repository identity is unavailable during recheck".to_string(),
        });
    };
    let current_shared =
        directory_identity(&old.shared_repo, "jj shared repository").map_err(|error| {
            KeepDetail {
                reason: KeepReason::Identity,
                detail: format!("jj shared repository cannot be inspected during recheck: {error}"),
            }
        })?;
    if current_shared != expected_shared {
        return Err(KeepDetail {
            reason: KeepReason::Identity,
            detail: "jj shared repository identity changed during recheck".to_string(),
        });
    }
    let entries =
        query_jj_workspaces(&old.manager_root, Some(expected_op)).map_err(|error| KeepDetail {
            reason: KeepReason::InspectionFailed,
            detail: format!("jj workspace list failed during recheck: {error}"),
        })?;
    let Some(entry) = entries.into_iter().find(|entry| entry.name == old.name) else {
        return Err(KeepDetail {
            reason: KeepReason::Identity,
            detail: "jj workspace registration disappeared".to_string(),
        });
    };
    let root = std::fs::canonicalize(&entry.root).map_err(|error| KeepDetail {
        reason: KeepReason::Identity,
        detail: format!("jj workspace root cannot be resolved during recheck: {error}"),
    })?;
    if root != candidate.path || entry.root != old.raw_root {
        return Err(KeepDetail {
            reason: KeepReason::Identity,
            detail: "jj workspace root changed".to_string(),
        });
    }
    Ok(Some(JjCandidateInfo {
        shared_repo: old.shared_repo.clone(),
        shared_repo_dev_ino: Some(current_shared),
        manager_root: old.manager_root.clone(),
        name: old.name.clone(),
        raw_root: entry.root,
        target_commit: entry.target_commit,
        op_id: expected_op.to_string(),
    }))
}

struct JjExecState {
    expected_op: String,
    stopped: bool,
}

fn stop_managers(
    candidate: &WorktreeCandidate,
    git_states: &mut HashMap<PathBuf, bool>,
    jj_states: &mut HashMap<PathBuf, JjExecState>,
) {
    if let Some(git) = &candidate.git {
        git_states.insert(git.common_dir.clone(), true);
    }
    if let Some(jj) = &candidate.jj {
        if let Some(state) = jj_states.get_mut(&jj.shared_repo) {
            state.stopped = true;
        }
    }
}

fn execute_git_removal(
    candidate: &WorktreeCandidate,
    git: &GitCandidateInfo,
) -> (ExecState, String) {
    let Some(path) = candidate.path.to_str() else {
        return (
            ExecState::Failed,
            "remove=failed, registration=unknown, directory=present; path is not UTF-8".to_string(),
        );
    };
    let output = git_read_output(&git.manager_dir, &["worktree", "remove", "--", path]);
    let (command_ok, command_error) = match output {
        Ok(output) => (
            output.status.success(),
            String::from_utf8_lossy(&output.stderr).trim().to_string(),
        ),
        Err(error) => (false, error),
    };
    let directory = observe_directory(&candidate.path);
    let directory_label = directory.label();
    let directory_note = directory.unknown_note();
    let dir_present = matches!(directory, DirectoryObservation::Present(_));
    let list = list_git_worktrees(&git.manager_dir);
    let registration = match &list {
        Ok(list) => {
            let present = list.entries.iter().any(|entry| {
                entry.path == git.raw_path
                    || std::fs::canonicalize(&entry.path).ok().as_deref()
                        == Some(candidate.path.as_path())
            });
            if present { "present" } else { "absent" }
        }
        Err(_) => "unknown",
    };
    if list.is_err() {
        return (
            ExecState::Unknown,
            format!(
                "remove={}, registration=unknown, directory={directory_label}{directory_note}",
                if command_ok { "done" } else { "failed" }
            ),
        );
    }
    if command_ok {
        match (registration, &directory) {
            ("absent", DirectoryObservation::Absent) => (ExecState::Removed, String::new()),
            ("present", DirectoryObservation::Present(_)) => (
                ExecState::Unknown,
                "remove=unknown, registration=present, directory=present".to_string(),
            ),
            ("present", DirectoryObservation::Absent) => (
                ExecState::Partial,
                "remove=done, registration=present, directory=absent".to_string(),
            ),
            ("absent", DirectoryObservation::Present(_)) => (
                ExecState::Partial,
                "remove=done, registration=absent, directory=present".to_string(),
            ),
            (_, DirectoryObservation::Unknown(error)) => (
                ExecState::Unknown,
                format!("remove=unknown, registration={registration}, directory=unknown; {error}"),
            ),
            _ => (
                ExecState::Unknown,
                format!(
                    "remove=unknown, registration={registration}, directory={directory_label}{directory_note}"
                ),
            ),
        }
    } else if registration == "present" && dir_present {
        let mut detail = "remove=failed, registration=present, directory=present".to_string();
        if !command_error.is_empty() {
            detail.push_str(&format!(": {}", sanitize_for_log(&command_error)));
        }
        (ExecState::Failed, detail)
    } else {
        let state = if matches!(directory, DirectoryObservation::Unknown(_)) {
            ExecState::Unknown
        } else {
            ExecState::Partial
        };
        (
            state,
            format!(
                "remove=failed, registration={registration}, directory={directory_label}{directory_note}"
            ),
        )
    }
}

fn jj_forget(manager_root: &Path, name: &str) -> Result<(bool, String), String> {
    let output = jj_output(manager_root, None, &["workspace", "forget", "--", name])?;
    Ok((
        output.status.success(),
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JjRegistrationState {
    original: bool,
    aliases: Vec<String>,
}

impl JjRegistrationState {
    fn is_absent(&self) -> bool {
        !self.original && self.aliases.is_empty()
    }

    fn label(&self) -> &'static str {
        match (self.original, self.aliases.is_empty()) {
            (true, true) => "present",
            (false, false) => "alias-present",
            (true, false) => "present+alias-present",
            (false, true) => "absent",
        }
    }

    fn alias_note(&self) -> String {
        if self.aliases.is_empty() {
            String::new()
        } else {
            format!("; aliases={}", self.aliases.join(","))
        }
    }
}

fn jj_registration_state(
    manager_root: &Path,
    op: &str,
    name: &str,
    candidate_path: &Path,
    raw_root: &Path,
    candidate_dev_ino: Option<(u64, u64)>,
) -> Result<JjRegistrationState, String> {
    let Some((candidate_dev, candidate_ino)) = candidate_dev_ino else {
        return Err("candidate device and inode are unavailable".to_string());
    };
    let entries = query_jj_workspaces(manager_root, Some(op))?;
    let mut state = JjRegistrationState::default();
    for entry in entries {
        if entry.name == name {
            state.original = true;
            continue;
        }
        let mut alias = entry.root == raw_root;
        if !alias {
            match std::fs::canonicalize(&entry.root) {
                Ok(path) => {
                    alias = path == candidate_path || path.starts_with(candidate_path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot resolve jj workspace {} root {}: {error}",
                        sanitize_for_log(&entry.name),
                        sanitize_for_log(&entry.root.to_string_lossy())
                    ));
                }
            }
        }
        if !alias {
            match std::fs::metadata(&entry.root) {
                Ok(metadata) => {
                    alias = (metadata.dev(), metadata.ino()) == (candidate_dev, candidate_ino);
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!(
                        "cannot inspect jj workspace {} root {}: {error}",
                        sanitize_for_log(&entry.name),
                        sanitize_for_log(&entry.root.to_string_lossy())
                    ));
                }
            }
        }
        if alias {
            state.aliases.push(entry.name);
        }
    }
    state.aliases.sort();
    state.aliases.dedup();
    Ok(state)
}

enum DirectoryObservation {
    Present(std::fs::Metadata),
    Absent,
    Unknown(String),
}

impl DirectoryObservation {
    fn label(&self) -> &'static str {
        match self {
            DirectoryObservation::Present(_) => "present",
            DirectoryObservation::Absent => "absent",
            DirectoryObservation::Unknown(_) => "unknown",
        }
    }

    fn unknown_note(&self) -> String {
        match self {
            DirectoryObservation::Unknown(error) => {
                format!("; cannot inspect directory: {error}")
            }
            _ => String::new(),
        }
    }
}

fn observe_directory(path: &Path) -> DirectoryObservation {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => DirectoryObservation::Present(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => DirectoryObservation::Absent,
        Err(error) => DirectoryObservation::Unknown(error.to_string()),
    }
}

fn directory_identity(path: &Path, label: &str) -> Result<(u64, u64), String> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        format!(
            "cannot inspect {label} {}: {error}",
            sanitize_for_log(&path.to_string_lossy())
        )
    })?;
    if !metadata.file_type().is_dir() {
        return Err(format!("{label} is not a directory"));
    }
    Ok((metadata.dev(), metadata.ino()))
}

fn jj_management_identity(jj: &JjCandidateInfo) -> Result<(u64, u64), String> {
    let Some(expected) = jj.shared_repo_dev_ino else {
        return Err("jj shared repository identity is unavailable".to_string());
    };
    let current = directory_identity(&jj.shared_repo, "jj shared repository")?;
    if current != expected {
        return Err("jj shared repository identity changed".to_string());
    }
    Ok(expected)
}

fn verify_jj_management(
    jj: &JjCandidateInfo,
    candidate_path: &Path,
    expected_shared: (u64, u64),
    after_forget: bool,
) -> Result<(), String> {
    let manager = resolve_jj_shared_repo(&jj.manager_root)
        .map_err(|error| format!("cannot resolve jj management root: {error}"))?;
    if manager.shared_repo != jj.shared_repo || manager.manager_root != jj.manager_root {
        return Err("jj management root changed".to_string());
    }
    if directory_identity(&jj.shared_repo, "jj shared repository")? != expected_shared {
        return Err("jj shared repository changed".to_string());
    }
    match std::fs::symlink_metadata(candidate_path.join(".jj")) {
        Ok(_) => {
            let workspace = resolve_jj_shared_repo(candidate_path)
                .map_err(|error| format!("cannot resolve candidate jj workspace: {error}"))?;
            if workspace.shared_repo != jj.shared_repo || workspace.manager_root != jj.manager_root
            {
                return Err("candidate jj workspace management changed".to_string());
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound && after_forget => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err("candidate jj directory disappeared before forget".to_string());
        }
        Err(error) => {
            return Err(format!(
                "cannot inspect candidate jj directory {}: {error}",
                sanitize_for_log(&candidate_path.to_string_lossy())
            ));
        }
    }
    Ok(())
}

fn execute_jj_removal(
    candidate: &WorktreeCandidate,
    jj: &JjCandidateInfo,
    git: Option<&GitCandidateInfo>,
) -> (ExecState, String, Option<String>, bool) {
    let shared_identity = match jj_management_identity(jj) {
        Ok(identity) => identity,
        Err(error) => {
            let directory = observe_directory(&candidate.path);
            return (
                ExecState::Unknown,
                format!(
                    "forget=not-attempted, registration=unknown, directory={}{}; {error}",
                    directory.label(),
                    directory.unknown_note()
                ),
                None,
                true,
            );
        }
    };
    if let Err(error) = verify_jj_management(jj, &candidate.path, shared_identity, false) {
        let directory = observe_directory(&candidate.path);
        return (
            ExecState::Unknown,
            format!(
                "forget=not-attempted, registration=unknown, directory={}{}; {error}",
                directory.label(),
                directory.unknown_note()
            ),
            None,
            true,
        );
    }
    let forget = jj_forget(&jj.manager_root, &jj.name);
    let (success, _stderr) = match forget {
        Ok(result) => result,
        Err(error) => {
            let directory = observe_directory(&candidate.path);
            return (
                ExecState::Unknown,
                format!(
                    "forget=unknown, registration=unknown, directory={}{}; {error}",
                    directory.label(),
                    directory.unknown_note()
                ),
                None,
                true,
            );
        }
    };
    if !success {
        let current = jj_current_operation(&jj.manager_root);
        let registration = match &current {
            Ok(op) => jj_registration_state(
                &jj.manager_root,
                op,
                &jj.name,
                &candidate.path,
                &jj.raw_root,
                candidate.dev_ino,
            ),
            Err(error) => Err(error.clone()),
        };
        let directory = observe_directory(&candidate.path);
        let dir_label = directory.label();
        let dir_note = directory.unknown_note();
        return match (current, registration) {
            (Ok(op), Ok(state)) if !state.is_absent() && op == jj.op_id => (
                ExecState::Failed,
                format!(
                    "forget=failed, registration={}, directory={dir_label}{}{}",
                    state.label(),
                    state.alias_note(),
                    dir_note
                ),
                Some(op),
                true,
            ),
            (Ok(op), Ok(state)) if !state.is_absent() => (
                ExecState::Unknown,
                format!(
                    "forget=failed, registration={}, directory={dir_label}{}{}; operation changed",
                    state.label(),
                    state.alias_note(),
                    dir_note
                ),
                Some(op),
                true,
            ),
            (Ok(op), Ok(state)) if state.is_absent() => (
                ExecState::Partial,
                format!("forget=failed, registration=absent, directory={dir_label}{dir_note}"),
                Some(op),
                true,
            ),
            (Ok(op), Err(error)) => (
                ExecState::Unknown,
                format!(
                    "forget=failed, registration=unknown, directory={dir_label}{dir_note}; {error}"
                ),
                Some(op),
                true,
            ),
            (Ok(op), Ok(state)) => (
                ExecState::Unknown,
                format!(
                    "forget=failed, registration={}, directory={dir_label}{}{}",
                    state.label(),
                    state.alias_note(),
                    dir_note
                ),
                Some(op),
                true,
            ),
            (Err(error), _) => (
                ExecState::Unknown,
                format!(
                    "forget=failed, registration=unknown, directory={dir_label}{dir_note}; {error}"
                ),
                None,
                true,
            ),
        };
    }
    let new_op = match jj_current_operation(&jj.manager_root) {
        Ok(op) => op,
        Err(error) => {
            let directory = observe_directory(&candidate.path);
            return (
                ExecState::Unknown,
                format!(
                    "forget=done, registration=unknown, directory={}{}; {error}",
                    directory.label(),
                    directory.unknown_note()
                ),
                None,
                true,
            );
        }
    };
    let registration = jj_registration_state(
        &jj.manager_root,
        &new_op,
        &jj.name,
        &candidate.path,
        &jj.raw_root,
        candidate.dev_ino,
    );
    let directory = observe_directory(&candidate.path);
    let dir_label = directory.label();
    let dir_note = directory.unknown_note();
    let state = match registration {
        Ok(state) => state,
        Err(error) => {
            return (
                ExecState::Unknown,
                format!(
                    "forget=done, registration=unknown, directory={dir_label}{dir_note}; {error}"
                ),
                Some(new_op),
                true,
            );
        }
    };
    if !state.is_absent() {
        return (
            ExecState::Unknown,
            format!(
                "forget=unknown, registration={}, directory={dir_label}{}{}",
                state.label(),
                state.alias_note(),
                dir_note
            ),
            Some(new_op),
            true,
        );
    }
    if let DirectoryObservation::Unknown(error) = &directory {
        return (
            ExecState::Unknown,
            format!("forget=done, registration=absent, directory=unknown; {error}"),
            Some(new_op),
            true,
        );
    }
    if let Err(error) = verify_jj_management(jj, &candidate.path, shared_identity, true) {
        return (
            ExecState::Unknown,
            format!("forget=done, registration=absent, directory={dir_label}{dir_note}; {error}"),
            Some(new_op),
            true,
        );
    }
    let metadata = match directory {
        DirectoryObservation::Present(metadata) => metadata,
        DirectoryObservation::Absent => {
            return (ExecState::Removed, String::new(), Some(new_op), false);
        }
        DirectoryObservation::Unknown(_) => unreachable!(),
    };
    if !metadata.file_type().is_dir() || candidate.dev_ino != Some((metadata.dev(), metadata.ino()))
    {
        return (
            ExecState::Partial,
            "forget=done, directory=present; directory identity changed".to_string(),
            Some(new_op),
            true,
        );
    }
    let cwds = match process_cwds() {
        Some(cwds) => cwds,
        None => {
            return (
                ExecState::Partial,
                "forget=done, directory=present; cannot list process working directories"
                    .to_string(),
                Some(new_op),
                true,
            );
        }
    };
    if path_in_use(&candidate.path, &cwds) {
        return (
            ExecState::Partial,
            "forget=done, directory=present; a running process has its working directory in it"
                .to_string(),
            Some(new_op),
            true,
        );
    }
    let mut excluded: BTreeSet<OsString> = BTreeSet::new();
    excluded.insert(OsString::from(".jj"));
    if git.is_some() {
        excluded.insert(OsString::from(".git"));
    }
    let backend = match jj_backend_git_dir(&jj.shared_repo) {
        Ok(backend) => backend,
        Err(error) => {
            return (
                ExecState::Partial,
                format!("forget=done, directory=present; cannot read jj backend: {error}"),
                Some(new_op),
                true,
            );
        }
    };
    let check = compare_jj_tree(&candidate.path, &backend, &jj.target_commit, &excluded);
    if let Some(first) = check.dirty.first() {
        return (
            ExecState::Partial,
            format!("forget=done, directory=present; files changed: {first}"),
            Some(new_op),
            true,
        );
    }
    if let Some(first) = check.inspection.first() {
        return (
            ExecState::Partial,
            format!("forget=done, directory=present; cannot verify files: {first}"),
            Some(new_op),
            true,
        );
    }
    if let Some(git) = git {
        match list_git_worktrees(&git.manager_dir) {
            Ok(list) => {
                let entry = list.entries.iter().find(|entry| {
                    entry.path == git.raw_path
                        || std::fs::canonicalize(&entry.path).ok().as_deref()
                            == Some(candidate.path.as_path())
                });
                if entry.is_some_and(|entry| entry.locked) {
                    return (
                        ExecState::Partial,
                        "forget=done, directory=present; git worktree is locked".to_string(),
                        Some(new_op),
                        true,
                    );
                }
            }
            Err(error) => {
                return (
                    ExecState::Partial,
                    format!(
                        "forget=done, directory=present; cannot inspect git registration: {error}"
                    ),
                    Some(new_op),
                    true,
                );
            }
        }
    }
    match std::fs::remove_dir_all(&candidate.path) {
        Ok(()) => match observe_directory(&candidate.path) {
            DirectoryObservation::Absent => {
                (ExecState::Removed, String::new(), Some(new_op), false)
            }
            DirectoryObservation::Present(_) => (
                ExecState::Partial,
                "forget=done, directory=present; remove directory left the path in place"
                    .to_string(),
                Some(new_op),
                true,
            ),
            DirectoryObservation::Unknown(error) => (
                ExecState::Unknown,
                format!(
                    "forget=done, directory=unknown; cannot inspect directory after removal: {error}"
                ),
                Some(new_op),
                true,
            ),
        },
        Err(error) => {
            let directory = observe_directory(&candidate.path);
            let state = match directory {
                DirectoryObservation::Unknown(_) => ExecState::Unknown,
                _ => ExecState::Partial,
            };
            (
                state,
                format!(
                    "forget=done, directory={}{}; remove directory failed: {error}",
                    directory.label(),
                    directory.unknown_note()
                ),
                Some(new_op),
                true,
            )
        }
    }
}

#[derive(Default)]
struct WorktreeSummary {
    dry_run: bool,
    incomplete: bool,
    candidates: usize,
    git_only: usize,
    jj_count: usize,
    overlap: usize,
    planned: usize,
    planned_git: usize,
    planned_jj: usize,
    planned_overlap: usize,
    removed: usize,
    kept: usize,
    failed: usize,
    unknown: usize,
    partial: usize,
    kept_reasons: BTreeMap<KeepReason, usize>,
}

impl WorktreeSummary {
    fn record_planned(&mut self, management: Management) {
        self.planned += 1;
        match management {
            Management::Git => self.planned_git += 1,
            Management::Jj => self.planned_jj += 1,
            Management::Both => {
                self.planned_jj += 1;
                self.planned_overlap += 1;
            }
        }
    }
}

fn log_worktree_summary(summary: &WorktreeSummary) {
    debug_assert_eq!(summary.candidates, summary.git_only + summary.jj_count);
    debug_assert!(summary.overlap <= summary.jj_count);
    debug_assert_eq!(summary.planned, summary.planned_git + summary.planned_jj);
    debug_assert!(summary.planned_overlap <= summary.planned_jj);
    if summary.dry_run {
        debug_assert_eq!(
            summary.candidates,
            summary.planned + summary.kept + summary.unknown
        );
    } else {
        debug_assert_eq!(
            summary.candidates,
            summary.removed + summary.kept + summary.failed + summary.unknown + summary.partial
        );
    }
    let mode = if summary.dry_run { "dry-run" } else { "run" };
    let completeness = if summary.incomplete {
        "incomplete"
    } else {
        "complete"
    };
    let mut line = format!(
        "worktree summary ({mode}, {completeness}): candidates={} git={} jj={} overlap={}",
        summary.candidates, summary.git_only, summary.jj_count, summary.overlap
    );
    if summary.dry_run {
        line.push_str(&format!(
            " planned={} planned_git={} planned_jj={} planned_overlap={} kept={} unknown={}",
            summary.planned,
            summary.planned_git,
            summary.planned_jj,
            summary.planned_overlap,
            summary.kept,
            summary.unknown
        ));
    } else {
        line.push_str(&format!(
            " removed={} kept={} failed={} unknown={} partial={}",
            summary.removed, summary.kept, summary.failed, summary.unknown, summary.partial
        ));
    }
    log(&line);
    if summary.kept > 0 {
        let reasons = summary
            .kept_reasons
            .iter()
            .map(|(reason, count)| format!("{}={count}", reason.as_str()))
            .collect::<Vec<_>>()
            .join(" ");
        log(&format!("worktree kept reasons: {reasons}"));
    }
}

struct WorktreeReport {
    failed_git_common: HashSet<PathBuf>,
    has_failure: bool,
    summary: WorktreeSummary,
}

fn run_worktree_phase(
    cfg: &Config,
    repos: &[RepoInfo],
    fetch_results: &HashMap<PathBuf, bool>,
    protected_branches: &[String],
    dry_run: bool,
) -> WorktreeReport {
    let discovery = discover_worktrees(cfg, repos);
    let mut summary = WorktreeSummary {
        dry_run,
        incomplete: discovery.incomplete,
        ..WorktreeSummary::default()
    };
    for (path, detail) in &discovery.unidentified {
        log(&format!(
            "inspection_failed worktree {} ({})",
            sanitize_for_log(&path.to_string_lossy()),
            sanitize_for_log(detail)
        ));
    }
    let mut candidates = discovery.candidates;
    candidates.sort_by(|left, right| left.path.cmp(&right.path));
    for candidate in &candidates {
        summary.candidates += 1;
        match candidate.management() {
            Management::Git => summary.git_only += 1,
            Management::Jj => summary.jj_count += 1,
            Management::Both => {
                summary.jj_count += 1;
                summary.overlap += 1;
            }
        }
    }
    let cwds = process_cwds();
    if cwds.is_none() {
        summary.incomplete = true;
    }
    let ctx = AssessCtx {
        protected_branches,
        fetch_results,
        live_fetch: !dry_run,
        cwds: cwds.as_deref(),
    };
    let mut report = WorktreeReport {
        failed_git_common: HashSet::new(),
        has_failure: false,
        summary,
    };
    if dry_run {
        for candidate in &candidates {
            let assessment = assess_candidate(candidate, &ctx);
            match assessment.decision {
                Decision::Remove(reason) => {
                    report.summary.record_planned(candidate.management());
                    log_dry_run_removal(candidate, reason);
                }
                Decision::Keep(detail) => {
                    report.summary.kept += 1;
                    *report
                        .summary
                        .kept_reasons
                        .entry(detail.reason)
                        .or_default() += 1;
                    log_keep(candidate, &detail, true);
                }
            }
        }
        return report;
    }
    if cwds.is_none() {
        report.has_failure = true;
        for candidate in &candidates {
            if let Some(git) = &candidate.git {
                report.failed_git_common.insert(git.common_dir.clone());
            }
        }
    }
    let planned: Vec<Assessment> = candidates
        .iter()
        .map(|candidate| assess_candidate(candidate, &ctx))
        .collect();
    let mut git_states: HashMap<PathBuf, bool> = HashMap::new();
    let mut jj_states: HashMap<PathBuf, JjExecState> = HashMap::new();
    for (candidate, assessment) in candidates.iter().zip(planned) {
        match assessment.decision {
            Decision::Keep(detail) => {
                report.summary.kept += 1;
                *report
                    .summary
                    .kept_reasons
                    .entry(detail.reason)
                    .or_default() += 1;
                log_keep(candidate, &detail, false);
                continue;
            }
            Decision::Remove(plan_reason) => {
                let planned_snapshot = assessment.snapshot;
                let git_stopped = candidate
                    .git
                    .as_ref()
                    .is_some_and(|git| git_states.get(&git.common_dir).copied().unwrap_or(false));
                let jj_stopped = candidate.jj.as_ref().is_some_and(|jj| {
                    jj_states
                        .get(&jj.shared_repo)
                        .is_some_and(|state| state.stopped)
                });
                if git_stopped || jj_stopped {
                    let detail = KeepDetail {
                        reason: KeepReason::InspectionFailed,
                        detail: "another target in the same repository changed or failed recheck"
                            .to_string(),
                    };
                    report.summary.kept += 1;
                    *report
                        .summary
                        .kept_reasons
                        .entry(detail.reason)
                        .or_default() += 1;
                    log_keep(candidate, &detail, false);
                    continue;
                }
                if let Some(jj) = &candidate.jj {
                    let state = jj_states
                        .entry(jj.shared_repo.clone())
                        .or_insert(JjExecState {
                            expected_op: jj.op_id.clone(),
                            stopped: false,
                        });
                    match jj_current_operation(&jj.manager_root) {
                        Ok(current) if current == state.expected_op => {}
                        Ok(_) => {
                            state.stopped = true;
                            let detail = KeepDetail {
                                reason: KeepReason::InspectionFailed,
                                detail: "jj operation changed since planning".to_string(),
                            };
                            report.summary.kept += 1;
                            *report
                                .summary
                                .kept_reasons
                                .entry(detail.reason)
                                .or_default() += 1;
                            log_keep(candidate, &detail, false);
                            continue;
                        }
                        Err(error) => {
                            state.stopped = true;
                            let detail = KeepDetail {
                                reason: KeepReason::InspectionFailed,
                                detail: format!("cannot read current jj operation: {error}"),
                            };
                            report.summary.kept += 1;
                            *report
                                .summary
                                .kept_reasons
                                .entry(detail.reason)
                                .or_default() += 1;
                            log_keep(candidate, &detail, false);
                            continue;
                        }
                    }
                }
                let mut fresh = candidate.clone();
                if candidate.git.is_some() {
                    match refresh_git_part(candidate) {
                        Ok(git) => fresh.git = git,
                        Err(detail) => {
                            stop_managers(candidate, &mut git_states, &mut jj_states);
                            report.summary.kept += 1;
                            *report
                                .summary
                                .kept_reasons
                                .entry(detail.reason)
                                .or_default() += 1;
                            log_keep(candidate, &detail, false);
                            continue;
                        }
                    }
                }
                if let Some(jj) = &candidate.jj {
                    let expected = jj_states
                        .get(&jj.shared_repo)
                        .map(|state| state.expected_op.clone())
                        .unwrap_or_else(|| jj.op_id.clone());
                    match refresh_jj_part(candidate, &expected) {
                        Ok(jj_info) => fresh.jj = jj_info,
                        Err(detail) => {
                            stop_managers(candidate, &mut git_states, &mut jj_states);
                            report.summary.kept += 1;
                            *report
                                .summary
                                .kept_reasons
                                .entry(detail.reason)
                                .or_default() += 1;
                            log_keep(candidate, &detail, false);
                            continue;
                        }
                    }
                }
                let cwds_now = process_cwds();
                let ctx_now = AssessCtx {
                    protected_branches,
                    fetch_results,
                    live_fetch: true,
                    cwds: cwds_now.as_deref(),
                };
                let reassessed = assess_candidate(&fresh, &ctx_now);
                match reassessed.decision {
                    Decision::Keep(detail) => {
                        if matches!(
                            detail.reason,
                            KeepReason::Identity | KeepReason::InspectionFailed
                        ) {
                            stop_managers(candidate, &mut git_states, &mut jj_states);
                        }
                        report.summary.kept += 1;
                        *report
                            .summary
                            .kept_reasons
                            .entry(detail.reason)
                            .or_default() += 1;
                        log_keep(candidate, &detail, false);
                        continue;
                    }
                    Decision::Remove(reason) => {
                        if reassessed.snapshot != planned_snapshot {
                            stop_managers(candidate, &mut git_states, &mut jj_states);
                            let detail = KeepDetail {
                                reason: KeepReason::InspectionFailed,
                                detail: "state changed since planning".to_string(),
                            };
                            report.summary.kept += 1;
                            *report
                                .summary
                                .kept_reasons
                                .entry(detail.reason)
                                .or_default() += 1;
                            log_keep(candidate, &detail, false);
                            continue;
                        }
                        if let Some(jj) = &fresh.jj {
                            let (state, detail, next_op, stop) =
                                execute_jj_removal(&fresh, jj, fresh.git.as_ref());
                            if let Some(jj_state) = jj_states.get_mut(&jj.shared_repo) {
                                if let Some(op) = next_op {
                                    jj_state.expected_op = op;
                                }
                                if stop {
                                    jj_state.stopped = true;
                                }
                            }
                            match state {
                                ExecState::Removed => {
                                    report.summary.removed += 1;
                                    log_removed(candidate, plan_reason);
                                }
                                _ => {
                                    match state {
                                        ExecState::Failed => report.summary.failed += 1,
                                        ExecState::Unknown => report.summary.unknown += 1,
                                        ExecState::Partial => report.summary.partial += 1,
                                        ExecState::Removed => {}
                                    }
                                    report.has_failure = true;
                                    if let Some(git) = &candidate.git {
                                        report.failed_git_common.insert(git.common_dir.clone());
                                        git_states.insert(git.common_dir.clone(), true);
                                    }
                                    if state == ExecState::Partial || state == ExecState::Unknown {
                                        if let Some(jj_state) = jj_states.get_mut(&jj.shared_repo) {
                                            jj_state.stopped = true;
                                        }
                                    }
                                    log_exec_state(candidate, state, &detail);
                                }
                            }
                            continue;
                        }
                        if let Some(git) = &fresh.git {
                            let (state, detail) = execute_git_removal(&fresh, git);
                            match state {
                                ExecState::Removed => {
                                    report.summary.removed += 1;
                                    log_removed(candidate, reason);
                                }
                                _ => {
                                    match state {
                                        ExecState::Failed => report.summary.failed += 1,
                                        ExecState::Unknown => report.summary.unknown += 1,
                                        ExecState::Partial => report.summary.partial += 1,
                                        ExecState::Removed => {}
                                    }
                                    report.has_failure = true;
                                    report.failed_git_common.insert(git.common_dir.clone());
                                    if matches!(state, ExecState::Unknown | ExecState::Partial) {
                                        git_states.insert(git.common_dir.clone(), true);
                                    }
                                    log_exec_state(candidate, state, &detail);
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    report
}

fn has_packfiles(dir: &str) -> bool {
    let mut command = hardened_git_command();
    command
        .env("GIT_CONFIG_COUNT", "0")
        .args(["rev-parse", "--git-path", "objects/pack"])
        .current_dir(dir)
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| String::from_utf8(output.stdout).ok())
        .map(|path| {
            let path = Path::new(path.trim());
            let path = if path.is_absolute() {
                path.to_path_buf()
            } else {
                Path::new(dir).join(path)
            };
            std::fs::read_dir(path)
                .ok()
                .into_iter()
                .flatten()
                .filter_map(Result::ok)
                .any(|entry| entry.path().extension().is_some_and(|ext| ext == "pack"))
        })
        .unwrap_or(false)
}

fn phase_objects_normal(dir: &str) -> bool {
    // Empty repositories have no pack for incremental-repack to index.
    let ok = git(dir, &["maintenance", "run", "--task=loose-objects"]);
    let ok = if !has_packfiles(dir) {
        ok
    } else {
        ok & git(dir, &["maintenance", "run", "--task=incremental-repack"])
    };
    ok & git(dir, &["gc", "--auto"])
}

fn phase_objects_aggressive(dir: &str) -> bool {
    // Full repack: -a packs everything, -d removes redundant packs, -f forces re-deltaing
    let ok = git(dir, &["repack", "-a", "-d", "-f"]);
    ok & git(dir, &["gc", "--aggressive", "--prune=all"])
}

fn phase_indices(dir: &str) -> bool {
    git(dir, &["maintenance", "run", "--task=commit-graph"])
}

fn phase_submodules(dir: &str) -> bool {
    let ok = git(dir, &["submodule", "sync", "--recursive"]);
    ok & git(
        dir,
        &["submodule", "foreach", "--recursive", "git", "gc", "--auto"],
    )
}

fn phase_lfs(dir: &str, credential_helpers: bool) -> bool {
    // Route through git's exec-path so git-lfs is resolved the same way the
    // user's shell would find it (handles PATH-independent Nix setups)
    git_with(dir, &["lfs", "prune"], credential_helpers)
}

// ── per-repo cleanup orchestration ───────────────────────────────────────────

fn clean_repo(repo: &RepoInfo, opts: &CleanOptions, dry_run: bool, n: usize, total: usize) -> bool {
    let dir = &repo.path;
    let t = Instant::now();
    log(&format!(
        "[{n}/{total}] cleaning: {}{}",
        sanitize_for_log(dir),
        if repo.kind.is_bare() { " (bare)" } else { "" }
    ));

    if dry_run {
        if opts.prune_tags {
            log("  (dry-run) git fetch --all --prune --prune-tags");
        } else {
            log("  (dry-run) git fetch --all --prune");
        }
        log("  (dry-run) git pack-refs --all");
        if !repo.kind.is_bare() {
            log("  (dry-run) git worktree prune");
        }
        log(&format!(
            "  (dry-run) git reflog expire --expire={} --all",
            opts.reflog_expire
        ));
        log("  (dry-run) git rerere gc");
        log("  (dry-run) git notes prune");
        if !repo.kind.is_bare() && opts.prune_branches {
            match detect_mainline(dir) {
                Some(mainline) => log(&format!(
                    "  (dry-run) git branch --merged {} | git branch -d -- (merged branches)",
                    sanitize_for_log(&mainline)
                )),
                None => log("  (dry-run) branch pruning skipped: no mainline branch found"),
            }
        }
        log("  (dry-run) git maintenance run --task=loose-objects");
        if opts.aggressive {
            log("  (dry-run) git repack -a -d -f");
            log("  (dry-run) git gc --aggressive --prune=all");
        } else {
            log(
                "  (dry-run) git maintenance run --task=incremental-repack (if a pack is available)",
            );
            log("  (dry-run) git gc --auto");
        }
        log("  (dry-run) git maintenance run --task=commit-graph");
        if !repo.kind.is_bare() && !opts.skip_submodules && has_submodules(dir) {
            log("  (dry-run) git submodule sync --recursive");
            log("  (dry-run) git submodule foreach --recursive git gc --auto");
        }
        if !opts.skip_lfs && has_lfs(dir) {
            log("  (dry-run) git lfs prune");
        }
        return true;
    }

    let fetch_ok = phase_fetch(dir, opts.prune_tags, opts.credential_helpers);
    let ok = fetch_ok
        & phase_refs(dir, repo.kind, &opts.reflog_expire)
        & if !repo.kind.is_bare() && opts.prune_branches {
            phase_branches(dir, &opts.protected_branches)
        } else {
            true
        }
        & if opts.aggressive {
            phase_objects_aggressive(dir)
        } else {
            phase_objects_normal(dir)
        }
        & phase_indices(dir);

    // Submodule cleanup requires a working tree — skip for bare repos
    let ok = if !repo.kind.is_bare() && !opts.skip_submodules && has_submodules(dir) {
        ok & phase_submodules(dir)
    } else {
        ok
    };

    let ok = if !opts.skip_lfs && has_lfs(dir) {
        ok & phase_lfs(dir, opts.credential_helpers)
    } else {
        ok
    };

    let ms = t.elapsed().as_millis();
    log(&format!(
        "[{n}/{total}] {}: done in {ms}ms ({})",
        sanitize_for_log(dir),
        if ok { "ok" } else { "some errors" }
    ));
    ok
}

fn clean_repo_start(
    repo: &RepoInfo,
    opts: &CleanOptions,
    dry_run: bool,
    n: usize,
    total: usize,
) -> bool {
    let dir = &repo.path;
    log(&format!(
        "[{n}/{total}] cleaning: {}{}",
        sanitize_for_log(dir),
        if repo.kind.is_bare() { " (bare)" } else { "" }
    ));
    if dry_run {
        if opts.prune_tags {
            log("  (dry-run) git fetch --all --prune --prune-tags");
        } else {
            log("  (dry-run) git fetch --all --prune");
        }
        return true;
    }
    phase_fetch(dir, opts.prune_tags, opts.credential_helpers)
}

fn clean_repo_finish(
    repo: &RepoInfo,
    opts: &CleanOptions,
    dry_run: bool,
    n: usize,
    total: usize,
    fetch_ok: bool,
    worktree_ok: bool,
) -> bool {
    let dir = &repo.path;
    let t = Instant::now();
    if dry_run {
        log("  (dry-run) git pack-refs --all");
        if !repo.kind.is_bare() {
            log("  (dry-run) git worktree prune");
        }
        log(&format!(
            "  (dry-run) git reflog expire --expire={} --all",
            opts.reflog_expire
        ));
        log("  (dry-run) git rerere gc");
        log("  (dry-run) git notes prune");
        if !repo.kind.is_bare() && opts.prune_branches {
            match detect_mainline(dir) {
                Some(mainline) => log(&format!(
                    "  (dry-run) git branch --merged {} | git branch -d -- (merged branches)",
                    sanitize_for_log(&mainline)
                )),
                None => log("  (dry-run) branch pruning skipped: no mainline branch found"),
            }
        }
        log("  (dry-run) git maintenance run --task=loose-objects");
        if opts.aggressive {
            log("  (dry-run) git repack -a -d -f");
            log("  (dry-run) git gc --aggressive --prune=all");
        } else {
            log(
                "  (dry-run) git maintenance run --task=incremental-repack (if a pack is available)",
            );
            log("  (dry-run) git gc --auto");
        }
        log("  (dry-run) git maintenance run --task=commit-graph");
        if !repo.kind.is_bare() && !opts.skip_submodules && has_submodules(dir) {
            log("  (dry-run) git submodule sync --recursive");
            log("  (dry-run) git submodule foreach --recursive git gc --auto");
        }
        if !opts.skip_lfs && has_lfs(dir) {
            log("  (dry-run) git lfs prune");
        }
        return true;
    }

    let ok = fetch_ok
        & worktree_ok
        & phase_refs(dir, repo.kind, &opts.reflog_expire)
        & if !repo.kind.is_bare() && opts.prune_branches {
            phase_branches(dir, &opts.protected_branches)
        } else {
            true
        }
        & if opts.aggressive {
            phase_objects_aggressive(dir)
        } else {
            phase_objects_normal(dir)
        }
        & phase_indices(dir);
    let ok = if !repo.kind.is_bare() && !opts.skip_submodules && has_submodules(dir) {
        ok & phase_submodules(dir)
    } else {
        ok
    };
    let ok = if !opts.skip_lfs && has_lfs(dir) {
        ok & phase_lfs(dir, opts.credential_helpers)
    } else {
        ok
    };
    let ms = t.elapsed().as_millis();
    log(&format!(
        "[{n}/{total}] {}: done in {ms}ms ({})",
        sanitize_for_log(dir),
        if ok { "ok" } else { "some errors" }
    ));
    ok
}

// ── worker pool ───────────────────────────────────────────────────────────────

struct CycleStats {
    failed: usize,
    worktree_failed: bool,
}

fn run_indexed_workers<T, F>(items: Arc<Vec<T>>, configured_workers: usize, work: F) -> usize
where
    T: Send + Sync + 'static,
    F: Fn(&T, usize) -> bool + Send + Sync + 'static,
{
    if items.is_empty() {
        return 0;
    }

    let worker_count = configured_workers.min(items.len());
    let next = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicUsize::new(0));
    let work = Arc::new(work);
    let handles: Vec<_> = (0..worker_count)
        .map(|_| {
            let items = Arc::clone(&items);
            let next = Arc::clone(&next);
            let failed = Arc::clone(&failed);
            let work = Arc::clone(&work);
            thread::spawn(move || {
                loop {
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(index) else {
                        break;
                    };
                    if !catch_unwind(AssertUnwindSafe(|| work(item, index))).unwrap_or(false) {
                        failed.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    let panicked = handles
        .into_iter()
        .map(|handle| handle.join())
        .filter(Result::is_err)
        .count();
    if panicked > 0 {
        log(&format!("{panicked} worker thread(s) panicked"));
    }
    // Per-item panics are caught above so one bad repository cannot strand
    // work assigned to the same worker. A thread-level panic is still counted
    // defensively in case pool code itself fails.
    failed
        .load(Ordering::Relaxed)
        .saturating_add(panicked)
        .min(items.len())
}

fn run_cycle(cfg: &Config, dry_run: bool) -> CycleStats {
    let repos = match collect_repos(cfg) {
        Ok(repos) => repos,
        Err(error) => {
            log(&format!("repository discovery failed: {error}"));
            log("cycle complete: 0 repositories, 1 discovery failure");
            return CycleStats {
                failed: 1,
                worktree_failed: false,
            };
        }
    };
    let total = repos.len();
    let opts = CleanOptions::from_config(cfg);

    if total == 0 {
        if !opts.prune_worktrees {
            log("no repositories found");
            return CycleStats {
                failed: 0,
                worktree_failed: false,
            };
        }
        let fetch_results = HashMap::new();
        let report = run_worktree_phase(
            cfg,
            &repos,
            &fetch_results,
            &opts.protected_branches,
            dry_run,
        );
        log("cycle complete — 0/0 ok, 0 failed");
        log_worktree_summary(&report.summary);
        return CycleStats {
            failed: 0,
            worktree_failed: report.has_failure,
        };
    }

    let bare_count = repos.iter().filter(|r| r.kind.is_bare()).count();
    let workers = cfg.num_workers.get().min(total);
    let worker_label = if workers == 1 { "worker" } else { "workers" };
    log(&format!(
        "starting cycle: {total} repositories ({bare_count} bare), {workers} {worker_label}"
    ));

    let repos = Arc::new(repos);
    let opts = Arc::new(opts);
    if !opts.prune_worktrees {
        let failed = run_indexed_workers(repos, cfg.num_workers.get(), move |repo, index| {
            clean_repo(repo, &opts, dry_run, index + 1, total)
        });
        let succeeded = total - failed;
        log(&format!(
            "cycle complete — {succeeded}/{total} ok, {failed} failed"
        ));
        return CycleStats {
            failed,
            worktree_failed: false,
        };
    }
    let fetch_results = if dry_run {
        let opts_start = Arc::clone(&opts);
        run_indexed_workers(repos.clone(), cfg.num_workers.get(), move |repo, index| {
            clean_repo_start(repo, &opts_start, true, index + 1, total);
            true
        });
        HashMap::new()
    } else {
        let fetch_map: Arc<Mutex<HashMap<usize, bool>>> = Arc::new(Mutex::new(HashMap::new()));
        let opts_start = Arc::clone(&opts);
        let map = Arc::clone(&fetch_map);
        run_indexed_workers(repos.clone(), cfg.num_workers.get(), move |repo, index| {
            let ok = clean_repo_start(repo, &opts_start, false, index + 1, total);
            if let Ok(mut entries) = map.lock() {
                entries.insert(index, ok);
            }
            true
        });
        let entries = fetch_map
            .lock()
            .map(|entries| entries.clone())
            .unwrap_or_default();
        let mut results: HashMap<PathBuf, bool> = HashMap::new();
        for (index, repo) in repos.iter().enumerate() {
            let ok = entries.get(&index).copied().unwrap_or(false);
            let key = std::fs::canonicalize(&repo.common_dir)
                .unwrap_or_else(|_| PathBuf::from(&repo.common_dir));
            results
                .entry(key)
                .and_modify(|value| *value &= ok)
                .or_insert(ok);
        }
        results
    };
    let report = run_worktree_phase(
        cfg,
        &repos,
        &fetch_results,
        &opts.protected_branches,
        dry_run,
    );
    let fetch_by_index = Arc::new(
        repos
            .iter()
            .map(|repo| {
                if dry_run {
                    true
                } else {
                    let key = std::fs::canonicalize(&repo.common_dir)
                        .unwrap_or_else(|_| PathBuf::from(&repo.common_dir));
                    fetch_results.get(&key).copied().unwrap_or(false)
                }
            })
            .collect::<Vec<bool>>(),
    );
    let worktree_by_index = Arc::new(
        repos
            .iter()
            .map(|repo| {
                let key = std::fs::canonicalize(&repo.common_dir)
                    .unwrap_or_else(|_| PathBuf::from(&repo.common_dir));
                !report.failed_git_common.contains(&key)
            })
            .collect::<Vec<bool>>(),
    );
    let opts_finish = Arc::clone(&opts);
    let failed = run_indexed_workers(repos, cfg.num_workers.get(), move |repo, index| {
        clean_repo_finish(
            repo,
            &opts_finish,
            dry_run,
            index + 1,
            total,
            fetch_by_index[index],
            worktree_by_index[index],
        )
    });
    let succeeded = total - failed;
    log(&format!(
        "cycle complete — {succeeded}/{total} ok, {failed} failed"
    ));
    log_worktree_summary(&report.summary);

    CycleStats {
        failed,
        worktree_failed: report.has_failure,
    }
}

// ── signal handling ─────────────────────────────────────────────────────────

// Without this, a SIGTERM/SIGINT sent to this process alone leaves whatever
// `git` child it spawned (fetch, gc, ...) running to completion, orphaned
// once the parent daemon has exited. `signal`, not `sigaction`, so no
// per-platform siginfo/sigset_t struct layout needs to be hand-declared here;
// the values of SIGINT and SIGTERM are identical on Linux and Darwin. The
// bare `signal` symbol — not a <signal.h> macro — has BSD-reliable semantics
// on both glibc and Darwin's libc: the handler stays installed after firing
// (no need to reinstall inside handle_termination), the signal being handled
// is blocked for the duration of its own handler, and slow syscalls restart
// (SA_RESTART) rather than failing with EINTR.
#[cfg(unix)]
#[allow(unsafe_code)]
unsafe extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
    fn kill(pid: i32, sig: i32) -> i32;
    fn setpgid(pid: i32, pgid: i32) -> i32;
    fn _exit(status: i32) -> !;
}

#[cfg(unix)]
const SIGINT: i32 = 2;
#[cfg(unix)]
const SIGTERM: i32 = 15;

// Only async-signal-safe operations belong in this function: no allocation,
// no formatting, no std::process::exit (which runs Rust's own cleanup and
// can deadlock if the signal interrupted that same cleanup elsewhere).
#[cfg(unix)]
extern "C" fn handle_termination(sig: i32) {
    #[allow(unsafe_code)]
    unsafe {
        // pid 0 means "every process in the caller's own process group" —
        // see install_signal_handlers for why this process has one to itself.
        kill(0, SIGTERM);
        _exit(128 + sig);
    }
}

#[cfg(unix)]
fn install_signal_handlers() {
    // An interactive `cargo run` sits in the terminal's own process group,
    // so Ctrl-C already reaches this process and every child it spawned
    // directly, without any of the code below. Moving to a new group removes
    // that shortcut: from here on this process receives only an explicit
    // kill, which matches the production target, where there is no
    // controlling terminal to send Ctrl-C from in the first place.
    //
    // A non-zero return here is expected, not a bug, when this process is
    // already a session leader (e.g. some service supervisors start it that
    // way): a session leader already has pid == pgid, which is the property
    // setpgid(0, 0) exists to establish, so setpgid fails with EPERM but the
    // goal already holds. Any other failure just means SIGTERM forwarding
    // below is best-effort rather than guaranteed — the handlers are still
    // installed either way.
    #[allow(unsafe_code)]
    let setpgid_result = unsafe { setpgid(0, 0) };
    if setpgid_result != 0 {
        log(
            "could not move into a new process group; SIGTERM forwarding to child processes on exit is best-effort",
        );
    }

    #[allow(unsafe_code)]
    unsafe {
        let handler = handle_termination as *const () as usize;
        signal(SIGINT, handler);
        signal(SIGTERM, handler);
    }
}

#[cfg(not(unix))]
fn install_signal_handlers() {}

// ── cli ───────────────────────────────────────────────────────────────────────

#[derive(Debug, PartialEq, Eq)]
enum CliAction {
    Help,
    Version,
    GenerateCompletions(Shell),
    List,
    Run { daemon: bool, dry_run: bool },
}

fn parse_args(flags: &[String]) -> Result<CliAction, String> {
    // Reject unknown options first so a typo (e.g. "--deamon") cannot silently
    // fall through to a one-shot live run.
    let mut iter = flags.iter();
    while let Some(flag) = iter.next() {
        match flag.as_str() {
            "-h" | "--help" | "-V" | "--version" | "--list" | "--daemon" | "--dry-run" => {}
            "--generate-completions" => {
                iter.next(); // shell name validated below
            }
            other => return Err(format!("unknown option {other:?} (see --help)")),
        }
    }
    if flags.iter().any(|a| a == "-h" || a == "--help") {
        return Ok(CliAction::Help);
    }
    if flags.iter().any(|a| a == "-V" || a == "--version") {
        return Ok(CliAction::Version);
    }
    if let Some(pos) = flags.iter().position(|a| a == "--generate-completions") {
        return match flags.get(pos + 1) {
            Some(arg) => Shell::parse(arg).map(CliAction::GenerateCompletions),
            None => Err(
                "--generate-completions requires a shell argument (bash, zsh, fish)".to_string(),
            ),
        };
    }
    if flags.iter().any(|a| a == "--list") {
        return Ok(CliAction::List);
    }
    Ok(CliAction::Run {
        daemon: flags.iter().any(|a| a == "--daemon"),
        dry_run: flags.iter().any(|a| a == "--dry-run"),
    })
}

fn help_text(prog: &str) -> String {
    format!(
        "Usage: {prog} [OPTIONS]

Options:
  --daemon                      Loop forever, sleeping MAINTENANCE_INTERVAL between cycles
  --dry-run                     Skip mutating Git and jj commands; read-only detection still runs
  --list                        Print discovered repositories and exit
  --generate-completions SHELL  Print completion script (bash, zsh, fish) and exit
  -V, --version                 Print version and exit
  -h, --help                    Print this help and exit

Environment variables:
  MAINTENANCE_REPOS              Comma-separated repo paths
  MAINTENANCE_GHQ_ENABLE         true → include all ghq-managed repos
  MAINTENANCE_REFLOG_EXPIRE      Reflog cutoff (default: {DEFAULT_REFLOG_EXPIRE})
  MAINTENANCE_AGGRESSIVE         true → full repack + gc --aggressive
  MAINTENANCE_INTERVAL           Daemon sleep interval in seconds (default: {DEFAULT_INTERVAL_SECS})
  MAINTENANCE_WORKERS            Parallel workers (default: {DEFAULT_WORKERS})
  MAINTENANCE_SKIP_SUBMODULES    true → skip submodule cleanup
  MAINTENANCE_SKIP_LFS           true → skip git-lfs prune
  MAINTENANCE_PRUNE_TAGS         true → also delete local tags missing from the remote (fetch --prune-tags)
  MAINTENANCE_PRUNE_BRANCHES     true → delete merged local branches (non-bare only)
  MAINTENANCE_PRUNE_WORKTREES    true → delete safe stale Git worktrees and jj workspaces (never locked, in use, unpublished, dirty, or unverified)
  MAINTENANCE_PROTECTED_BRANCHES Comma-separated branch names to protect from deletion
  MAINTENANCE_CREDENTIAL_HELPERS true → let fetch and lfs prune use the configured credential helpers

Cleanup pipeline (per repo):
  1. git fetch --all --prune                         (--prune-tags if MAINTENANCE_PRUNE_TAGS; helpers if MAINTENANCE_CREDENTIAL_HELPERS)
  2. git pack-refs --all
  3. git worktree prune                              (non-bare only)
  4. git worktree remove -- <stale> / jj workspace forget + remove directory (if MAINTENANCE_PRUNE_WORKTREES)
  5. git reflog expire --expire=<REFLOG_EXPIRE> --all
  6. git rerere gc
  7. git notes prune
  8. git branch -d -- <merged>                       (if MAINTENANCE_PRUNE_BRANCHES, non-bare)
  9. git maintenance run --task=loose-objects
 10. git maintenance run --task=incremental-repack  (normal; skipped if no pack after loose-objects)
     git repack -a -d -f                  (aggressive)
 11. git gc --auto                                   (normal)
     git gc --aggressive --prune=all                (aggressive)
 12. git maintenance run --task=commit-graph
 13. git submodule sync + foreach gc                 (if .gitmodules, non-bare only)
 14. git lfs prune                                   (if LFS configured; helpers if MAINTENANCE_CREDENTIAL_HELPERS)
"
    )
}

// Explicitly requested help/version go to stdout so they can be piped;
// errors and logs stay on stderr.
fn print_help(prog: &str) {
    print!("{}", help_text(prog));
}

fn main() {
    install_signal_handlers();

    let args: Vec<String> = env::args().collect();
    let prog = args.first().map(String::as_str).unwrap_or("git-bulk-clean");
    let flags: &[String] = args.get(1..).unwrap_or_default();

    match parse_args(flags) {
        Ok(CliAction::Help) => {
            print_help(prog);
        }
        Ok(CliAction::Version) => {
            println!("git-bulk-clean {VERSION}");
        }
        Ok(CliAction::GenerateCompletions(shell)) => {
            print!("{}", shell.completion_script());
        }
        Ok(CliAction::List) => {
            let cfg = Config::from_env();
            let repos = match collect_repos(&cfg) {
                Ok(repos) => repos,
                Err(error) => {
                    log(&format!("repository discovery failed: {error}"));
                    std::process::exit(1);
                }
            };
            if repos.is_empty() {
                log("no repositories found");
            }
            for repo in repos {
                println!("{}  {}", repo.kind.label(), repo.path);
            }
        }
        Ok(CliAction::Run { daemon, dry_run }) => {
            let cfg = Config::from_env();
            if dry_run {
                log(
                    "dry-run mode: mutating Git and jj commands are skipped; read-only detection still runs",
                );
            }
            if daemon {
                log(&format!(
                    "daemon mode — interval {}s, {} workers",
                    cfg.interval_secs, cfg.num_workers
                ));
                loop {
                    run_cycle(&cfg, dry_run);
                    log(&format!("sleeping {}s", cfg.interval_secs));
                    thread::sleep(Duration::from_secs(cfg.interval_secs));
                }
            } else {
                let stats = run_cycle(&cfg, dry_run);
                if stats.failed > 0 || stats.worktree_failed {
                    std::process::exit(1);
                }
            }
        }
        Err(msg) => {
            eprintln!("error: {msg}");
            std::process::exit(2);
        }
    }
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;

    fn make_config(vars: &[(&str, &str)]) -> Config {
        let map: HashMap<&str, &str> = vars.iter().cloned().collect();
        Config::from_vars(|k| {
            map.get(k)
                .map(|v| v.to_string())
                .ok_or(env::VarError::NotPresent)
        })
    }

    fn dedup_sorted(lists: Vec<Vec<String>>) -> Vec<String> {
        let mut seen: HashSet<String> = HashSet::new();
        for list in lists {
            seen.extend(list);
        }
        let mut v: Vec<_> = seen.into_iter().collect();
        v.sort();
        v
    }

    #[test]
    fn dedup_empty() {
        assert!(dedup_sorted(vec![vec![], vec![]]).is_empty());
    }

    #[test]
    fn dedup_no_overlap() {
        let got = dedup_sorted(vec![
            vec!["/a/1".into(), "/a/2".into()],
            vec!["/b/3".into()],
        ]);
        assert_eq!(got, ["/a/1", "/a/2", "/b/3"]);
    }

    #[test]
    fn dedup_full_overlap() {
        let got = dedup_sorted(vec![
            vec!["/x".into(), "/y".into()],
            vec!["/x".into(), "/y".into()],
        ]);
        assert_eq!(got, ["/x", "/y"]);
    }

    #[test]
    fn dedup_partial_overlap() {
        let got = dedup_sorted(vec![
            vec!["/a".into(), "/b".into()],
            vec!["/b".into(), "/c".into()],
        ]);
        assert_eq!(got, ["/a", "/b", "/c"]);
    }

    #[test]
    fn dedup_sorted_order() {
        let got = dedup_sorted(vec![vec!["/z".into(), "/a".into()], vec!["/m".into()]]);
        assert_eq!(got, ["/a", "/m", "/z"]);
    }

    #[test]
    fn config_defaults() {
        let cfg = make_config(&[]);
        assert!(cfg.repos.is_empty());
        assert!(!cfg.ghq_enable);
        assert_eq!(cfg.reflog_expire, DEFAULT_REFLOG_EXPIRE);
        assert!(!cfg.aggressive);
        assert_eq!(cfg.interval_secs, DEFAULT_INTERVAL_SECS);
        assert_eq!(cfg.num_workers, DEFAULT_WORKERS);
        assert!(!cfg.skip_submodules);
        assert!(!cfg.skip_lfs);
    }

    #[test]
    fn config_all_vars() {
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", "/a, /b , /c"),
            ("MAINTENANCE_GHQ_ENABLE", "true"),
            ("MAINTENANCE_REFLOG_EXPIRE", "7.days.ago"),
            ("MAINTENANCE_AGGRESSIVE", "true"),
            ("MAINTENANCE_INTERVAL", "3600"),
            ("MAINTENANCE_WORKERS", "8"),
            ("MAINTENANCE_SKIP_SUBMODULES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
            ("MAINTENANCE_PRUNE_BRANCHES", "true"),
            ("MAINTENANCE_PROTECTED_BRANCHES", "main,release"),
        ]);
        assert_eq!(cfg.repos, ["/a", "/b", "/c"]);
        assert!(cfg.ghq_enable);
        assert_eq!(cfg.reflog_expire, "7.days.ago");
        assert!(cfg.aggressive);
        assert_eq!(cfg.interval_secs, 3600);
        assert_eq!(cfg.num_workers.get(), 8);
        assert!(cfg.skip_submodules);
        assert!(cfg.skip_lfs);
        assert!(cfg.prune_branches);
        assert_eq!(cfg.protected_branches, ["main", "release"]);
    }

    #[test]
    fn config_repos_filters_blank() {
        let cfg = make_config(&[("MAINTENANCE_REPOS", "/a,,  ,/b")]);
        assert_eq!(cfg.repos, ["/a", "/b"]);
    }

    #[test]
    fn config_interval_bad_value_falls_back() {
        let cfg = make_config(&[("MAINTENANCE_INTERVAL", "oops")]);
        assert_eq!(cfg.interval_secs, DEFAULT_INTERVAL_SECS);
    }

    #[test]
    fn config_interval_zero_falls_back() {
        // 0 would turn the daemon loop into a busy loop
        let cfg = make_config(&[("MAINTENANCE_INTERVAL", "0")]);
        assert_eq!(cfg.interval_secs, DEFAULT_INTERVAL_SECS);
    }

    #[test]
    fn config_prune_tags_defaults_false() {
        // fetch --prune-tags deletes unpushed local tags, so it must be opt-in
        let cfg = make_config(&[]);
        assert!(!cfg.prune_tags);
    }

    #[test]
    fn config_prune_tags_enabled() {
        let cfg = make_config(&[("MAINTENANCE_PRUNE_TAGS", "true")]);
        assert!(cfg.prune_tags);
    }

    #[test]
    fn config_workers_zero_falls_back() {
        let cfg = make_config(&[("MAINTENANCE_WORKERS", "0")]);
        assert_eq!(cfg.num_workers, DEFAULT_WORKERS);
    }

    #[test]
    fn config_bool_case_insensitive() {
        for val in ["true", "TRUE", "True"] {
            let cfg = make_config(&[("MAINTENANCE_GHQ_ENABLE", val)]);
            assert!(cfg.ghq_enable, "expected true for {val:?}");
        }
        for val in ["false", "FALSE", "0", "yes"] {
            let cfg = make_config(&[("MAINTENANCE_GHQ_ENABLE", val)]);
            assert!(!cfg.ghq_enable, "expected false for {val:?}");
        }
    }

    #[test]
    fn collect_deduplicates_and_validates_git_repo() {
        // Build a real, non-bare git repo so the test never relies on the
        // ambient checkout (the source is a plain copy in sandboxed builds).
        let tmp = make_temp_git_repo("collect_dedup");
        let repo_path = tmp.to_str().unwrap().to_string();
        let cfg = make_config(&[(
            "MAINTENANCE_REPOS",
            &format!("{repo_path},{repo_path},/no-such-path-xyz"),
        )]);
        let repos = collect_repos(&cfg).expect("repository discovery should succeed");
        assert_eq!(repos.len(), 1);
        assert_eq!(
            repos[0].path,
            fs::canonicalize(&tmp).unwrap().to_string_lossy()
        );
        assert!(!repos[0].kind.is_bare(), "temp repo should not be bare");
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_deduplicates_linked_worktrees_by_common_dir() {
        let tmp = make_temp_git_repo("collect_worktree");
        let linked = tmp.with_extension("linked");
        let _ = fs::remove_dir_all(&linked);
        assert!(
            Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(&linked)
                .current_dir(&tmp)
                .status()
                .unwrap()
                .success()
        );
        let cfg = make_config(&[(
            "MAINTENANCE_REPOS",
            &format!("{},{}", tmp.display(), linked.display()),
        )]);
        assert_eq!(
            collect_repos(&cfg)
                .expect("repository discovery should succeed")
                .len(),
            1
        );
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn probe_repo_project_is_non_bare() {
        let tmp = make_temp_git_repo("detect_kind_nonbare");
        let (kind, git_dir, path) = probe_repo(tmp.to_str().unwrap()).expect("should be a repo");
        assert_eq!(kind, RepoKind::Normal);
        assert_eq!(path, fs::canonicalize(&tmp).unwrap().to_string_lossy());
        assert!(
            git_dir.ends_with(".git"),
            "expected absolute git dir, got {git_dir:?}"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn probe_repo_non_repo_returns_none() {
        // Create a temp dir that is not a git repo
        let tmp = unique_temp_dir("nonrepo_test");
        let _ = fs::create_dir_all(&tmp);
        let kind = probe_repo(tmp.to_str().unwrap());
        assert!(
            kind.is_none(),
            "plain directory should not be detected as a repo"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn collect_deduplicates_same_repo_via_trailing_slash() {
        let tmp = make_temp_git_repo("collect_dedup_slash");
        let repo_path = tmp.to_str().unwrap().to_string();
        let cfg = make_config(&[("MAINTENANCE_REPOS", &format!("{repo_path},{repo_path}/"))]);
        let repos = collect_repos(&cfg).expect("repository discovery should succeed");
        assert_eq!(
            repos.len(),
            1,
            "same repo via different spellings must be cleaned once"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn has_submodules_detects_gitmodules() {
        let tmp = unique_temp_dir("submodule_test");
        let _ = fs::create_dir_all(&tmp);
        assert!(!has_submodules(tmp.to_str().unwrap()));
        fs::write(tmp.join(".gitmodules"), "[submodule]\n").unwrap();
        assert!(has_submodules(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    const ALL_FLAGS: &[&str] = &[
        "--daemon",
        "--dry-run",
        "--list",
        "--version",
        "--help",
        "--generate-completions",
    ];

    #[test]
    fn completion_bash_contains_all_flags() {
        for flag in ALL_FLAGS {
            assert!(
                COMPLETION_BASH.contains(flag),
                "bash completion missing {flag}"
            );
        }
    }

    #[test]
    fn completion_zsh_contains_all_flags() {
        for flag in ALL_FLAGS {
            assert!(
                COMPLETION_ZSH.contains(flag),
                "zsh completion missing {flag}"
            );
        }
    }

    #[test]
    fn completion_fish_contains_all_flags() {
        // fish uses `-l <name>` syntax, not `--<name>`
        const FISH_FLAGS: &[&str] = &[
            "-l daemon",
            "-l dry-run",
            "-l list",
            "-l version",
            "-l help",
            "-l generate-completions",
        ];
        for flag in FISH_FLAGS {
            assert!(
                COMPLETION_FISH.contains(flag),
                "fish completion missing {flag}"
            );
        }
    }

    #[test]
    fn completion_bash_handles_generate_completions_subarg() {
        assert!(COMPLETION_BASH.contains("bash"));
        assert!(COMPLETION_BASH.contains("zsh"));
        assert!(COMPLETION_BASH.contains("fish"));
    }

    #[test]
    fn completion_zsh_generate_completions_has_shell_choices() {
        assert!(COMPLETION_ZSH.contains("bash"));
        assert!(COMPLETION_ZSH.contains("zsh"));
        assert!(COMPLETION_ZSH.contains("fish"));
    }

    #[test]
    fn completion_fish_generate_completions_requires_argument() {
        assert!(COMPLETION_FISH.contains("-r") || COMPLETION_FISH.contains("--require-parameter"));
    }

    #[test]
    fn log_timestamp_format() {
        assert_eq!(format_timestamp(3661), "01:01:01");
    }

    #[test]
    fn unique_temp_dir_path_embeds_process_id() {
        let path = unique_temp_dir("pid_check");
        let name = path.file_name().unwrap().to_string_lossy();
        assert!(
            name.contains(&std::process::id().to_string()),
            "temp dir name {name:?} does not embed this process's id — two \
             concurrently running test binaries could compute the same path \
             and corrupt each other's fixtures"
        );
    }

    // ── helpers ───────────────────────────────────────────────────────────────

    fn strs(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    // A bare atomic counter is only unique within this process; two test
    // binaries invoked concurrently (or a stray leftover process) both start
    // counting at zero and land on the same path under the shared $TMPDIR.
    // Mixing in the process id closes that cross-process collision.
    fn unique_temp_dir(label: &str) -> std::path::PathBuf {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static SEQ: AtomicUsize = AtomicUsize::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        env::temp_dir().join(format!(
            "git_bulk_clean_{}_{}_{}",
            label,
            std::process::id(),
            id
        ))
    }

    // Overrides the two global-config settings that would otherwise make test
    // setup depend on the developer's machine: a hooksPath pointing at a
    // scanner (e.g. gitleaks) that runs on every commit, and commit signing,
    // which fails outright without a configured key.
    const NO_HOOKS_NO_SIGN: [&str; 4] = [
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgsign=false",
    ];

    fn make_temp_git_repo(name: &str) -> std::path::PathBuf {
        let tmp = unique_temp_dir(name);
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .arg("init")
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        fs::write(tmp.join("f"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "init"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        tmp
    }

    // ── format_timestamp ─────────────────────────────────────────────────────

    #[test]
    fn format_timestamp_zero_is_midnight() {
        assert_eq!(format_timestamp(0), "00:00:00");
    }

    #[test]
    fn format_timestamp_noon() {
        assert_eq!(format_timestamp(12 * 3600), "12:00:00");
    }

    #[test]
    fn format_timestamp_wraps_at_86400() {
        assert_eq!(format_timestamp(86400), "00:00:00");
        assert_eq!(format_timestamp(86400 + 3661), "01:01:01");
    }

    // ── bool_var ─────────────────────────────────────────────────────────────

    #[test]
    fn bool_var_absent_returns_default() {
        let get = |_k: &str| Err::<String, _>(env::VarError::NotPresent);
        assert!(!bool_var(&get, "X", false));
        assert!(bool_var(&get, "X", true));
    }

    #[test]
    fn bool_var_case_insensitive_true() {
        for val in ["true", "TRUE", "True", "tRuE"] {
            let v = val.to_string();
            let get = |_k: &str| Ok::<String, env::VarError>(v.clone());
            assert!(bool_var(&get, "X", false), "expected true for {val:?}");
        }
    }

    #[test]
    fn bool_var_non_true_values_are_false() {
        for val in ["false", "FALSE", "1", "yes", "on", "0", "no"] {
            let v = val.to_string();
            let get = |_k: &str| Ok::<String, env::VarError>(v.clone());
            assert!(!bool_var(&get, "X", false), "expected false for {val:?}");
        }
    }

    // ── CleanOptions ─────────────────────────────────────────────────────────

    #[test]
    fn clean_options_mirrors_config_fields() {
        let cfg = make_config(&[
            ("MAINTENANCE_REFLOG_EXPIRE", "90.days.ago"),
            ("MAINTENANCE_AGGRESSIVE", "true"),
            ("MAINTENANCE_SKIP_SUBMODULES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
            ("MAINTENANCE_PRUNE_BRANCHES", "true"),
            ("MAINTENANCE_PROTECTED_BRANCHES", "main,develop"),
        ]);
        let opts = CleanOptions::from_config(&cfg);
        assert_eq!(opts.reflog_expire, "90.days.ago");
        assert!(opts.aggressive);
        assert!(opts.skip_submodules);
        assert!(opts.skip_lfs);
        assert!(opts.prune_branches);
        assert_eq!(opts.protected_branches, ["main", "develop"]);
    }

    #[test]
    fn clean_options_defaults_are_off() {
        let opts = CleanOptions::from_config(&make_config(&[]));
        assert_eq!(opts.reflog_expire, DEFAULT_REFLOG_EXPIRE);
        assert!(!opts.aggressive);
        assert!(!opts.skip_submodules);
        assert!(!opts.skip_lfs);
    }

    // ── parse_args ───────────────────────────────────────────────────────────

    #[test]
    fn parse_args_empty_gives_run_defaults() {
        assert!(matches!(
            parse_args(&strs(&[])),
            Ok(CliAction::Run {
                daemon: false,
                dry_run: false
            })
        ));
    }

    #[test]
    fn parse_args_help_short() {
        assert!(matches!(parse_args(&strs(&["-h"])), Ok(CliAction::Help)));
    }

    #[test]
    fn parse_args_help_long() {
        assert!(matches!(
            parse_args(&strs(&["--help"])),
            Ok(CliAction::Help)
        ));
    }

    #[test]
    fn parse_args_version_short() {
        assert!(matches!(parse_args(&strs(&["-V"])), Ok(CliAction::Version)));
    }

    #[test]
    fn parse_args_version_long() {
        assert!(matches!(
            parse_args(&strs(&["--version"])),
            Ok(CliAction::Version)
        ));
    }

    #[test]
    fn parse_args_generate_completions_bash() {
        let Ok(CliAction::GenerateCompletions(s)) =
            parse_args(&strs(&["--generate-completions", "bash"]))
        else {
            panic!("expected GenerateCompletions");
        };
        assert_eq!(s, Shell::Bash);
    }

    #[test]
    fn parse_args_generate_completions_zsh() {
        let Ok(CliAction::GenerateCompletions(s)) =
            parse_args(&strs(&["--generate-completions", "zsh"]))
        else {
            panic!("expected GenerateCompletions");
        };
        assert_eq!(s, Shell::Zsh);
    }

    #[test]
    fn parse_args_generate_completions_fish() {
        let Ok(CliAction::GenerateCompletions(s)) =
            parse_args(&strs(&["--generate-completions", "fish"]))
        else {
            panic!("expected GenerateCompletions");
        };
        assert_eq!(s, Shell::Fish);
    }

    #[test]
    fn parse_args_generate_completions_unknown_shell() {
        let err = parse_args(&strs(&["--generate-completions", "powershell"])).unwrap_err();
        assert!(
            err.contains("powershell"),
            "error should name the unknown shell"
        );
    }

    #[test]
    fn parse_args_generate_completions_missing_arg() {
        assert!(parse_args(&strs(&["--generate-completions"])).is_err());
    }

    #[test]
    fn parse_args_list() {
        assert!(matches!(
            parse_args(&strs(&["--list"])),
            Ok(CliAction::List)
        ));
    }

    #[test]
    fn parse_args_daemon_only() {
        assert!(matches!(
            parse_args(&strs(&["--daemon"])),
            Ok(CliAction::Run {
                daemon: true,
                dry_run: false
            })
        ));
    }

    #[test]
    fn parse_args_dry_run_only() {
        assert!(matches!(
            parse_args(&strs(&["--dry-run"])),
            Ok(CliAction::Run {
                daemon: false,
                dry_run: true
            })
        ));
    }

    #[test]
    fn parse_args_unknown_flag_is_an_error() {
        for bad in ["--deamon", "--force", "-x", "--dry_run"] {
            let err = parse_args(&strs(&[bad])).unwrap_err();
            assert!(err.contains(bad), "error should name the unknown flag");
        }
    }

    #[test]
    fn parse_args_unknown_flag_rejected_even_with_valid_flags() {
        assert!(parse_args(&strs(&["--daemon", "--oops"])).is_err());
    }

    #[test]
    fn parse_args_daemon_and_dry_run() {
        assert!(matches!(
            parse_args(&strs(&["--daemon", "--dry-run"])),
            Ok(CliAction::Run {
                daemon: true,
                dry_run: true
            })
        ));
    }

    // ── help_text ────────────────────────────────────────────────────────────

    #[test]
    fn help_text_contains_all_flags_and_env_vars() {
        let text = help_text("git-bulk-clean");
        for flag in &[
            "--daemon",
            "--dry-run",
            "--list",
            "--version",
            "--help",
            "--generate-completions",
        ] {
            assert!(text.contains(flag), "help text missing flag {flag}");
        }
        for var in &[
            "MAINTENANCE_REPOS",
            "MAINTENANCE_GHQ_ENABLE",
            "MAINTENANCE_REFLOG_EXPIRE",
            "MAINTENANCE_AGGRESSIVE",
            "MAINTENANCE_INTERVAL",
            "MAINTENANCE_WORKERS",
            "MAINTENANCE_SKIP_SUBMODULES",
            "MAINTENANCE_SKIP_LFS",
            "MAINTENANCE_PRUNE_TAGS",
            "MAINTENANCE_PRUNE_BRANCHES",
            "MAINTENANCE_PROTECTED_BRANCHES",
            "MAINTENANCE_CREDENTIAL_HELPERS",
        ] {
            assert!(text.contains(var), "help text missing env var {var}");
        }
    }

    // ── git() ────────────────────────────────────────────────────────────────

    #[test]
    fn git_fn_succeeds_on_valid_command() {
        let tmp = make_temp_git_repo("git_fn_status");
        assert!(git(tmp.to_str().unwrap(), &["status"]));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn git_fn_fails_on_invalid_subcommand() {
        assert!(!git(
            env!("CARGO_MANIFEST_DIR"),
            &["not-a-real-subcommand-xyz"]
        ));
    }

    #[test]
    fn hardened_git_command_removes_repository_redirecting_environment() {
        let command = hardened_git_command();
        for key in DANGEROUS_GIT_ENV {
            assert!(
                command
                    .get_envs()
                    .any(|(name, value)| name == std::ffi::OsStr::new(key) && value.is_none()),
                "expected {key} to be removed"
            );
        }
    }

    #[test]
    fn maintenance_git_command_forces_non_executable_repository_config() {
        let command = maintenance_git_command(false);
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();

        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_COUNT")),
            Some(&Some(std::ffi::OsStr::new("5")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_1")),
            Some(&Some(std::ffi::OsStr::new("credential.helper")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_VALUE_1")),
            Some(&Some(std::ffi::OsStr::new("")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_3")),
            Some(&Some(std::ffi::OsStr::new("core.sshCommand")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_VALUE_3")),
            Some(&Some(std::ffi::OsStr::new("ssh")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_4")),
            Some(&Some(std::ffi::OsStr::new("protocol.ext.allow")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_VALUE_4")),
            Some(&Some(std::ffi::OsStr::new("never")))
        );
    }

    #[test]
    fn maintenance_git_command_with_credential_helpers_keeps_configured_helpers() {
        let command = maintenance_git_command(true);
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();

        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_COUNT")),
            Some(&Some(std::ffi::OsStr::new("4")))
        );
        assert!(
            !envs
                .values()
                .any(|value| *value == Some(std::ffi::OsStr::new("credential.helper"))),
            "credential.helper must not be reset when helpers are allowed"
        );
        for (index, key, value) in [
            (0, "core.hooksPath", "/dev/null"),
            (1, "core.fsmonitor", "false"),
            (2, "core.sshCommand", "ssh"),
            (3, "protocol.ext.allow", "never"),
        ] {
            assert_eq!(
                envs.get(std::ffi::OsStr::new(&format!("GIT_CONFIG_KEY_{index}"))),
                Some(&Some(std::ffi::OsStr::new(key)))
            );
            assert_eq!(
                envs.get(std::ffi::OsStr::new(&format!("GIT_CONFIG_VALUE_{index}"))),
                Some(&Some(std::ffi::OsStr::new(value)))
            );
        }
        assert!(!envs.contains_key(std::ffi::OsStr::new("GIT_CONFIG_KEY_4")));
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_TERMINAL_PROMPT")),
            Some(&Some(std::ffi::OsStr::new("0")))
        );
    }

    #[test]
    fn with_git_config_sets_count_and_every_pair() {
        let mut command = Command::new("git");
        with_git_config(&mut command, &[("a.b", "1"), ("c.d", "2")]);
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();

        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_COUNT")),
            Some(&Some(std::ffi::OsStr::new("2")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_0")),
            Some(&Some(std::ffi::OsStr::new("a.b")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_VALUE_0")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_KEY_1")),
            Some(&Some(std::ffi::OsStr::new("c.d")))
        );
        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_VALUE_1")),
            Some(&Some(std::ffi::OsStr::new("2")))
        );
    }

    #[test]
    fn with_git_config_empty_entries_sets_count_zero() {
        let mut command = Command::new("git");
        with_git_config(&mut command, &[]);
        let envs: std::collections::HashMap<_, _> = command.get_envs().collect();

        assert_eq!(
            envs.get(std::ffi::OsStr::new("GIT_CONFIG_COUNT")),
            Some(&Some(std::ffi::OsStr::new("0")))
        );
        assert!(!envs.contains_key(std::ffi::OsStr::new("GIT_CONFIG_KEY_0")));
    }

    // ── has_lfs ──────────────────────────────────────────────────────────────

    #[test]
    fn has_lfs_false_on_project_root() {
        assert!(!has_lfs(env!("CARGO_MANIFEST_DIR")));
    }

    #[test]
    fn has_lfs_true_when_filter_lfs_configured() {
        let tmp = make_temp_git_repo("has_lfs_true");
        Command::new("git")
            .args(["config", "filter.lfs.clean", "git-lfs clean -- %f"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        assert!(has_lfs(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    // ── phase functions ──────────────────────────────────────────────────────

    #[test]
    fn phase_fetch_on_repo_without_remotes_succeeds() {
        let tmp = make_temp_git_repo("phase_fetch");
        assert!(phase_fetch(tmp.to_str().unwrap(), false, false));
        assert!(phase_fetch(tmp.to_str().unwrap(), true, false));
        assert!(phase_fetch(tmp.to_str().unwrap(), false, true));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_refs_on_fresh_repo_succeeds() {
        let tmp = make_temp_git_repo("phase_refs");
        assert!(phase_refs(
            tmp.to_str().unwrap(),
            RepoKind::Normal,
            "30.days.ago"
        ));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_objects_normal_on_fresh_repo_succeeds() {
        let tmp = make_temp_git_repo("phase_objects_normal");
        assert!(phase_objects_normal(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_objects_normal_on_empty_repo_succeeds() {
        let tmp = unique_temp_dir("empty_normal");
        let _ = fs::remove_dir_all(&tmp);
        assert!(
            Command::new("git")
                .arg("init")
                .arg(&tmp)
                .status()
                .unwrap()
                .success()
        );
        assert!(phase_objects_normal(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_objects_aggressive_on_fresh_repo_succeeds() {
        let tmp = make_temp_git_repo("phase_objects_aggressive");
        assert!(phase_objects_aggressive(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_indices_on_fresh_repo_succeeds() {
        let tmp = make_temp_git_repo("phase_indices");
        assert!(phase_indices(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_submodules_on_repo_without_submodules_succeeds() {
        let tmp = make_temp_git_repo("phase_submodules");
        assert!(phase_submodules(tmp.to_str().unwrap()));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_lfs_on_repo_without_lfs_does_not_panic() {
        let tmp = make_temp_git_repo("phase_lfs");
        let _ = phase_lfs(tmp.to_str().unwrap(), false);
        let _ = fs::remove_dir_all(&tmp);
    }

    // ── clean_repo ───────────────────────────────────────────────────────────

    #[test]
    fn clean_repo_dry_run_normal_returns_true() {
        let repo = RepoInfo {
            path: env!("CARGO_MANIFEST_DIR").to_string(),
            kind: RepoKind::Normal,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[]));
        assert!(clean_repo(&repo, &opts, true, 1, 1));
    }

    #[test]
    fn clean_repo_dry_run_aggressive_returns_true() {
        let repo = RepoInfo {
            path: env!("CARGO_MANIFEST_DIR").to_string(),
            kind: RepoKind::Normal,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[("MAINTENANCE_AGGRESSIVE", "true")]));
        assert!(clean_repo(&repo, &opts, true, 1, 1));
    }

    #[test]
    fn clean_repo_dry_run_bare_returns_true() {
        // Pretend the project root is a bare repo to exercise the bare branch
        let repo = RepoInfo {
            path: env!("CARGO_MANIFEST_DIR").to_string(),
            kind: RepoKind::Bare,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[]));
        assert!(clean_repo(&repo, &opts, true, 1, 1));
    }

    #[test]
    fn clean_repo_live_on_temp_repo_succeeds() {
        let tmp = make_temp_git_repo("clean_repo_live");
        let repo = RepoInfo {
            path: tmp.to_str().unwrap().to_string(),
            kind: RepoKind::Normal,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[("MAINTENANCE_SKIP_LFS", "true")]));
        assert!(clean_repo(&repo, &opts, false, 1, 1));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clean_repo_live_on_empty_bare_repo_succeeds() {
        let tmp = unique_temp_dir("empty_bare");
        let _ = fs::remove_dir_all(&tmp);
        assert!(
            Command::new("git")
                .args(["init", "--bare"])
                .arg(&tmp)
                .status()
                .unwrap()
                .success()
        );
        let repo = RepoInfo {
            path: tmp.to_string_lossy().into_owned(),
            kind: RepoKind::Bare,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[("MAINTENANCE_SKIP_LFS", "true")]));
        assert!(clean_repo(&repo, &opts, false, 1, 1));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn clean_repo_live_with_prune_branches_succeeds() {
        let tmp = make_temp_git_repo("clean_repo_prune");
        let repo = RepoInfo {
            path: tmp.to_str().unwrap().to_string(),
            kind: RepoKind::Normal,
            common_dir: String::new(),
        };
        let opts = CleanOptions::from_config(&make_config(&[
            ("MAINTENANCE_PRUNE_BRANCHES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]));
        assert!(clean_repo(&repo, &opts, false, 1, 1));
        let _ = fs::remove_dir_all(&tmp);
    }

    // ── run_cycle ────────────────────────────────────────────────────────────

    #[test]
    fn run_cycle_no_repos_returns_zero_failures() {
        let stats = run_cycle(&make_config(&[]), false);
        assert_eq!(stats.failed, 0);
    }

    #[test]
    fn run_cycle_dry_run_returns_zero_failures() {
        let cfg = make_config(&[("MAINTENANCE_REPOS", env!("CARGO_MANIFEST_DIR"))]);
        let stats = run_cycle(&cfg, true);
        assert_eq!(stats.failed, 0);
    }

    #[test]
    fn indexed_workers_count_panics_as_failures() {
        let failed = run_indexed_workers(Arc::new(vec![1]), 8, |_, _| panic!("worker panic"));
        assert_eq!(failed, 1);
    }

    #[test]
    fn indexed_workers_continue_after_item_panics() {
        let processed = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&processed);
        let failed = run_indexed_workers(Arc::new((0..100).collect()), 4, move |_, index| {
            observed.fetch_add(1, Ordering::Relaxed);
            assert!(index % 2 != 0, "intentional item panic");
            true
        });

        assert_eq!(processed.load(Ordering::Relaxed), 100);
        assert_eq!(failed, 50);
    }

    #[test]
    fn run_cycle_live_on_temp_repo_succeeds() {
        let tmp = make_temp_git_repo("run_cycle_live");
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        assert_eq!(run_cycle(&cfg, false).failed, 0);
        let _ = fs::remove_dir_all(&tmp);
    }

    // ── is_valid_reflog_expire ───────────────────────────────────────────────

    #[test]
    fn reflog_expire_valid_values_accepted() {
        for v in [
            "never",
            "30.days.ago",
            "7.days.ago",
            "1.year.ago",
            "2024-01-01",
            "90 days ago",
        ] {
            assert!(is_valid_reflog_expire(v), "expected valid for {v:?}");
        }
    }

    #[test]
    fn reflog_expire_dangerous_values_rejected() {
        // git parses these case-insensitively, so the guard must too
        for v in ["now", "all", "NOW", "All", " now "] {
            assert!(!is_valid_reflog_expire(v), "expected invalid for {v:?}");
        }
    }

    #[test]
    fn reflog_expire_never_accepted_case_insensitively() {
        for v in ["never", "NEVER", "Never"] {
            assert!(is_valid_reflog_expire(v), "expected valid for {v:?}");
        }
    }

    #[test]
    fn reflog_expire_invalid_chars_rejected() {
        assert!(!is_valid_reflog_expire("; rm -rf /"));
        assert!(!is_valid_reflog_expire("$(whoami)"));
        assert!(!is_valid_reflog_expire("1970-01-01T00:00:00Z")); // colons not allowed
    }

    #[test]
    fn reflog_expire_empty_and_whitespace_rejected() {
        assert!(!is_valid_reflog_expire(""));
        assert!(!is_valid_reflog_expire("   \t\n"));
    }

    #[test]
    fn config_reflog_expire_bad_value_falls_back() {
        let cfg = make_config(&[("MAINTENANCE_REFLOG_EXPIRE", "now")]);
        assert_eq!(cfg.reflog_expire, DEFAULT_REFLOG_EXPIRE);
    }

    // ── sanitize_for_log ─────────────────────────────────────────────────────

    #[test]
    fn sanitize_log_str_passes_normal_paths() {
        assert_eq!(
            sanitize_for_log("/home/user/repos/project"),
            "/home/user/repos/project"
        );
    }

    #[test]
    fn sanitize_log_str_replaces_newline() {
        assert_eq!(
            sanitize_for_log("path\nfake-log-entry"),
            "path?fake-log-entry"
        );
    }

    #[test]
    fn sanitize_log_str_replaces_ansi_escape() {
        assert_eq!(sanitize_for_log("\x1b[31mred\x1b[0m"), "?[31mred?[0m");
    }

    #[test]
    fn sanitize_log_str_replaces_carriage_return() {
        assert_eq!(sanitize_for_log("path\r\nwindows"), "path??windows");
    }

    // ── MAX_WORKERS clamp ────────────────────────────────────────────────────

    #[test]
    fn config_workers_above_max_is_clamped() {
        let cfg = make_config(&[("MAINTENANCE_WORKERS", "10000")]);
        assert_eq!(cfg.num_workers, MAX_WORKERS);
    }

    #[test]
    fn config_workers_at_max_is_accepted() {
        let cfg = make_config(&[("MAINTENANCE_WORKERS", &MAX_WORKERS.to_string())]);
        assert_eq!(cfg.num_workers, MAX_WORKERS);
    }

    // ── MAINTENANCE_PRUNE_BRANCHES / MAINTENANCE_PROTECTED_BRANCHES ──────────

    #[test]
    fn config_prune_branches_defaults_false() {
        let cfg = make_config(&[]);
        assert!(!cfg.prune_branches);
        assert!(cfg.protected_branches.is_empty());
    }

    #[test]
    fn config_prune_branches_enabled() {
        let cfg = make_config(&[("MAINTENANCE_PRUNE_BRANCHES", "true")]);
        assert!(cfg.prune_branches);
    }

    #[test]
    fn config_protected_branches_parsed() {
        let cfg = make_config(&[("MAINTENANCE_PROTECTED_BRANCHES", "main, develop , release")]);
        assert_eq!(cfg.protected_branches, ["main", "develop", "release"]);
    }

    #[test]
    fn config_protected_branches_filters_blank() {
        let cfg = make_config(&[("MAINTENANCE_PROTECTED_BRANCHES", "main,,develop")]);
        assert_eq!(cfg.protected_branches, ["main", "develop"]);
    }

    #[test]
    fn clean_options_mirrors_prune_branches_fields() {
        let cfg = make_config(&[
            ("MAINTENANCE_PRUNE_BRANCHES", "true"),
            ("MAINTENANCE_PROTECTED_BRANCHES", "main,develop"),
        ]);
        let opts = CleanOptions::from_config(&cfg);
        assert!(opts.prune_branches);
        assert_eq!(opts.protected_branches, ["main", "develop"]);
    }

    // ── MAINTENANCE_PRUNE_WORKTREES ───────────────────────────────────────────

    #[test]
    fn config_prune_worktrees_defaults_false() {
        let cfg = make_config(&[]);
        assert!(!cfg.prune_worktrees);
    }

    #[test]
    fn config_prune_worktrees_enabled() {
        let cfg = make_config(&[("MAINTENANCE_PRUNE_WORKTREES", "true")]);
        assert!(cfg.prune_worktrees);
    }

    #[test]
    fn clean_options_mirrors_prune_worktrees_field() {
        let cfg = make_config(&[("MAINTENANCE_PRUNE_WORKTREES", "true")]);
        let opts = CleanOptions::from_config(&cfg);
        assert!(opts.prune_worktrees);
    }

    #[test]
    fn config_credential_helpers_defaults_false() {
        let cfg = make_config(&[]);
        assert!(!cfg.credential_helpers);
    }

    #[test]
    fn config_credential_helpers_enabled() {
        let cfg = make_config(&[("MAINTENANCE_CREDENTIAL_HELPERS", "true")]);
        assert!(cfg.credential_helpers);
    }

    #[test]
    fn clean_options_mirrors_credential_helpers_field() {
        let cfg = make_config(&[("MAINTENANCE_CREDENTIAL_HELPERS", "true")]);
        let opts = CleanOptions::from_config(&cfg);
        assert!(opts.credential_helpers);
    }

    // ── detect_mainline ──────────────────────────────────────────────────────

    #[test]
    fn detect_mainline_falls_back_to_master_when_no_main() {
        let tmp = unique_temp_dir("mainline_master");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Force "master" so this test is unconditional regardless of init.defaultBranch
        Command::new("git")
            .args(["init", "-b", "master"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        fs::write(tmp.join("f"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "init"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        assert_eq!(
            detect_mainline(tmp.to_str().unwrap()),
            Some("master".to_string())
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detect_mainline_none_when_no_main_or_master() {
        let tmp = unique_temp_dir("mainline_none");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        Command::new("git")
            .args(["init", "-b", "trunk"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        assert_eq!(detect_mainline(tmp.to_str().unwrap()), None);
        // With no mainline, branch pruning must be skipped, not failed
        assert!(phase_branches(tmp.to_str().unwrap(), &[]));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn detect_mainline_falls_back_to_main_when_main_exists() {
        let tmp = unique_temp_dir("mainline_main");
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        // Force "main" so there is no origin/HEAD but "main" exists locally
        Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "t@t.com"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "T"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        fs::write(tmp.join("f"), "x").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&tmp)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "init"])
            .current_dir(&tmp)
            .output()
            .unwrap();
        assert_eq!(
            detect_mainline(tmp.to_str().unwrap()),
            Some("main".to_string())
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    // ── phase_branches ───────────────────────────────────────────────────────

    #[test]
    fn phase_branches_no_merged_branches_succeeds() {
        // A fresh repo with only one commit on master has no other merged branches
        let tmp = make_temp_git_repo("phase_branches_none");
        assert!(phase_branches(tmp.to_str().unwrap(), &[]));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_branches_deletes_merged_branch() {
        let tmp = make_temp_git_repo("phase_branches_delete");
        let dir = tmp.to_str().unwrap();
        // Detect the default branch name
        let mainline = detect_mainline(dir).unwrap();
        // Create a feature branch, commit, merge back, then run phase_branches
        Command::new("git")
            .args(["checkout", "-b", "feature/x"])
            .current_dir(dir)
            .output()
            .unwrap();
        fs::write(tmp.join("feature.txt"), "feature").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "feature"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["checkout", &mainline])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["merge", "feature/x", "--no-ff", "-m", "merge"])
            .current_dir(dir)
            .output()
            .unwrap();
        // feature/x is now merged into mainline
        let result = phase_branches(dir, &[]);
        assert!(result);
        // Verify feature/x is gone
        let branches = Command::new("git")
            .args(["branch"])
            .current_dir(dir)
            .output()
            .unwrap();
        let branch_list = String::from_utf8_lossy(&branches.stdout);
        assert!(
            !branch_list.contains("feature/x"),
            "merged branch should have been deleted"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_branches_skips_protected_branch() {
        let tmp = make_temp_git_repo("phase_branches_protected");
        let dir = tmp.to_str().unwrap();
        let mainline = detect_mainline(dir).unwrap();
        // Create a feature branch and merge it
        Command::new("git")
            .args(["checkout", "-b", "protected-branch"])
            .current_dir(dir)
            .output()
            .unwrap();
        fs::write(tmp.join("p.txt"), "p").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "p"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["checkout", &mainline])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["merge", "protected-branch", "--no-ff", "-m", "merge"])
            .current_dir(dir)
            .output()
            .unwrap();
        // Run with protected-branch in the protected list
        let protected = vec!["protected-branch".to_string()];
        assert!(phase_branches(dir, &protected));
        // Verify protected-branch still exists
        let branches = Command::new("git")
            .args(["branch"])
            .current_dir(dir)
            .output()
            .unwrap();
        let branch_list = String::from_utf8_lossy(&branches.stdout);
        assert!(
            branch_list.contains("protected-branch"),
            "protected branch should not have been deleted"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_branches_never_passes_flag_like_names() {
        // A ref literally named "-D" can be created via update-ref (bypassing
        // git branch's name validation). It must never reach `git branch -d`
        // as an argument, where it would be parsed as the force-delete flag.
        let tmp = make_temp_git_repo("phase_branches_flag_name");
        let dir = tmp.to_str().unwrap();
        Command::new("git")
            .args(["update-ref", "refs/heads/-D", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(phase_branches(dir, &[]));
        let branches = Command::new("git")
            .args(["for-each-ref", "--format=%(refname)", "refs/heads/"])
            .current_dir(dir)
            .output()
            .unwrap();
        let refs = String::from_utf8_lossy(&branches.stdout);
        assert!(
            refs.contains("refs/heads/-D"),
            "flag-like branch must be skipped, not deleted or misparsed"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn phase_branches_skips_currently_checked_out_branch() {
        // HEAD on a merged feature branch: git cannot delete it, so it must
        // be filtered out and the phase must still succeed.
        let tmp = make_temp_git_repo("phase_branches_checked_out");
        let dir = tmp.to_str().unwrap();
        let mainline = detect_mainline(dir).unwrap();
        Command::new("git")
            .args(["checkout", "-b", "feature/current"])
            .current_dir(dir)
            .output()
            .unwrap();
        fs::write(tmp.join("c.txt"), "c").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["commit", "-m", "c"])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(["checkout", &mainline])
            .current_dir(dir)
            .output()
            .unwrap();
        Command::new("git")
            .args(NO_HOOKS_NO_SIGN)
            .args(["merge", "feature/current", "--no-ff", "-m", "merge"])
            .current_dir(dir)
            .output()
            .unwrap();
        // Go back to the (now merged) feature branch before pruning
        Command::new("git")
            .args(["checkout", "feature/current"])
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(phase_branches(dir, &[]));
        let branches = Command::new("git")
            .args(["branch"])
            .current_dir(dir)
            .output()
            .unwrap();
        let branch_list = String::from_utf8_lossy(&branches.stdout);
        assert!(
            branch_list.contains("feature/current"),
            "checked-out branch must survive pruning"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn help_text_contains_new_env_vars() {
        let text = help_text("git-bulk-clean");
        assert!(
            text.contains("MAINTENANCE_PRUNE_BRANCHES"),
            "help text missing MAINTENANCE_PRUNE_BRANCHES"
        );
        assert!(
            text.contains("MAINTENANCE_PROTECTED_BRANCHES"),
            "help text missing MAINTENANCE_PROTECTED_BRANCHES"
        );
    }

    #[test]
    fn help_text_contains_prune_worktrees_env_var() {
        let text = help_text("git-bulk-clean");
        assert!(
            text.contains("MAINTENANCE_PRUNE_WORKTREES"),
            "help text missing MAINTENANCE_PRUNE_WORKTREES"
        );
    }

    #[test]
    fn help_text_contains_credential_helpers_env_var() {
        let text = help_text("git-bulk-clean");
        assert!(
            text.contains("MAINTENANCE_CREDENTIAL_HELPERS"),
            "help text missing MAINTENANCE_CREDENTIAL_HELPERS"
        );
    }

    // ── worktrees ────────────────────────────────────────────────────────────

    fn git_ok(dir: &Path, args: &[&str]) {
        assert!(
            Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap()
                .success(),
            "git {args:?} failed"
        );
    }

    fn add_local_remote(repo: &Path) {
        let remote = repo.join("fixture-remote.git");
        git_ok(repo, &["clone", "--bare", ".", remote.to_str().unwrap()]);
        git_ok(repo, &["remote", "add", "origin", remote.to_str().unwrap()]);
        git_ok(repo, &["fetch", "origin"]);
    }

    fn backdate_path(path: &Path, past: SystemTime) {
        let metadata = fs::symlink_metadata(path).unwrap();
        if metadata.file_type().is_symlink() {
            return;
        }
        if metadata.file_type().is_dir() {
            let mut children: Vec<PathBuf> = fs::read_dir(path)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .collect();
            children.sort();
            for child in children {
                backdate_path(&child, past);
            }
        }
        if metadata.file_type().is_file() || metadata.file_type().is_dir() {
            fs::File::open(path).unwrap().set_modified(past).unwrap();
        }
    }

    fn backdate_worktree(linked: &Path) {
        let output = Command::new("git")
            .args(["rev-parse", "--absolute-git-dir"])
            .current_dir(linked)
            .output()
            .unwrap();
        assert!(output.status.success());
        let admin_dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        let past = SystemTime::now() - Duration::from_secs(WORKTREE_IDLE_THRESHOLD_SECS + 86400);
        for name in ["gitdir", "HEAD", "index"] {
            fs::File::open(admin_dir.join(name))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
        backdate_path(linked, past);
    }

    fn worktree_report_for_test(cfg: &Config, dry_run: bool, fetched: bool) -> WorktreeReport {
        let repos = collect_repos(cfg).unwrap();
        let mut fetch_results = HashMap::new();
        if fetched {
            for repo in &repos {
                let key = std::fs::canonicalize(&repo.common_dir)
                    .unwrap_or_else(|_| PathBuf::from(&repo.common_dir));
                fetch_results.insert(key, true);
            }
        }
        run_worktree_phase(cfg, &repos, &fetch_results, &[], dry_run)
    }

    fn add_detached_worktree(tmp: &Path, label: &str) -> PathBuf {
        let linked = tmp.with_extension(format!("linked_{label}"));
        let _ = fs::remove_dir_all(&linked);
        assert!(
            Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(&linked)
                .current_dir(tmp)
                .status()
                .unwrap()
                .success()
        );
        linked
    }

    #[test]
    fn worktree_publication_requires_configured_remote_tracking_ref() {
        let tmp = make_temp_git_repo("publication_refs");
        assert!(!git_head_published(&tmp).unwrap(), "local branch alone");
        git_ok(&tmp, &["update-ref", "refs/tags/local-tag", "HEAD"]);
        assert!(!git_head_published(&tmp).unwrap(), "local tag");
        git_ok(
            &tmp,
            &["update-ref", "refs/remotes/unconfigured/main", "HEAD"],
        );
        assert!(!git_head_published(&tmp).unwrap(), "unconfigured remote");
        git_ok(&tmp, &["remote", "add", "origin", tmp.to_str().unwrap()]);
        git_ok(&tmp, &["update-ref", "refs/remotes/origin/main", "HEAD"]);
        assert!(git_head_published(&tmp).unwrap(), "configured remote");
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn git_index_flags_clear_holds_assume_unchanged_and_skip_worktree() {
        let tmp = make_temp_git_repo("index_flags");
        git_index_flags_clear(&tmp).unwrap();
        git_ok(&tmp, &["update-index", "--assume-unchanged", "f"]);
        let error = git_index_flags_clear(&tmp).unwrap_err();
        assert!(error.contains("assume-unchanged"), "{error}");
        assert!(error.contains("f"), "{error}");
        git_ok(&tmp, &["update-index", "--no-assume-unchanged", "f"]);
        git_ok(&tmp, &["update-index", "--skip-worktree", "f"]);
        let error = git_index_flags_clear(&tmp).unwrap_err();
        assert!(error.contains("skip-worktree"), "{error}");
        git_ok(&tmp, &["update-index", "--no-skip-worktree", "f"]);
        git_index_flags_clear(&tmp).unwrap();
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn worktree_prunes_published_merged_worktree_in_isolation() {
        let tmp = make_temp_git_repo("worktree_prune_merged");
        add_local_remote(&tmp);
        let linked = add_detached_worktree(&tmp, "prune_merged");
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let report = worktree_report_for_test(&cfg, false, true);
        assert_eq!(report.summary.removed, 1, "report has one removal");
        assert!(!linked.exists(), "published merged worktree is removed");
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn worktree_dry_run_does_not_change_state() {
        let tmp = make_temp_git_repo("worktree_dry_run");
        add_local_remote(&tmp);
        let linked = add_detached_worktree(&tmp, "dry_run");
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let before = fs::read(linked.join("f")).unwrap();
        let report = worktree_report_for_test(&cfg, true, false);
        assert_eq!(report.summary.planned, 1);
        assert_eq!(report.summary.planned_git, 1);
        assert_eq!(report.summary.planned_jj, 0);
        assert_eq!(report.summary.planned_overlap, 0);
        assert_eq!(
            report.summary.planned,
            report.summary.planned_git + report.summary.planned_jj
        );
        assert!(linked.exists(), "dry-run keeps the directory");
        assert_eq!(fs::read(linked.join("f")).unwrap(), before);
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn worktree_summary_planned_totals_are_consistent() {
        let mut summary = WorktreeSummary::default();
        summary.record_planned(Management::Git);
        summary.record_planned(Management::Jj);
        summary.record_planned(Management::Both);
        assert_eq!(summary.planned, 3);
        assert_eq!(summary.planned_git, 1);
        assert_eq!(summary.planned_jj, 2);
        assert_eq!(summary.planned_overlap, 1);
        assert_eq!(summary.planned, summary.planned_git + summary.planned_jj);
        assert!(summary.planned_overlap <= summary.planned_jj);
    }

    #[test]
    fn worktree_keeps_unpublished_worktree() {
        let tmp = make_temp_git_repo("worktree_unpublished");
        let linked = add_detached_worktree(&tmp, "unpublished");
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let report = worktree_report_for_test(&cfg, true, false);
        assert_eq!(report.summary.planned, 0);
        assert_eq!(
            report
                .summary
                .kept_reasons
                .get(&KeepReason::Unpublished)
                .copied(),
            Some(1)
        );
        assert!(linked.exists());
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn worktree_keeps_locked_worktree() {
        let tmp = make_temp_git_repo("worktree_locked");
        add_local_remote(&tmp);
        let linked = add_detached_worktree(&tmp, "locked");
        git_ok(
            &tmp,
            &[
                "worktree",
                "lock",
                "--reason",
                "fixture",
                linked.to_str().unwrap(),
            ],
        );
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let report = worktree_report_for_test(&cfg, true, false);
        assert_eq!(report.summary.planned, 0);
        assert_eq!(
            report
                .summary
                .kept_reasons
                .get(&KeepReason::Locked)
                .copied(),
            Some(1)
        );
        assert!(linked.exists());
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn worktree_keeps_modified_worktree() {
        let tmp = make_temp_git_repo("worktree_dirty");
        add_local_remote(&tmp);
        let linked = add_detached_worktree(&tmp, "dirty");
        fs::write(linked.join("extra.txt"), "changed").unwrap();
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let report = worktree_report_for_test(&cfg, true, false);
        assert_eq!(report.summary.planned, 0);
        assert_eq!(
            report
                .summary
                .kept_reasons
                .get(&KeepReason::DirtyFiles)
                .copied(),
            Some(1)
        );
        assert!(linked.exists());
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn worktree_fetch_failure_keeps_worktree() {
        let tmp = make_temp_git_repo("worktree_fetch_failure");
        add_local_remote(&tmp);
        let linked = add_detached_worktree(&tmp, "fetch_failure");
        backdate_worktree(&linked);
        let cfg = make_config(&[
            ("MAINTENANCE_REPOS", tmp.to_str().unwrap()),
            ("MAINTENANCE_PRUNE_WORKTREES", "true"),
            ("MAINTENANCE_SKIP_LFS", "true"),
        ]);
        let repos = collect_repos(&cfg).unwrap();
        let mut fetch_results = HashMap::new();
        for repo in &repos {
            let key = std::fs::canonicalize(&repo.common_dir)
                .unwrap_or_else(|_| PathBuf::from(&repo.common_dir));
            fetch_results.insert(key, false);
        }
        let report = run_worktree_phase(&cfg, &repos, &fetch_results, &[], false);
        assert_eq!(report.summary.removed, 0);
        assert_eq!(report.summary.kept, 1);
        assert!(linked.exists());
        let _ = fs::remove_dir_all(&linked);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn parse_git_worktree_records_rejects_truncated_output() {
        assert!(parse_jj_workspaces(b"\"default\"\0/tmp\0true\0not-a-commit\0").is_err());
    }

    // ── Shell ────────────────────────────────────────────────────────────────

    #[test]
    fn shell_parse_accepts_supported_shells() {
        assert_eq!(Shell::parse("bash"), Ok(Shell::Bash));
        assert_eq!(Shell::parse("zsh"), Ok(Shell::Zsh));
        assert_eq!(Shell::parse("fish"), Ok(Shell::Fish));
    }

    #[test]
    fn shell_parse_rejects_unknown_shell() {
        let err = Shell::parse("powershell").unwrap_err();
        assert!(err.contains("powershell"), "error should name the shell");
        assert!(err.contains("bash, zsh, fish"), "error should list choices");
    }

    #[test]
    fn shell_as_str_roundtrips_through_parse() {
        for shell in Shell::ALL {
            assert_eq!(Shell::parse(shell.as_str()), Ok(shell));
        }
    }

    #[test]
    fn shell_completion_script_is_shell_specific() {
        assert!(Shell::Bash.completion_script().contains("complete -F"));
        assert!(Shell::Zsh.completion_script().contains("#compdef"));
        assert!(Shell::Fish.completion_script().contains("complete -c"));
    }

    // ── RepoKind ─────────────────────────────────────────────────────────────

    #[test]
    fn repo_kind_from_is_bare_maps_both_variants() {
        assert_eq!(RepoKind::from_is_bare(true), RepoKind::Bare);
        assert_eq!(RepoKind::from_is_bare(false), RepoKind::Normal);
    }

    #[test]
    fn repo_kind_is_bare_and_label() {
        assert!(RepoKind::Bare.is_bare());
        assert!(!RepoKind::Normal.is_bare());
        assert_eq!(RepoKind::Bare.label(), "bare");
        assert_eq!(RepoKind::Normal.label(), "norm");
    }

    // ── NonZeroUsize workers ─────────────────────────────────────────────────

    #[test]
    fn config_workers_non_numeric_falls_back() {
        let cfg = make_config(&[("MAINTENANCE_WORKERS", "not-a-number")]);
        assert_eq!(cfg.num_workers, DEFAULT_WORKERS);
    }

    #[test]
    fn config_workers_valid_value_is_parsed() {
        let cfg = make_config(&[("MAINTENANCE_WORKERS", "3")]);
        assert_eq!(cfg.num_workers.get(), 3);
    }
}
