# Giv protocol models

These TLA+ models cover the Giv protocols where a crash or a concurrent reader
can land between two individually correct operations. They complement the
runtime tests; they do not replace FUSE syscall tests, Git parity checks, or
filesystem fault injection.

| Model | Implementation | Protocol |
| --- | --- | --- |
| [GivGc.tla](GivGc.tla) | [`src/store.rs`](../src/store.rs) | Slab write-transaction fence, GC scan/in-flight pin, compaction, manifest switch, retirement and open readers |
| [GivMetaLog.tla](GivMetaLog.tla) | [`src/meta.rs`](../src/meta.rs), [`src/meta/journal.rs`](../src/meta/journal.rs) | Atomic event batches, explicit acknowledgement, read-only refresh and checkpoint replacement |
| [GivExchange.tla](GivExchange.tla) | [`src/workspace/exchange.rs`](../src/workspace/exchange.rs) | Three-rename exchange without `RENAME_EXCHANGE`, durable intent journal and crash recovery |
| [GivCommit.tla](GivCommit.tla) | [`src/workspace.rs`](../src/workspace.rs), [`src/daemon/ws_ops.rs`](../src/daemon/ws_ops.rs) | Cross-layer ordering between slab object sync and snapshot/change/ref publication |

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
passed through `put()`/its dedup-hit path while the scan was active. The model
checks the store mechanisms behind that contract; it cannot prove every RPC
caller announces a previously detached object that it pins by raw OID.

| Property | Meaning |
| --- | --- |
| `RootsReadable` | Every published root is present in the segments used by this process. |
| `DurableRootsReadable` | Every published root remains present in the durable manifest and files after a crash. |
| `ManifestDurable` | A manifest never names a segment whose bytes were not synced first. |
| `ReferencedFilesPresent` | Unlinking never removes a path still named by a manifest. |
| `CompactionKeepsScanWrites` | Compaction contains every object observed through the scan's in-flight list. |
| `OpenHandleReadable` | Retiring a path does not invalidate data available through an already-open handle. |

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

## Negative controls

The normal run checks every invariant. Every mutation uses one deliberate fault
and checks only the invariant intended to catch that fault. A baseline without
these counterexamples would not show that the properties can detect a missing
mechanism.

| Cases | Fault families | Mutants |
| --- | --- | --- |
| `no-fence`, `ignore-inflight`, `drop-pin`, `manifest-early`, `unlink-live`, `drop-copy`, `path-reader` | GC/compaction | `NoFence`, `IgnoreInflight`, `DropPin`, `ManifestEarly`, `UnlinkLive`, `DropCopy`, `PathReader` |
| `meta-early-ack`, `meta-partial`, `meta-no-reset`, `meta-truncate`, `meta-unready`, `meta-drop` | Metadata durability | `EarlyAck`, `ApplyPartial`, `NoReset`, `TruncateFirst`, `InstallUnready`, `CheckpointDrop` |
| `exchange-journal`, `exchange-finish`, `exchange-overwrite`, `exchange-done` | Exchange recovery | `ForgetJournal`, `FinishEarly`, `Overwrite`, `ReuseDone` |
| `commit-meta-first`, `commit-ack-early`, `commit-partial` | Cross-layer publication | `MetaBeforeSlab`, `AckBeforeMeta`, `PartialSync` |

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
`meta-no-reset`, or `exchange-done`. Every invocation creates a fresh result
directory and preserves each case's `tlc.log` and `exit-code`.

The GitHub Actions workflow installs the pinned TLA Tools version and runs all
normal and negative-control cases with 16 workers.
