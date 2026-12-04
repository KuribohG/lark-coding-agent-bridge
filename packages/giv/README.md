# giv

Scalable, snapshot-first version control daemon, CitC-style FUSE thin workspaces, in-process 3-way merge/landing engine, 100% Git-compatible packfile bridge, and Tier-2 `git` CLI shim — designed for both high-concurrency multi-agent swarms and human daily coding on large C++/Rust/Python monorepos (including repos with Git submodules, tracked symlinks, and Git LFS such as `3fs-vnext`, `tlav`, and `hai-llm`).

Developed as a standalone Rust module (`packages/giv`) with zero runtime dependency on Node or the bridge and zero external crate additions (`--offline --locked`).

## Module Layout

```
packages/giv/src/
├── main.rs            # Multi-call entrypoint (`git` -> git_shim, else -> cli)
├── store.rs           # Pack-only Git SHA-1 object store (`pread`, zero loose objects, GC/compaction)
├── meta.rs            # Event-sourced refs/tags, ChangeIds, snapshots, stashes, op-log, atomic obs
├── admission.rs       # Tree & .gitattributes admission (allows symlinks, submodules, filter=lfs)
├── submodule.rs       # Read-only Git submodule mount-through registry (O(1) off when absent)
├── lfs.rs             # Transparent Git LFS clean/smudge & pure-Rust SHA-256 object store
├── merge.rs           # O(changed) subtree-sharing 3-way merge, conflict markers, blame, describe
├── ignore.rs          # Root + nested `.gitignore` & `<git>/info/exclude` matcher
├── workspace.rs       # Per-workspace overlay (`upper/` + `white.log` + `staged.json` + `conflicts.json`)
├── setbase.rs         # O(changed) base-pointer sync (`reset`/`keep`/`merge`) & overlay ops
├── fs.rs              # FUSE3 server (zero `.git`, hidden `.giv-ws`, LFS `pread`, submodule mount-through)
├── git_bridge.rs      # Bidirectional Git packfile import/export, tag import, remote mirror sync
├── exec.rs            # Hermetic execution over immutable `snap_id` (`daemon`/`fuse`/`materialize`)
├── daemon/
│   ├── mod.rs         # `givd` lifecycle, dual admin/worker socket auth, RPC dispatch, background GC
│   ├── ws_ops.rs      # Workspace, snapshot, commit, stage, restore, stash, merge, cherry-pick, resolve
│   ├── vcs_ops.rs     # Repo-wide ChangeId, graft, land, revert, ref, import/export/sync, compact
│   └── query_ops.rs   # Read-only diff, log, blame, describe, ls-files, ls-tree, cat-file, obs, stat
├── git_shim/
│   ├── mod.rs         # Multi-call `git` shim discovery, passthrough, and human vs agent write gating
│   ├── read.rs        # Read-only Git commands (shared by both agent and human workspaces)
│   └── write.rs       # Human-mode mutating Git commands (`marker.human == true` or `GIV_GIT_SHIM_MODE=human`)
└── cli/
    ├── mod.rs         # CLI dispatch, arg parsing, workspace auto-discovery & daemon auto-recovery
    ├── user.rs        # Human daily-coding CLI (`giv open`, `daemon`, `ws`, `branch`, `switch`, `stash`, ...)
    └── ops.rs         # Core repo, daemon server, snapshot, commit, land, exec, obs, and plumbing CLI
```

## Architecture

1. **Pack-Only Object Store (`src/store.rs`)**:
   - Uses exact Git SHA-1 canonical serialization (`blob`/`tree`/`commit`), so every commit and tree OID is 100% GitLab/GitHub-compatible.
   - All writes append sequentially into framed, zlib-compressed, CRC32-checked pack segments (`objects/seg-*.gseg` + `.gidx`) — **zero loose object files**.
   - Reads use `pread()` (never `mmap()`), avoiding stale-mmap corruption on 3FS/Weka, with `open_readonly()` + incremental `refresh()` for cross-node CitC readers, gradual LRU / 2-generation bounded caches (`trim_caches` on RSS watermark), and `compact [--gc] [--grace-secs <secs>]` with atomic `objects/manifest.json` generation switching.
   - Supports zero-copy onboarding over an immutable base Git repository (`--from-git`) or full self-contained copy (`--copy`).

