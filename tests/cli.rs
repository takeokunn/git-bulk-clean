use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn binary() -> Command {
    Command::new(env!("CARGO_BIN_EXE_git-bulk-clean"))
}

fn create_temp_dir(name: &str) -> PathBuf {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    for _ in 0..100 {
        let path = std::env::temp_dir().join(format!(
            "git_bulk_clean_cli_{name}_{}_{}_{}",
            std::process::id(),
            timestamp,
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&path) {
            Ok(()) => return path,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => panic!("failed to create temporary directory: {error}"),
        }
    }
    panic!("failed to allocate a unique temporary directory")
}

fn temp_repo() -> PathBuf {
    let path = create_temp_dir("repo");
    assert!(
        Command::new("git")
            // Overrides the developer's global hooksPath/signing config so
            // setup does not depend on what is installed on this machine.
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
            ])
            .arg("init")
            .current_dir(&path)
            .status()
            .unwrap()
            .success()
    );
    path
}

fn temp_dir(name: &str) -> PathBuf {
    create_temp_dir(name)
}

fn ghq_stub(dir: &Path, body: &str) {
    let path = dir.join("ghq");
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn path_with(dir: &Path) -> String {
    format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn resolve_real_git() -> PathBuf {
    let path = std::env::var("PATH").unwrap_or_default();
    std::env::split_paths(&path)
        .map(|dir| dir.join("git"))
        .find(|candidate| candidate.is_file())
        .expect("git not found on PATH")
}

// Intercepts every git invocation, appends its argv and GIT_CONFIG_* env to
// `log` as one record delimited by a "---" line, then execs the real git so
// the maintenance run still completes normally.
fn git_stub(dir: &Path, real_git: &Path, log: &Path) {
    let path = dir.join("git");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\n{{\n  printf '%s\\n' \"$*\"\n  env | grep '^GIT_CONFIG_'\n  printf -- '---\\n'\n}} >> \"{log}\"\nexec \"{real_git}\" \"$@\"\n",
            log = log.display(),
            real_git = real_git.display(),
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

// A git stub that never execs the real binary: it records its own pid to
// `marker` (so the test can tell it has actually started, and later confirm
// the pid is gone rather than merely that a file was created) and then
// sleeps, standing in for a long-running `git fetch` the daemon must be able
// to kill on SIGTERM/SIGINT.
fn sleeping_git_stub(dir: &Path, marker: &Path) {
    let path = dir.join("git");
    fs::write(
        &path,
        format!(
            "#!/bin/sh\necho $$ > \"{marker}\"\nexec sleep 30\n",
            marker = marker.display(),
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(path, permissions).unwrap();
}

fn git_stub_records(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .split("---\n")
        .map(str::to_string)
        .filter(|record| !record.trim().is_empty())
        .collect()
}

fn find_git_stub_record<'a>(records: &'a [String], argv: &str) -> &'a str {
    records
        .iter()
        .find(|record| record.lines().next() == Some(argv))
        .unwrap_or_else(|| panic!("no recorded git invocation {argv:?} among {records:?}"))
}

#[test]
fn help_exits_zero() {
    assert_eq!(binary().arg("--help").status().unwrap().code(), Some(0));
}

#[test]
fn invalid_argument_exits_two() {
    assert_eq!(
        binary().arg("--not-a-real-option").status().unwrap().code(),
        Some(2)
    );
}

#[test]
fn failed_maintenance_exits_one() {
    let repo = temp_repo();
    assert!(
        Command::new("git")
            .args([
                "remote",
                "add",
                "origin",
                "/definitely/missing/git/repository"
            ])
            .current_dir(&repo)
            .status()
            .unwrap()
            .success()
    );
    let status = binary()
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(1));
    let _ = fs::remove_dir_all(repo);
}

#[test]
fn failed_ghq_discovery_exits_one() {
    let stubs = temp_dir("failed_ghq");
    ghq_stub(&stubs, "exit 23");

    let output = binary()
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_GHQ_ENABLE", "true")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("repository discovery failed"));
    let _ = fs::remove_dir_all(stubs);
}

#[test]
fn list_with_successful_ghq_exits_zero() {
    let repo = temp_repo();
    let stubs = temp_dir("successful_ghq");
    ghq_stub(&stubs, &format!("printf '%s\\n' '{}'", repo.display()));

    let output = binary()
        .arg("--list")
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_GHQ_ENABLE", "true")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("norm  {}\n", repo.canonicalize().unwrap().display())
    );
    let _ = fs::remove_dir_all(repo);
    let _ = fs::remove_dir_all(stubs);
}

#[test]
fn parent_git_config_injection_does_not_break_repository_detection() {
    let repo = temp_repo();
    let output = binary()
        .arg("--list")
        .env("MAINTENANCE_REPOS", &repo)
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "core.bare")
        .env("GIT_CONFIG_VALUE_0", "true")
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        format!("norm  {}\n", repo.canonicalize().unwrap().display())
    );
    let _ = fs::remove_dir_all(repo);
}

#[test]
fn one_repo_dry_run_output_contract() {
    let repo = temp_repo();
    let output = binary()
        .arg("--dry-run")
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("starting cycle: 1 repositories (0 bare), 1 worker"));
    assert!(stderr.contains("[1/1] cleaning:"));
    assert!(stderr.contains("git worktree prune"));
    assert!(stderr.contains("incremental-repack (if a pack is available)"));
    assert!(stderr.contains("cycle complete"));
    assert!(stderr.contains("1/1 ok, 0 failed"));
    let _ = fs::remove_dir_all(repo);
}

