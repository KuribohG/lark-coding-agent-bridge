# giv

[中文用户手册](../../docs/user-guide/giv.md)

Scalable, snapshot-first version control daemon, CitC-style FUSE thin workspaces, in-process 3-way merge/landing engine, 100% Git-compatible packfile bridge, and Tier-2 `git` CLI shim — designed for both high-concurrency multi-agent swarms and human daily coding on large C++/Rust/Python monorepos (including repos with Git submodules, tracked symlinks, and Git LFS such as `3fs-vnext`, `tlav`, and `hai-llm`).

Developed as a standalone Rust module (`packages/giv`) with zero runtime dependency on Node or the bridge and zero external crate additions (`--offline --locked`).

## Module Layout

```
packages/giv/src/
├── main.rs            # Multi-call entrypoint (`git`/`git.exe` -> git_shim, else -> cli)
├── sys.rs             # Cross-platform OS layer (`unix` + `windows`: offset IO, locks, MoveFileExW, \\?\ paths, Job Objects, IPC)
├── delta.rs           # Pure-Rust Git pack-delta binary encoder/decoder
├── store.rs           # Pack-only Git SHA-1 store (`pread`, delta compaction, disk-backed GIV2 fanout `.gidx`)
├── meta.rs            # Event-sourced refs/tags, stacked ChangeIds, snapshots, stashes, op-log, subset obs cache
├── path_index.rs      # Persistent path-inverted commit history index (`log --follow`, O(1)-skip `blame`)
├── admission.rs       # Tree & .gitattributes admission (allows symlinks, submodules, filter=lfs)
├── submodule.rs       # Read-only Git submodule mount-through registry (O(1) off when absent)
├── lfs.rs             # Transparent Git LFS clean/smudge & pure-Rust SHA-256 object store
├── merge.rs           # O(changed) subtree-sharing rename-aware 3-way merge, conflict markers, indexed blame, describe
├── ignore.rs          # Standard Git excludes and nested `.gitignore` matcher
├── workspace.rs       # Per-workspace overlay (`upper/`, `white.log`, `staged.json`, `conflicts.json`, `sparse.json`, `auto_snaps.json`)
├── setbase.rs         # O(changed) base-pointer sync (`reset`/`keep`/`merge`) & writeback-safe inode orphaning
├── setbase/install.rs # Shared file preflight, cleanup and durable installation during execution and replay
├── setbase/overlay.rs # Replay worktree edits with their index, conflicts and operation state
├── transaction.rs     # Match local installation plans to durable repository events
├── fs.rs              # FUSE3 server (writeback cache, lower dir rename, hard links, sparse views, virtual `.giv/` browser)
├── git_bridge.rs      # Bidirectional Git packfile import/export, tag import, remote mirror sync
├── exec.rs            # Hermetic execution over immutable `snap_id` (`daemon`/`fuse`/`materialize`)
├── sandbox.rs         # Zero-sudo execution sandbox (`env` whitelist + Linux Landlock v1..v4 FS + Seccomp-BPF IP deny)
├── tap.rs             # Universal TAP (`run`/`list`/`affected`/`suspects`/`bisect`/`watch`, build gating, trace-drift verify)
├── tap_index.rs       # String-interned `meta/tap-index.json`, inverted `path -> targets/builds` index, build-dir stamps & trace pruning
├── gc.rs              # Live and offline workspace roots for object GC and snapshot retention
├── daemon/
│   ├── mod.rs         # Cross-platform daemon facade (`rpc_call`, `MaintenanceConfig`, Unix/Windows dispatch)
│   ├── unix_server.rs # Unix `givd` FUSE3 server lifecycle, dual admin/worker socket auth, RPC dispatch, background GC
│   ├── ws_ops.rs      # Workspace, snapshot, commit, stage, restore, stash, merge, cherry-pick, resolve
│   ├── share.rs       # Exchange committed history through an offline GIV store
│   ├── rename.rs      # Branch rename recovery for attached workspaces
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

1. **Pack-Only Object Store with Delta Compression & Disk-Backed GIV2 Index (`src/store.rs`, `src/delta.rs`)**:
   - Uses exact Git SHA-1 canonical serialization (`blob`/`tree`/`commit`), so every commit and tree OID is 100% GitLab/GitHub-compatible.
   - All writes append sequentially into framed, zlib/delta-compressed (`FLAG_DELTA`), CRC32-checked pack segments (`objects/seg-*.gseg` + OID-sorted 256-bucket fanout `GIV2` `.gidx`) — **zero loose object files**, with bounded on-write & compaction sliding-window delta compression (GC-safe base reconstruction) and ~1.1 KiB RAM per sealed segment via `pread` binary search + 2-generation lookup cache.
   - Reads use `pread()` (never `mmap()`), avoiding stale-mmap corruption on 3FS/Weka, with `open_readonly()` + incremental `refresh()` for cross-node CitC readers, gradual LRU / 2-generation bounded caches (`trim_caches` on RSS watermark), and `compact [--gc] [--grace-secs <secs>]` with atomic `objects/manifest.json` generation switching.
   - Supports zero-copy onboarding over an immutable base Git repository (`--from-git`) or full self-contained copy (`--copy`).

2. **Stacked `ChangeId`, Auto-Snapshots, Time-Travel Rewind & Input-Subset Observation Cache (`src/meta.rs`, `src/path_index.rs`)**:
   - Every logical change has a stable `chg_<hex>` ID that survives rebases and landing replays (`Giv-Change-Id` trailer), with optional `parent_change_id` dependency links (`giv stack show|sync|reparent`, `giv land --stack`) supporting in-memory cascade rebase & atomic bottom-up stack landing.
   - Upgraded daemons preserve historical IDs in the message body and write one current `Giv-Change-Id` in the final Git trailer block. Upgraded TAP checks the recorded revision before relying on a trailer. For imported history without local records, it accepts a single `chg_` ID with 16 hexadecimal digits.
   - Automatic workspace safety snapshots (`auto_snaps.json`, pre-op + debounced periodic) + CitC time-travel `giv rewind` / `giv undo --workspace` restore both base commit and uncommitted `upper/` + `white.log`.
   - `obs_record` / `obs_query` and `giv exec --inputs <paths...>` attach build/test results either to `(tree_oid, target)` or fine-grained `(input_digest, target)` under `meta/obs-input/` (Merkle subtree OID hashing so unrelated edits still hit cache!).
   - Aggregated Constructive Trace index (`meta/tap-index.json`, `src/tap_index.rs`) + in-memory inverted `path -> targets/builds` index power O(1) unaffected-target cache hits (`index_cache`), `[[build]]` change gating (explicit `inputs`/`outputs` or zero-config FUSE trace + active build-dir stamps), `giv tap affected`, and Trace dependency pruning (`giv tap suspects`, pruned `giv tap bisect`, clustered `giv tap watch`, and suspect-guided landing-train bisects).
   - Persistent path-inverted commit history index (`meta/path_index.jsonl`) accelerates `log -- <path>`, `log --follow`, and `blame` across renames in O(1) per untouched commit.

3. **CitC-Style FUSE3 Thin Workspaces, Writeback Cache, Sparse Views & Virtual `.giv/` (`src/fs.rs`, `src/workspace.rs`, `src/submodule.rs`, `src/lfs.rs`)**:
   - **No `.git` directory, no Git index, no `index.lock`** inside workspaces; supports `FUSE_WRITEBACK_CACHE` (safe across `set_base` via per-file inode generation orphaning), lower-backed directory `rename` (zero `EXDEV`), hard links (`link()` with automatic copy-up), and workspace-level sparse client views (`giv sparse set|add|clear`).
   - Hidden lookup-only `.giv-ws` marker and read-only virtual `.giv/` browser (`.giv/base`, `.giv/modified`, `.giv/status`, `.giv/snapshots/<snap_id>/...` served directly from `ObjectStore` with zero disk copy).
   - Least-privilege dual control sockets (`--control <admin.sock>` + `--worker-control <worker.sock>`): agent worker sockets stay strictly read-only/workspace-scoped and block all admin/daemon operations.
   - **Tracked symlinks (`120000`)**: read, edited, snapshotted, merged, and exported identically to Git.
   - **Read-only Git submodule mount-through (`160000`)**: lazily opens `<base_git>/modules/<name>` read-only (O(1) no-op on repos without `.gitmodules`), mounts submodule files transparently via FUSE while keeping untracked/build outputs (e.g. `src/storage/chunk_engine/target`) local in `upper/` across `ws_sync --mode reset` without corrupting parent `160000` entries.
   - **Transparent Git LFS (`filter=lfs`)**: O(1) read-side check when root `.gitattributes` has no `filter=lfs`; streams real binary content on FUSE `read` via `pread` (returning real byte size in `stat`), hashes & stores modified LFS files into `<repo>/lfs/objects/` with pure-Rust SHA-256 on snapshot/commit, and verifies required payloads in `<target_git>/lfs/objects/` before publishing Git refs. Like Git LFS, export identifies pointer dependencies by blob contents even when the matching rules were omitted or changed before commit. Upgrade givd before exporting with the new CLI or Bridge. They require `export_git_v2` (or `sync_remote_v2` for remote sync) and never fall back to legacy publication. The upgraded daemon still accepts old clients and applies the same checks. Remote sync of LFS content requires Git LFS on PATH. GIV uploads the verified objects before pushing the Git ref and checks local file remotes on disk. For network remotes it relies on the LFS endpoint to acknowledge uploads.

4. **In-Process 3-Way Merge, Interactive Conflict Markers, Blame & Describe (`src/merge.rs`)**:
   - Subtree-sharing O(changed) 3-way tree + Myers line-level blob merge purely in memory (zero worktrees, zero `git` subprocess forks).
   - Path-level `.gitattributes` conflict resolution policies (`merge=union`, `merge=lww`, `merge=ours`, `merge=theirs`, plus `-merge`/`!merge` overrides), loaded strictly from the target (`ours`) tree with nested directory scoping and audit notices across `merge`, `rebase`, `cherry-pick`, `revert`, `land`, `graft`, `stack sync`, and `export-git`.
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

With the upgraded CLI and daemon, `giv daemon stop` waits up to 30 seconds after shutdown is accepted. On Linux it checks that the original process exited and the control socket, locks and mount were released. A query failure, rejected shutdown or timeout returns an error. Check `giv daemon status` before retrying. A raw `giv ctl shutdown` reply only acknowledges the request.

With the upgraded daemon, `giv ws remove NAME --abandon` records the open Change IDs before retiring the workspace. If a storage error requires recovery, stop writers and restart the same daemon version with the original repository and state directory. Keep any `workspace-remove-*.json` records intact. Writable startup checks which workspace survived and finishes abandoning only the recorded Changes of a removed workspace. Check the workspace list and Change states before retrying.

Upgrade the shim and daemon together before using Git writes. The shim checks daemon support before operations that depend on the new write semantics. Older daemons cannot interpret an index containing intent-to-add entries.

For `giv branch -d` and `git branch -d`, givd checks that the branch tip is merged into the current workspace HEAD. When using `giv --control`, specify `--ws` for this check. Use `-D` to delete without a merge check. Even forced deletion refuses a missing or checked-out branch. Upgrade the clients and daemon together. Administrative `ref_del` requests for local branches also need a workspace or explicit `force=true`.

The Git shim fetches from the linked base repository. Both `git fetch origin main` and `git fetch origin refs/heads/main` update `refs/remotes/origin/main`, leaving the local branch and workspace untouched. The shim accepts one source and rejects destination refspecs, including forced local updates.

The shim supports one push refspec to the configured origin. It rejects deletion, force and malformed refspecs. `git push origin HEAD:refs/heads/topic` publishes the workspace commit and refuses non-fast-forward updates. Detached HEAD requires an explicit destination. Use a named source to push a branch tip instead. For native `giv push` from a detached workspace, choose a source branch with `--ref`.

In a human workspace, `git add --dry-run` and `git commit --dry-run` preview workspace status without staging or committing. Use `git stash push -u` to include untracked files and `git stash pop --index` to restore the staged versions recorded by this release. If a branch update reports that publication succeeded but installation failed, follow [the recovery steps](#concurrent-commits-and-recovery) before retrying.

The Git shim accepts one merge target and rebases the current branch onto one upstream (optionally with `--onto <newbase>`). It rejects multiple merge targets and an explicit second rebase branch before contacting the daemon to change history. Switch to the intended branch first.

The daemon checks `git add` pathspecs, including glob and exclusion rules, before staging edits or clearing conflicts. An unmatched path aborts staging. As in Git, explicitly naming an ignored file alongside valid paths can stage the valid paths and still return an error. Check `git diff --cached` after a failure.

`git add -u` follows Git 2.45 and later. Each positive pathspec must match a file in the index. If you stage a deletion and then recreate the file, `git add -u` and `git commit -a` leave the replacement untracked. Use `git add -- path` to include it.

`git commit -- paths` selects names from both HEAD and the index, including staged deletions. It commits the current working copy of each selected file. If a selected file has become a directory, the command stops before publishing a commit. Stage the intended children and use a normal staged commit for that transition. Upgrade the shim and daemon together before using path-limited commits.

`git restore .` and `git checkout -- .` restore tracked files from the index and leave untracked files alone. `git restore --source=HEAD -- path` updates only the working copy. Add `--staged --worktree` to update both copies. The native `giv restore` command can also discard an explicitly named untracked file. Upgrade the shim and daemon together to use the new Git restore operation.

`git clean` skips nested checkouts with a `.git` directory or gitfile unless given two force flags. Preview the matching paths with `git clean -nd`. If cleanup reports an I/O error, some earlier paths may already have changed. Check `git status`, `git diff` and `git diff --cached` before retrying. A failed cleanup keeps the files it could not remove visible.

Upgrade the shim and daemon together for `git check-ignore`. The shim requires query support from the daemon to distinguish indexed paths from ignored files. Use `--no-index` to query rules even for tracked files, and `-v` to show the matching source, line and pattern (including negations). Input path spelling is preserved in the output.

Upgrade the CLI, shim and daemon together for clean. The new clients use a separate clean operation so an older daemon cannot delete files with incomplete ignore rules. The daemon reads Git configuration from its own environment and the backing Git repository (if any). For linked worktrees it uses the shared repository config and the selected worktree's optional `config.worktree` when enabled. Branch-conditional includes follow the backing worktree's current HEAD. The daemon loads `core.excludesFile` or the default XDG Git ignore file, then the backing repository's `info/exclude`, then visible `.gitignore` files. A rule file larger than 4 MiB stops the operation, including preview. Use an absolute configured path for a standalone copied repository. As in Git, `git clean -x` keeps command-line `-e` rules active and `git clean -X` **deletes** ignored files, including matches added by `-e`. Preview with the same options and `-n` first.

Environment overrides for human daemon paths:
- `GIV_HOME` (default `$XDG_DATA_HOME/giv` or `~/.local/share/giv`): persistent slab repos, upper state, and `registry.json`.
- `GIV_MOUNT_ROOT` (default `/tmp/giv-mnt-$UID`): FUSE3 mount root (local tmpfs/ext4/hf3fs; avoids Weka non-root FUSE restriction).
- `GIV_SOCK_ROOT` (default `/tmp/giv-ctl-$UID`): short Unix control socket paths.

## Workflow Engine Integration (`isolation: "giv"`)

- Built automatically via `npm run build:native` (`native/build-giv.mjs`), installing `bin/giv` and the Tier-2 shim symlink `bin/giv-shim/git -> ../giv` (`GIV_BUILD=required|skip`, override runtime binary via `WORKFLOW_GIV_COMMAND`).
- Enabled in workflow scripts via `createWorkspace({ key, isolation: "giv", ... })`, `snapshotWorkspace({ key, workspace, label? })` + `createWorkspace({ key, snapshot })`, or `staff_swarm({ workspace: { isolation: "giv" }, ... })`.
- `packages/workflow-engine/src/engine/workspace-giv.ts` (`GivMounts`) manages per-repository `giv` FUSE mounts, separated `--control` / `--worker-control` sockets, automatic background GC/TTL maintenance, Landlock `worker_sandbox` allowlisting of only `worker.sock`, independent `workflow.giv_repo_directory`, crash auto-restart, worker `PATH` shim injection, fully in-process `givd` landing trains (0 loose objects in source `.git`), and automatic `GIV_REPO`/`GIV_SNAPSHOT_ID`/`GIV_TREE_OID` injection + lock-free observation recording.

### Agent commits and history checks

Run `giv status`, review `giv diff`, then run `giv commit -m "message"`. This stages edits automatically. `giv commit` rejects `--dry-run`. Use `giv status` and `giv diff` for a preview. Worker sockets deny separate staging and synchronization. After a timeout or reconnect, inspect `git rev-parse HEAD`, `git log -1` and `giv status` before retrying a commit. A denied operation requires a different command.

A worker's detached HEAD advances independently of `main`. The workflow supplies `GIV_WORKSPACE_BASE` to workers and `GIV_LANDING_REF` when landing is configured. Precheck and train commands get a pinned `GIV_LANDING_BASE` even before the first result ref exists. Use the merge base with that commit for change checks. Treat an unresolved baseline as an error. The shim and daemon should be upgraded together. The shim rejects responses from older daemons for queries that require Git path filtering.

Object queries include `ls-tree -rlz`, `cat-file blob`, `--batch`, `--batch-check` (objectname, objecttype, objectsize), and `rev-parse REV:path`. Batch consumers should verify each header, payload length, delimiter, record count and exit status. Missing objects have an explicit `missing` record. The shim implements a subset of Git. In particular, `rev-parse --git-path` returns workspace-local virtual paths for HEAD and operation-marker probes.

### Concurrent commits and recovery

When sync, reset, restore or clean needs a pre-operation snapshot, a failure to save it stops the operation. Fix the storage error before retrying. Snapshots omit ignored files, so keep a separate copy of any ignored data you need.

By default, a commit advances an attached branch only if its tip still matches the workspace base. A competing commit or branch deletion causes a nonzero exit. Review `git diff --cached` and `git diff` before retrying. If the branch still exists, run `giv sync --mode keep` to bring in non-overlapping changes. With no explicit target, sync uses the attached branch or the configured default ref for a detached workspace. Check the exit status and resolve conflicts before committing. Creating an existing branch or lightweight tag requires an explicit force option.

Use `giv commit --auto-merge -m "message"` to replay changes on a newer tip of the same branch. Each successful publication creates one commit with that tip as parent. The daemon checks the original base is still an ancestor, checks both tree diffs and rechecks live edits before publishing. Overlapping paths, file/descendant collisions and changes to merge policy files such as `.gitattributes` require manual review when the tip moves. A concurrent reset, deletion or ordinary commit can still cause the final compare-and-swap to fail. The Git shim keeps its default behavior.

To separate capture from publication, flush your edits, run `giv snap` and save `snapshot.id` from its JSON output. Continue editing, then run `giv commit --snapshot ID -m "message"` with optional `--auto-merge`. The snapshot must still exist, have a materialized tree, and match the workspace, base commit and base tree. This commits the captured workspace including untracked, non-ignored files. It requires an empty staging area. Later changes remain in the worktree. Finish any merge, cherry-pick or rebase first. Neither new mode supports amend. Upgrade both daemon and CLI before using these options.

Capture briefly excludes FUSE mutations while reading the overlay. For up to 4,096 ordinary files totaling at most 32 MiB per capture, hashing and storage encoding can run after releasing the workspace gate. Larger captures can still do work under the gate. The final installation also needs exclusive access.

If the error identifies a published commit, record its OID and any change ID. Check `giv ctl --control SOCKET ws_list`. A workspace with `recovery_required` rejects writes while its installation is incomplete. Stop writers, preserve local edits, fix the storage error and restart the same daemon version with the same repo and state directory. Check `git rev-parse HEAD`, the branch tip, `git diff --cached` and `git diff` before resuming. Repeating a commit or hard reset can duplicate work or discard edits.

On restart, givd can finish the original workspace installation even if a different workspace advanced the same branch. It never republishes the commit or moves the branch back. If givd reports an `unconfirmed legacy publication`, the old writer left no proof of publication. The daemon keeps the local files and index. Compare both histories and reconcile edits before retrying.

An interrupted sync, branch switch, `merge --abort`, `cherry-pick --abort` or `rebase --abort` can also leave a pending installation. Restart the same version to finish applying the base, branch attachment and index cleanup. Hard reset and abort record staged additions to remove during replay, even if the index was already cleared. Unrelated untracked files survive.

The daemon also records worktree edits together with the relevant index, conflicts and operation state for merge, cherry-pick and revert conflicts or `--no-commit`, a rebase paused on conflicts, sync merge conflicts, stash push/apply/pop and full or partial rewind. If installation fails, stop writers, fix the storage error and restart the same version with the original repo and state directory. Older binaries cannot replay these records. Upgrade the daemon and maintenance tools together.

For `git restore`, `giv restore`, `giv resolve` and conflict resolution with `git add`, givd records the selected changes before replacing files or updating the index and conflict list. A rejected preflight leaves the selection untouched. A later I/O failure can leave some changes visible and block further writes. After fixing storage and restarting, check `git ls-files -u`, `git diff --cached` and `git diff` before retrying. The daemon can finish the original operation on restart.

Recovery checks the file objects before installation and reads each file as needed. Memory still depends on the largest file, the object cache and the number of paths. The daemon checks directory syncs for the journal and the installed edits before advancing the recovery generation. Keep matched backups and verify storage durability on your target filesystem.

Before publishing a reset or commit, givd checks access to the directories where it plans to remove files or prune empty directories. If the preflight reports `cannot edit directory`, fix the permissions through the mount and retry. A later removal or sync error can leave a pending installation. Restart the upgraded writer after fixing storage. It uses the saved parent directories to finish cleanup and syncs them even when the removed files are already gone. Keep the same version through recovery.

With a workspace selected, `stash apply`, `pop` and `drop` resolve the default entry, numeric positions and `stash@{N}` against that workspace's list. An empty list or an out-of-range position fails. An explicit GIV stash ID (`stash_...`) still selects that record across workspaces.

A path-limited `git stash push -- PATHS` saves the complete index. Its saved worktree includes the selected working files and the staged versions outside the selection; later unstaged edits outside the selection remain local. Selected paths are rolled back, including necessary changes to conflicting parent entries in the index. Unselected child data is preserved. `apply/pop --index` checks the saved index before changing files and retains the stash on an index conflict. An already-matching index is recognized by its entire tree, not by individual matching paths. When a saved tracked parent blocks untracked descendants, apply/pop reports failure and keeps the stash, including those descendants. Path-limited `--keep-index` can report an unmatched saved-index path after saving the stash and cleaning the selected files, as Git does. Older stash records remain readable, but upgrading cannot recover content an older writer omitted from a path-limited stash.

When both sides rename `a` to different paths `b` and `c`, the upgraded daemon records `DD a`, `AU b` and `UA c`. Use `giv resolve --ours a` to keep `b` or `giv resolve --theirs a` to keep `c`. Naming either destination explicitly also selects the whole unresolved rename, even across directories. If you edited either destination, resolve it explicitly. A collision with another path can stop the merge before installation. For a rename conflict recorded only at the old name by an older daemon, save any manual edits, abort and retry on the upgraded daemon.

Unresolved index stages count as changes in `git diff --cached`, including `--quiet`, path filters and the `U` diff filter. Unstaged queries retain the unmerged indication even when the working file matches stage 2. Use `git ls-files -u` to inspect the stages. Resolving a conflict removes the `U` entry from cached queries. Conflict patch output uses an unmerged marker and per-path unified diffs; Git's combined `diff --cc` patch format is not implemented.

Stash application merges against the current index and preserves unrelated unstaged edits. It refuses before publication when checkout would overwrite local changes. With the upgraded daemon, `--index` can apply a saved text delta to a changed index using intact three-line patch context, including uniquely located offsets. All hunks are checked before publication. Changed or ambiguous context, binary deltas against changed contents, and unsupported type changes refuse without changing HEAD, index, worktree or stash. Repeated context may be refused even where Git chooses a location. This conservative placement rule protects local data. A plain `stash apply` can be used to merge the working version while keeping the stash for explicit staging.

Some protective refusals intentionally differ from native Git: worktree-only restore of an intent-to-add entry preserves its local bytes, and clean preserves a recreated file whose deletion is staged. In the upgraded shim, unmatched `git add` paths return 128 before staging any path. Stashing live intent-to-add entries preserves all state: explicit `stash push/save` returns 128, while implicit `stash` (including option-only forms) returns 1, matching Git 2.56.1. A deleted intent-to-add entry has no working bytes to save: stash omits it from the saved tree and removes it from the selected index, including with `--keep-index`. Selecting only deleted intent-to-add paths can save the stash and then report 128 because there is no cleanup patch, as Git does; inspect the retained stash before retrying. Ignored add paths still return 1 and can stage other selected paths. Upgrade the shim and daemon together; older shims may return 1 for fatal path or stash errors. Diagnostic wording is not a compatibility guarantee.

With the upgraded shim and daemon, `stash apply/pop/drop` reject extra positional arguments with 128 before sending a mutating request. Quiet options and `--` do not bypass this check. Missing or invalid stash references and unresolved `restore --source` revisions return 128; ordinary restore path errors and the protective intent-to-add refusal remain 1. Real stash merge conflicts also remain 1 and retain the stash. An overflowing numeric stash selector is rejected with 128 without mutation, even where Git 2.56.1 interprets it as the newest entry. Upgrade both components for reference error classification: older daemons do not send the optional RPC error code, and older shims still report these lookup failures as 1. The RPC response retains `ok: false` and the original error text, so older clients continue to see failure.

For a whole-workspace `git stash push --keep-index` with every file staged for deletion, the shim follows Git 2.56. It leaves HEAD's files in the worktree and index. The stash still records the deletions for `git stash pop --index`.

If a staged addition is a file but the saved worktree contains a directory at the same path, use `git stash pop --index` to restore both versions. A plain pop stops before applying edits and keeps the stash. You can also use `git stash apply` to restore only the working copy and retain the stash.

After an interrupted or failed `stash pop`, inspect `git stash list`, the index and the worktree before retrying. A clean pop removes the selected stash by ID after applying the edits. Conflicts keep the stash. Use `git ls-files -s` to inspect the full index or `git ls-files -u` for just the conflict stages. If restoring untracked files from `stash push -u` would overwrite local files, those files are preserved and the stash is kept. Other edits may already have been applied. Retrying by position can apply a different entry.

When `rebase --continue` or `rebase --skip` installs a resolved or skipped commit, its progress is saved with the index cleanup. After a restart, inspect HEAD and local edits. If the rebase is still in progress with no unresolved conflicts, use `git rebase --continue` to finish the remaining work. Before downgrading, follow [the backup instructions](#upgrading-persistent-workspaces) and restore a matched pre-upgrade repo and state directory.

Garbage collection retains the commit, tree and staged files needed for a pending installation. If givd cannot read the required recovery record, object collection stops. Repair the underlying storage or restore a matched backup before retrying maintenance.

On Linux, new names must be valid UTF-8. Inaccessible upper files abort status and snapshot capture. If a kernel writeback error is reported, verify the affected bytes against a known good copy and rewrite any lost changes. The daemon retains the first such error in memory until a commit attempt reports it. Finish writing and check fsync results before committing. The daemon does not provide a barrier against concurrent writers or a power-loss guarantee.

Upgrade the daemon and CLI together. Git path queries require protocol version 2. The shim supports recursive `diff-tree` with a revision pair or one full commit ID per line on `--stdin`. Unsupported forms can return a nonzero exit. A long-lived `cat-file --batch-check` resolves symbolic names for each request.

### Sharing committed history across hosts

Give each writable daemon its own repository, mount and state directory. Initialize a separate self-contained GIV repository once on a trusted shared filesystem. All participating hosts need coherent cross-host `flock`, atomic rename, durable sync and close-to-open visibility. Keep this shared repository offline between exchanges. Only the admin socket of a writable daemon accepts these operations.

```sh
# Once, from the same seed history as the local repositories
giv init --from-git /path/to/seed --ref main --copy /shared/team.giv

