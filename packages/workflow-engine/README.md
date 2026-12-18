# @kuribohg/agent-workflows

Durable, script-led multi-agent workflows for coding-agent hosts. This is the engine behind `/workflow` in [lark-channel-bridge](../../README.md). It has no dependency on Lark or on any agent backend. A host supplies an agent runner and authorization callbacks; the engine handles scripts, durable state, replay, mailboxes, work queues, nested workflows and managed Git worktrees.

The package is developed in the bridge repository and is not yet published on its own. Until it is, the bridge bundles it and re-exports the same API as `lark-channel-bridge/workflows`.

## Layout

| Path | Role |
| --- | --- |
| `src/engine` | Kernel (SQLite state), script VM, runtime, worker IPC, worktrees |
| `src/engine/tools` | Agent-callable workflow operations as tool plugins, each with the instructions that describe it |
| `src/chat` | `/workflow` command text and status rendering |
| `src/dashboard` | Read-only web dashboard: view projections, a reader that follows a store another process owns, JSON API, server and page ([guide](../../docs/workflow-dashboard.md)) |
| `src/index.ts` | Public API |
| `src/cli.ts` | Worker CLI (`agent-workflow workflow <operation>`), and `agent-workflow dashboard --db [name=]<store>` |

Each operation the main agent or a worker can call through the workflow CLI is a `WorkflowTool` in one of the plugins under `src/engine/tools` (lifecycle, artifacts, member context, mailbox, work queue, nested workflows). A tool declares which caller may use it and, for main operations, how the kernel guards it (read-only, start, or versioned mutation allowed while interrupted or after the deadline). `KernelOperations` keeps authorization, idempotency and the shared state checks, then dispatches through `WorkflowToolRegistry`. Agents learn tools only from the generated instructions, so a plugin carries its own signatures and member/nested paragraphs, and `tests/workflow-tools.test.ts` checks that every registered tool is documented. The registry is internal; hosts cannot add tools yet.

## State

Workflow state is event-sourced. The journal table `wf_events` is the only source of truth; everything else in the database can be rebuilt from it.

- **Events and the reducer.** Every change is a `DomainEvent` (`src/engine/events.ts`) applied by `evolve()` (`src/engine/evolve.ts`), the only code that changes workflow state. The reducer must stay deterministic: no clocks, generated IDs or I/O. Whatever varies is decided by the caller and carried in the event.
- **Leases.** A `claim_renewed` heartbeat is the one change that does not reach the journal: it updates the claim in memory and one row of `wf_leases` (replayed over the journal by `load()`), and it does not bump the state version, because a lease is not a change a caller could conflict with. A claim's row lives as long as the workflow, so a claim that ended still replays the lease it ended with.
- **Transactions.** Domain code changes a workflow by calling `emit(state, event)` inside `store.transact()`. One operation is one transaction: its events, the texts it stored, the main agent's idempotency record and the catalog row commit together, and the workflow gets one new `stateVersion`. If the operation throws, nothing is written and the workflows it touched are rebuilt from the journal on their next read, so a state object must not be used again after a failed transaction.
- **Memory.** Unfinished workflows stay in memory and reads never touch the database. Inside the engine code works on live read-only views (`WorkflowView`). `WorkflowKernel` hands hosts detached copies in the public `WorkflowState` shape.
- **Texts.** Artifact texts and task prompts are stored once under their digest in `wf_texts` and loaded when read. In memory a task holds `objective: { digest, chars }`; in the copies hosts receive, `artifact.text` and `task.objective` are strings that load on first access.
- **Snapshots.** `wf_snapshots` bounds what a restart replays. A snapshot is written when a workflow finishes, on a clean close, and once the events since the last one outnumber both `snapshotEvery` (2000) and the entities in the state. It is a cache of the journal and is written after the transaction it covers, in a transaction of its own: a durable commit then fsyncs its events rather than a whole state, and a snapshot that cannot be written leaves its events committed and is retried by the next commit (reported through `snapshotFailed`).
- **Durability.** The store commits with `synchronous = NORMAL` in WAL mode: a commit survives a process crash, and only a power loss can drop the last ones. A transaction carrying an event that replaying cannot cheaply reproduce — a worker turn's result, the session it ran in, a checkpoint, a delivered message, a native execution receipt, a terminal state — switches to `synchronous = FULL` for that commit alone (`DURABLE` in `src/engine/events.ts`). The choice is per transaction, so a durable event never commits without the state, archive row and idempotency record it produced.
- **Maintenance.** The scheduler runs `store.maintenance()` every 30 minutes, in chunks that yield to the event loop: events a workflow's snapshot already covers are deleted, texts no workflow refers to are dropped (`wf_text_refs` is written with each commit), and a workflow tree whose root finished more than `WORKFLOW_JOURNAL_RETENTION_DAYS` ago (default 30) is deleted whole with its journal, archive, catalog row and operation records. Texts written before the refs table existed are backfilled by one scan of the remaining rows. `WORKFLOW_ENGINE_VERIFY=1` skips compaction, because verification replays from a workflow's first event.
- **Notifications.** After a commit the store notifies `watch(workflowId, topics)` subscribers of the topics the committed events touch (`task:<id>`, `wait:<id>`, `pool`, `mailbox`, `lifecycle`), then `onChange(scope)` and `onCommit`. A script waiting for one agent wakes for that task's events only.
- **Scheduling.** After every commit the runtime runs `admitReady()`, which starts what the commit made runnable without calling the host. The 500 ms `tick()` remains for what only the clock or the host changes: deadlines, claim leases, wait timers and the root session's authorization. `admitReady()` acts on a workflow only while the last root check by `tick()` is under one interval old.