fn git_in(dir: &Path, args: &[&str]) {
    assert!(
        Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "commit.gpgsign=false",
                "-c",
                "user.name=T",
                "-c",
                "user.email=t@t.com",
            ])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap()
            .success(),
        "git {args:?} failed"
    );
}

// A repository with one commit on `main` and a detached linked worktree at
// its tip whose admin and real files are four days old: merged and stale.
fn repo_with_stale_worktree() -> (PathBuf, PathBuf) {
    let repo = temp_repo();
    let linked = repo.with_extension("linked");
    stale_worktree_at(repo, linked)
}

fn stale_worktree_at(repo: PathBuf, linked: PathBuf) -> (PathBuf, PathBuf) {
    git_in(&repo, &["checkout", "-q", "-b", "main"]);
    fs::write(repo.join("f"), "x").unwrap();
    git_in(&repo, &["add", "."]);
    git_in(&repo, &["commit", "-q", "-m", "init"]);
    let remote = repo.join("fixture-remote.git");
    git_in(&repo, &["clone", "--bare", ".", remote.to_str().unwrap()]);
    git_in(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git_in(&repo, &["fetch", "origin"]);
    git_in(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            linked.to_str().unwrap(),
        ],
    );
    let output = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(&linked)
        .output()
        .unwrap();
    let admin_dir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    let past = SystemTime::now() - Duration::from_secs(4 * 24 * 60 * 60);
    for name in ["gitdir", "HEAD", "index"] {
        fs::File::options()
            .write(true)
            .open(admin_dir.join(name))
            .unwrap()
            .set_modified(past)
            .unwrap();
    }
    fn backdate_tree(path: &Path, past: SystemTime) {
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
                backdate_tree(&child, past);
            }
        }
        if metadata.file_type().is_dir() || metadata.file_type().is_file() {
            fs::File::open(path).unwrap().set_modified(past).unwrap();
        }
    }
    backdate_tree(&linked, past);
    let linked = fs::canonicalize(linked).unwrap();
    (repo, linked)
}

struct WorktreeFixture {
    repo: PathBuf,
    linked: PathBuf,
}

impl Drop for WorktreeFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.linked);
        let _ = fs::remove_dir_all(&self.repo);
    }
}

#[test]
fn prune_worktrees_keeps_when_fetch_fails() {
    let (repo, linked) = repo_with_stale_worktree();
    let fixture = WorktreeFixture { repo, linked };
    let home = fixture.repo.join("test-home");
    fs::create_dir(&home).unwrap();
    git_in(
        &fixture.repo,
        &["remote", "set-url", "origin", "/nonexistent-fixture-remote"],
    );
    let output = binary()
        .env("HOME", &home)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(fixture.linked.exists());
}

#[test]
fn prune_worktrees_keeps_when_admin_time_is_missing() {
    let (repo, linked) = repo_with_stale_worktree();
    let fixture = WorktreeFixture { repo, linked };
    let home = fixture.repo.join("test-home");
    fs::create_dir(&home).unwrap();
    let output = Command::new("git")
        .args(["rev-parse", "--absolute-git-dir"])
        .current_dir(&fixture.linked)
        .output()
        .unwrap();
    assert!(output.status.success());
    let admin = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
    fs::remove_file(admin.join("index")).unwrap();
    let output = binary()
        .arg("--dry-run")
        .env("HOME", &home)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("(dry-run) git worktree remove"));
    assert!(fixture.linked.exists());
}

#[test]
fn prune_worktrees_dry_run_output_contract() {
    let (repo, linked) = repo_with_stale_worktree();
    let output = binary()
        .arg("--dry-run")
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "(dry-run) git worktree remove -- {} (merged into mainline)",
            linked.display()
        )),
        "{stderr}"
    );
    assert!(stderr.contains("1/1 ok, 0 failed"));
    assert!(
        stderr.contains("planned=1 planned_git=1 planned_jj=0 planned_overlap=0"),
        "{stderr}"
    );
    assert!(linked.exists());
    let _ = fs::remove_dir_all(linked);
    let _ = fs::remove_dir_all(repo);
}