# In each local human workspace after committing
giv share push --store /shared/team.giv --branch main --auto-merge
giv share pull --store /shared/team.giv --branch main
git merge --ff-only refs/remotes/shared/main
```

Push sends the committed workspace HEAD. A fast-forward or an already incorporated commit succeeds by default. With `--auto-merge`, divergent work with one merge base and disjoint paths produces a two-parent Git commit. On conflict the shared ref stays unchanged. Pull updates the local tracking ref only. Inspect the returned `tip`, then fast-forward explicitly using the GIV Git shim. A retry of the same published commit is safe. Inspect the shared tip after a timeout before making another commit.

Peers serialize transfers through a shared file lock and acquire the repository writer lock. The exchange copies missing Git objects, checks their Git identities and syncs the object store before publishing a ref. It assumes healthy existing repositories. Workspace state, change ledgers, submodule repositories and external Git LFS payloads remain local. Arrange separate distribution of those payloads when needed. This mode has a single writer at the shared store and relies on the filesystem for coordination and availability.

### Large file updates

For versions of the same regular Git blob larger than 4 MiB and up to 256 MiB, GIV can reuse aligned 64 KiB blocks from the base. Small overwrites store copy instructions and changed bytes in the existing Git delta format. Deltas exceeding one eighth of the file or 1 MiB, and excessively deep chains, fall back to a full record. Compaction flattens a delta when its base is collected. Shared stores can reuse a delta if they already have its base.

FUSE can read a requested window directly from raw records and these aligned deltas. A zlib stream or external Git base can require full decompression. First write to a lower file still performs copy-up, and computing the canonical Git object ID still reads the complete logical content. Reuse is per base version. There is no repository-wide chunk index.

### Missing workspace directories

Keep `--state` private to givd. If a live workspace loses its `upper/` directory, run `giv status` inside that workspace. The running daemon can recreate the directory tree when its in-memory index shows that no files were lost. Creating a file or copying a tracked file up for editing also triggers this check. This preserves the workspace identity, base and deletion records. Recreated directories use default permissions.

If givd reports lost upper files, stop writing and recover the affected workspace from a matched backup. Cached reads can still return old bytes. Moving or replacing `upper/` does not count as a deletion. On Linux, givd checks the original open directory directly, including on filesystems where the link count cannot identify a removed directory. A missing persistent `upper/` still stops startup. Upgraded writable workspaces also keep an append-only `upper-inventory.jsonl`: if a recorded file or symlink disappears, including through a lost child directory, restart stops instead of exposing the old lower contents as clean. Restore the missing data from a matched backup before restarting. The inventory detects missing names; it is not a content backup or checksum. Normal file writes still require the usual `fsync` contract for power-loss durability.

Writable workspace clones are built in scratch storage and published after copying the selected files and metadata. An unreadable or missing source file aborts the clone. The daemon applies directory permissions after copying their contents, so a read-only directory can contain edits. An interrupted copy in scratch storage is discarded on restart.

A namespace mutation records permission to remove or move only its selected names. Recovery checks every other recorded name, accepts the old or new layout of an interrupted atomic rename, then checkpoints the observed namespace. A failed inventory or rename-directory sync blocks further writes in that workspace until restart. A complete malformed inventory record or a missing inventory in an upgraded workspace stops startup; an incomplete final record is repaired under the state lock. An older workspace without the inventory flag is imported once from its existing upper tree, which cannot retrospectively detect files lost before the upgrade.

Copy-up syncs file data and mode before publishing an upper inode, including the dirfd path for names exceeding PATH_MAX. This prevents a durable directory entry from shadowing committed data with an empty file after a power cut.

Workspace creation and clone prepare metadata, file data and directories under the owned scratch root, establish branch references, then publish a complete directory. A failed sync after publication retains a fenced table entry so neither its name nor branch can be reused before recovery. Unacknowledged creation can leave an unused branch or a complete workspace, but never a partial published workspace.

Clean uses one selection and preflight plan under the workspace gate. Dry-run and execution select the same names. An I/O failure after some deletions leaves those deletions visible; it does not replay the original selection on restart, because new files at those names belong to the user. Open file descriptors retain ordinary unlink behavior, including read, write and fsync after successful clean. On backing filesystems without atomic exchange, GIV holds an exclusive workspace gate and journals the two inode identities before moving either name. The kept inode lives beside upper/, outside disposable temporary-file cleanup. Startup completes this journal before scanning files; missing data or a mismatched inode stops recovery. Every intermediate rename syncs both parents, and failed journal or directory syncs fence writes.

The inventory syncs the parent directories and its log when a file first enters upper, and records deletion and rename intents. Repeated writes to an already recorded file do not add inventory syncs. Checkpoint cost scales with the number of upper files; compaction occurs after more than `2 * files + 1024` records. Many tiny creates/deletes on high-latency backing storage can therefore be slower. Measure the intended storage and workload before making throughput claims.

### Garbage collection and snapshot retention

Prefer `giv compact --control "$CONTROL" --gc --keep-snapshots 256` on the writable daemon. Offline, stop the daemon and use `giv compact --repo "$REPO" --state "$STATE" --gc --keep-snapshots 256`. Supply the same state directory as the writable daemon. The repository alone cannot locate a separate index or identify every state directory. Keep one persistent writable state directory per repository. Only use `--no-workspaces` for a store without persistent workspaces, such as an offline exchange store. A plain `--compact-meta` checkpoint without GC or snapshot pruning still works with just `--repo`.

Workspace bases, staged blobs, conflicts, pending installations and in-progress merge, cherry-pick and rebase records contribute GC roots. A mounted snapshot and entries in the workspace safety history survive pruning, including `--keep-snapshots 0`. An unreadable recovery record stops object GC. If an older run already removed a staged blob, restore the index and objects from a matched backup or explicitly stage the intended version again. Re-staging replaces the old selection with current file contents.

### Repository journal recovery

The repository writer takes the object-store lock before changing configuration or repairing journals. A second writable process should exit with a lock error. Direct commands to the running daemon with `--control` where supported.

`giv init` refuses to replace an initialized repository. Use `giv import-git` for later imports. Renaming the default branch also moves the repository default. If a branch rename is interrupted after its ref update, restart the upgraded writer with the same repository and state. It uses `ref_rename.json` to finish updating attached workspaces before mounting. Preserve this file until recovery completes. Upgrade peers together so they can follow changes to the default branch.

A directory sync error can leave a new `config.json` or object manifest visible even though initialization or compaction returned an error. Preserve the repository, fix the storage error and reopen it. Check the configured Git baseline and imported refs before resuming an interrupted import. Compaction keeps previous segments until the new manifest is synced, including with zero grace.

If a metadata checkpoint or a failed append rollback reports uncertain durability, readers may already see the new state. The writer blocks publication and garbage collection, and rejects metadata queries if it cannot identify the visible state. Fix the storage error and restart the writer before publishing changes or collecting objects. The writer syncs the recovered journal directory before accepting new writes.

New multi-event writes to `meta/events.jsonl` include a position and a count on each line. Recovery and read-only refresh wait for the entire batch before applying a branch rename or a combined snapshot, change and ref update. Older unmarked events remain readable as individual records. Upgrade readers and writers together to get batch recovery. Previously interrupted unmarked batches cannot be reconstructed automatically.

Readers briefly take a shared file lock to sample each journal length. Writers hold an exclusive lock through append, sync and any rollback. Upgrade both sides and use a filesystem with coherent cross-host file locks to prevent a peer from caching a failed append after an equal-length retry.

After the first revision of a Change, commits, amends and stack syncs append only the new revision. Replay checks the previous commit and revision number before applying the batch. Existing full Change records remain readable. Older binaries cannot read `append_revision` events, so upgrade readers, writers and offline tools together before resuming writes.

Upgrading leaves existing journal bytes in place. For a large legacy journal, allow time for a full replay. After taking a matched backup and stopping the writer, run `giv compact --repo "$REPO" --compact-meta` to write a checkpoint with one full record per retained Change. Restart and verify revision histories and branch tips before resuming work.

For operations that also change a persistent workspace, givd first saves a local plan. The repository batch contains a receipt with a unique transaction ID and a digest of the plan. A metadata checkpoint preserves outstanding receipts. The writable daemon checks the plan against its receipt before finishing installation. A mismatched digest, a missing receipt for a confirmed transaction, or simultaneous `prepared.json` and `pending.json` files stops writable startup. Preserve the files and restore a matching repository and state backup if needed. Use the upgraded binary for offline maintenance too.

`giv land` publishes the target ref and all successfully landed Change records in one batch. Review the returned conflicts for skipped changes. With the upgraded daemon, `giv land --stack` stops at the first conflict and leaves the whole stack open. Its dry run also reports no partial landing. `giv stack sync` publishes one Change at a time. A competing branch update can stop that step while earlier steps remain published. A dirty workspace stays on its current base and the result reports `synced_workspace: false`. Check the stack and workspace state before retrying.

Writable startup truncates an unterminated tail or an incomplete final batch. A malformed complete record in `events.jsonl` or `ops.jsonl` stops loading and reports a byte offset. Preserve the original files, stop writers and inspect a copy before recovering from a matched backup. Never truncate the log at an error offset without checking for valid history after it. After an uncertain write or failed rollback, compare the branch, workspace and operation history before retrying.

### Upgrading persistent workspaces

1. Stop writers and cleanly shut down givd. Back up the repo and its `--state` directory together. Keep the pair for rollback. Older binaries cannot safely replay the new installation records or interpret deletion records for filenames containing newlines. Previously misrecorded deletions require comparison with a known good copy.
2. Assign each running daemon a separate `--state` directory, including `--readonly` instances. New scratch workspaces live under `.giv-scratch-v1` and are disposable on restart. Keep persistent workspaces under `ws/`.
3. Start the upgraded daemon and verify the workspace list, branch tips, staged changes and local files before enabling writers. If any persistent workspace has missing or invalid required metadata, writable startup stops for the entire state directory. Inspect the reported path offline. Older versions also put scratch directories under `ws/`. Move an entry aside only after backing it up and verifying that it is disposable. Restore damaged persistent state from the matched backup. Never clear `ws/` or manually delete recovery records to force startup.

### Many builds on one mount

Each workspace needs a private build directory on a writable filesystem outside the mount. With a worker-specific TMPDIR, use `cmake -S . -B "$TMPDIR/build" -G Ninja`. On incremental builds let Ninja check its CMake inputs and configured globs. Avoid recursive timestamp scans over the whole mount.

For Linux builds that can use relative source paths, the optional [ccache launcher](contrib/giv-ccache.sh) coalesces simultaneous cold compiles. Set a shared, trusted `CCACHE_DIR` on a filesystem supporting flock. Configure the launcher once, with no other compiler wrapper:

```bash
cmake -S . -B "$TMPDIR/build" -G Ninja \
  "-DCMAKE_CXX_COMPILER_LAUNCHER=/path/to/giv-ccache.sh;$PWD;ccache"
