# giv

Scalable, snapshot-first version control daemon, CitC-style FUSE thin workspaces, in-process 3-way merge/landing engine, 100% GitLab-compatible packfile bridge, and Tier-2 `git` CLI shim for multi-agent workflows.

Developed as a standalone Rust module (`packages/giv`) matching the packaging conventions of `packages/workspace-fs`, with zero runtime dependency on Node or the bridge.

## Architecture (Tier 2)

1. **Pack-Only Object Store (`src/store.rs`)**:
   - Uses exact Git SHA-1 canonical serialization (`blob`/`tree`/`commit`), so every commit and tree OID is 100% GitLab-compatible.
   - All writes append sequentially into framed, zlib-compressed, CRC32-checked pack segments (`objects/seg-*.gseg` + `.gidx`) — **zero loose object files**.
   - Reads use `pread()` (never `mmap()`), avoiding stale-mmap corruption on 3FS/Weka, with `open_readonly()` + incremental `refresh()` for cross-node CitC readers, gradual LRU / 2-generation bounded in-memory `trees`/`sizes`/`commits`/`blobs`/`.gitignore` caches (`trim_caches` on RSS watermark), and `compact [--gc] [--grace-secs <secs>]` with atomic `objects/manifest.json` generation switching and grace-period deferred segment unlinking for safe cross-node compaction.
   - Supports zero-copy onboarding over an immutable base Git repository (`--from-git`) or full self-contained copy (`--copy`).

2. **Stable `ChangeId`, Immutable `Snapshot`, Op Log & Observation Cache (`src/meta.rs`)**:
   - Every logical change has a stable `chg_<hex>` ID that survives rebases and landing replays, linking revisions cleanly even when Git commit SHAs change (`Giv-Change-Id` trailer emitted in exported commits).
   - `ws_snap` freezes O(changed) workspace edits into a content-addressed `snap_<hex>` that can be mounted read-only or with a local scratch overlay (`scratch=true`) in milliseconds (`snap_mount`, including from cross-node `giv daemon --readonly` instances), materialized directly without a daemon (`giv materialize`), or executed with `giv exec --repo <repo> --snapshot <sid> [--daemon-socket <ro.sock>] [--mode auto|fuse|materialize] [--writable] [--cache-target <t>] [--skip-if-cached] -- <cmd...>`.
   - `obs_record` / `obs_query` attach build/test results directly to `(tree_oid, target)` via lock-free atomic per-record files under `meta/obs/<aa>/<tree_oid>/<obs_id>.json` (safe for concurrent remote HFAI/DSec nodes over 3FS/Weka without touching `events.jsonl`).
   - `op_log` + `undo` record and reverse ref movements safely; `giv compact --compact-meta [--prune-snapshots-older-than <secs>] [--keep-snapshots <n>]` prunes expired unpinned snapshots and atomically checkpoints `meta/events.jsonl` (detected cleanly by remote `--readonly` peers on `refresh()`). `givd` also runs an automatic background maintenance loop (`--gc-interval-secs`, `--snapshot-ttl-secs`, `--keep-snapshots`, `--compact-grace-secs`, `--auto-compact-segments`, `--auto-compact-events-mb`, `--max-rss-mb`).

3. **CitC-Style FUSE3 Thin Workspaces (`src/fs.rs`, `src/workspace.rs`, `src/setbase.rs`)**:
   - **No `.git` directory, no Git index, no `index.lock`** inside worker workspaces.
   - Hidden lookup-only `.giv-ws` marker (omitted from `readdir`) lets `giv` and the `git` shim discover the daemon socket and per-workspace 128-bit capability `token` (`ws_*`) automatically.
   - Least-privilege dual control sockets (`--control <admin.sock>` + `--worker-control <worker.sock>`): worker sockets enforce capability tokens, block all admin/daemon operations (`shutdown`, `ws_create`, `ws_remove`, `ws_sync`, `ws_list`, `land`, `revert`, `undo`, `compact`, `snap_materialize`, etc.), and prevent cross-workspace access.
   - Full `.gitignore` support across root, nested subdirectory `.gitignore` files (cached per `root_tree` with O(dirty dirs) overlay/whiteout updates), and `<base_git>/info/exclude`.
   - 128 KiB `blksize`, 2048 open-file LRU, 64 default FUSE threads, hf3fs `late_times` mtime settling (`GIV_LATE_TIMES` / auto-detected via `statfs`), crash-safe `pending.json` syncs, and O(changed) `ws_sync` with surgical kernel cache invalidation.

