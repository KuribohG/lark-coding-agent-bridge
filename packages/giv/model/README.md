# Giv protocol models

These TLA+ models cover the Giv protocols where a crash or a concurrent reader
can land between two individually correct operations. They complement the
runtime tests; they do not replace FUSE syscall tests, Git parity checks, or
filesystem fault injection.

| Model | Implementation | Protocol |
| --- | --- | --- |
| [GivGc.tla](GivGc.tla) | [`src/store.rs`](../src/store.rs) | Slab write-transaction fence, GC scan/in-flight pin, compaction, manifest switch, retirement and open readers |
| [GivRotate.tla](GivRotate.tla) | [`src/store.rs`](../src/store.rs) | Active-segment rotation, crash recovery and discovery of higher-numbered files |
| [GivRootPin.tla](GivRootPin.tla) | [`src/store.rs`](../src/store.rs), [`src/daemon/unix_server.rs`](../src/daemon/unix_server.rs) | Publisher barrier between detached-object adoption and the frozen GC root set |
| [GivMetaLog.tla](GivMetaLog.tla) | [`src/meta.rs`](../src/meta.rs), [`src/meta/journal.rs`](../src/meta/journal.rs) | Atomic event batches, explicit acknowledgement, read-only refresh and checkpoint replacement |
| [GivCommit.tla](GivCommit.tla) | [`src/workspace.rs`](../src/workspace.rs), [`src/daemon/ws_ops.rs`](../src/daemon/ws_ops.rs) | Cross-layer ordering between slab object sync and snapshot/change/ref publication |
| [GivWorkspace.tla](GivWorkspace.tla) | [`src/setbase.rs`](../src/setbase.rs), [`src/transaction.rs`](../src/transaction.rs) | Prepared/pending installation intent, receipt publication, generation cutoff and replay |
| [GivRefRename.tla](GivRefRename.tla) | [`src/daemon/rename.rs`](../src/daemon/rename.rs) | Ref rename and multi-workspace attachment recovery |
| [GivInventory.tla](GivInventory.tla) | [`src/workspace/inventory.rs`](../src/workspace/inventory.rs) | Persistent upper-file tracking, move intent and authorized removal |
| [GivExchange.tla](GivExchange.tla) | [`src/workspace/exchange.rs`](../src/workspace/exchange.rs) | Three-rename exchange without `RENAME_EXCHANGE`, durable intent journal and crash recovery |

The existing [state model](../tests/state_model.py) remains the better tool for
branch, index and working-tree semantics because that model directly exercises
the parser, native Git and real restarts. Git CLI compatibility is mostly
output and option-surface parity, so differential and refusal contracts fit it
better than TLA+. In-memory caches that have no recovery protocol do not need a
separate model.

## Slab GC and compaction

`GivGc.tla` covers three mechanisms that ordinary unit tests usually exercise
one at a time:

1. `WriteTxGuard`/`gc_tx` fences a scan against writes that have put bytes in a
   slab but have not published their roots.
2. `gc_inflight` retains new records and deduplication hits written while a GC
   scan is active.
3. Compaction fsyncs a fresh segment before atomically replacing
   `manifest.json`; old paths remain available for grace-period readers, while
   an already-open file handle survives unlinking.

It stops at durable files, atomic manifest replacement, open file handles and
crash recovery. It assumes the documented write-transaction contract: a root is
published only after its slab bytes are synced, and every object newly
reachable through that root was either present in the scan's root snapshot or
passed through `put()`/its dedup-hit path while the scan was active. The
separate publisher barrier covers roots that adopt an existing detached object
without calling `put()`.

| Property | Meaning |
| --- | --- |
| `RootsReadable` | Every published root is present in the segments used by this process. |
| `DurableRootsReadable` | Every published root remains present in the durable manifest and files after a crash. |
| `ManifestDurable` | A manifest never names a segment whose bytes were not synced first. |
| `ReferencedFilesPresent` | Unlinking never removes a path still named by a manifest. |
| `CompactionKeepsScanWrites` | Compaction contains every object observed through the scan's in-flight list. |
| `OpenHandleReadable` | Retiring a path does not invalidate data available through an already-open handle. |

## Detached roots and the publisher barrier

`GivRootPin.tla` covers an object that already exists in slab but is absent
from the GC root snapshot. Calling `put()` does not happen on this path, so
`gc_inflight` cannot retain it. Examples include materializing a tree selected
by raw object ID or reusing an existing input tree in a merge result.

The implementation uses a two-sided publisher barrier:

* `WriteTxGuard` holds a shared `gc_publish` permit from before an operation
  resolves an object until its root is published.
* `GcScanGuard::freeze_publishers()` takes the exclusive permit before root
  traversal. Compaction therefore waits for already-running publishers, then
  blocks new ones while roots are collected, reached and compacted.