cmake --build "$TMPDIR/build" -j 4
```

It uses a local `.giv-src` symlink, which affects source spellings in diagnostics, depfiles and `__FILE__`. Identical basenames share a lock. Each invocation still checks its own inputs through ccache. Build outputs stay private. Run `bash tests/ccache.sh` to verify reuse and header invalidation.

`giv ctl --control SOCKET stat` exposes cumulative `fuse_io.write` and `fuse_io.fsync` for operations reaching the upper file. Compare successive samples of calls, successful write bytes, workspace entry/gate wait, file resolution and backend time (nanoseconds). `max_ns` is the maximum total callback time and `ge_100ms` counts slow operations. Kernel dirty throttling, queueing before callback dispatch and the writeback drain before FSYNC are outside these timers. One shared connection serves all workspaces. For controlled comparisons, set `GIV_WRITEBACK=0` or `GIV_MAX_BACKGROUND` (2–1024, default 16, congestion at three quarters) before starting a separate daemon. Keep fsync enabled.

## Build & Verify

```bash
export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_TARGET_DIR="/tmp/giv-build-$(id -u)"
cargo test --offline --locked -j 6
cargo test --release --offline --locked -j 6
cargo build --release --offline --locked -j 6
cargo clippy --all-targets --offline --locked -j 6
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/smoke.sh