#[test]
fn prune_worktrees_keeps_flagged_modified_files_and_clean_removes() {
    for (flag, update_arg) in [
        ("assume-unchanged", "--assume-unchanged"),
        ("skip-worktree", "--skip-worktree"),
    ] {
        let (repo, linked) = repo_with_stale_worktree();
        fs::write(linked.join("f"), "changed").unwrap();
        let flags = Command::new("git")
            .args(["update-index", update_arg, "f"])
            .current_dir(&linked)
            .output()
            .unwrap();
        assert!(
            flags.status.success(),
            "git update-index {update_arg} failed: {}",
            String::from_utf8_lossy(&flags.stderr)
        );
        let head = Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(&linked)
            .output()
            .unwrap();
        let published = Command::new("git")
            .args(["rev-parse", "origin/main"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(head.status.success());
        assert!(published.status.success());
        assert_eq!(
            String::from_utf8_lossy(&head.stdout).trim(),
            String::from_utf8_lossy(&published.stdout).trim(),
            "fixture HEAD must be published"
        );
        let status = Command::new("git")
            .args(["status", "--porcelain=v1"])
            .current_dir(&linked)
            .output()
            .unwrap();
        assert!(status.status.success());
        assert!(
            status.stdout.is_empty(),
            "{flag} must hide the modified tracked file: {}",
            String::from_utf8_lossy(&status.stdout)
        );
        let tags = Command::new("git")
            .args(["ls-files", "-v", "-z"])
            .current_dir(&linked)
            .output()
            .unwrap();
        assert!(tags.status.success());
        let expected_tag = if flag == "assume-unchanged" {
            b'h'
        } else {
            b'S'
        };
        assert!(
            tags.stdout.split(|byte| *byte == 0).any(|token| {
                token.len() >= 3 && token[0] == expected_tag && &token[2..] == b"f"
            }),
            "fixture did not set {flag}: {:?}",
            tags.stdout
        );
        backdate_jj_workspace(&linked, true);
        let run = |extra: &[&str]| {
            let mut command = binary();
            command
                .env("MAINTENANCE_REPOS", &repo)
                .env("MAINTENANCE_SKIP_LFS", "true")
                .env("MAINTENANCE_PRUNE_WORKTREES", "true");
            for arg in extra {
                command.arg(arg);
            }
            command.output().unwrap()
        };
        let dry = run(&["--dry-run"]);
        let stderr = String::from_utf8_lossy(&dry.stderr);
        assert!(dry.status.success(), "{stderr}");
        assert!(linked.exists(), "{stderr}");
        assert_eq!(fs::read_to_string(linked.join("f")).unwrap(), "changed");
        assert!(git_worktree_registered(&repo, &linked), "{stderr}");
        assert!(stderr.contains("reason=inspection_failed"), "{stderr}");
        assert!(stderr.contains(flag), "{stderr}");
        let live = run(&[]);
        let stderr = String::from_utf8_lossy(&live.stderr);
        assert!(live.status.success(), "{stderr}");
        assert!(linked.exists(), "{stderr}");
        assert_eq!(fs::read_to_string(linked.join("f")).unwrap(), "changed");
        assert!(git_worktree_registered(&repo, &linked), "{stderr}");
        assert!(stderr.contains("reason=inspection_failed"), "{stderr}");
        assert!(stderr.contains(flag), "{stderr}");
        let clear = Command::new("git")
            .args(["update-index", &format!("--no-{flag}"), "f"])
            .current_dir(&linked)
            .output()
            .unwrap();
        assert!(
            clear.status.success(),
            "{}",
            String::from_utf8_lossy(&clear.stderr)
        );
        fs::write(linked.join("f"), "x").unwrap();
        backdate_jj_workspace(&linked, true);
        let clean = run(&[]);
        let stderr = String::from_utf8_lossy(&clean.stderr);
        assert!(clean.status.success(), "{stderr}");
        assert!(!linked.exists(), "{stderr}");
        assert!(!git_worktree_registered(&repo, &linked), "{stderr}");
        let _ = fs::remove_dir_all(&repo);
        let _ = fs::remove_dir_all(&linked);
    }
}

#[test]
fn prune_worktrees_keeps_when_git_index_cannot_be_read() {
    let (repo, linked) = repo_with_stale_worktree();
    let stubs = temp_dir("git_stub_ls_files_failure");
    let real_git = resolve_real_git();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n  *\" ls-files -v -z \"*)\n    echo 'injected ls-files failure' >&2\n    exit 1\n    ;;\nesac\nexec \"{}\" \"$@\"\n",
        real_git.display()
    );
    fs::write(stubs.join("git"), script).unwrap();
    let mut permissions = fs::metadata(stubs.join("git")).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(stubs.join("git"), permissions).unwrap();
    let run = |extra: &[&str]| {
        let mut command = binary();
        command
            .env("PATH", path_with(&stubs))
            .env("MAINTENANCE_REPOS", &repo)
            .env("MAINTENANCE_SKIP_LFS", "true")
            .env("MAINTENANCE_PRUNE_WORKTREES", "true");
        for arg in extra {
            command.arg(arg);
        }
        command.output().unwrap()
    };
    for extra in [&["--dry-run"][..], &[][..]] {
        let output = run(extra);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{stderr}");
        assert!(linked.exists(), "{stderr}");
        assert!(git_worktree_registered(&repo, &linked), "{stderr}");
        assert!(stderr.contains("reason=inspection_failed"), "{stderr}");
        assert!(stderr.contains("injected ls-files failure"), "{stderr}");
    }
    let _ = fs::remove_dir_all(linked);
    let _ = fs::remove_dir_all(repo);
    let _ = fs::remove_dir_all(stubs);
}

fn git_worktree_registered(repo: &Path, linked: &Path) -> bool {
    let output = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    String::from_utf8_lossy(&output.stdout).contains(&format!("worktree {}", linked.display()))
}

#[test]
fn prune_worktrees_logs_each_removed_worktree() {
    let (repo, linked) = repo_with_stale_worktree();
    let output = binary()
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains(&format!(
            "removed worktree {} (merged into mainline)",
            linked.display()
        )),
        "{stderr}"
    );
    assert!(!linked.exists());
    let _ = fs::remove_dir_all(repo);
}

