# Giv slab GC model

[GivGc.tla](GivGc.tla) is a finite TLA+ model of the slab storage protocol in
[`src/store.rs`](../src/store.rs). It covers three mechanisms that ordinary
unit tests exercise mostly one at a time:

1. `WriteTxGuard`/`gc_tx` fences a scan against writes that have put bytes in a
   slab but have not published their roots.
2. `gc_inflight` retains new records and deduplication hits written while a GC
   scan is active.
3. Compaction fsyncs a fresh segment before atomically replacing
   `manifest.json`; old paths remain available for grace-period readers, while
   an already-open file handle survives unlinking.

The model deliberately stops at durable files, atomic manifest replacement,
open file handles, and crash recovery. It does **not** model FUSE callbacks,
Git objects, Cargo, filesystem error injection, or the format of individual
records. Those remain integration-test responsibilities.

It also assumes the documented write-transaction contract: a root is published
only after its slab bytes are synced, and every object newly reachable through
that root was either present in the scan's root snapshot or passed through
`put()`/its dedup-hit path while the scan was active. The model checks that the
store implements the mechanisms behind that contract; it cannot prove that
every RPC caller announces a previously detached object it pins by raw OID.
That caller-level assumption should be audited when new root-publication paths
are added.

## What is checked

| Property | Meaning |
| --- | --- |
| `RootsReadable` | Every published root is present in the segments used by this process. |
| `DurableRootsReadable` | Every published root remains present in the durable manifest and files after a crash. |
| `ManifestDurable` | A visible or durable manifest never names a segment whose bytes were not synced first. |
| `ReferencedFilesPresent` | Unlinking never removes a path still named by a visible or durable manifest. |
| `CompactionKeepsScanWrites` | Compaction contains every object observed through the scan's in-flight pin list. |
| `OpenHandleReadable` | Retiring a path does not invalidate data available through an already-open handle. |

`NoFence`, `IgnoreInflight`, `DropPin`, `ManifestEarly`, `UnlinkLive`,
`DropCopy`, and `PathReader` are negative controls. The mutation suite runs
each one against only the invariant intended to catch it. A passing baseline
without these counterexamples would not show that the checks can detect a
missing mechanism.

| Case | Missing or incorrect mechanism | Counterexample |
| --- | --- | --- |
| `no-fence` | A scan starts while a pre-scan write transaction still holds its guard. | Its root publishes after the scan snapshot and an unretained object disappears. |
| `ignore-inflight` | Compaction omits `gc_inflight` from `keep`. | A write or dedup hit made during the scan is not copied. |
| `drop-pin` | The scan guard drops after root capture and later writes are not pinned. | A concurrent commit publishes an object that compaction already passed. |
| `manifest-early` | `manifest.json` names a compact segment before `sync_all()`. | Durable state names a missing segment. |
| `unlink-live` | A referenced path is removed before manifest switch. | A visible manifest points at an absent file. |
| `drop-copy` | Compaction records a keep set but writes an empty segment. | A published root disappears even though bookkeeping says it was kept. |
| `path-reader` | An open reader resolves data through an unlinked path. | Retiring a segment invalidates a reader that already holds it. |

The normal model passes all six invariants. Each negative control must fail
its named invariant; otherwise `check.sh` reports the mutation as unexpected.

## Run

Use the shared TLA Tools jar and the indexed CPU pinned Java wrapper from the
repository instructions:

```sh
TLA2TOOLS=/weka-hg/prod/deepseek/permanent/zouyuhengagi/private/tools/tlc/tla2tools-1.8.0.jar \
JAVA=/weka-hg/prod/deepseek/permanent/zouyuhengagi/private/tools/tlc/tlc-java \
./check.sh /weka-hg/prod/deepseek/permanent/zouyuhengagi/private/giv-model-results
```

Set `TLAV=/absolute/path/to/tlav` instead to use TLAV. To iterate on one
counterexample, append its case name, such as `no-fence` or `path-reader`.
The checker creates a fresh output directory for every invocation and leaves
each `tlc.log` and `exit-code` in place.

The GitHub Actions workflow installs the same TLA Tools version and runs all
normal and mutant cases with 16 workers.
