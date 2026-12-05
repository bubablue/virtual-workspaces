<div align="center">

<img src=".github/assets/logo.svg" alt="vws logo: a branch on an orange card, with two dashed copy-on-write copies behind it" width="104" height="104"/>

# vws

### Instant copy-on-write Git workspaces

Give every branch, agent and review its own full working tree, with dependencies already installed,<br/>in about a second and with almost no extra disk.

![Rust 1.89+](https://img.shields.io/badge/rust-1.89%2B-orange?logo=rust)
![macOS APFS](https://img.shields.io/badge/macOS-APFS-black?logo=apple)
![Linux btrfs and XFS](https://img.shields.io/badge/Linux-btrfs%20%7C%20XFS-yellow?logo=linux&logoColor=white)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)

[Why](#why-vws) · [How it works](#how-it-works) · [Quick start](#quick-start) · [Commands](#commands) · [Setup config](#setup-config) · [Performance](#performance)

<br/>

<img src=".github/assets/demo.svg" alt="Terminal demo: vws create gives the branch feature/login a full worktree with node_modules in 334 ms, git status is clean right away, the workspace owns 76 KiB of its 158 MiB, and vws remove deletes it" width="760"/>

<br/>

| | Without vws<br/><sub>`git worktree add` + install</sub> | With vws<br/><sub>`vws create`</sub> | |
|---|---:|---:|:---|
| **Python API** with its venv | 17.2 s · 520 MB of disk | **0.35 s · 0 MB** | **49× faster** |
| **Next.js app** with `node_modules` | 6.3 s · 717 MB of disk | **0.72 s · 0 MB** | **9× faster** |
| **Removing** a workspace | 1.4–12.8 s | **0.03–0.04 s** | **up to 320× faster** |

</div>

## Why vws

|  |  |
|---|---|
| **Real worktrees** | Every workspace is a standard linked Git worktree. GitHub Desktop, VS Code and the `git` CLI see it as normal. |
| **Nothing copied** | Files, and whatever setup installed (`node_modules`, a Python `.venv`, …), are copy-on-write clones of a clean template. They share disk blocks until someone edits them. |
| **No re-hashing** | Each workspace's Git index is written from the template's, so the first `git status` is as fast as in a checkout you've had for weeks. |
| **Any stack** | vws knows no language or package manager. The repository's own config says what setup runs and when its output can be reused. |
| **Crash-safe** | Create, remove and template builds are journaled. An interrupted one is undone or finished the next time vws runs. |
| **Built for agents** | A daemon with a JSON socket and an MCP server let tools and AI agents create, fork and remove workspaces themselves. |
| **Always warm** | Opt in with `vws daemon --background-refresh`, and when a lockfile or another setup input changes on main, the daemon refreshes the template in the background, so even the first workspace afterwards skips the install. |
| **Never a silent copy** | A clone either succeeds or fails with an explicit error. vws never falls back to copying files. |

## How it works

```mermaid
flowchart LR
    O(["origin/main"]) -- "checkout + setup, once" --> T["Template<br/>files + installed dependencies"]
    T -- "copy-on-write clone" --> A["feature/auth"]
    T -- "copy-on-write clone" --> B["feature/search"]
    T -- "copy-on-write clone" --> C["review, detached"]
```

A template is built once per repository and base branch. Each workspace is a clone of it, followed by a `git checkout` that rewrites only the files that differ.

<details>
<summary><b>Step by step</b></summary>

1. **Template** (once per repository and base branch). The engine checks out `origin/<base>` into its own folder (`~/.vws/templates.noindex/…`) using a separate index file. Nothing is registered as a worktree in your repository. It then:
   - runs the setup steps from the repository's config, if any (see [Setup config](#setup-config));
   - keeps every ignored path setup produced, narrowed by the config's `outputs`; anything setup leaves that is neither tracked nor ignored is an error;
   - records absolute paths that point into the template;
   - re-verifies the index so every entry's file stat data is trusted.
2. **Workspace** (`vws create`):
   1. `git worktree add --no-checkout --detach <path> <template commit>`.
   2. Clone the template's files into the workspace: APFS `clonefile` on macOS, which clones whole folders, or `ioctl(FICLONE)` per file on Linux. Large folders are split across threads, and a clone either succeeds or fails, never falls back to a copy.
   3. Rewrite the recorded absolute paths so they point into the workspace.
   4. Write the workspace's Git index from the template's index, filling in stat data from `lstat` of the clones, so no file is read or hashed.
   5. `git checkout -b <branch> <from>`. Git rewrites only the files that differ between the template commit and `<from>`.
   6. Clone `copy_from_checkout` files from your own checkout (and, with `--seed-cache-from`, the `caches` folders from a worktree), then decide each setup step: `reused` when its fingerprint matches the template's, otherwise `rerun` in the workspace on top of the cloned outputs (or `stale`, or a failure, as the step's `on_change` says).
   7. Check with `git diff-files --quiet` that the index matches the files without a refresh.
3. **Remove** refuses when the workspace has uncommitted changes or commits that are on no other branch or remote. It then moves the folder to trash (instant), prunes the worktree and deletes the files in the background.
4. **Crashes:** create, remove and template build log each step in the state database. If vws dies midway, the next vws command (or `vws recover`) undoes an unfinished create or template build and finishes an unfinished remove.

</details>

## Quick start

```sh
cargo install --locked --path crates/vws-cli
vws create ~/Projects/my-app feature/auth
vws open feature/auth --app code
vws remove feature/auth --delete-branch
```

`vws` is one binary with SQLite included. `vws create` registers the repository and builds its template on first use. Run `vws doctor` to check that your Git version and filesystem are supported.

## Commands

| Command | What it does |
|---|---|
| `vws create <repo> [branch]` | Create a workspace: a Git worktree whose files are copy-on-write clones of the template |
| `vws fork <workspace> <branch>` | Copy a workspace, uncommitted changes and untracked files included, onto a new branch at the same commit |
| `vws list` · `vws inspect <workspace>` | List workspaces; show one's Git state and real disk use |
| `vws remove <workspace>` | Remove a workspace; refuses when it holds uncommitted or unpushed work |
| `vws open <workspace> --app desktop\|code\|finder` | Open a workspace in GitHub Desktop, VS Code or Finder |
| `vws repo add\|list\|config\|remove` | Register repositories, list them and manage their setup config |
| `vws template build\|refresh\|list` | Build, refresh and list the clean templates workspaces are cloned from |
| `vws gc` | Delete old templates, forget missing workspaces, empty the trash and prune the operations log |
| `vws maintenance` | Run `git maintenance` for repositories whose maintenance vws manages |
| `vws recover` | Finish or undo operations a crash interrupted (also runs whenever vws starts) |
| `vws doctor` | Check Git, the filesystem, backups, repositories, templates, the trash and in-flight operations |
| `vws probe <folder>` · `vws usage <folder>` | Check a folder's copy-on-write support; measure its logical size and private bytes |
| `vws daemon` | Serve requests over `$VWS_HOME/vws.sock` |
| `vws mcp` | Serve the Model Context Protocol on stdio |

Every command takes `--json` for machine-readable output.

<details>
<summary><b>More on <code>vws create</code> and templates</b></summary>

<br/>

`vws create` builds a missing template on demand. `--from <ref>` starts the workspace from a newer commit than the template. `--path` places it anywhere on the same volume. `--no-setup` reports changed steps as `stale` instead of rerunning them. `--detach --name <n>` creates a workspace with no branch (for reviews), `--no-track` skips upstream tracking, and `--run-hooks` runs the repository's `post-checkout` hook afterwards. `--refresh-after <commits>` first brings the template up to date when its base has moved that far or its setup inputs changed. `--seed-cache-from [<worktree>]` clones the build caches listed under `[caches]` from another worktree of the repository (your main checkout when no folder is given).

`vws template refresh` builds the next template version from a clone of the current one: it applies the commits in between and reruns only the setup steps whose inputs changed, so it costs about a clone rather than a full setup run.

</details>

<details>
<summary><b>The daemon</b></summary>

<br/>

`vws daemon` keeps an engine running and serves newline-delimited JSON on `$VWS_HOME/vws.sock`. While it runs, every `vws` command goes through it (`--no-daemon` runs in-process instead), requests on one repository run one at a time, and fingerprint commands are cached. Other programs can use the socket directly: send `{"id": 1, "method": "create", "params": {"repo": "/path/to/repo", "branch": "feature/x"}, "env": {…}}` and read `phase` events until the `result` or `error` line.

With `--background-refresh`, the daemon also keeps templates current. Every 30 seconds (`--refresh-templates-every`) it checks whether a setup step's inputs, tools or definition changed on each repository's base, a new lockfile for example, and if so refreshes that template in the background. The next workspace then reuses the new dependencies instead of installing them. It fetches the base branch of every repository with a template every 5 minutes (`--fetch-every`, `0` leaves fetching to other tools), without writing `FETCH_HEAD`; fetches by other tools count too. Background refreshes run setup with the daemon's own environment. Without the flag, the daemon neither refreshes nor fetches anything on its own.

`vws daemon --launchd-plist` prints a launchd agent that keeps it running (`--systemd-unit` prints a systemd user unit on Linux). The daemon deletes removed workspaces in the background, one at a time at low I/O priority, and it runs `git maintenance` on repositories registered with `--manage-maintenance` once they have been idle for 10 minutes (`--idle-maintenance-after`).

</details>

<details>
<summary><b>Agents and MCP</b></summary>

<br/>

`vws mcp` is a Model Context Protocol server on stdio with the tools `create`, `list`, `inspect`, `fork`, `remove` and `usage`. Add it to Claude Code with:

```sh
claude mcp add vws -- vws mcp
```

</details>

## Setup config

With no config, a template is a clean checkout and workspaces get tracked files only. To reuse installed dependencies or other setup outputs, commit a `.vws.toml` at the repository root, or keep one outside the repository with `vws repo config <repo> --file <path>` (it replaces the committed file; `--clear` removes it).

```toml
[[setup]]
name = "python"
run = "python3 -m venv .venv && .venv/bin/pip install -r requirements.txt"
inputs = ["requirements.txt"]
fingerprint = ["python3 --version"]

[[setup]]
name = "web"
run = "pnpm install --frozen-lockfile"
inputs = ["pnpm-lock.yaml", ".npmrc", "patches"]
fingerprint = ["node --version"]
env = { CI = "1" }
on_change = "rerun"

[outputs]
exclude = [".cache/"]

[copy_from_checkout]
paths = [".env.local"]

[caches]
paths = [".cache/build"]
```

<details>
<summary><b>All keys</b></summary>

<br/>

| Key | Default | Meaning |
|---|---|---|
| `setup.name` | required | Unique step name |
| `setup.run` | required | Runs with `/bin/sh -c` in the template or workspace root; gets `VWS_PHASE`, `VWS_STEP`, `VWS_ROOT` and no Git location variables |
| `setup.inputs` | whole tree | Git glob paths whose content decides reuse; `[]` means none |
| `setup.fingerprint` | `[]` | Commands whose output also decides reuse, such as tool versions |
| `setup.env` | `{}` | Extra environment variables |
| `setup.on_change` | `rerun` | `rerun`, `stale` or `fail` when the fingerprint differs from the template's |
| `setup.rerun` | `on_change` | `always` reruns the step in every workspace, for outputs that embed the template path in binary files |
| `setup.timeout_secs` | 1800 | |
| `outputs.include` / `exclude` | `[]` | `.gitignore`-style patterns that narrow which ignored paths the template keeps |
| `copy_from_checkout.paths` | `[]` | Ignored files cloned from your checkout into each workspace, never stored in templates or shown to setup |
| `fixups.max_text_bytes` | 524288 | Largest text file in which the template path is rewritten for each workspace |
| `caches.paths` | `[]` | Ignored build-cache folders that `vws create --seed-cache-from` clones from another worktree; never stored in templates. List only caches that are content-addressed and don't record absolute paths |

</details>

The paths a step produces must be ignored by Git (`.gitignore` or `.git/info/exclude`). Secrets a step needs, such as registry tokens, come from the environment vws runs in.

## Performance

<div align="center">

**Up to 49× faster to create, up to 320× faster to remove,<br/>and no copy of the dependencies in each workspace.**

<img src=".github/assets/performance.svg" alt="Bar chart of the time to a ready workspace: Python API 17.2 s without vws, 0.35 s with vws (49× faster); Next.js app 6.3 s and 0.72 s (9×); pnpm monorepo 4.7 s and 1.1 s (4.4×); large pnpm monorepo 9.2 s and 4.2 s (2.2×)" width="760"/>

<sub>Each run creates a workspace for a new branch with its dependencies installed, then removes it:<br/>`git worktree add` plus the repository's install against `vws create` and `vws remove`.<br/>Mean of 2 runs per repository on Apple Silicon with APFS; the vws template was built once beforehand.</sub>

</div>

| Repository | Create<br/><sub>without → with vws</sub> | Speed-up | Disk each workspace owns<br/><sub>without → with vws</sub> | Remove<br/><sub>without → with vws</sub> |
|---|---:|---:|---:|---:|
| Python API, venv (482 MB, 19k entries) | 17.2 s → **0.35 s** | **49×** | 520 MB → **0 MB** | 1.4 s → **0.03 s** |
| Next.js app, npm (600 MB, 41k entries) | 6.3 s → **0.72 s** | **9×** | 717 MB → **0 MB** | 4.5 s → **0.04 s** |
| pnpm monorepo, 1,021 tracked files (864 MB) | 4.7 s → **1.1 s** | **4.4×** | 6 MB → **0 MB** | 5.9 s → **0.04 s** |
| Large pnpm monorepo, 10,812 tracked files (995 MB, 113k entries) | 9.2 s → **4.2 s** | **2.2×** | 53 MB → **2 MB** | 12.8 s → **0.04 s** |

- **Why the speed-up varies:** vws create time is mostly the clone phase, about 15–40 µs per filesystem entry, which APFS serializes. It grows with the number of files, while an install costs whatever the package manager costs. The more an install does per file, the bigger the win.
- **Disk:** npm and pip copy packages into every worktree, so each plain worktree owns its full dependency size; a vws workspace owns none of it. pnpm on APFS already clones from its store, so there the win is time.
- **First `git status`:** the index is adopted from the template, not rebuilt. In the large monorepo all 10,812 entries were reused with no re-hashing, and the first `git status` took 0.37 s instead of 0.72 s.
- **One-off cost:** building the template runs the install once and takes a little longer than one plain worktree (6.4–17.5 s in these repositories). After that, only a change to a setup input reruns a step; with `vws daemon --background-refresh` that happens in the background.
- **Where a virtual filesystem starts to pay:** in repositories with hundreds of thousands of entries in `node_modules`, the clone phase reaches several seconds. That is the measured trigger for virtual-filesystem work, which is deferred until a repository needs it.

## Crates

| Crate | Role |
|---|---|
| `vws-storage` | APFS `clonefile` and Linux `FICLONE` (clone or fail), split parallel cloning, private-size accounting via `getattrlist(ATTR_CMNEXT_PRIVATESIZE)` on macOS and `FIEMAP` shared extents on Linux, parallel tree walk |
| `vws-index` | Git index reader (formats v2, v3, v4; SHA-1 and SHA-256; skip-hash) and writer (v2/v3), checked against real `git` in tests |
| `vws-git` | `git` CLI runner with timeouts, process-group kill and typed errors |
| `vws-store` | State in SQLite (`~/.vws/state.db`, WAL, schema migrations through `user_version`, operations log) |
| `vws-core` | Setup config, templates, workspace lifecycle, rollback, setup fingerprints, path fixups and locks |
| `vws-cli` | The `vws` binary (`--json` for automation) |

## Not yet supported

Sparse checkouts, split or sparse indexes, commits whose paths differ only by case (on a case-insensitive volume), nested initialized submodules when forking, Windows, and Linux filesystems without reflinks (such as ext4) are not supported yet. Where a request hits one of them, it fails with an explicit error instead of silently doing something else. Submodules work, but `vws create --submodules` lets Git clone their contents rather than sharing them.

## License

[MIT](LICENSE)