* `pin_ephemeral_root` requires `&WriteTxGuard`, making the transaction scope a
  type-level prerequisite. `snap materialize` acquires that guard before
  resolving a raw revision and holds it through materialization.

The unit test in `src/store.rs` verifies the exclusive/shared lock
relationship. The TLA model proves that a publisher either finishes before the
root snapshot or cannot publish until compaction ends, and that a transaction
cannot overlap the frozen root set.

| Property | Meaning |
| --- | --- |
| `RootsReadable` | A root adopted before the freeze remains present after compaction. |
| `CapturedRootsRetained` | Compaction keeps every root captured after the publisher barrier. |
| `NoTransactionAcrossFreeze` | No root transaction overlaps the interval in which the root set is frozen. |
| `Progress` | Under fair publisher and compaction steps, every scan reaches completion. |

## Active segment rotation

`GivRotate.tla` models the smaller persistence boundary crossed when the active
segment reaches its byte threshold. Unlike compaction, rotation keeps the same
manifest generation. The old active segment is already synced; the model checks
the new empty segment creation, same-generation manifest replacement and
in-memory ownership switch.

A crash before manifest replacement leaves a higher-numbered segment on disk.
Both writable open and read-only refresh must discover it from the directory
rather than assuming that the manifest contains every segment ever created.

| Property | Meaning |
| --- | --- |
| `ManifestNamesDurable` | The manifest never names the next segment before its directory entry is durable. |
| `DurableFilesVisible` | After recovery finishes, every durable segment found on disk is visible to the store. |
| `OldSegmentRetained` | Switching to the new active segment never discards the sealed old segment. |

## Metadata journal and checkpoint

`GivMetaLog.tla` models a two-line event batch. A read-only peer may observe the
first line, both lines before the writer's `sync_data`, or nothing. It applies a
transition only after both lines are present. The writer cannot acknowledge the
operation before the batch is synced.

`compact_meta` builds a canonical checkpoint from the acknowledged state. It
writes and fsyncs a temporary file, atomically replaces `events.jsonl`, and
syncs the directory before the replacement is crash-durable. A peer detects
the inode replacement or shrink and reloads from the canonical prefix rather
than continuing from its old cursor.

The model assumes one repository writer and the writer lock held by the real
implementation. JSON decoding, revision validation and filesystem error
classification are checked by the Rust tests; the model preserves their
ordering obligations.

| Property | Meaning |
| --- | --- |
| `AckDurable` | A successful acknowledgement never exceeds the fsynced journal state. |
| `ReaderCoherent` | A refreshed peer state is a legal prefix and never includes a partial two-line batch. |
| `CheckpointPreservesState` | Before and during replacement, the visible and durable names preserve the state selected under the write lock. |
| `WriterProgress` | With finitely many crashes and fair writer steps, both modelled batches are eventually acknowledged. |

## Commit publication across layers

`GivCommit.tla` models the boundary used by workspace commits: blobs, trees and
the commit object are written to slab, `sync_slab()` runs, and only then the
snapshot/change/ref batch is appended to `events.jsonl`. A peer may apply both
JSON lines before the writer fsyncs the journal, so the model requires the slab
bytes to be durable by the first complete visible batch, not merely by the
later acknowledgement.

The model ends at the MetaStore commit callback. The surrounding publication
intent, receipt recovery and workspace-index installation have their own crash
tests in `workspace_publication.py` and `chaos_recovery.py`.

| Property | Meaning |
| --- | --- |
| `VisibleRootsHaveObjects` | A complete visible metadata batch never names slab objects that are still volatile. |
| `DurableMetaHasObjects` | Durable metadata never outlives its object graph. |
| `MetaBatchAtomic` | Only a complete two-line batch becomes durable. |
| `AckPublished` | A successful commit response requires both layers to be durable and the batch to be complete. |
| `CommitProgress` | With finitely many crashes and fair steps, a writer that starts publication eventually receives acknowledgement. |

## Workspace installation and generation cutoff

`GivWorkspace.tla` follows the published half of `PendingBase` across
`transaction::prepare`, the MetaStore receipt, promotion to `pending.json`,
idempotent file installation, durable `meta.json` generation publication and
intent removal.

Recovery may replay file installation any number of times. It may not publish
the repository change again. Once the next generation is durable, a pending
intent left behind by a crash is cleanup work: replaying a destructive reset
would overwrite edits made after that generation.