#[test]
fn prune_worktrees_uninspectable_directory_after_remove_is_unknown() {
    let root = temp_dir("git_directory_unknown");
    let parent = root.join("worktrees");
    fs::create_dir(&parent).unwrap();
    let repo = temp_repo();
    let (repo, linked) = stale_worktree_at(repo, parent.join("linked"));
    let parent = linked.parent().unwrap().to_path_buf();
    let stubs = temp_dir("git_stub_directory_unknown");
    let real_git = resolve_real_git();
    let script = format!(
        "#!/bin/sh\ncase \" $* \" in\n  *\" worktree remove \"*)\n    \"{}\" \"$@\" || exit $?\n    chmod 000 \"{}\" || exit 91\n    exit 0\n    ;;\nesac\nexec \"{}\" \"$@\"\n",
        real_git.display(),
        parent.display(),
        real_git.display()
    );
    fs::write(stubs.join("git"), script).unwrap();
    let mut permissions = fs::metadata(stubs.join("git")).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(stubs.join("git"), permissions).unwrap();
    let output = binary()
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let mut permissions = fs::metadata(&parent).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&parent, permissions).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(stderr.contains("directory=unknown"), "{stderr}");
    assert!(!stderr.contains("removed worktree"), "{stderr}");
    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&repo);
    let _ = fs::remove_dir_all(&stubs);
}

#[test]
fn prune_worktrees_disabled_by_default_dry_run_output_contract() {
    let repo = temp_repo();
    let output = binary()
        .arg("--dry-run")
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("git worktree remove --"));
    let _ = fs::remove_dir_all(repo);
}

#[test]
fn credential_helpers_env_var_lets_only_remote_phases_use_configured_helpers() {
    let repo = temp_repo();
    let stubs = temp_dir("credential_helpers_on");
    let real_git = resolve_real_git();
    let log = stubs.join("git-stub.log");
    git_stub(&stubs, &real_git, &log);

    let status = binary()
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_CREDENTIAL_HELPERS", "true")
        .status()
        .unwrap();
    assert!(status.success());

    let records = git_stub_records(&log);
    let fetch = find_git_stub_record(&records, "fetch --all --prune");
    assert!(
        !fetch.contains("credential.helper"),
        "fetch must not reset credential.helper when opted in: {fetch}"
    );
    let pack_refs = find_git_stub_record(&records, "pack-refs --all");
    assert!(
        pack_refs.contains("credential.helper"),
        "a local phase must still reset credential.helper: {pack_refs}"
    );

    let _ = fs::remove_dir_all(repo);
    let _ = fs::remove_dir_all(stubs);
}

#[test]
fn credential_helpers_env_var_defaults_to_resetting_helper_on_fetch() {
    let repo = temp_repo();
    let stubs = temp_dir("credential_helpers_off");
    let real_git = resolve_real_git();
    let log = stubs.join("git-stub.log");
    git_stub(&stubs, &real_git, &log);

    let status = binary()
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .status()
        .unwrap();
    assert!(status.success());

    let records = git_stub_records(&log);
    let fetch = find_git_stub_record(&records, "fetch --all --prune");
    assert!(
        fetch.contains("credential.helper"),
        "fetch must reset credential.helper by default: {fetch}"
    );

    let _ = fs::remove_dir_all(repo);
    let _ = fs::remove_dir_all(stubs);
}

// Ensures the daemon child and, best-effort, the stub it may have spawned
// are cleaned up even when an assertion above panics mid-test — otherwise a
// failing assertion leaks a sleeping `sleep 30` process and two temp
// directories instead of just failing the one test.
struct KillOnDrop {
    child: Child,
    repo: PathBuf,
    stubs: PathBuf,
    marker: PathBuf,
}

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Ok(contents) = fs::read_to_string(&self.marker) {
            if let Ok(stub_pid) = contents.trim().parse::<u32>() {
                let _ = Command::new("kill")
                    .args(["-TERM", &stub_pid.to_string()])
                    .stderr(Stdio::null())
                    .status();
            }
        }
        let _ = fs::remove_dir_all(&self.repo);
        let _ = fs::remove_dir_all(&self.stubs);
    }
}