# Linux with /dev/fuse, fusermount3, native Git, strace and a mountable local TMPDIR
for copy in 0 1; do
  for wb in 0 1; do
    GIV="$CARGO_TARGET_DIR/release/giv" GIV_TEST_COPY="$copy" GIV_WRITEBACK="$wb" python3 tests/reliability.py || exit 1
  done
done
for wb in 0 1; do
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/sequences.py || exit 1
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/transactions.py || exit 1
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/replay_io.py || exit 1
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/maintenance.py || exit 1
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/chaos.py --rounds 3 --seed "$((17 + wb))" || exit 1
  GIV="$CARGO_TARGET_DIR/release/giv" GIV_WRITEBACK="$wb" python3 tests/durability.py --rounds 25 --writers 8 || exit 1
done
GIV="$CARGO_TARGET_DIR/release/giv" bash tests/bench.sh /path/to/git-repo HEAD

# Bridge native build & workflow-engine integration tests:
node native/build-giv.mjs
npx vitest run packages/workflow-engine/tests/giv-workspaces.test.ts
```

The Linux chaos test runs independent workspaces against disposable native Git copies. It rotates through killing the test daemon during concurrent writes, blocking a workspace metadata installation and limiting file size to inject short writes. Some rounds compact the stopped repository before recovery. A successful command must survive restart. A command with a lost reply must leave either the complete old state or the complete new state. The test checks file contents and modes, symlink targets, index entries, committed trees, branch tips and stash recovery, then makes a new commit and restarts again.

Use `tests/chaos.py --seed 17 --rounds 25 --files 64` for a longer run. The seed reproduces operation selection and file layouts. The exact interruption point depends on scheduling. To test a separate backing filesystem, add `--storage-dir /path/to/scratch`. The test creates temporary directories there and keeps its mount and control socket under local `TMPDIR`.

`tests/replay_io.py` uses Linux strace with `--kill-on-exit` and fault injection on its own child daemon. It interrupts a reset, a commit and a snapshot commit, compacts the stopped repository, then fails selected sync calls during recovery. It verifies that each failed attempt keeps the pending record and generation intact and that the next successful restart preserves later edits without publishing again.

The GIV workflow compares two seeded sequences against native Git for each writeback setting. It checks command success, working files, the index and the HEAD tree after each step and restarts the daemon every 32 steps. Use `tests/sequences.py --steps 384 --seeds 17 31` with the same environment to extend a run or reproduce a failure.

The concurrent publication test runs three rounds with four writers per writeback setting on relevant pushes and pull requests. A manual run uses 25 rounds with eight writers. Each round races staged commits on a shared branch, kills the daemon after it replies, then checks the winning commit, every losing index and all later edits. The test also limits the disposable daemon's file size to force a short journal write.

After metadata compaction, the test shuts the daemon down, copies the self-contained `--copy` repository and state directory to a new location and checks every workspace again with the original paths unavailable. For a Git-backed repository, preserve the backing Git repository as well. Power-loss durability, sustained throughput and restoration from operational backups require separate validation on the deployment storage.
### Model and persistence regressions

Use a separate `CARGO_TARGET_DIR`, a disposable local `TMPDIR`, native Git 2.45+ (CI pins 2.56.1), and the candidate binary. These tests never need an existing user repository. Do not run Python with `-O`.

```bash
export GIV="$CARGO_TARGET_DIR/release/giv"
python3 tests/startup_recovery.py
python3 tests/state_model.py --backend native --depth 2 --steps 64 --seeds 17 31
for wb in 0 1; do
  export GIV_WRITEBACK="$wb"
  python3 tests/index_fsync.py --artifact-dir "$ARTIFACTS/index-$wb" || exit 1
  python3 tests/namespace_contract.py --artifact-dir "$ARTIFACTS/namespace-$wb" || exit 1
  python3 tests/mount_lifecycle.py || exit 1
  python3 tests/cargo_contract.py || exit 1
  python3 tests/upper_inventory.py || exit 1
  python3 tests/copyup_durability.py --artifact-dir "$ARTIFACTS/copyup-$wb" || exit 1
  python3 tests/workspace_publication.py --artifact-dir "$ARTIFACTS/publication-$wb" || exit 1
  python3 tests/exchange_recovery.py --artifact-dir "$ARTIFACTS/exchange-$wb" || exit 1
  python3 tests/git_transition_cases.py || exit 1
  python3 tests/index_objects.py --artifact-dir "$ARTIFACTS/index-objects-$wb" || exit 1
  python3 tests/git_edge_contracts.py --artifact-dir "$ARTIFACTS/git-edge-$wb" || exit 1
  python3 tests/git_refusal_contracts.py --artifact-dir "$ARTIFACTS/git-refusal-$wb" || exit 1
  python3 tests/stash_index.py --artifact-dir "$ARTIFACTS/stash-index-$wb" || exit 1
  python3 tests/stash_index_recovery.py --repeats 2 --artifact-dir "$ARTIFACTS/stash-recovery-$wb" || exit 1
  python3 tests/state_model.py --depth 2 --steps 64 --seeds 17 31 --failure-file "$ARTIFACTS/model-$wb.json" || exit 1
  python3 tests/chaos_recovery.py --rounds 1 --repeats 2 || exit 1