4. **In-Process 3-Way Merge, Batch Landing & GitLab Bridge (`src/merge.rs`, `src/git_bridge.rs`)**:
   - Subtree-sharing O(changed) 3-way tree + Myers line-level blob merge purely in memory (zero worktrees, zero `git` subprocess forks).
   - `land` stacks N changes atomically onto `main`, isolates conflicts per change, and advances `main` via CAS; `graft` replays linear commit ranges onto any target directly inside `giv`'s pack-only slab (0 loose objects, 0 `git merge-tree`/`commit-tree` subprocesses).
   - `export_git` emits a canonical Git Packfile v2 (`git index-pack --stdin`, 0 loose objects; supports `objects_only=true` for landing trains) and automatically imports/rebases if GitLab `main` advanced concurrently; `sync-remote` automates fetch/export/fast-forward push via a private `<repo>/git-mirror.git`.

5. **Tier-2 Lightweight `git` Compatibility Shim (`src/git_shim.rs`)**:
   - Multi-call binary: symlinking `git -> giv` ahead of `/usr/bin/git` on worker `PATH` intercepts read-only commands (`rev-parse`, `status`, `diff`, `ls-files` incl. `:(literal)`/`:/`, `log`, `show`, `cat-file`, `ls-tree`, `merge-base`, `rev-list`, `check-ignore`, `symbolic-ref`, `branch`, `show-ref`, `archive`, `count-objects`, `grep`, read-only `config`) and answers them via `givd` in milliseconds.
   - Blocks mutating `git` commands (`config <k> <v>`, `checkout`, `reset`, `rebase`, `commit`, `push`, `worktree`, etc.) with exit code 2 and actionable `giv` guidance.
   - Transparently `execvp`s real `/usr/bin/git` outside giv workspaces or inside nested test repos created with `git init`.

## Workflow Engine Integration (`isolation: "giv"`)

- Built automatically via `npm run build:native` (`native/build-giv.mjs`), installing `bin/giv` and the Tier-2 shim symlink `bin/giv-shim/git -> ../giv` (`GIV_BUILD=required|skip`, override runtime binary via `WORKFLOW_GIV_COMMAND`).
- Enabled in workflow scripts via `createWorkspace({ key, isolation: "giv", ... })`, `snapshotWorkspace({ key, workspace, label? })` + `createWorkspace({ key, snapshot })`, or `staff_swarm({ workspace: { isolation: "giv" }, ... })`.
- `packages/workflow-engine/src/engine/workspace-giv.ts` (`GivMounts`) manages per-repository `giv` FUSE mounts, separated `--control` / `--worker-control` sockets, automatic background GC/TTL maintenance, Landlock `worker_sandbox` allowlisting of only `worker.sock` (`givWritePaths`, keeping `admin.sock`, `repo.giv`, and `.git/objects` closed), independent `workflow.giv_repo_directory` (e.g. shared 3FS for `repo.giv` while `wsfs_state_directory` keeps local upper overlays), crash auto-restart, worker `PATH` shim injection, fully in-process `givd` landing trains (`graft` + internal `refs/giv/work/` pinning + single packfile `export_git objects_only=true` on land -> **0 loose objects in source `.git`**), and automatic `GIV_REPO`/`GIV_SNAPSHOT_ID`/`GIV_TREE_OID` injection + lock-free observation recording on `precheck`/`train`/`check`.

## Build & Verify

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="/tmp/giv-build-$(id -u)"
cargo test --release --offline
cargo build --release --offline
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/smoke.sh
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/bench.sh /path/to/git-repo HEAD

# Bridge native build & workflow-engine integration tests:
node native/build-giv.mjs
npx vitest run packages/workflow-engine/tests/giv-workspaces.test.ts
```