The store keeps its tables (`wf_*`) in the same database file as earlier versions and does not read their `workflows` table. Workflows that were unfinished under an earlier version are not carried over; the kernel logs `legacy-workflows-ignored` with their count at startup.

With `WORKFLOW_ENGINE_VERIFY=1`, which the test configuration sets, every commit replays the workflow from its first event and fails if the result differs from the state in memory. `readWorkflowStates(path)` and `replaceWorkflowState(path, state)` in `kernel-store.ts` read and overwrite workflows in a store file that no kernel has open, for tests and repair.

### Swarm scheduling

`work-selection.ts` computes the items available for dispatch, status and atomic claims. It keeps no state between reads. `swarm-demand.ts` builds a single view for dispatch, to-dos and status. The view covers all running swarms and is discarded after the pass. A consumer on its way to a claim reserves one offer, preferring its assigned work among items of equal age. Items sharing any reserved resource drop out of the other queues for this pass. These reservations only limit speculative starts. `claim_work` checks the current queue and grants the item atomically. A claim attempt clears the wake fingerprint even if it finds nothing or takes a newer item. An unchanged offer that the member ignored does not repeatedly wake it. A turn with only a message records no ignored offer, so another worker leaving without a claim can still wake this member.

`swarm-lifecycle.ts` records which members need a retry. Automatic retries, manual revivals, replay and between-claim handoffs use the same capacity check in `swarm-member.ts`. Reopening a failed swarm clears ignored offers and preserves any queue closure the producer has already repeated in this run. A retry waits for a worker slot and a ready, unoccupied worktree. It keeps the original task, predecessor and role and reuses any call already recorded in this run.

`swarm-pump.ts` settles prior turns, dispatches ready members in order of demand with roster order as the tie-breaker and checks for progress after all groups have dispatched. An idle queue can still progress through another consumer, a resource release, a gate or a chain of dependencies. Only the remaining demand drives worktree preparation. The kind of failure determines how the script receives it. Changing a diagnostic cannot change control flow.

A failed worker attempt releases its claim. The item stays pending with its checkpoint and generation, including after `maxAttempts`. This threshold limits immediate retries. A handoff clears the assignment. Each item remembers which workers handed it back, with just one entry per worker. Dispatch prefers workers who have yet to return that item, then the least recent to return it. Ties across swarms use the least recent pickup. At claim time a returning worker yields that item while a preferred peer has a live consumer turn that can still take it. This preference creates no lock. A lone worker can retry on its next turn. Each active attempt remembers its own handoffs, so simultaneous consumers cannot keep handing a job back to each other. Archiving a receipt leaves this record intact. A fresh attempt starts with no exclusions. Only explicit cancellation or replacement removes a job without success. A rejected submission by the main agent has a separate failure receipt because no consumer owns those commits.