| Property | Meaning |
| --- | --- |
| `HeadImpliesFiles` | A visible or durable head never names files that were not installed and synced. |
| `PublishedHasJournal` | A published change retains a recovery intent until the generation cutoff is durable. |
| `PublishAtMostOnce` | Retries and recovery never publish one workspace change twice. |
| `NoReplayAfterHead` | Recovery never replays a destructive plan after the generation cutoff. |
| `InstallRequiresReceipt` | Recovery never installs a plan without the publication receipt that authorizes it. |
| `RecoveryProgress` | Under finitely many crashes and fair scheduling, publication or safe abandonment reaches a terminal state. |

## Ref rename and workspace attachment

`GivRefRename.tla` covers the second durability boundary in `daemon/rename.rs`:
the old/new ref and receipt commit atomically, then each attached workspace
replaces its own `meta.json`. A durable journal lists every attachment that must
move before the journal can be removed.

The model explores two workspaces so it exercises the partial-attachment prefix,
not only the one-workspace trivial case.

| Property | Meaning |
| --- | --- |
| `AttachAfterPublish` | No workspace points at the new ref before that rename is published. |
| `PublishedIntentRetained` | While any listed attachment is old, the recovery journal remains present. |
| `PublishAtMostOnce` | Recovery does not publish the rename repeatedly. |
| `RecoveryComplete` | A published rename reaches completion only after every listed attachment is durable. |
| `RecoveryProgress` | With finitely many crashes and fair steps, the rename reaches completion or safe abandonment. |

## Persistent upper-file inventory

`GivInventory.tla` models why the inventory is more than a rebuildable cache.
A missing tracked name is accepted only if an earlier durable `Forget`
authorized removal, or if a durable `Moving` record maps it to an existing
destination. Recovery checkpoints the observed namespace only after that
classification succeeds.

The model includes externally lost file data. Correct recovery rejects it;
`AcceptLoss` demonstrates the bug that would silently checkpoint the damaged
view and forget the original name.

| Property | Meaning |
| --- | --- |
| `NoSilentLoss` | Recovery never accepts a missing tracked file without a matching move or explicit forget. |
| `NoFalseReject` | Every legal rename/old/new/forget prefix remains recoverable without manual repair. |
| `AuthorizedDeleteRecoverable` | A delete whose unlink and sync completed can be recovered from its durable permission record. |
| `RenamePrefixJournaled` | Until `Moved` is durable, every persisted rename is covered by `Moving`. |
| `RecoveryProgress` | With finitely many crashes and fair steps, normal operation or recovery reaches a terminal state. |

## Recoverable exchange

`GivExchange.tla` explores the four layouts produced by these
`RENAME_NOREPLACE` steps:

```text
(from=source, to=target, hidden=empty)
(from=empty,  to=target, hidden=source)
(from=target, to=empty,  hidden=source)
(from=target, to=source, hidden=empty)
```

The durable journal stores both inode identities before the first move. At each
prefix, recovery derives exactly one next move, fsyncs the observed parents
before changing the namespace, and removes the journal only after the final
layout is durable. A crash before a parent fsync may expose either the old or
new layout; both remain in the four-state prefix.

The model assumes an atomic rename, a durable journal before the first rename,
and the exclusive workspace gate. It does not model path traversal, permission
checks or FUSE error injection.

| Property | Meaning |
| --- | --- |
| `ContentsConserved` | No crash or recovery step loses or duplicates either directory identity. |
| `NamespaceAllowed` | Both visible and durable namespaces remain in the four legal layouts. |
| `JournalCoversIntermediates` | Any non-initial/non-final layout still has the recovery journal. |
| `CompletionDurable` | Completion requires both layouts to be final and the journal to be removed. |
| `RecoveryPlanExact` | A prepared move is exactly the move selected from the observed identity triple. |
| `RecoveryProgress` | With finitely many crashes and fair steps, every journaled exchange reaches final or aborts safely when the journal was never written. |

## Runtime traces

[GivExchangeTrace.tla](GivExchangeTrace.tla) connects the abstract exchange
protocol to the real daemon. [exchange_trace.py](../tests/exchange_trace.py)
builds a disposable repository and runs a real `RENAME_EXCHANGE` through Giv
with a syscall barrier. The barrier pauses before each durable fallback step;
the driver records the actual backing-file inode identities and whether
`exchange.json` exists, then releases one syscall at a time.

Runtime supplies only the operation boundary and the observable snapshot. TLA
composes the hidden `Observe` and `Fence` transitions, computes
`Move`/`Finish`, and compares its derived state with the runtime JSON. It runs
both `GIV_WRITEBACK=0/1` across regular files, directories and symlinks. The
generator emits 30 traces and 222 snapshots:

* six uninterrupted fallback exchanges;
* 24 traces that kill the daemon before the first, second and third rename, and
  before journal removal, restart it through normal Giv startup and follow the
  real recovery syscalls to completion.

The negative control changes the first trace's computed plan from `from` to
`to`. TLC must report the original trace name and show both the model and
runtime states. A skipped trace, disabled action or vacuous assertion therefore
cannot pass.

