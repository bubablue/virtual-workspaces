# virtual-workspaces (`vws`)

A Rust engine that creates Git workspaces for parallel agents without copying files. Every workspace is a standard linked Git worktree, so GitHub Desktop, VS Code and the `git` CLI see it as normal. Its files, including whatever the repository's setup installs (`node_modules`, a Python `.venv`, …), are copy-on-write clones of a clean template (APFS on macOS, btrfs or XFS on Linux), so they share disk blocks until someone edits them. vws knows no language or package manager: the repository's own config says what setup runs.

## How a workspace is made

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

## Usage

Install with `cargo install --locked --path crates/vws-cli` (one binary, SQLite included).

```sh
vws repo add ~/Projects/my-app
vws repo config my-app
vws template build my-app --fetch
vws template refresh my-app --fetch
vws create my-app feature/auth --json
vws list
vws inspect feature/auth
vws fork feature/auth feature/auth-try-2
vws remove feature/auth --delete-branch
vws gc
vws maintenance
vws repo remove my-app
vws recover --list
vws doctor
vws open feature/auth --app desktop
vws probe ~/Projects
vws usage ~/Projects/my-app.worktrees/feature-auth
```

`vws create` builds a missing template on demand. `--from <ref>` starts the workspace from a newer commit than the template. `--path` places it anywhere on the same volume. `--no-setup` reports changed steps as `stale` instead of rerunning them. `--detach --name <n>` creates a workspace with no branch (for reviews), `--no-track` skips upstream tracking, and `--run-hooks` runs the repository's `post-checkout` hook afterwards. `--refresh-after <commits>` first brings the template up to date when its base has moved that far or its setup inputs changed. `--seed-cache-from [<worktree>]` clones the build caches listed under `[caches]` from another worktree of the repository (your main checkout when no folder is given).

`vws template refresh` builds the next template version from a clone of the current one: it applies the commits in between and reruns only the setup steps whose inputs changed, so it costs about a clone rather than a full setup run.

### The daemon

`vws daemon` keeps an engine running and serves newline-delimited JSON on `$VWS_HOME/vws.sock`. While it runs, every `vws` command goes through it (`--no-daemon` runs in-process instead), requests on one repository run one at a time, and fingerprint commands are cached. Other programs can use the socket directly: send `{"id": 1, "method": "create", "params": {"repo": "/path/to/repo", "branch": "feature/x"}, "env": {…}}` and read `phase` events until the `result` or `error` line. `vws daemon --launchd-plist` prints a launchd agent that keeps it running (`--systemd-unit` prints a systemd user unit on Linux), the daemon deletes removed workspaces in the background, one at a time at low I/O priority, and it runs `git maintenance` on repositories registered with `--manage-maintenance` once they have been idle for 10 minutes (`--idle-maintenance-after`).

### Agents

`vws mcp` is a Model Context Protocol server on stdio with the tools `create`, `list`, `inspect`, `fork`, `remove` and `usage`. Add it to Claude Code with `claude mcp add vws -- vws mcp`.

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

The paths a step produces must be ignored by Git (`.gitignore` or `.git/info/exclude`). Secrets a step needs, such as registry tokens, come from the environment vws runs in.

## Measured (a pnpm monorepo, 1,021 tracked files, 864 MB with `node_modules`, Apple Silicon)

| | create | first `git status` | private disk | remove |
|---|---|---|---|---|
| `git worktree add` + `pnpm install` | 4.7–5.3 s | 0.07–0.21 s | 6 MB | 5.9–6.7 s |
| `vws create` | 1.0 s | 0.05–0.07 s | 0 MB | 0.05–0.07 s |

- **Index adoption:** all 1,021 entries were reused with no re-hashing.
- **What dominates create time:** the clone phase, about 15–40 µs per filesystem entry. APFS serializes it, so it grows with the number of files.
- **Where a virtual filesystem starts to pay:** in repositories with hundreds of thousands of entries in `node_modules`, the clone phase reaches several seconds. That is the measured trigger for virtual-filesystem work, which is deferred until a repository needs it.
- **Disk use:** pnpm on APFS already clones packages from its store, so the plain path also uses little private disk; the win there is time. Package managers that copy save the full size per workspace: on a Python repository, a plain worktree with its venv took 17 s and 520 MB of private disk, a vws workspace 0.35 s and 0 MB.

## Layout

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