2. **Stable `ChangeId`, Immutable `Snapshot`, Stash, Op Log & Observation Cache (`src/meta.rs`)**:
   - Every logical change has a stable `chg_<hex>` ID that survives rebases and landing replays (`Giv-Change-Id` trailer emitted in exported commits).
   - `ws_snap` freezes O(changed) workspace edits into a content-addressed `snap_<hex>` that can be mounted read-only or with a local scratch overlay (`scratch=true`) in milliseconds (`snap_mount`), materialized directly without a daemon (`giv materialize`), or executed via `giv exec`.
   - `giv stash push|list|pop|apply|drop` persists O(changed) stashes backed by pinned immutable snapshots (zero loose objects, GC-safe).
   - `obs_record` / `obs_query` attach build/test results directly to `(tree_oid, target)` via lock-free atomic per-record files under `meta/obs/`.
   - `op_log` + `undo` record and reverse ref movements safely; `givd` runs automatic background GC/checkpoint maintenance.

3. **CitC-Style FUSE3 Thin Workspaces, Submodules & Git LFS (`src/fs.rs`, `src/workspace.rs`, `src/submodule.rs`, `src/lfs.rs`)**:
   - **No `.git` directory, no Git index, no `index.lock`** inside workspaces.
   - Hidden lookup-only `.giv-ws` marker (omitted from `readdir`) lets `giv` and the `git` shim auto-discover the daemon socket, workspace mode (`human: bool`), and per-workspace 128-bit capability `token` (`ws_*`).
   - Least-privilege dual control sockets (`--control <admin.sock>` + `--worker-control <worker.sock>`): agent worker sockets stay strictly read-only/workspace-scoped and block all admin/daemon operations.
   - **Tracked symlinks (`120000`)**: read, edited, snapshotted, merged, and exported identically to Git.
   - **Read-only Git submodule mount-through (`160000`)**: lazily opens `<base_git>/modules/<name>` read-only (O(1) no-op on repos without `.gitmodules`), mounts submodule files transparently via FUSE while keeping untracked/build outputs (e.g. `src/storage/chunk_engine/target`) local in `upper/` across `ws_sync --mode reset` without corrupting parent `160000` entries.
   - **Transparent Git LFS (`filter=lfs`)**: O(1) no-op when `.gitattributes` has no `filter=lfs`; streams real binary content on FUSE `read` via `pread` (returning real byte size in `stat`), hashes & stores modified LFS files into `<repo>/lfs/objects/` with pure-Rust SHA-256 on snapshot/commit, and copies new objects to `<target_git>/lfs/objects/` on `export_git`.

4. **In-Process 3-Way Merge, Interactive Conflict Markers, Blame & Describe (`src/merge.rs`)**:
   - Subtree-sharing O(changed) 3-way tree + Myers line-level blob merge purely in memory (zero worktrees, zero `git` subprocess forks).
   - Agent `graft` / `land` keeps fast fail-on-conflict with zero extra overhead.
   - Human `giv merge` / `giv cherry-pick` / `giv sync --mode merge` / `giv stash pop` supports opt-in standard Git conflict markers (`<<<<<<<` / `=======` / `>>>>>>>`) written to `upper/` with persisted `conflicts.json` and guarded `giv resolve [--ours|--theirs]`.
   - In-process `giv blame` and `giv describe` (using batch-imported `refs/tags/*`) require zero real `.git` directory.

5. **Tier-2 `git` Compatibility Shim (`src/git_shim/`)**:
   - Multi-call binary (`git -> giv` on `PATH`, auto-maintained by `giv open` at `~/.local/share/giv/shim/git`): transparently `execvp`s real `/usr/bin/git` outside giv workspaces or inside nested `git init` test repos.
   - Read-only commands (`rev-parse`, `status`, `diff`, `ls-files`, `log`, `show`, `cat-file`, `ls-tree`, `merge-base`, `rev-list`, `check-ignore`, `symbolic-ref`, `branch`, `show-ref`, `for-each-ref`, `tag`, `describe`, `blame`, `config`, `archive`, `count-objects`, `grep`, `remote`) work in milliseconds in all workspaces.
   - **Agent workspaces** (`human: false`): keep one-shot `giv commit -m "..."` without staging, and mutating `git` commands remain strictly blocked with exit code 2.
   - **Human workspaces** (`human: true` or `GIV_GIT_SHIM_MODE=human`): full Git-aligned content-addressed staging (`MM`/`AM`/`AD` two-column status, separated `diff --cached` vs `diff`, strict staging on commit unless `-a` or paths given, interactive `$GIT_EDITOR`/`$VISUAL`/`$EDITOR` when `-m` omitted) and full mutating `git` commands (`add`, `commit`, `switch`, `checkout`, `restore`, `reset`, `branch`, `tag`, `stash`, `cherry-pick`, `merge`, `rebase`, `revert`, `clean`, `push`, `pull`, `fetch`, `mv`, `rm`) translated cleanly to `givd` RPCs.