fn signal_stops_daemon_and_child(signal: &str) {
    let repo = temp_repo();
    let stubs = temp_dir("signal_stub");
    let marker = stubs.join("stub.pid");
    sleeping_git_stub(&stubs, &marker);

    let child = binary()
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &repo)
        .spawn()
        .unwrap();
    let daemon_pid = child.id();
    let mut guard = KillOnDrop {
        child,
        repo,
        stubs,
        marker: marker.clone(),
    };

    // Wait for the stub to actually be running before signalling — sending
    // the signal before the child git process exists would prove nothing
    // about stopping it.
    let start_deadline = Instant::now() + Duration::from_secs(5);
    let stub_pid: u32 = loop {
        if let Ok(text) = fs::read_to_string(&marker) {
            if let Ok(pid) = text.trim().parse() {
                break pid;
            }
        }
        assert!(Instant::now() < start_deadline, "git stub never started");
        std::thread::sleep(Duration::from_millis(20));
    };

    assert!(
        Command::new("kill")
            .args([signal, &daemon_pid.to_string()])
            .status()
            .unwrap()
            .success()
    );

    let exit_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if guard.child.try_wait().unwrap().is_some() {
            break;
        }
        assert!(
            Instant::now() < exit_deadline,
            "daemon did not exit within 2s of {signal}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // `ps` is not on PATH in the Nix build sandbox (only coreutils and the
    // package's declared inputs are), so liveness is checked with `kill -0`
    // instead: it sends no signal, only reports whether the pid still
    // resolves to a process. A brief window after the daemon's own exit is
    // expected before the kernel finishes delivering the forwarded SIGTERM
    // and reparenting/reaping the stub, so this polls for up to 500ms rather
    // than checking once. `.stderr(null)` suppresses the "No such process"
    // message `kill -0` prints once the pid is gone, which is the expected
    // and desired outcome here, not an error.
    let liveness_deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let still_running = Command::new("kill")
            .args(["-0", &stub_pid.to_string()])
            .stderr(Stdio::null())
            .status()
            .unwrap();
        if !still_running.success() {
            break;
        }
        assert!(
            Instant::now() < liveness_deadline,
            "git stub (pid {stub_pid}) is still running 500ms after the daemon exited"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn sigterm_kills_git_child_and_daemon_exits_promptly() {
    signal_stops_daemon_and_child("-TERM");
}

#[test]
fn sigint_kills_git_child_and_daemon_exits_promptly() {
    signal_stops_daemon_and_child("-INT");
}

// ── jj workspaces ──────────────────────────────────────────────────────────

fn jj_home(root: &Path) -> PathBuf {
    let home = root.join("home");
    fs::create_dir_all(home.join(".config").join("jj")).unwrap();
    fs::write(
        home.join(".config").join("jj").join("config.toml"),
        "user.name = \"T\"\nuser.email = \"t@t.com\"\ngit.colocate = true\n",
    )
    .unwrap();
    home
}

fn jj_output(home: &Path, dir: &Path, args: &[&str]) -> std::process::Output {
    Command::new("jj")
        .env("HOME", home)
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
}

fn jj_ok(home: &Path, dir: &Path, args: &[&str]) {
    let output = jj_output(home, dir, args);
    assert!(
        output.status.success(),
        "jj {args:?} failed\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write_jj_stub(dir: &Path, body: &str) {
    let real_jj = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|entry| Path::new(entry).join("jj"))
        .find(|candidate| candidate.is_file())
        .expect("jj not found on PATH");
    let stub = dir.join("jj");
    fs::write(
        &stub,
        format!("#!/bin/sh\nREAL_JJ=\"{}\"\n{}\n", real_jj.display(), body),
    )
    .unwrap();
    let mut permissions = fs::metadata(&stub).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&stub, permissions).unwrap();
}

struct JjFixture {
    root: PathBuf,
    home: PathBuf,
    repo: PathBuf,
    workspace: PathBuf,
}

impl Drop for JjFixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn jj_fixture(label: &str, colocated: bool) -> JjFixture {
    let root = create_temp_dir(label);
    let home = jj_home(&root);
    let repo = root.join("repo");
    if colocated {
        jj_ok(&home, &root, &["git", "init", "--colocate", "repo"]);
    } else {
        jj_ok(&home, &root, &["git", "init", "--no-colocate", "repo"]);
    }
    fs::write(repo.join("f"), "x").unwrap();
    jj_ok(&home, &repo, &["describe", "-m", "init"]);
    jj_ok(&home, &repo, &["bookmark", "create", "main", "-r", "@"]);
    let remote = root.join("remote.git");
    git_in(&root, &["init", "--bare", remote.to_str().unwrap()]);
    jj_ok(
        &home,
        &repo,
        &["git", "remote", "add", "origin", remote.to_str().unwrap()],
    );
    jj_ok(
        &home,
        &repo,
        &["git", "push", "--remote", "origin", "-b", "main"],
    );
    let workspace = repo.join(".worktrees").join("ws");
    fs::create_dir_all(repo.join(".worktrees")).unwrap();
    let args = vec![
        "workspace",
        "add",
        "--name",
        "ws",
        "-r",
        "main",
        workspace.to_str().unwrap(),
    ];
    jj_ok(&home, &repo, &args);
    if colocated {
        assert!(
            workspace.join(".git").exists(),
            "colocated jj workspace must create a Git worktree; jj 0.48.x is required for the Git+jj tests"
        );
    }
    JjFixture {
        root,
        home,
        repo,
        workspace,
    }
}

fn backdate_all(path: &Path, past: SystemTime) {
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
            backdate_all(&child, past);
        }
    }
    if metadata.file_type().is_dir() || metadata.file_type().is_file() {
        fs::File::open(path).unwrap().set_modified(past).unwrap();
    }
}