done
python3 tests/check_changed_format.py --base "$BASE" --candidate "$CANDIDATE"
```

`state_model.py` independently predicts HEAD, index, working files, file modes, symlinks, parent/child collisions and partial selection. It enumerates short traces and then runs seeded sequences, checking every step and actual restarts. It does not derive expected state from daemon metadata. The same model is checked against native Git. GIV permits pruning empty former tracked parents; the model enumerates that bounded set of allowed outcomes before observing the daemon. It does not predict stash, conflicts, intent-to-add, racing branches or I/O failures; differential and fault tests cover those separately. A mutation self-check prints the shortest trace for the historical deleted-pathspec validation bug. Runtime failures save their shortest failing prefix, environment and hashes for `--replay TRACE.json`; this is not a claim of globally minimal subsequences.

The executable TLA+ models in [`model/`](model/README.md) isolate nine
durability protocols that seeded runtime sequences cannot exhaust: slab GC and
compaction, active-segment rotation, detached-root publication, metadata
batches and checkpoint replacement, cross-layer commit publication, workspace
intent/generation recovery, multi-workspace ref rename, persistent upper
inventory, and fallback directory exchange. Run
`model/check.sh OUTPUT_DIRECTORY` with `TLA2TOOLS` and `JAVA` set as described
in [model/README](model/README.md). Each mutant removes one guard or ordering
step and must be rejected by its named invariant; GitHub Actions runs the same
matrix with 16 TLC workers.

After building Giv, run `model/check-traces.sh OUTPUT_DIRECTORY exchange` with
`GIV` and `TLA2TOOLS` set. It drives the real fallback daemon through four
rename/unlink crash cuts, records actual inode layouts and journal state, and
replays all 30 traces in TLA across both writeback modes and files, directories
and symlinks. The negative control alters a computed plan and
requires TLC to reject the original trace.

`index_objects.py` compares `show`, `cat-file` and `rev-parse` for stage-zero and unmerged index object specifications, including relative paths, symlinks, deletion, intent-to-add and restart. These index queries read the selected stage, never substitute HEAD.

`cargo_contract.py` runs a dependency-free Rust crate through real Cargo builds. It reuses a Cargo target across two Giv workspaces, deliberately gives a changed source file an older timestamp before `ws_sync`, and requires Cargo to rebuild the changed binary. It also verifies that ignored Cargo configuration is reported while still active and exercises four concurrent default-target builds inside Giv mounts.

`git_refusal_contracts.py` checks stash argument cardinality, failed reference resolution, restore aliases and ordinary path failures against native Git, preserving before/after/restart state and raw failure repositories. It also checks successful selections and the intentional integer-overflow protection.

`git_edge_contracts.py` compares add/stash error codes, aliases and pathspecs, contextual index restoration against a newer HEAD, conflict stages and restarts with native Git 2.56.1. It separately proves the two intentional local-data protection contracts and records native destructive outcomes without normalizing them. `stash_index.py` compares partial stash, complete-index restoration/refusal, excluded paths, modes, symlinks, file/directory replacements, cached conflict queries and restarts with native Git. It checks exact exit codes and observable state after every command and stores raw failure repositories. CI runs it with both debug/release binaries and both writeback modes. `stash_index_recovery.py` repeatedly fails and kills recovery while syncing the selected and excluded staged files' directories, checks each injection hit, then verifies the full index, retained older stash, parent commit and another writable restart. It also interrupts restoration of a context-applied index on a newer HEAD and repeats recovery failures with GC between retries. Extended CI raises each consecutive failure count from two to four.

`index_fsync.py` checks that post-replacement directory-sync failures return errors and fence both commands and existing write handles. `namespace_contract.py` holds actual syscalls to race create/switch/clone against branch deletion, checks clean with open descriptors against Git, and fails or kills a partial clean. `upper_inventory.py` checks missing child data, legal unlink/rename, transaction cleanup, migration, malformed/torn records, two consecutive injected rename-sync failures and a later successful commit. `copyup_durability.py` requires file-fsync fault hits before upper publication on both short and long paths, then checks data and executable mode across restart. `workspace_publication.py` cuts create and both clone modes before metadata publication, during clone data sync and after namespace publication. `exchange_recovery.py` tests every exchange-journal cut, two consecutive failed recoveries, open handles, directories and symlinks, forcing the unsupported-exchange path with counted hits. `chaos_recovery.py` requires at least two failed replays per intent and rejects missed fault points. Missing tools, missed injections and timeouts are failures, not skips.

Relevant push/PR CI runs debug and release Rust tests/builds, Clippy, formatting on changed Rust lines, the four copy/writeback reliability combinations, both writeback settings for transactions, replay, maintenance, sequences, durability, chaos and the regressions above. Manual dispatch with `extended=true` increases durability to 25 rounds/eight writers, model seeds to 17/31/97/211 with 256 steps, and repeated recovery to five rounds/four failures per intent. Command exits, versions, source SHA, binary hashes, logs, traces and model failures are retained as Actions artifacts. A local pass or an Actions run is evidence for that candidate; production signoff still requires independent review, an identical final SHA, upgrade/backup checks and storage-specific durability/performance validation.