## Human Daily-Coding Quickstart

```bash
# Put giv's git shim ahead of /usr/bin/git (created automatically by `giv open`):
export PATH="$HOME/.local/share/giv/shim:$PATH"

# Open any local Git repo (including 3fs-vnext with submodules & LFS):
# auto-initializes repo metadata, imports tags, starts/reuses a background givd,
# and prints the mounted human workspace path (defaults to /tmp/giv-mnt-$UID/...).
cd "$(giv open ~/3fs-vnext)"

# Manage daemon & multiple instant zero-copy workspaces on the same repo:
giv daemon status
giv ws create feat-ec --branch feat-ec
cd "$(giv ws path feat-ec)"

# Daily coding with standard `git` commands (or equivalent `giv` subcommands):
git status
git add src/foo.cc             # content-addressed O(changed) staging
git diff --cached              # HEAD vs staged blobs
git diff                       # staged index vs live working tree
git commit                     # launches $GIT_EDITOR / $VISUAL / $EDITOR / vi (or -m / -a)
git commit --amend             # edits message or amends with staged changes
git stash push -m "wip" && git stash pop
git rebase main                # clean replay or conflict markers -> git add -> --continue / --abort
git merge other                # writes <<<<<<< markers on conflict -> git add -> git commit
git revert HEAD~1              # workspace-scoped revert (or -n)
git clean -nd && git clean -fd # dry-run / clean untracked (protects staged files)
git remote -v
git push origin HEAD:refs/heads/feat-ec
```

Environment overrides for human daemon paths:
- `GIV_HOME` (default `$XDG_DATA_HOME/giv` or `~/.local/share/giv`): persistent slab repos, upper state, and `registry.json`.
- `GIV_MOUNT_ROOT` (default `/tmp/giv-mnt-$UID`): FUSE3 mount root (local tmpfs/ext4/hf3fs; avoids Weka non-root FUSE restriction).
- `GIV_SOCK_ROOT` (default `/tmp/giv-ctl-$UID`): short Unix control socket paths.

## Workflow Engine Integration (`isolation: "giv"`)

- Built automatically via `npm run build:native` (`native/build-giv.mjs`), installing `bin/giv` and the Tier-2 shim symlink `bin/giv-shim/git -> ../giv` (`GIV_BUILD=required|skip`, override runtime binary via `WORKFLOW_GIV_COMMAND`).
- Enabled in workflow scripts via `createWorkspace({ key, isolation: "giv", ... })`, `snapshotWorkspace({ key, workspace, label? })` + `createWorkspace({ key, snapshot })`, or `staff_swarm({ workspace: { isolation: "giv" }, ... })`.
- `packages/workflow-engine/src/engine/workspace-giv.ts` (`GivMounts`) manages per-repository `giv` FUSE mounts, separated `--control` / `--worker-control` sockets, automatic background GC/TTL maintenance, Landlock `worker_sandbox` allowlisting of only `worker.sock`, independent `workflow.giv_repo_directory`, crash auto-restart, worker `PATH` shim injection, fully in-process `givd` landing trains (0 loose objects in source `.git`), and automatic `GIV_REPO`/`GIV_SNAPSHOT_ID`/`GIV_TREE_OID` injection + lock-free observation recording.

## Build & Verify

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="/tmp/giv-build-$(id -u)"
cargo test --release --offline --locked
cargo build --release --offline --locked
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/smoke.sh
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/bench.sh /path/to/git-repo HEAD

# Bridge native build & workflow-engine integration tests:
node native/build-giv.mjs
npx vitest run packages/workflow-engine/tests/giv-workspaces.test.ts
```