fn backdate_jj_workspace(workspace: &Path, both: bool) {
    let past = SystemTime::now() - Duration::from_secs(4 * 24 * 60 * 60);
    backdate_all(workspace, past);
    if both {
        let output = Command::new("git")
            .args(["rev-parse", "--absolute-git-dir"])
            .current_dir(workspace)
            .output()
            .unwrap();
        assert!(output.status.success());
        let admin = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
        for name in ["gitdir", "HEAD", "index"] {
            fs::File::open(admin.join(name))
                .unwrap()
                .set_modified(past)
                .unwrap();
        }
    }
    fs::File::open(workspace)
        .unwrap()
        .set_modified(past)
        .unwrap();
}

fn run_jj_cli(fixture: &JjFixture, extra_args: &[&str]) -> std::process::Output {
    let mut command = binary();
    command
        .env("HOME", &fixture.home)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true");
    for arg in extra_args {
        command.arg(arg);
    }
    command.output().unwrap()
}

#[test]
fn jj_workspace_prunes_empty_child_of_published_parent() {
    let fixture = jj_fixture("jj_remove", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let output = run_jj_cli(&fixture, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!fixture.workspace.exists(), "{stderr}");
    assert!(
        stderr.contains(
            "worktree summary (run, complete): candidates=1 git=0 jj=1 overlap=0 removed=1"
        ),
        "{stderr}"
    );
    assert!(
        stderr.contains("removed worktree") && stderr.contains("(jj)"),
        "{stderr}"
    );
    assert!(fixture.repo.exists());
}

#[test]
fn jj_workspace_dry_run_preserves_operation_files_and_registration() {
    let fixture = jj_fixture("jj_dry_run", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let op_before = jj_output(
        &fixture.home,
        &fixture.repo,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "-n",
            "1",
            "--no-graph",
            "-T",
            "id",
        ],
    );
    assert!(op_before.status.success());
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(
        stderr.contains("(dry-run) jj workspace forget ws; remove directory"),
        "{stderr}"
    );
    let op_after = jj_output(
        &fixture.home,
        &fixture.repo,
        &[
            "--ignore-working-copy",
            "op",
            "log",
            "-n",
            "1",
            "--no-graph",
            "-T",
            "id",
        ],
    );
    assert_eq!(op_before.stdout, op_after.stdout);
}

#[test]
fn jj_workspace_keeps_dirty_real_file() {
    let fixture = jj_fixture("jj_dirty", false);
    fs::write(fixture.workspace.join("untracked.txt"), "new").unwrap();
    backdate_jj_workspace(&fixture.workspace, false);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=dirty_files"), "{stderr}");
    assert!(stderr.contains("planned=0"), "{stderr}");
}

#[test]
fn jj_workspace_keeps_described_commit() {
    let fixture = jj_fixture("jj_described", false);
    jj_ok(
        &fixture.home,
        &fixture.workspace,
        &["describe", "-m", "work"],
    );
    backdate_jj_workspace(&fixture.workspace, false);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=unpublished"), "{stderr}");
}

#[test]
fn jj_workspace_keeps_published_target_with_diff() {
    let fixture = jj_fixture("jj_published_diff", false);
    fs::write(fixture.workspace.join("work.txt"), "new").unwrap();
    jj_ok(
        &fixture.home,
        &fixture.workspace,
        &["describe", "-m", "work"],
    );
    jj_ok(
        &fixture.home,
        &fixture.workspace,
        &["bookmark", "create", "work", "-r", "@"],
    );
    jj_ok(
        &fixture.home,
        &fixture.workspace,
        &["git", "push", "--remote", "origin", "-b", "work"],
    );
    backdate_jj_workspace(&fixture.workspace, false);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=nonempty_commit"), "{stderr}");
    assert!(
        stderr.contains("published @ differs from parent"),
        "{stderr}"
    );
}

#[test]
fn jj_and_git_worktree_are_forgotten_once_and_removed() {
    let fixture = jj_fixture("jj_git_both", true);
    backdate_jj_workspace(&fixture.workspace, true);
    let output = run_jj_cli(&fixture, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!fixture.workspace.exists(), "{stderr}");
    assert!(
        stderr.contains("candidates=1 git=0 jj=1 overlap=1 removed=1"),
        "{stderr}"
    );
    assert!(stderr.contains("(jj, also git)"), "{stderr}");
    let list = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(&fixture.repo)
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&list.stdout).contains("ws"));
    let workspaces = jj_output(
        &fixture.home,
        &fixture.repo,
        &["--ignore-working-copy", "workspace", "list"],
    );
    assert!(
        !String::from_utf8_lossy(&workspaces.stdout)
            .lines()
            .any(|line| line.starts_with("ws:"))
    );
}