The barrier stops after the parent syncs required before each rename, so the
trace's `durable` snapshot equals the visible layout at those boundaries. It
does not pretend to observe an interrupted `fsync` itself; those cuts remain in
`exchange_recovery.py`.

## Negative controls

The normal run checks every configured safety invariant and liveness property.
There are 53 executable cases: nine normal runs and 44 single-fault negative
controls. Every mutation checks only the invariant intended to catch that
fault.

Before starting TLC, `mutation_plan` rejects duplicate case names, unknown
targets and any invariant that lacks at least one dedicated negative control.
A baseline without these counterexamples would not show that the properties can
detect a missing mechanism.

| Cases | Fault families | Mutants |
| --- | --- | --- |
| `no-fence`, `durable-root`, `ignore-inflight`, `drop-pin`, `manifest-early`, `unlink-live`, `drop-copy`, `path-reader` | ObjectStore GC and compaction | `NoFence`, `IgnoreInflight`, `DropPin`, `ManifestEarly`, `UnlinkLive`, `DropCopy`, `PathReader` |
| `rotate-early`, `rotate-ignore`, `rotate-drop-old` | Active segment rotation | `PublishEarly`, `IgnoreExtra`, `DropOld` |
| `root-fence`, `root-transaction`, `root-drop` | Detached-root publisher barrier | `NoPublisherFence`, `DropCapturedRoots` |
| `meta-early-ack`, `meta-partial`, `meta-no-reset`, `meta-truncate`, `meta-unready`, `meta-drop` | Metadata durability | `EarlyAck`, `ApplyPartial`, `NoReset`, `TruncateFirst`, `InstallUnready`, `CheckpointDrop` |
| `commit-meta-first`, `commit-durable`, `commit-ack-early`, `commit-partial` | Cross-layer publication | `MetaBeforeSlab`, `AckBeforeMeta`, `PartialSync` |
| `workspace-early`, `workspace-head`, `workspace-drop`, `workspace-replay`, `workspace-publish`, `workspace-receipt` | Workspace intent and generation recovery | `PublishBeforePrepared`, `HeadBeforeFiles`, `DropPrepared`, `ReplayAfterHead`, `PublishAgain`, `IgnoreReceipt` |
| `rename-journal`, `rename-remove`, `rename-early`, `rename-publish`, `rename-skip` | Ref rename attachment recovery | `PublishBeforeJournal`, `RemoveEarly`, `AttachEarly`, `Republish`, `SkipWorkspace` |
| `inventory-rename`, `inventory-unlink`, `inventory-move`, `inventory-loss` | Persistent upper inventory | `RenameBeforeJournal`, `UnlinkBeforeForget`, `IgnoreMovement`, `AcceptLoss` |
| `exchange-namespace`, `exchange-journal`, `exchange-finish`, `exchange-overwrite`, `exchange-done` | Directory exchange recovery | `ForgetJournal`, `FinishEarly`, `Overwrite`, `ReuseDone` |

For example, `meta-partial` lets a peer apply the first line of an uncommitted
batch and must fail `ReaderCoherent`; `manifest-early` publishes a compact
manifest before the segment sync and must fail `ManifestDurable`.

## Run

Use the shared TLA Tools jar and the indexed CPU pinned Java wrapper:

```sh
TLA2TOOLS=/weka-hg/prod/deepseek/permanent/zouyuhengagi/private/tools/tlc/tla2tools-1.8.0.jar \
JAVA=/weka-hg/prod/deepseek/permanent/zouyuhengagi/private/tools/tlc/tlc-java \
./check.sh /weka-hg/prod/deepseek/permanent/zouyuhengagi/private/giv-model-results
```

Set `TLAV=/absolute/path/to/tlav` instead to use TLAV. Append a case name to
run one model or counterexample, such as `normal`, `meta-normal`,
`meta-no-reset`, `workspace-replay`, `rename-skip`, `inventory-loss`, or
`root-fence`. Every invocation creates a fresh result directory and preserves
each case's `tlc.log` and `exit-code`.

To generate and replay protocol traces, build Giv and point the trace runner at
the binary:

```sh
GIV=/absolute/path/to/giv \
TLA2TOOLS=/weka-hg/prod/deepseek/permanent/zouyuhengagi/private/tools/tlc/tla2tools-1.8.0.jar \
./check-traces.sh /weka-hg/prod/deepseek/permanent/zouyuhengagi/private/giv-trace-results exchange
```

`JAVA=/absolute/path/to/java` can select a Java runtime. The workflow builds
Giv in a separate job, runs the real exchange traces and then executes the
altered-plan control.

The GitHub Actions workflow installs the pinned TLA Tools version and runs all
normal and negative-control cases with 16 workers.