Every grant advances a journaled counter. After four other grants, older work outranks newer work at resource selection, worker admission and claim time. A long-running consumer yields a contested slot or worktree between claims only if a peer can use it. A consumer dispatched for older work also gets a chance to claim a shared resource. To let an aged multi-resource request run, younger requests can wait for active claims to release the remaining resources. This makes no persistent reservation. A second counter gives queue work precedence after four dispatches without a grant. Three ordinary returns trigger a handoff even if every attempt saved progress. Only consecutive returns without progress or a reported failure trigger a spin alert. A consumer can yield between claims so a preferred peer can resume a returned job even as fresh work arrives. Eventual pickup requires a running workflow, remaining budget, consumers that request work and finish turns, and dependencies and resources that eventually allow progress.

### Swarm fault tests

The [TLA+ queue specification](model/README.md) defines the proposed safety and progress guarantees and includes a standalone TLC runner. The [Chinese overview](model/SWARM.zh-CN.md) compares this contract with the current scheduler. The tests below exercise the TypeScript scheduler.

Run these commands in `packages/workflow-engine` with the workspace dependencies installed.

```sh
pnpm exec vitest run tests/swarm-chaos.test.ts
SWARM_EXPLORE_REPORT=1 pnpm exec vitest run tests/swarm-explore.test.ts
SWARM_EXPLORE_EXTENDED=1 SWARM_EXPLORE_REPORT=1 pnpm exec vitest run tests/swarm-explore.test.ts
SWARM_CHAOS_SEED=81 pnpm exec vitest run tests/swarm-chaos.test.ts
SWARM_CHAOS_RUNS=1024 pnpm exec vitest run tests/swarm-chaos.test.ts
```

The bounded explorer replays each decision prefix on a fresh in-memory store. It runs the real scheduler after each decision and reports the shortest failing prefix within each layout. With two workers and two jobs it explores every order of pickup and reply in the model. Ordinary layouts allow one failure, release, crash, ignored offer or restart. Specialist layouts keep failing each mismatched pickup and allow one restart, including with a single slot or two swarms. A path still running at ten decisions fails the test. These are bounds on the simulated scenarios.

A separate three-worker test varies the only capable worker for each of three jobs, including when all jobs need the same worker. It tries every pair of alternating pickup orders and capacities one through three, with replies in reverse order. All 2,916 combinations must finish when workers report mismatches as failures. The extended run repeats the matrix for six modes in total (17,496 cases). The other modes alternate failures and releases, save a checkpoint before each release, release without saving, end the turn with unfinished work, or combine failures with priorities and shared resources. Fixed cases also cover a restart during checkpointed returns followed by continuous high-priority arrivals. With no capable worker, exhausting the budget must leave all three items pending and release every claim.

Each random seed runs three traces. Each trace drives the scheduler and the in-memory journal with simulated workers and a logical clock. The first two traces use three swarms sharing resources and worktrees. Each step checks call and concurrency limits, claim generations, ownership, mutual exclusion, dependency order and completed items against an independent ledger. Test mode checks journal replay on commit. A failure reports the seed and the operations leading up to it.

For transient faults, the first 40 steps allow crashes, restarts, lease expiry, releases, duplicate results and messages. The second trace adds overlapping resource pairs, explicit failed handoffs, checkpoint recovery and lost acknowledgements after durable writes. Workers then cooperate and all nine items must complete within 180 total steps.

The third trace gives each of three queues two independent swarms. It varies worker capacity from one to four and combines delayed workspace preparation, overlapping resource pairs, jobs with two prerequisites and repeated claims in the same turn. Faults can occur during the first 64 steps. All 15 jobs must finish within 280 steps.

Separate cases keep injecting failures or returning without doing work. They require bounded retries, release of claims, preservation of every unfinished job and a diagnostic or a to-do for the lead. Cancellation must also reject late results. Fixed traces also check progress during continuous mail, repeated returns and alternating resource use. They force competing attempts to alternate, archive claim receipts during a long turn and check that a healthy peer can take over despite previous work in the same or a different swarm. They cover unready worktrees, exhausted budgets, the gap between dispatch and claim, and a downstream queue waiting behind a displaced multi-resource offer. Script runtime cases replay a failed swarm after the producer closes a default or named queue. The worker behaviour is simulated. Process termination and filesystem recovery are covered separately by the host tests.

### Archive search