#[test]
fn jj_workspace_forget_failure_keeps_directory_and_fails_run() {
    let fixture = jj_fixture("jj_forget_fail", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let stubs = temp_dir("jj_stub_forget_fail");
    let real_jj = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|dir| Path::new(dir).join("jj"))
        .find(|candidate| candidate.is_file())
        .expect("jj not found on PATH");
    let stub = stubs.join("jj");
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" workspace forget \"*) exit 1 ;;\nesac\nexec \"{}\" \"$@\"\n",
            real_jj.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&stub).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&stub, permissions).unwrap();
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("failed worktree"), "{stderr}");
    assert!(stderr.contains("forget=failed"), "{stderr}");
}

#[test]
fn jj_workspace_locked_by_git_worktree_lock_is_kept() {
    let fixture = jj_fixture("jj_git_locked", true);
    let output = Command::new("git")
        .args([
            "worktree",
            "lock",
            "--reason",
            "fixture",
            fixture.workspace.to_str().unwrap(),
        ])
        .current_dir(&fixture.repo)
        .output()
        .unwrap();
    assert!(output.status.success());
    backdate_jj_workspace(&fixture.workspace, true);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=locked"), "{stderr}");
}

#[test]
fn jj_workspace_removes_multiple_workspaces_in_one_pass() {
    let fixture = jj_fixture("jj_multi", false);
    let second = fixture.repo.join(".worktrees").join("ws2");
    jj_ok(
        &fixture.home,
        &fixture.repo,
        &[
            "workspace",
            "add",
            "--name",
            "ws2",
            "-r",
            "main",
            second.to_str().unwrap(),
        ],
    );
    backdate_jj_workspace(&fixture.workspace, false);
    backdate_jj_workspace(&second, false);
    let output = run_jj_cli(&fixture, &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!fixture.workspace.exists());
    assert!(!second.exists());
    assert!(
        stderr.contains("candidates=2 git=0 jj=2 overlap=0 removed=2"),
        "{stderr}"
    );
}

#[test]
fn jj_workspace_keeps_extra_file_and_empty_directory() {
    let fixture = jj_fixture("jj_extra", false);
    fs::write(fixture.workspace.join("ignored-extra"), "x").unwrap();
    fs::create_dir(fixture.workspace.join("empty-extra")).unwrap();
    backdate_jj_workspace(&fixture.workspace, false);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=dirty_files"), "{stderr}");
    assert!(
        stderr.contains("extra file") || stderr.contains("extra directory"),
        "{stderr}"
    );
}

#[test]
fn jj_workspace_keeps_when_admin_file_is_missing() {
    let fixture = jj_fixture("jj_admin_missing", false);
    backdate_jj_workspace(&fixture.workspace, false);
    fs::remove_file(fixture.workspace.join(".jj/working_copy/type")).unwrap();
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=inspection_failed"), "{stderr}");
    assert!(stderr.contains("planned=0"), "{stderr}");
}

#[test]
fn jj_workspace_lock_file_is_locked() {
    let fixture = jj_fixture("jj_lock", false);
    backdate_jj_workspace(&fixture.workspace, false);
    fs::write(fixture.workspace.join(".jj/working_copy.lock"), "").unwrap();
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=locked"), "{stderr}");
}

#[test]
fn jj_workspace_noop_forget_is_unknown_and_keeps_directory() {
    let fixture = jj_fixture("jj_forget_noop", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let stubs = temp_dir("jj_stub_forget_noop");
    let real_jj = std::env::var("PATH")
        .unwrap_or_default()
        .split(':')
        .map(|dir| Path::new(dir).join("jj"))
        .find(|candidate| candidate.is_file())
        .expect("jj not found on PATH");
    let stub = stubs.join("jj");
    fs::write(
        &stub,
        format!(
            "#!/bin/sh\ncase \" $* \" in\n  *\" workspace forget \"*) exit 0 ;;\nesac\nexec \"{}\" \"$@\"\n",
            real_jj.display()
        ),
    )
    .unwrap();
    let mut permissions = fs::metadata(&stub).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&stub, permissions).unwrap();
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(stderr.contains("registration=present"), "{stderr}");
}

