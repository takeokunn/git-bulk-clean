# git-bulk-clean

> Parallel Git repository maintenance CLI and daemon — written in Rust, zero external dependencies.

[![CI](https://github.com/takeokunn/git-bulk-clean/actions/workflows/main.yml/badge.svg)](https://github.com/takeokunn/git-bulk-clean/actions/workflows/main.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org)

---

If you manage dozens (or hundreds) of Git repositories locally — especially via [ghq](https://github.com/x-motemen/ghq) — they slowly accumulate stale remote-tracking branches, loose objects, oversized reflogs, and orphaned worktrees or jj workspaces.
`git-bulk-clean` automatically traverses every repository and runs the full Git housekeeping pipeline in parallel, keeping your local clones lean and fast.

## Contents

- [Features](#features)
- [Demo](#demo)
- [How it works](#how-it-works)
- [Cleanup pipeline](#cleanup-pipeline)
- [Installation](#installation)
- [Usage](#usage)
- [Configuration](#configuration)
- [Security boundary](#security-boundary)
- [Home Manager integration](#home-manager-integration)
- [Development](#development)
- [Contributing and security](#contributing-and-security)
- [License](#license)

---

## Features

| | |
|---|---|
| **Parallel execution** | Configurable worker pool (default 5) processes repos concurrently |
| **ghq integration** | `MAINTENANCE_GHQ_ENABLE=true` automatically includes every `ghq` repo |
| **Bare repo aware** | Detects bare repositories; skips branch and submodule phases that require a working tree |
| **Submodule support** | Auto-detects `.gitmodules` and runs `sync` + `gc` recursively |
| **Git LFS support** | Auto-detects `filter.lfs` config and runs `git lfs prune` |
| **Daemon mode** | `--daemon` loops indefinitely with a configurable sleep interval |
| **Dry-run mode** | `--dry-run` skips commands that change repositories while retaining read-only detection |
| **Repo discovery** | `--list` prints all discovered repositories with bare/normal indicator |
| **Zero dependencies** | Built entirely on Rust's standard library — no `Cargo.lock` bloat |
| **Nix-native** | Ships a flake with `buildRustPackage`, `wrapProgram`, dev shell, and Home Manager module |

---

## Demo

### Dry-run — see what would happen

```console
$ MAINTENANCE_GHQ_ENABLE=true git-bulk-clean --dry-run
[git-bulk-clean 14:11:16] starting cycle: 1 repositories (0 bare), 1 workers
[git-bulk-clean 14:11:16] [1/1] cleaning: ~/ghq/github.com/takeokunn/git-bulk-clean
[git-bulk-clean 14:11:16]   (dry-run) git fetch --all --prune
[git-bulk-clean 14:11:16]   (dry-run) git pack-refs --all
[git-bulk-clean 14:11:16]   (dry-run) git worktree prune
[git-bulk-clean 14:11:16]   (dry-run) git reflog expire --expire=30.days.ago --all
[git-bulk-clean 14:11:16]   (dry-run) git rerere gc
[git-bulk-clean 14:11:16]   (dry-run) git notes prune
[git-bulk-clean 14:11:16]   (dry-run) git maintenance run --task=loose-objects
[git-bulk-clean 14:11:16]   (dry-run) git maintenance run --task=incremental-repack (if a pack is available)
[git-bulk-clean 14:11:16]   (dry-run) git gc --auto
[git-bulk-clean 14:11:16]   (dry-run) git maintenance run --task=commit-graph
[git-bulk-clean 14:11:16] cycle complete — 1/1 ok, 0 failed
```

### List — inspect discovered repositories

```console
$ MAINTENANCE_GHQ_ENABLE=true git-bulk-clean --list
norm  ~/ghq/github.com/foo/bar
norm  ~/ghq/github.com/foo/baz
bare  ~/ghq/github.com/foo/infra.git
```

### One-shot — clean everything once

```console
$ MAINTENANCE_GHQ_ENABLE=true git-bulk-clean
[git-bulk-clean 09:00:01] starting cycle: 42 repositories (2 bare), 5 workers
[git-bulk-clean 09:00:01] [1/42] cleaning: ~/ghq/github.com/foo/api
[git-bulk-clean 09:00:01] [2/42] cleaning: ~/ghq/github.com/foo/bar
[git-bulk-clean 09:00:03] [1/42] ~/ghq/github.com/foo/api: done in 2341ms (ok)
...
[git-bulk-clean 09:00:47] cycle complete — 42/42 ok, 0 failed
```

---

## How it works

```
main thread
  │
  ├─ collect_repos()          reads MAINTENANCE_REPOS + ghq list -p
  │    └─ probe_repo()        one git call per path: validates git repo + bare flag,
  │                           dedupes paths that resolve to the same git dir
  │
  ├─ Arc<Vec<RepoInfo>> + AtomicUsize ───────────────────────────────────────
  │    immutable task list with a lock-free shared next-item index
  │
  ├─ worker 0 ─┐
  ├─ worker 1  │  each worker claims an index → clean_repo → repeat
  ├─ worker 2  │  exits when every index has been claimed
  ├─ worker 3  │
  └─ worker 4 ─┘
       │
       └─ clean_repo()
            phase_fetch         git fetch --all --prune  (+ --prune-tags if MAINTENANCE_PRUNE_TAGS)
            phase_refs          pack-refs / worktree prune / reflog expire / rerere gc / notes prune
            worktree phase      Git worktree removal / jj workspace forget + directory removal
                                (one global pass when MAINTENANCE_PRUNE_WORKTREES=true)
            phase_branches      branch -d -- <merged>  (if MAINTENANCE_PRUNE_BRANCHES, non-bare)
            phase_objects       loose-objects / incremental-repack / gc
            phase_indices       commit-graph
            phase_submodules    (if .gitmodules && !bare)
            phase_lfs           (if filter.lfs configured)
```

Workers share an immutable `Arc<Vec<RepoInfo>>` and claim work through an
`AtomicUsize`, avoiding a receiver lock on every repository.

---

## Cleanup pipeline

Each repository runs through these phases in order. All phases are attempted even if an earlier one fails — errors are logged and the repo is counted as failed, but processing continues.

| # | Command | When |
|---|---------|------|
| 1 | `git fetch --all --prune` (`--prune-tags` added when `MAINTENANCE_PRUNE_TAGS=true`; credential helpers only when `MAINTENANCE_CREDENTIAL_HELPERS=true`) | always |
| 2 | `git pack-refs --all` | always |
| 3 | `git worktree prune` | non-bare |
| 4 | `git worktree remove -- <stale>` or `jj workspace forget <name>` followed by directory removal | `MAINTENANCE_PRUNE_WORKTREES=true` (see [Worktree pruning](#worktree-pruning)) |
| 5 | `git reflog expire --expire=<REFLOG_EXPIRE> --all` | always |
| 6 | `git rerere gc` | always |
| 7 | `git notes prune` | always |
| 8 | `git branch -d -- <merged>` | `MAINTENANCE_PRUNE_BRANCHES=true`, non-bare |
| 9 | `git maintenance run --task=loose-objects` | always |
| 10 | `git maintenance run --task=incremental-repack` | normal mode; skipped when no pack is available after `loose-objects` |
| 10 | `git repack -a -d -f` | aggressive mode |
| 11 | `git gc --auto` | normal mode |
| 11 | `git gc --aggressive --prune=all` | aggressive mode |
| 12 | `git maintenance run --task=commit-graph` | always |
| 13 | `git submodule sync --recursive` + `foreach git gc --auto` | `.gitmodules` exists, non-bare |
| 14 | `git lfs prune` (credential helpers only when `MAINTENANCE_CREDENTIAL_HELPERS=true`) | `filter.lfs` configured in repo |

### Worktree pruning

With `MAINTENANCE_PRUNE_WORKTREES=true`, git-bulk-clean discovers linked Git
worktrees and jj workspaces, evaluates every additional checkout (Git
worktrees that are merged into the mainline or idle for more than three days,
and all jj workspaces other than `default` and the main workspace), and
rechecks each target immediately before a removal. Default is off; when it is
off, jj is never invoked.

A Git worktree is removed only when:

- Its HEAD is reachable from a configured remote-tracking ref
  (`refs/remotes/<configured-remote>/`). Local branches and tags are not
  publication evidence, and a fetch failure or unknown fetch state holds
  removals for that repository.
- Its admin files `gitdir`, `HEAD`, and `index`, and every real file and
  directory in the worktree, are more than three days old. Missing timestamps
  and future timestamps hold the target.
- No running process of the invoking user has its working directory inside it.
  Processes are listed from `/proc` on Linux and with `/usr/sbin/lsof` on
  macOS; when they cannot be listed, no worktree is removed.
- It is not locked, not the primary worktree, and not checked out to a
  protected branch or the mainline. `git status --porcelain=v1 -z
  --untracked-files=all --ignored=matching` reports no changed, untracked, or
  ignored entries, and no unverifiable filter configuration is present.
  Tracked paths must also have only the ordinary `H` tag in
  `git ls-files -v -z`: assume-unchanged, skip-worktree, malformed, or
  unreadable index listings hold the worktree because status cannot verify
  those paths.

jj workspaces are discovered from configured paths, ghq, detected Git
worktrees, and `.worktrees/` directories below ghq roots. The current jj
operation is pinned (with a single operation head) and all checks use that
operation. Workspaces outside the configured paths or ghq roots (unless
nested under their managing repository) are kept as out of scope. A workspace
is removed only when:

- Its target commit is contained in `::remote_bookmarks()` (remote bookmarks
  are the only publication evidence; local bookmarks, tags, and `@git` do not
  count), or it is the single empty working-copy commit on a published parent
  with no description, conflicts, or explicit refs.
- Its jj admin files (`repo`, `working_copy/checkout`,
  `working_copy/tree_state`, `working_copy/type`) and every real file and
  directory are more than three days old, it is not locked, not `default` or
  the main workspace, no process is using it, and the saved tree matches the
  real tree exactly (paths, file contents, executable bits, symlink targets,
  and no extra files or directories). The comparison reads jj's Git backend;
  conflicts, submodules, unreadable entries, and unsupported file types hold.
- The workspace is registered uniquely, reverse lookup and the
  current-workspace-root check agree, and a jj+Git overlap has matching
  `jj git root` and Git common directories.

Removal is never forced. Git-only targets use `git worktree remove -- <path>`;
jj and overlapping targets use `jj workspace forget <name>` once, then verify
the original registration name is gone, no other workspace references the
target path or its device/inode, the shared repository identity is unchanged,
and the identity, working directory, files, and any remaining Git lock still
match before deleting the directory. A failed or unknown forget leaves the
directory in place and as a manual-check state; a partial removal is reported
as such. Directory inspection errors are reported as unknown, never as
absent. A dry run prints the plan and summary without changing operations,
registrations, or files; its summary splits the planned total into
`planned_git`, `planned_jj`, and `planned_overlap`.

> **Why run `loose-objects` and `incremental-repack` before `gc`?**
> `git gc --auto` only triggers when internal thresholds are exceeded.
> `loose-objects` runs unconditionally. `incremental-repack` then runs when a pack is
> available, ensuring objects are consolidated without failing on empty repositories.

---

## Installation

### Cargo (from the current release tag)

This project is not published on crates.io. Install the current `v0.8.0`
source tag directly from GitHub:

```sh
cargo install --git https://github.com/takeokunn/git-bulk-clean --tag v0.8.0 --locked
```

### Nix — one-off run

```sh
nix run github:takeokunn/git-bulk-clean -- --help
```

### Nix — persistent install

```nix
# flake.nix
inputs.git-bulk-clean.url = "github:takeokunn/git-bulk-clean";

# home.nix
home.packages = [ inputs.git-bulk-clean.packages.${pkgs.system}.default ];
```

---

## Usage

### Synopsis

```
git-bulk-clean [OPTIONS]
```

All repository discovery and tuning is done via environment variables — there are no positional arguments.

---

### Options

| Flag | Description |
|------|-------------|
| _(none)_ | One-shot: clean every discovered repository and exit |
| `--daemon` | Loop forever, sleeping `MAINTENANCE_INTERVAL` seconds between cycles |
| `--dry-run` | Print repository-changing commands without running them; read-only repository, mainline, worktree, jj, and LFS detection still runs |
| `--list` | Print all discovered repositories (`norm` / `bare`) and exit |
| `--generate-completions SHELL` | Print the completion script for `bash`, `zsh`, or `fish` and exit |
| `-V`, `--version` | Print version and exit |
| `-h`, `--help` | Print a usage summary and exit |

Exit code is `0` on full success, `1` if any repository encountered errors,
and `2` for invalid command-line arguments.

---

### Common recipes

#### Explore before you run

Always start with `--list` and `--dry-run` to verify what will happen:

```sh
# See which repositories were discovered
MAINTENANCE_GHQ_ENABLE=true git-bulk-clean --list

# Preview changing commands; read-only detection still runs
MAINTENANCE_GHQ_ENABLE=true git-bulk-clean --dry-run
```

#### One-shot: clean everything managed by ghq

```sh
MAINTENANCE_GHQ_ENABLE=true git-bulk-clean
```

#### One-shot: clean a specific set of repositories

```sh
MAINTENANCE_REPOS=/path/to/repo1,/path/to/repo2 git-bulk-clean
```

#### Combine ghq and explicit paths

```sh
MAINTENANCE_GHQ_ENABLE=true \
  MAINTENANCE_REPOS=/path/to/extra/repo \
  git-bulk-clean
```

#### Run as a daemon (every 24 hours)

```sh
MAINTENANCE_GHQ_ENABLE=true git-bulk-clean --daemon
```

#### Run as a daemon every 6 hours with aggressive GC

```sh
MAINTENANCE_GHQ_ENABLE=true \
  MAINTENANCE_INTERVAL=21600 \
  MAINTENANCE_AGGRESSIVE=true \
  git-bulk-clean --daemon
```

`MAINTENANCE_AGGRESSIVE=true` replaces `git gc --auto` with `git gc --aggressive --prune=all` and uses a full `git repack -a -d -f` instead of incremental repacking. Significantly slower, but produces the smallest possible pack files.

#### Use more parallel workers for a large collection

```sh
MAINTENANCE_GHQ_ENABLE=true MAINTENANCE_WORKERS=12 git-bulk-clean
```

Default is 5 workers. Set higher if your disk I/O can handle it.

#### Skip submodules or LFS for a quick pass

```sh
MAINTENANCE_GHQ_ENABLE=true \
  MAINTENANCE_SKIP_SUBMODULES=true \
  MAINTENANCE_SKIP_LFS=true \
  git-bulk-clean
```

#### Set a longer reflog expiry

```sh
MAINTENANCE_GHQ_ENABLE=true MAINTENANCE_REFLOG_EXPIRE=90.days.ago git-bulk-clean
```

Accepted values are intentionally limited to ASCII letters, digits, dots,
hyphens, and spaces. Examples include `90.days.ago`, `2024-01-01`, and `never`;
the immediately destructive values `now` and `all` are rejected. Other date
syntax that Git may accept, such as ISO 8601 timestamps containing colons, is
rejected and replaced with the safe default `30.days.ago` after a warning.

---

### Shell completions

Source directly (fish):

```sh
git-bulk-clean --generate-completions fish | source
```

Install permanently:

```sh
# bash
git-bulk-clean --generate-completions bash > ~/.bash_completion.d/git-bulk-clean

# zsh
git-bulk-clean --generate-completions zsh > ~/.zsh/completions/_git-bulk-clean

# fish
git-bulk-clean --generate-completions fish > ~/.config/fish/completions/git-bulk-clean.fish
```

When installed via Nix (`nix build` or the Home Manager module), completion files are installed automatically into the correct locations — no manual step required.

---

## Configuration

All configuration is via environment variables — no config file required.

| Variable | Default | Description |
|----------|---------|-------------|
| `MAINTENANCE_REPOS` | _(empty)_ | Comma-separated absolute paths to repositories |
| `MAINTENANCE_GHQ_ENABLE` | `false` | `true` → also include all repos from `ghq list -p` |
| `MAINTENANCE_REFLOG_EXPIRE` | `30.days.ago` | Cutoff passed to `git reflog expire --expire` |
| `MAINTENANCE_AGGRESSIVE` | `false` | `true` → full repack + `gc --aggressive --prune=all` |
| `MAINTENANCE_INTERVAL` | `86400` | Daemon sleep between cycles (seconds; 0 or invalid falls back to default) |
| `MAINTENANCE_WORKERS` | `5` | Parallel worker threads (0 falls back to default) |
| `MAINTENANCE_SKIP_SUBMODULES` | `false` | `true` → skip submodule sync/gc even if `.gitmodules` exists |
| `MAINTENANCE_SKIP_LFS` | `false` | `true` → skip `git lfs prune` even if LFS is configured |
| `MAINTENANCE_PRUNE_TAGS` | `false` | `true` → `git fetch --prune-tags`: deletes local tags missing from the remote (**including unpushed tags**) |
| `MAINTENANCE_PRUNE_BRANCHES` | `false` | `true` → delete local branches merged into the mainline (non-bare only) |
| `MAINTENANCE_PRUNE_WORKTREES` | `false` | `true` → delete safe stale Git worktrees and jj workspaces; never locked, in-use, unpublished, dirty, or unverified targets ([Worktree pruning](#worktree-pruning)) |
| `MAINTENANCE_PROTECTED_BRANCHES` | _(empty)_ | Comma-separated branch names to never delete (mainline is always protected); also skips worktrees checked out to a protected branch |
| `MAINTENANCE_CREDENTIAL_HELPERS` | `false` | `true` → `git fetch` and `git lfs prune` use the credential helpers from git config, so authenticated HTTPS remotes work unattended. Off: every helper is reset and such remotes fail to fetch |

Paths listed in `MAINTENANCE_REPOS` that do not exist or are not git repositories are silently ignored.

## Security boundary

Run `git-bulk-clean` only on repositories that the current operating-system
user owns and manages, and whose Git configuration and hooks are trusted.
Repository discovery is not a security scanner or sandbox. Do not include a
repository whose `.git` or `.jj` directory, configuration, objects, worktrees,
jj workspaces, or helper programs can be modified by another user or by
untrusted automation. In
particular, avoid shared or other-user-writable repositories and repositories
that configure arbitrary credential, transport, filter, diff, or LFS helpers.
Credential helpers are reset on every maintenance command unless
`MAINTENANCE_CREDENTIAL_HELPERS=true`; enabling it lets each repository's
git config choose which helper program runs during fetch and LFS prune, and
a helper value beginning with `!` is executed as a shell command, so turn it
on only for repositories whose configuration you control.

Maintenance changes repository metadata and may permanently remove reflog
entries, unreachable objects, stale worktree metadata, jj workspace
registrations, LFS cache objects, local tags when tag pruning is enabled, and
merged local branches when branch pruning is enabled. With
`MAINTENANCE_PRUNE_WORKTREES=true`, deletion uses Git's no-force worktree
removal for Git-only targets and `jj workspace forget` followed by directory
removal for jj targets; an interrupted removal can leave a directory without
its registration and requires manual recovery. Keep independent backups of
irreplaceable work and inspect both `--list` and `--dry-run` before the first
changing run. Dry-run prevents mutating commands from changing repositories,
but it still invokes Git and jj for read-only repository, mainline, worktree,
and LFS detection, lists process working directories when a worktree is a
removal candidate, and checks the filesystem for submodule metadata.

See [SECURITY.md](SECURITY.md) for vulnerability reporting and the supported
security scope.

---

## Home Manager integration

`git-bulk-clean` ships a [Home Manager](https://github.com/nix-community/home-manager) module that runs maintenance at **background priority** so it never competes with your active work. It is cross-platform:

- **Linux** — a `systemd` user service running the daemon at idle CPU and I/O priority (`Nice=19`, `IOSchedulingClass=idle`).
- **macOS** — a `launchd` agent that runs one cleanup pass on each `StartInterval` at background priority (`ProcessType=Background`, `LowPriorityIO`, `Nice=19`), logging to `~/Library/Logs/git-maintenance.log`.

The same options drive both backends.

```nix
# flake.nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    home-manager.url = "github:nix-community/home-manager";
    git-bulk-clean.url = "github:takeokunn/git-bulk-clean";
  };

  outputs = { nixpkgs, home-manager, git-bulk-clean, ... }: {
    homeConfigurations.yourname = home-manager.lib.homeManagerConfiguration {
      pkgs = nixpkgs.legacyPackages.aarch64-darwin;
      modules = [
        git-bulk-clean.homeManagerModules.default
        {
          services.git-maintenance = {
            enable = true;

            # include every repo managed by ghq
            ghq.enable = true;

            # plus any extra paths
            repositories = [
              "/path/to/extra/repo"
            ];

            interval    = 86400;          # seconds between cycles
            reflogExpire = "30.days.ago";
            aggressive  = false;
          };
        }
      ];
    };
  };
}
```

After `home-manager switch`, the service or agent starts automatically on login.
On Linux, inspect the systemd user service with:

```sh
systemctl --user status git-maintenance
systemctl --user journal -f git-maintenance
```

On macOS, inspect `~/Library/Logs/git-maintenance.log` and manage the generated
launchd agent through Home Manager.

### Available options

| Option | Type | Default | Description |
|--------|------|---------|-------------|
| `enable` | `bool` | `false` | Enable the service |
| `ghq.enable` | `bool` | `false` | Include all `ghq` repos |
| `repositories` | `[str]` | `[]` | Extra repo paths |
| `interval` | `int` | `86400` | Cycle interval in seconds |
| `reflogExpire` | `str` | `"30.days.ago"` | Reflog expiry cutoff |
| `aggressive` | `bool` | `false` | Use aggressive GC mode |
| `workers` | `int` | `5` | Parallel worker threads |
| `skipSubmodules` | `bool` | `false` | Skip submodule sync/gc |
| `skipLfs` | `bool` | `false` | Skip `git lfs prune` |
| `pruneTags` | `bool` | `false` | Delete local tags missing from the remote (removes unpushed tags too) |
| `pruneBranches` | `bool` | `false` | Delete merged local branches |
| `pruneWorktrees` | `bool` | `false` | Delete safe stale Git worktrees and jj workspaces (see [Worktree pruning](#worktree-pruning)) |
| `protectedBranches` | `[str]` | `[]` | Branches to never delete; also protects worktrees checked out to them |
| `credentialHelpers` | `bool` | `false` | Let fetch and lfs prune use configured credential helpers |

---

## Development

```sh
# Enter the Nix dev shell (cargo, rustc, clippy, rustfmt, git, ghq)
nix develop

# Build
cargo build

# Run tests
cargo test

# Lint
cargo clippy

# Format
cargo fmt

# Check flake outputs
nix flake check

# Build the Nix package
nix build

# Run directly via Nix
nix run . -- --help
```

### Project structure

```
git-bulk-clean/
├── src/main.rs       # All source — stdlib only, no external crates
├── Cargo.toml
├── Cargo.lock
├── flake.nix         # Nix package, dev shell, app, homeManagerModules
├── hm-module.nix     # Home Manager module (Linux systemd / macOS launchd)
├── man/
│   └── git-bulk-clean.1.scd  # scdoc man page (built by the Nix package)
└── .github/
    ├── workflows/
    │   ├── ci.yml    # actionlint + flake check + fmt + clippy + build + test
    │   └── main.yml  # triggers on push to main
    └── dependabot.yml
```

---

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) before opening a pull request. For
security vulnerabilities, do not open a public issue; follow
[SECURITY.md](SECURITY.md). Project changes are recorded in
[CHANGELOG.md](CHANGELOG.md). Community participation follows
[CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

---

## License

MIT — see [LICENSE](LICENSE).