`search_work` and `search_board` scan file-backed archives on a read-only worker. Equivalent prefilters share a request, even when callers choose different display limits or filters. The owning store caches raw candidates (including misses) for up to 60 seconds, capped at 256 entries and a 32 MiB byte budget. Archive changes invalidate the affected workflow and record kind. Each caller still uses its own binding, current live records, field matching and ranking. Read-only observers do not cache, and in-memory and transactional reads keep their synchronous path.

For existing archives a separate worker starts at kernel startup, or on first search for a new archive. It creates the ordered `(workflow_id, kind)` index and backfills an optional contentless FTS5 trigram index in resumable batches of 128 rows. SQLite still takes a write lock for the ordinary index build and each batch. Triggers record changed row IDs using ordinary SQL only, so an older writer need not know about FTS. The next owner catches up after a downgrade. As before, run only one controller per journal.

Trigrams only narrow the candidates. The reader merges up to 512 pending changes with indexed matches in one snapshot, checks the original substring predicates, then applies the original archive order and limit. During backfill, with a larger backlog, without a usable trigram, or when SQLite lacks the required FTS5 features, it uses the original scan. Set `WORKFLOW_ARCHIVE_FTS=0` before starting the controller to bypass FTS reads and maintenance without dropping existing data or indexes. No manual migration is required.

The host receives `archive-search-index` readiness or failure events and cumulative `archive-search` counters after activity. `hitRate` and `mergeRate` are fractions of lookup attempts (including retries); `queueMs` and `sqlMs` are totals across scans. The counters contain no search text or result contents.

### Load tools

`tests/load` drives fake agents through the store alone (`store-load.ts`, no admission limits) and through the whole runtime (`runtime-load.ts`, real scheduler, script VM and worker IPC). `tests/load.test.ts` runs both small on every test run. For measurements:

```sh
WORKFLOW_ENGINE_VERIFY=0 WORKFLOW_LOAD='{"store":{"workers":1000,"turns":5,"workflows":1,"thinkMs":20000}}' \
  WORKFLOW_LOAD_DIR=/path/on/the/target/filesystem WORKFLOW_LOAD_REPORT=/path/report.json \
  npx vitest run tests/load.test.ts -t "configured load"
```

`WORKFLOW_LOAD` takes `store` and `runtime` option objects, or arrays of them. The runtime load cannot exceed the engine's current limits: 16 concurrent workers and 128 tasks per workflow, four root scripts at a time.

## Dashboard

`startDashboard({ sources: [{ name, path }] })` serves a read-only page over the given store files; `agent-workflow dashboard --db [name=]<workflows.sqlite>` does the same from the command line. The stores are opened read-only and followed through their journal (`WorkflowStore.follow`), so the host that owns them is not involved and need not be running. `DashboardApi` is the same API without a transport, for a host that mounts it under routes of its own. The view functions in `src/dashboard/views.ts` take a `WorkflowState`, so a host can also call them on `runtime.kernel.state()`. See the [guide](../../docs/workflow-dashboard.md).

## Dependencies

Runtime dependencies are `better-sqlite3` and `quickjs-emscripten` only. The bridge's `tests/static/contracts.test.ts` enforces this and keeps the bridge on the public entry. In this repository, `pnpm --filter @kuribohg/agent-workflows build|test|typecheck` works on the package alone; the bridge's root `test` and `typecheck` include it.

## Minimal host

```ts
import { WorkflowRuntime } from '@kuribohg/agent-workflows';

const runtime = new WorkflowRuntime({
  path: '/var/lib/my-host/workflows.sqlite',
  // Current authorization of a main session. Return undefined, or a root with a different digest, to revoke it.
  resolveRoot: async scopeId => rootFor(scopeId),
  // Starts one agent turn; see WorkerRunSpec / WorkerRun.
  runner: myRunner,
  // Called when a child result or event needs the main agent's attention.
  wakeMain: async scopeId => scheduleMainTurn(scopeId),
  // Optional:
  checkSelection: selection => { /* reject unknown harness / model / effort names */ },
  // Defaults to inheritedWorkerExecution, which keeps workers on the root's harness.
  resolveWorker: async (root, selection) => myWorkerExecution(root, selection),
  authorizeWorkspace: async (root, worker) => { /* allow managed worktrees, or omit to disable */ },
  log: myLogger,
});
await runtime.start();

// Main-agent turn that may create a workflow:
const binding = runtime.bindMain(scopeId, 'start');
// Give binding.env to the main agent process and binding.instructions to its system prompt.
// Call binding.release() when the turn ends.
```