#[test]
fn jj_workspace_keeps_when_process_cwd_is_inside() {
    let fixture = jj_fixture("jj_cwd", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let mut child = Command::new("sleep")
        .arg("30")
        .current_dir(&fixture.workspace)
        .spawn()
        .unwrap();
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let _ = child.kill();
    let _ = child.wait();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(stderr.contains("reason=in_use"), "{stderr}");
}

#[test]
fn jj_workspace_outside_configured_scope_is_protected() {
    let fixture = jj_fixture("jj_outside_scope", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let outside = fixture.root.join("outside-ws");
    jj_ok(
        &fixture.home,
        &fixture.repo,
        &[
            "workspace",
            "add",
            "--name",
            "outside",
            "-r",
            "main",
            outside.to_str().unwrap(),
        ],
    );
    backdate_jj_workspace(&outside, false);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(outside.exists());
    assert!(stderr.contains("reason=protected"), "{stderr}");
    assert!(stderr.contains("outside the configured scope"), "{stderr}");
    assert!(stderr.contains("planned=1"), "{stderr}");
}

#[test]
fn jj_workspace_alias_registration_after_forget_keeps_directory() {
    let fixture = jj_fixture("jj_alias_after_forget", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let stubs = temp_dir("jj_stub_alias_after_forget");
    write_jj_stub(
        &stubs,
        r#"case " $* " in
  *" workspace forget "*)
    cd "$STUB_WORKSPACE" || exit 90
    exec "$REAL_JJ" workspace rename alias
    ;;
esac
exec "$REAL_JJ" "$@""#,
    );
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("STUB_WORKSPACE", &fixture.workspace)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(stderr.contains("registration=alias-present"), "{stderr}");
    assert!(stderr.contains("aliases=alias"), "{stderr}");
    assert!(!stderr.contains("removed worktree"), "{stderr}");
}

#[test]
fn jj_workspace_uninspectable_directory_after_forget_is_not_removed() {
    let fixture = jj_fixture("jj_directory_unknown", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let parent = fixture.workspace.parent().unwrap().to_path_buf();
    let stubs = temp_dir("jj_stub_directory_unknown");
    write_jj_stub(
        &stubs,
        r#"case " $* " in
  *" workspace forget "*)
    "$REAL_JJ" "$@" || exit $?
    chmod 000 "$STUB_PARENT" || exit 91
    exit 0
    ;;
esac
exec "$REAL_JJ" "$@""#,
    );
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("STUB_PARENT", &parent)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let mut permissions = fs::metadata(&parent).unwrap().permissions();
    permissions.set_mode(0o755);
    fs::set_permissions(&parent, permissions).unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(stderr.contains("directory=unknown"), "{stderr}");
    assert!(!stderr.contains("removed worktree"), "{stderr}");
}

#[test]
fn jj_workspace_registration_query_failure_after_forget_is_unknown() {
    let fixture = jj_fixture("jj_registration_unknown", false);
    backdate_jj_workspace(&fixture.workspace, false);
    let stubs = temp_dir("jj_stub_registration_unknown");
    let marker = stubs.join("forgot.marker");
    write_jj_stub(
        &stubs,
        r#"case " $* " in
  *" workspace forget "*)
    "$REAL_JJ" "$@" || exit $?
    : > "$STUB_MARKER"
    exit 0
    ;;
  *" workspace list "*)
    if [ -e "$STUB_MARKER" ]; then
      echo "injected workspace list failure" >&2
      exit 1
    fi
    ;;
esac
exec "$REAL_JJ" "$@""#,
    );
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("STUB_MARKER", &marker)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(stderr.contains("registration=unknown"), "{stderr}");
    assert!(
        stderr.contains("injected workspace list failure"),
        "{stderr}"
    );
}

#[test]
fn jj_workspace_management_swap_after_forget_is_unknown() {
    let fixture = jj_fixture("jj_management_swap", false);
    backdate_jj_workspace(&fixture.workspace, false);
    jj_ok(
        &fixture.home,
        &fixture.root,
        &["git", "init", "--no-colocate", "other"],
    );
    let other_shared = fs::canonicalize(fixture.root.join("other/.jj/repo")).unwrap();
    let stubs = temp_dir("jj_stub_management_swap");
    write_jj_stub(
        &stubs,
        r#"case " $* " in
  *" workspace forget "*)
    "$REAL_JJ" "$@" || exit $?
    mkdir -p "$STUB_WORKSPACE/.jj" || exit 92
    printf '%s\n' "$STUB_OTHER_SHARED" > "$STUB_WORKSPACE/.jj/repo" || exit 93
    exit 0
    ;;
esac
exec "$REAL_JJ" "$@""#,
    );
    let output = binary()
        .env("HOME", &fixture.home)
        .env("PATH", path_with(&stubs))
        .env("STUB_WORKSPACE", &fixture.workspace)
        .env("STUB_OTHER_SHARED", &other_shared)
        .env("MAINTENANCE_REPOS", &fixture.repo)
        .env("MAINTENANCE_SKIP_LFS", "true")
        .env("MAINTENANCE_PRUNE_WORKTREES", "true")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists(), "{stderr}");
    assert!(stderr.contains("unknown worktree"), "{stderr}");
    assert!(
        stderr.contains("candidate jj workspace management changed"),
        "{stderr}"
    );
}

#[test]
fn jj_and_git_workspace_dry_run_reports_planned_overlap() {
    let fixture = jj_fixture("jj_git_both_dry_run", true);
    backdate_jj_workspace(&fixture.workspace, true);
    let output = run_jj_cli(&fixture, &["--dry-run"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(fixture.workspace.exists());
    assert!(
        stderr.contains(
            "worktree summary (dry-run, complete): candidates=1 git=0 jj=1 overlap=1 planned=1 planned_git=0 planned_jj=1 planned_overlap=1"
        ),
        "{stderr}"
    );
}