The main agent and workers call workflow operations through `node "$AGENT_WORKFLOW_CLI" workflow <operation> --input '<JSON>' --json`. `binding.env` carries a per-run endpoint and token, plus the CLI path (`cliPath`, defaulting to `cli.js` beside the bundle: this package's worker CLI, or the bridge CLI when bundled into the bridge; both accept the same command). The token is the only credential: each binding is scoped to one caller and is revoked on release.

## Runner contract

`runner.start(spec)` launches one agent turn and resolves after it has been admitted:

- Pass `spec.env` to the agent process and use `spec.systemPrompt` as additional system instructions. If `spec.workspace` is set, use `spec.workspace.path` as the working directory.
- Call `await spec.validateBeforeRun()` after any queueing and before starting the agent. It throws when the binding or worktree is stale. The engine records the call as the attempt's `admittedAt`, so call it as soon as the host grants an execution slot; without it, slot queueing is indistinguishable from execution time.
- When `spec.resume` is set, continue that native session (`kind` names the backend's session-ID field).
- `events()` yields `session` (the native session ID, needed for durable members), `activity` (the agent produced output; `busy` reports a tool in flight and `busyUntil`, when the host knows the limit its agent puts on the call, the time by which it is due back), `final_text`, `error`, `retry` (discards earlier text), `done` with `normal`, and `user_input` (the engine stops the turn and records the question).
- `result` resolves to `completed`, `stopped` or `failed`. A turn produces a result only when it completes with `done.normal` and has `final_text`.
- Hosts are expected to keep sending `activity` while a turn runs: the engine stops a turn that stayed silent for `stallMs` with no tool in flight (default 15 min), records it as a stall and retries it. A tool in flight explains silence only for as long as the tool may take: the turn is stopped the same way once `busyUntil` has passed, or, for a call without one, after `toolStallMs` of silence (default 7 h, above the six hours Claude Code holds a turn for its background tasks). A host should report calls by ID, as agents run calls side by side and one returning says nothing about the others. A worker answer longer than the artifact limit is kept, cut to the largest usable prefix, and marked `truncated` instead of failing the task.
- A failed attempt whose cause is a stall or a transient/transport error is retried up to `MAX_TASK_RETRIES` times with backoff (`retryDelaysMs`, default 30 s / 2 min / 5 min). Retries return the task to the queue with `retryAt` and never consume the per-task budget; `attempt_ended` carries `failureKind` and `retryable`.
- `spec.signal` aborts with `WorkflowStopped`; use `stopReasonOf(signal)` to read the reason.
- Optionally, `runner.hosting` lets workers outlive the host process. The engine then passes `spec.host = { key, attach }`: a run stopped for `shutdown` must keep its process running under that key, and a later `start` with `attach: true` replays its output from the start and continues it instead of spawning. `hosting.attachable` and `hosting.release` probe and end such processes; `release` resolves false when it cannot tell that the process has ended. The engine records hosts in its database and attaches them when a replay reaches the same turn. A run that reports `hosted: true` in a managed worktree keeps the worktree while no host process is attached, and the worktree is given to nothing else until `release` has resolved true for it.
- With worktrees, `waitForExit` must report process exit truthfully. If exit is uncertain, the engine retains the worktree and blocks further use.

## Authorization model

The engine pins a `WorkflowRoot` (profile, harness, cwd, policy fingerprint, model settings) when a workflow is created. Before each worker starts and again after admission, it compares `workflowDigest(root)` with `resolveRoot`, and the worker's `WorkerExecution` with `resolveWorker`. Any change stops new work. Hosts decide what is authorized. The engine never chooses credentials, profiles or permissions for a worker.

The bridge adapter (`src/workflows/bridge` in the bridge repository) is a complete implementation: it maps workers onto `RunExecutor`, derives worker run policies from the root policy, and allows worktrees only for full-access roots.

## Current limits

- Command, status and restart texts are in Chinese, as are the main-agent tool instructions and the role instructions prepended to every worker prompt. Hosts can render their own UI from `runtime.kernel.state()`, but cannot yet replace the text the engine sends to agents.
