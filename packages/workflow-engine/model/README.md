# Work queue specification

[中文版机制简介与运行时对照](SWARM.zh-CN.md)

The models run independently of the bridge. With Node 22.18+ and
`TLA2TOOLS` set, run `node check-choice.mjs "$OUT"` to compare
[QueueChoice](QueueChoice.tla) directly with the [TypeScript selector](../src/engine/queue-choice.ts).
[ChoiceOracle](ChoiceOracle.tla) enumerates four jobs with two locks,
all three pool memberships per job and every four-worker retry ring input.
This check covers FIFO and rotation. For complete sequences of operations,
run the [runtime trace check](#runtime-trace-check).
Changing a scheduling policy should require a new check against the same contract.
Start with [Swarm.tla](Swarm.tla) for the complete workflow or
[QueueChoice.tla](QueueChoice.tla) for the selection rule. Run `staff-journey`
to follow two replacements or `combined-fifo` to isolate job selection.

## Runtime trace check

From this directory, with the package dependencies installed and the same
Java and TLC settings as [the model checks](#run-the-checks), run

```sh
./check-traces.sh "$OUT"
SWARM_TRACE_RUNS=1024 ./check-traces.sh "$OUT"
SWARM_TRACE_SEED=42 ./check-traces.sh "$OUT"
SWARM_TRACE_LAYOUT=Both SWARM_TRACE_CAPACITY=1 SWARM_TRACE_RUNS=256 ./check-traces.sh "$OUT"
```

[The driver](../tests/swarm-trace.test.ts) runs the TypeScript pump, work
operations and staffing transactions with controlled worker turns. It
writes four fixed regressions plus 128 seeded schedules by default.
A seed by itself runs just that random schedule alongside the regressions.
Each random schedule has 48 input choices. A restart can also cause several
separately acknowledged exits. The driver then stops injecting faults,
replaces a cancelled parent if needed and fills a vacancy if the team is
empty. Within 16 rounds of successful workers it requires the child to
have finished and the recurring stream to make fresh progress.

`SWARM_TRACE_CAPACITY` limits concurrent turns in the runtime to 1–4
(default 4). `SWARM_TRACE_LAYOUT` sets the locks in both the runtime and TLC.
With `Split` (default) the parent uses one lock and the child and stream
share the other. With `Both` the parent needs both locks and each of the
others uses a different one. `NoLocks` removes the locks. For settings
other than `Split` at capacity 4 the driver sends a single initial grant
to TLC in place of the four fixed regressions. To replay a seed, keep its
layout and capacity.

[SwarmTrace](SwarmTrace.tla) replays the inputs using the actions of
[Swarm](Swarm.tla). TLC determines the grant, including an empty pull.
It compares queue order, dependency, priority protection, retry owners,
occupied and revoked slots, responsiveness, failures and vacancies at each
commit. A disabled input deadlocks. A mismatch reports the trace name,
one-based snapshot index and divergent fields in `tlc.log`. The runner also
changes the first grant's owner and requires TLC to reject that trace.

The projection uses one queue, two initial workers, two fresh IDs, two
possible locks, one child and one replacement. Successful stream jobs refill
the same logical slot. An extra empty poll without an available wake can
stutter only when the model offers nothing. These finite traces test safety
and bounded recovery under simulated process loss. They do not establish
unbounded liveness or exercise OS termination or capability warnings.

## Cross-queue progress and replay

```sh
./check.sh "$OUT" cross cross-early cross-priority cross-hidden cross-hog cross-late
./check-traces.sh "$OUT" cross
SWARM_EXPLORE_EXTENDED=1 ./check-traces.sh "$OUT" cross
```

[CrossQueue](CrossQueue.tla) starts when a parent and its child arrive
behind two recurring producers. Each producer uses a different lock.
The parent needs both and the child needs the second. Each queue has one
consumer. A turn holds a slot and optionally a workspace across polls.
A hint may delay another wake. Only a successful poll acquires the locks.

TLC explores 1–4 slots, four workspace layouts and all four choices of
which streams refill with urgent work. It interleaves dispatch, polls and
completion with at most one return, restart, permanent loss or supersession
while the parent is held. A restart here includes confirmed exits.
A failed worker keeps its locks until it stops, even if a successor joins
first. A replacement job becomes the child's new prerequisite.

The safety checks cover slots, shared workspaces, locks, dependencies,
the protected head and revoked results. Under weak fairness for dispatch,
responses of live turns and filling a vacancy, the child must finish and
both producers must keep getting grants. Winning a specific grant has no
fairness assumption. This focused model assumes ready workspaces,
sufficient budget and eventual responses. Persistent outages and retries
among many peers on one queue belong to the other models.

[CrossTrace](CrossTrace.tla) applies those same actions to the inputs from
[the runtime test](../tests/swarm-contention.test.ts). A poll supplies only
the caller. TLC computes the grant or empty turn and compares the queue
order, turns, holders, priority protection, failure, replacement and
completion state after each step. Completion and refill form one step.
The runner flips the protection bit on a real grant and requires rejection.

The default run checks 112 traces. The extended run combines 6,144 cases
covering all 24 original polling orders with 64 cases where the successor
joins after the previous owner stops. These 64 cover every initial model
setting, including one urgent producer and consumers sharing a workspace
without a common lock. The runtime also varies swarm grouping and explicit
assignment, which collapse to the same owner in this one-consumer model.
Each run allows 48 rounds for the child and a further completion by each
producer. The successor polls last in each round.

## One manager per workflow

The lead sets goals, staffing limits and skill requirements. A worker
pulls work and reports an outcome. The manager processes each input
against one authoritative workflow state. Given a terminal decision or
a provisioning reply for a specific predecessor, the resulting update
is deterministic. The model explores different input orders, delays,
worker outcomes and host outages. It assumes one atomic commit per step
and adds no daemon, election or model call.

| Module | Decision |
| --- | --- |
| [SwarmMembership](SwarmMembership.tla) | Derive admitted IDs, surviving members and open positions from two histories. Temporary absence leaves these histories intact. |
| [SwarmQueue](SwarmQueue.tla) | Accept rejoining IDs allowed by the caller. Decide grants, edits and collection from the queue and its roster. |
| [SwarmManager](SwarmManager.tla) | Commit a failure and detachment together, admit one fresh ID against a vacancy, or record a missing skill. Ordinary queue steps preserve the histories. |
| [Swarm](Swarm.tla) | Compose the manager with environmental loss, evidence, worker behavior and duplicate reports. Only the environment and checks can inspect latent loss. |

Both fixed and replaceable teams run `SwarmSpec`. The fixed cases give
every ID a seat and the watched skill. The staffing cases vary the seats,
reserve and qualifications. [AgentFailure](AgentFailure.tla) and
[AgentStaffing](AgentStaffing.tla) check the public transitions together
with the queue contract. The examples below specify a proposed design.
Lead decisions after a warning and the TypeScript implementation are outside the model.

## Job selection

Both decisions in `QueueChoice` use a snapshot and keep no state of their own.

1. `RetryTurn` assigns fresh work to the caller. For retries it walks the
   responding workers in cyclic order after the last failure.
2. `FifoChoice` returns one key or the empty set. Give the oldest ready
   job the first opportunity. If it has to wait, protect its resources
   and the oldest runnable alternative while allowing independent work.

The [pull protocol](#waking-workers-and-claiming-work) owns the queue,
claims, retries and wakes. Only a pull grants work. Collection settles
the claim. The [combined model](#when-these-policies-interact) supplies
the eligible jobs, resource checks and optional priority override.
`combined` adds fixed priority and `combined-live` permits priority edits.
Failure confirmation, staffing requests and capability warnings sit
outside the selector.

## Guarantees

[QueueContract.tla](QueueContract.tla) observes a fixed batch of admitted jobs plus optional
streams of background work. A stream immediately replaces each successful job with a new
one at the back of the queue. This keeps arrivals going indefinitely with a finite state
space. A stream cannot be a prerequisite.

| Property | Obligation |
| --- | --- |
| Conservation | Every job is waiting, owned, successful or explicitly cancelled. A failed attempt returns the job to the queue. |
| Exclusion | A worker holds at most one job. Concurrent owners cannot share a resource. All prerequisites must have succeeded before a grant. |
| LegalHistory | Every observable change must be a claim, an external cancellation request, or resolution of a live claim. A successful ordinary job stays successful. |
| Pickup | Whenever a waiting job is ready, eventually someone owns it or it is cancelled. This applies again after every return, even if every attempt fails forever. |
| Drain | A cancellation request on an active job eventually retires the claim. The job keeps its resources until the old writer stops. |
| AfterRecovery | A ready ordinary job with a capable worker eventually succeeds or is explicitly cancelled if transient faults end. |
| AllDone | With no cancellations, eventual recovery and a capable worker for every ordinary job, all ordinary jobs eventually succeed, including jobs behind dependencies. |

A job is ready when all its prerequisites have succeeded and its eligible worker pool is
nonempty. Eligibility gives permission to try. Capability means a worker can finish the
job after recovery. The scheduler cannot inspect capability. A cancelled prerequisite
leaves its dependents pending. A graph with missing prerequisites or cycles is invalid.

**Safety needs no fairness.** An indefinite pause may prevent progress but cannot erase
work. For progress the model assumes two things.

1. If some grant remains possible, the scheduler eventually makes **a** grant.
2. Each outstanding attempt eventually resolves, either through a reply or through
   confirmed termination and reclamation. A timeout alone cannot confirm termination.

These are weak fairness assumptions on the grant operation as a whole and on
resolution per worker. No fairness assumption names an individual waiting job.
Drain needs only the second assumption. Recovery can occur after any finite number of
failures or never occur. Pickup does not require recovery. After recovery, capable
workers succeed when given their jobs. Other workers may keep failing.

## Scheduling with a fixed pool

[FairQueue.tla](FairQueue.tla) gives a reference algorithm. Take the oldest ready job
first. Acquire its worker and all resources in one step. If it cannot start yet, let
other jobs run on disjoint resources. Protecting its resources prevents an endless
sequence of short jobs from alternately holding the two resources it needs.

The first attempt may use any eligible idle worker. On each unsuccessful attempt,
append the job at the tail and rotate to the next eligible worker in cyclic order.
Wait for that worker if necessary. This can cost some throughput. Picking the first
free worker on every retry can starve the only worker capable of finishing the job.

The progress argument is that a ready head has finitely many conflicting owners.
They must finish, and no new conflicting job can start while the head waits. Once the
resources are free, the next grant must serve the head as soon as its worker is free.
An older job can get ahead of a waiting job at most once before moving to the tail.
Repeated attempts therefore reach every eligible worker. TLC checks finite instances
of this argument, including infinite cycles of those instances.

[ClaimFence.tla](ClaimFence.tla) separately checks one job with an arbitrarily delayed
reply. It remembers any one claim, including its worker and key. All later fresh keys
are equivalent relative to that one reply. The two key values in the model encode
equality with the watched key. A real key must remain unique while an old reply can
arrive. Revoking authority and confirming the old writer has stopped are separate steps.

## Changing membership and budget

[ServiceQueue.tla](ServiceQueue.tla) adds queue routing, worker moves, a shared grant
budget and controller crashes. All queues share one admission order. A job's **effective
pool** contains its eligible workers assigned to that queue, excluding workers still
stopping a revoked attempt. A busy worker with a valid assignment stays in the pool.
The distinction matters for retry rotation.

* Moving a worker or removing it revokes its attempt. Moving back cannot restore the old
  authority. Revoked work still holds its slot and resources until settlement. Counting
  a new arrival before its old writer stops can make a retry wait forever for a worker
  who repeatedly moves away, even with another effective worker continuously available.
* Losing the last effective worker moves the affected waiting jobs to the tail in their
  previous relative order. Job identity, prerequisites and retry position survive.
  In [FlappingQueue.tla](FlappingQueue.tla), two streams use different resources. If an
  older job keeps its rank while its queue switches between staffed and unstaffed,
  it can protect one resource just long enough for a stream to take the other. Repeating
  the exchange starves a continuously staffed job even when every attempt succeeds.
* A controller crash revokes active attempts. The queue order, ownership, retry cursor,
  cancellation requests, completed jobs and credit balance survive the restart.
  Only a new grant consumes a credit. A refill is optional. Zero credits cannot block
  settlement, cancellation or reclamation.

The service checks separate environmental assumptions from scheduler obligations.
The controller may stay down forever in safety checks. For progress it must eventually
stay up and each continuously enabled settlement must occur. These assumptions alone
suffice for cancellation to drain. [ClaimRelease.tla](ClaimRelease.tla) checks that
every active job eventually returns to the queue, succeeds or completes cancellation,
even if all workers leave. This requires no new grants, capable workers or refills.
With refills disabled, all active claims must drain once the last credit is spent.

| Property | Additional conditions and obligation |
| --- | --- |
| ServicePickup | Credits are available infinitely often, continuously enabled dispatch eventually runs, and the job eventually has a continuously nonempty effective pool. Each ready wait ends in pickup or cancellation. The pool may change membership. |
| ServiceCompletion | With the same supply and dispatch assumptions, transient faults end and at least one capable worker stays assigned to the job's queue. A ready ordinary job eventually succeeds or is explicitly cancelled. |
| ServiceAllDone | With these conditions for every ordinary job and no cancellations, the whole batch eventually succeeds. |

These conditions do not assume a fair choice of queue or job. Continuous coverage by
capable workers alone cannot ensure completion. Each new owner could leave before
finishing, even if a replacement always arrives first. The `coverage` case checks
that TLC can find this behavior under the normal policy.

## Committed operations and lost replies

[CommitRecovery.tla](CommitRecovery.tla) follows one serial client through a claim,
a checkpoint, a return, a second worker claiming the saved work with the last credit,
and completion. Requests, atomic commits and replies are separate steps. The processor
can crash between steps. Replies can be lost and acknowledged requests can arrive again
after subsequent commits.

Each operation has a stable identity. Commit the effect and its original receipt
together. Look up that receipt before checking the budget for a new claim. Returning
a historical receipt conveys no new authority. An independent table checks every
committed prefix and response, including checkpoint progress and credits. The public
history must still satisfy the queue contract.

Safety holds regardless of message delivery in the checked model. Eventual acknowledgment
requires eventual uptime, weak fairness for processing a request, and strong fairness
for sending the next request and delivering each repeatedly offered response. This
allows arbitrary finite losses while ruling out permanent suppression by duplicates.

## Scheduling, persistence and lease recovery together

[LeaseProtocol.tla](LeaseProtocol.tla) runs the service scheduler with a durable
grant journal and a host that may outlive the controller. A committed reservation and
a process that actually started are two observable events. The model reuses the
service's admission, reassignment, cancellation, restart and settlement rules. It
generalizes the serial receipt example and the watched-key technique to repeated
grants in the same state graph.

| Transition | Obligation |
| --- | --- |
| Publish | Commit the reservation, debit and receipt together. A handoff includes the last committed checkpoint. |
| Lose, Launch | Recover a lost response from the existing grant, even at zero credits. The host must still have authority to start it. |
| Expire | Start the execution lease at launch. On expiry the writer loses commit authority but retains its resource. |
| Confirm | Record the outcome when the host confirms the writer has stopped. Fencing a launch that never ran cannot produce success. |
| Collect | Honor cancellation first. Commit a reported success only while the grant is valid. Otherwise return the job to the queue. |
| PowerLoss | Keep the journal and any live writer. Revoke outstanding grants, discard uncommitted reports and obtain fresh stop confirmations after restart. |
| ReadArchive, Delayed | A historical request gets its original receipt. Delayed messages cannot start or stop a newer attempt, even with the same worker and job. |

`ResultHistory` links settlement to the outcome observed at confirmation. For example,
a capable worker can fail, transient faults can end, and the controller can then
collect the report. That attempt still failed. Recovery affects future attempts.
For a stream, success replaces the job and clears the retry cursor. A failed attempt
keeps the previous worker in the cursor. Both outcomes append work at the tail.
`RetryHistory` checks these details even when a grant expires or is revoked. A
late success on a stream could otherwise reset the cursor without changing the
public pending set or adding anything to the completed set.

Two counterexamples explain the scheduling policy. An offer that expires before launch can
circulate forever, with every grant followed by reclamation and no actual work.
A different failure occurs with two independent jobs. A resident worker's writer
times out while a second worker repeatedly leaves before starting the other job.
Excluding the resident from rotation on each timeout can keep assigning that job to
the departing worker. The resident keeps its turn but stays busy until collection.
A worker that actually changes queues stays excluded while its old writer drains.

The combined checks use weak fairness for each enabled host launch, stop confirmation
and collection, plus eventual controller uptime. They check `Released` even without
new grants or any capable worker. They never assume abstract settlement is fair.
With recurring credits and weak fairness for global dispatch, `Picked` requires a
reservation under continuous effective staffing. With one continuously assigned
eligible worker, `Started` also requires an actual launch. Both allow explicit
cancellation. Neither assumes successful execution. A host that cannot accept a
launch must eventually be withdrawn from the roster or recover. Delivery can be
retried with the same identity. Endless silence from a worker that stays listed
violates the host assumption. `Completed` and `Batch` additionally require an end
to transient faults and continuously assigned capability. With this supply for every
ordinary job, `Batch` checks that the batch eventually stays settled. Each ordinary
job must have succeeded, been explicitly cancelled, or remain queued behind an unmet
prerequisite. In a finite acyclic graph, following unmet prerequisites in a settled
batch must lead to a cancellation. Cancelling one job leaves unrelated obligations
intact. With no cancellations the whole ordinary batch must succeed.

[LeaseCases.tla](LeaseCases.tla) narrows the turnover example and supplies a
reachability test. `lease-journey` asks TLC to violate `Unreached` by taking 15 real
protocol steps. Worker 1 saves a checkpoint, the controller crashes with its writer
live, and the host confirms termination after restart. Worker 2 inherits the work,
loses the last-credit response, starts on retry, receives an old message and finishes.
This is a witness that the path exists. The unrestricted cases check the obligations
across all reachable interleavings of their finite instances.

## When an agent never replies

[LeaseSupervision.tla](LeaseSupervision.tla) checks a second operating environment.
An agent can stay assigned forever and ignore every grant, hang after launch or
lose every report. There is no fairness assumption on agent launch or reply.
A deadline may fire before launch or during execution, including after recovery.
It removes commit authority. The host must still prevent a delayed launch or
stop the old process before the controller can release the slot and resources.
The supervisor can confirm that stop independently of the agent.

| Property | What must progress | What follows |
| --- | --- | --- |
| Reclaimed | The controller eventually stays up. Continuously enabled deadlines, host stops and collections eventually run. | Every active claim drains, even with no new credits and no agent response. |
| Reoffered | Also require recurring credits, fair global dispatch and continuous effective staffing of this ready job. | Each wait ends with a reservation or cancellation, including every return after a failure. |
| Launched | With the same control service, one eligible worker stays assigned and eventually avoids pre-launch timeouts on this job. | Each ready wait leads to a real launch or cancellation. Execution may still hang every time. |
| Finished | Transient execution faults end and one continuously assigned capable worker eventually avoids both kinds of timeout on this job. | A ready ordinary job succeeds or is explicitly cancelled. Other workers can keep timing out. |
| Independent | The completion conditions hold for the job and its transitive prerequisites. | The job eventually stays successful, cancelled or queued behind a cancelled ancestor. This obligation starts before the job is ready. |

These timing conditions describe the environment. The scheduler cannot predict a
worker's response. A reservation alone cannot guarantee execution. If every offer
times out, a job can cycle through the queue forever without starting. If even the
independent host cannot certify termination, retaining ownership is necessary for
exclusion. Eventual release requires that host to recover.

Two focused checks keep the progress assumptions testable. In `monitor-island`
an unrelated third job can never succeed. The dependency chain still has its own
completion obligation. In `monitor-failover` the silent worker spends the last
credit before the capable worker joins. It may hang before or after launch. Only
the second worker to arrive can report a result. Under weak fairness of the whole
scenario step, every execution must reach success. Allowing the same silent worker
to win every retry produces an infinite counterexample.

## Changing the task graph

[DynamicQueue.tla](DynamicQueue.tla) checks all interleavings of additions,
dependency edits, explicit cancellations, replacements, grants and outcomes in
a bounded key space. It starts empty. Each key can be admitted once. One execution
slot isolates the ordering of graph changes and the old writer's final result.
[QueueGraph.tla](QueueGraph.tla) defines the transformations shared with the
storage and concurrent models below. The single-slot and two-slot models also
share the checks for accounting, dependency order, preserved history, replacement
and waiting on cancelled ancestors. These checks inspect the observed graphs
independently of the functions that update them.

* New dependencies must name current keys. An edit can change a waiting job's
  prerequisites without moving its queue position. A new prerequisite cannot
  depend on the edited key, even indirectly. A separate invariant checks that
  every nonempty subgraph has a source.
* Cancelling a parent leaves its children waiting. An explicit edit can remove
  the dependency. A replacement can also repair a cancelled parent. It introduces
  a fresh key with its own prerequisites and redirects every incoming edge in one
  step. It inherits a pending parent's place or joins the tail otherwise.
  References to retired keys are rejected. Completed jobs are immutable.
* Cancelling or replacing a running job fences its result immediately. Its old
  writer still occupies the slot until settlement. A late success can clear that
  slot but cannot finish the replacement, requeue the old key or alter dependencies.

Weak fairness applies to dispatch as a whole and to settling the current slot.
A continuously ready waiter must be picked up unless explicitly cancelled or
replaced. Adding an unmet dependency interrupts readiness. Unrelated edits cannot
restart the wait. After transient execution failures end, each admitted key must
eventually succeed, be cancelled or replaced, or be waiting on a dependency path
to an explicit cancellation. This last property is checked again after every
change. It assumes no global freeze on edits. A child whose cancelled ancestor is
never repaired can stay queued indefinitely.

## Partial writes and unknown commit outcomes

[GraphJournal.tla](GraphJournal.tla) drives ten ordered operations through a
crashable store. The client may repeat its current request or any acknowledged
request. Queue data, dependency edges and the original receipt can reach staging
in any order. A crash can leave any subset of written parts intact. Publication
requires all three parts and one atomic durable switch of the generation marker.
Recovery discards unmarked staging. The previous committed generation must survive
until the switch. This is an assumption about the storage primitive.

An independent table lists the complete graph expected after each commit. A
duplicate must return its original receipt without rewriting the graph. Safety
checks allow repeated crashes and lost replies. Eventual acknowledgement requires
eventual uptime, weak fairness of processing, and strong fairness of issuing the
next request and delivering each repeatedly offered response.

[JournalJourney.tla](JournalJourney.tla) checks reachability through a partial
replacement write, restart, publication, a second crash before acknowledgement,
retry and a historical duplicate after the child completes. It uses the same
transitions as the unrestricted storage checks.

## Waking workers and claiming work

[PullQueue.tla](PullQueue.tla) models the existing separation between waking a
worker and granting a claim. In the bridge,
[`planTurns`](../src/engine/swarm-schedule.ts) estimates demand.
[`claim_work`](../src/engine/tools/work-queue.ts) calls
[`mutateWork`](../src/engine/work-queue.ts) inside a
[store transaction](../src/engine/kernel-store.ts). That transaction selects
work against the current queue and records the claim. Workers execute in
parallel. The model needs no separate writer process or durable dispatch queue.

| Step | Effect |
| --- | --- |
| Notify | Signal idle consumers when eligible work has a free resource. A hint carries no key and confers no ownership. Duplicate hints coalesce. |
| Pull | Recheck the current queue at the call. Atomically claim one item and its resource, or return empty. Another consumer or a graph edit may have won the race. |
| Timeout before a pull | Record a missed response and request another scan. Skip the silent worker in retry order until it calls again. No claim needs releasing. |
| Stop after a claim | Keep the resource until the host confirms the attempt has stopped. Collect an authorized success or return unfinished work to the tail. A cancelled or replaced attempt only releases its slot. |

The first claim can go to any caller. After a failure, start immediately
after the last worker in cyclic ID order. Skip workers whose wake expired.
The current caller counts as responsive even if it missed an earlier wake.
A responsive busy worker keeps its place while its attempt drains. The only
durable retry state is the ID of the last worker to fail this job.

With two workers, excluding the previous worker suffices while both respond.
With three, A and B can trade failures forever while C always arrives just
too late. Even a C that would always succeed gets no chance. In cyclic order,
A followed by B puts C first. A timeout at C lets another worker retry.
The scheduler never needs to know who can succeed.

The reason for the cyclic order is simple. Fix a worker whose timeout mark
has cleared and whose future wakes receive a response. Each failed retry by
another worker moves the cursor strictly closer to this worker in cyclic
order. At most `WorkerCount - 1` such retries can pass it on the same job.
This counts claims after a failure. It gives no wall-clock bound. Eventual
contact, job pickup and release of occupied slots are separate obligations.

One volatile bit requests a scan at startup, after recovery, after a queue
change or after a missed response. An ordinary empty pull consumes its hint
without requesting another scan. Otherwise, while a preferred worker is busy,
the other worker can wake and poll forever on an unchanged queue.

After a crash, clear the hints and mark everyone unconfirmed. The next
scan can wake every idle member. A real call, even one returning empty,
restores the caller's place in retry order. `Reentry` checks both the
reset and the event needed to clear a mark. Otherwise a worker could leave,
rejoin silently and regain priority just because the host restarted.
Pending edits, unread decisions, ownership and retry positions survive.
Old attempts lose commit authority and must drain before reuse.

**Progress assumptions.** Each edit, pull or collection is a separate atomic
operation. The model allows arbitrary interleavings. It assumes no fixed
service order or bound on how many operations precede an edit.

* Safety needs no fairness. An addition goes to the tail. Linking leaves the
  order intact. A claim removes only the selected job. A stop report requires
  a previously occupied slot and stays fixed until collection or crash.
  `Drained` requires eventual uptime and fair stop confirmation and collection
  per slot. Agent silence can end in a host-confirmed failure.
* With fair rescanning and resolution of each outstanding hint by a call or
  timeout, `Renotify` gives each persistently idle worker repeated chances
  whenever free work recurs. This covers a single job cycling between failure
  and retry even though the queue empties on every claim. All workers may
  remain silent forever without erasing work.
  `Quiet` checks that empty calls settle when the queue stops changing
  and new timeouts cease, even if a stuck owner retains an old mark.
* `Picked` additionally requires that the entire pool does not remain
  marked unresponsive forever. Workers may alternate availability and every
  attempt may fail. Each continuously ready wait ends in a claim, cancellation
  or replacement. Adding an unmet dependency interrupts readiness.
* `Rotation` gives each eventually responsive worker a turn on a persistently
  failing ready job, even if nobody can finish it. Responsiveness means that
  future wakes eventually stop timing out. Checking the timeout events matters.
  A worker that timed out once and never gets another wake cannot clear its
  old timeout mark. Requiring the mark to clear would hide that starvation.
  `RetryStartsClear` checks that the initial jobs have no retry history.
  `Returned` checks which worker was recorded at collection. `RetryState` checks
  the time between collection and the next claim. An unrelated edit must
  preserve the last failed worker of a queued job. Fresh keys, including
  replacements, start clear. Keys outside the queue have no retry cursor.
  Checking only the next grant would trust a cursor the edit could have
  erased or copied from another job.
  `RetryOrder` checks each grant against the cyclic distance from
  the last failed worker. Traversing the ring backwards can still give
  everyone a turn. Three workers let the check distinguish the directions.
* `Specialist` requires just one worker per ordinary job that eventually
  stops timing out before a pull and stops failing that job when assigned.
  It does not assume that worker is selected. `Finished` checks settlement
  under that condition for all ordinary jobs. A cancelled ancestor may keep
  its children queued until repair. `Replenished` checks recurring stream
  claims and, given a reliable worker, recurring successful reports.
* `Answered` requires fair processing of edits as a class. The two editors
  have finite request lists. Only `Edited` also needs them to keep issuing
  requests and reading replies. Neither pickup nor completion needs readers.

[PullJourney.tla](PullJourney.tla) witnesses two workers waking together, an
intervening dependency edit and an empty pull. Two editors then compete to
replace the running parent. A crash preserves the winning decision, the
other request is rejected, and both the replacement and its child finish.

**Scope.** The checked-in cases use one to four workers, up to two editors,
three or four keys, one possible dependency edge and one resource per job.
Worker IDs are fixed for a run. A wake abstracts a chance to pull, including
the next call within a running turn. Signalling all idle workers explores
contention without requiring simultaneous launches. A timeout represents a
supervised opportunity that ended without a call. Timing, the bridge's
turn budgets, workspace admission and late messages
need separate checks against implementation traces. The lease, service and journal models cover some of these boundaries
independently.

## Three scheduling questions

These experiments vary one boundary at a time. Each reuses an existing
transition system and checks the additional policy separately.

### What if workers keep leaving?

[RosterPull.tla](RosterPull.tla) starts with two independent jobs. Any
worker can leave or rejoin, even while an old attempt drains. Leaving
revokes its claim and requests a scan. Rejoining cannot restore commit
authority. Only an actual pull restores a returning worker's place in
retry rotation. Counting it immediately lets a peer repeatedly rejoin
just before a retry and leave before calling, blocking a steady worker.

With eventual uptime, fair host cleanup, scans and resolution of outstanding
wakes, `Contacted` checks repeated opportunities for resident idle workers.
`Served` also needs the pool to escape the all-missed state infinitely often.
A nonempty roster alone is insufficient. Two workers can alternate leaving
after each wake so neither makes a call. `Rotates` checks each worker that
eventually stays and responds, even if every attempt fails. `Completes`
needs one such worker per job that eventually stops failing that job.
The premises do not prescribe which job or worker gets a grant.

### What survives repeated replacement?

[LineageQueue.tla](LineageQueue.tla) starts with a chain or diamond.
The request here explicitly retains the old job's prerequisites. Two fresh
keys can replace the same unfinished role twice or two different roles.
`Exact` reconstructs the expected edges from the original graph and the
successor links. Checking only the redirection of dependents can miss the
replacement losing its own prerequisites.

`Finishable` lists each role's ancestors independently of the current edges.
Once attempts succeed and dispatch and settlement are fair, every role whose
latest ancestry stays free of cancellations must finish. A cancellation in
one branch cannot excuse a stuck sibling. [LineageJourney.tla](LineageJourney.tla)
witnesses cancellation of a running middle job, two replacements and a late
success from the cancelled writer. That success only frees its slot. The
last replacement finishes and unlocks the child.

### Can urgent arrivals starve a job?

[PriorityQueue.tla](PriorityQueue.tla) models two classes. Streams are
urgent. With no outstanding bypass, the oldest urgent job that can start
gets preference. `Preferred` checks this against the original queue.
A blocked urgent job must not hide another runnable urgent job.

If a grant skips the oldest ready job, one bit records that the scheduler
owes the queue a turn in ordinary order. Until the oldest ready job gets
a grant, protect its entire resource set. Disjoint grants can continue and
must keep the bit set. Cancellations and newly satisfied dependencies can
change which job is oldest. Strict priority and clearing the bit on a
disjoint grant both admit starvation. `Debt` derives the next value of
the bit from the grant and the queue and enforces resource protection.
`StartsClear` checks the initial value. A stuck bit would otherwise disable `Preferred` after
the first grant. `Picked` uses the usual weak fairness
of grants and resolution, including when attempts fail forever. `Finished`
checks both per-job completion after recovery and completion of the entire
uncancelled batch under the capability assumptions of the fixed pool.

## When these policies interact

[CombinedQueue.tla](CombinedQueue.tla) checks [SwarmQueue.tla](SwarmQueue.tla)
with every worker allowed to rejoin. Workers can leave, return or time out at any step. Job 2 needs parent 1. An
external request may cancel the parent, replace it directly or repair a
cancellation with a fresh key. With two fresh keys the parent can change
from 1 to 4 to 5. Each replacement redirects job 2 to the newest version.
All versions use the same resources. An old attempt holds them until the
host collects its stop report. One or two streams supply work indefinitely.

**Fair service.** `FifoChoice` selects the oldest dependency-ready job
if someone can start it. While that job waits for a worker or resources,
consider runnable jobs disjoint from the head. Protect the earliest of
these across the pool. The caller takes its earliest job that is either
that alternative or disjoint from it too. This uses the current queue
and retry order. It adds no priority history.

**Optional priority.** `Urgent` gives the initial high-priority keys.
`Streams` determines which jobs refill on success. A high-priority child
must still wait for its parent. A replacement has its own key and priority.
With `Editable` empty (the default), use `Urgent <- Streams` for fixed
urgent streams or `Urgent = {}` for fair service with protection always off.

**Live edits.** An edit promotes or demotes one unfinished, current key
in `Editable`, including blocked or running work. It changes no claim or
queue position. A retry keeps the latest priority. `RankEdit` checks
the scope of each change and rules out losing it on restart.

Two retries can belong to different workers after just two failures.
Suppose A is next for the oldest job and B for a younger urgent job.
A polls and defers to B. Demote the younger job before B polls, and B
defers to A. Promoting it again can repeat this cycle forever. Both
workers keep answering. Without another scan they can also run out of
hints before either gets a grant.

If a queued job has its dependencies satisfied and its resources free,
editing its priority requests a scan unless protection is already active.
Demoting such a job also sets the existing protection bit. While protected,
edits still take effect but cannot change selection or trigger scans.
No assumption requires edits to stop.

**Choose the job across the pool before granting it to the caller.** Suppose
A fails an urgent job, B is idle and next in retry order, and A calls again
first. Looking only at A's choices would let A take an ordinary job that
holds the resource B needs. The same error can bypass an older job while
protection is active. The checks keep both counterexamples.

A pull recomputes the following decisions in a single transition.

1. A fresh job can go to the caller. For a retry, walk once around the
   worker IDs after the last failure, skipping unconfirmed peers. Include
   the current caller. If the first worker in that order is busy, wait.
   Compute this turn once per available job. The caller's choices and the
   pool's runnable jobs both follow from those turns.
2. If priority is enabled and no protection is owed, the oldest runnable
   urgent job takes precedence. Otherwise use `FifoChoice`.
3. If a peer has the retry turn for the selected job and the caller has
   no permitted alternative, return empty. The peer gets no reservation.
   It must pull again against the then-current state. A timeout or
   departure triggers a scan.
4. With priority enabled, record whether a grant skipped the oldest ready
   job. Empty pulls, roster changes, edits and restarts cannot clear
   protection. Resetting it on rejoin can starve the parent.

While the same job stays at the head, at most one conflicting urgent
grant can pass it. After that grant the fair rule protects the head, and
disjoint grants leave protection in place. This bounds interference from
priority. It gives no time bound on worker responses or resource release.

**Which state matters?** Publish the last failed worker for each queued
retry atomically with the queue and slots. Commit the protection bit
and the current priorities with them. With order `1, 2, 3`, a successful
urgent job 3 can return the queue to that order with all slots free. Job 1 should
now go first, even though job 3 went first initially. `StartsClear` checks
the initial bit and priority set. `Protected` checks the bit on grants,
edits and other steps. The priority checks compute cyclic distances
independently of the selector.

**One mark per worker.** In the pull protocol `revoked` is computed as
`missed` minus the idle workers. A grant follows a real pull and clears the
mark. While the slot is occupied, only departure or host failure can set
it. Only an idle worker can poll again, so rejoining cannot restore an
old claim. Collection clears the slot and leaves the mark in place until
the next poll. Restart starts with all workers marked and no hints.
A protocol that accepts renewals while busy would need a separate check
of claim identity before using this simplification.

**Why keep both ordering rules?** Let a parent need two resources, with a
recurring stream using each one. Starting the first job that fits lets
the streams alternate releases and reclaims so the parent never sees
both resources free (`combined-first-free`). A separate failure occurs
if a responsive worker loses its retry turn whenever busy. Other workers
can take each retry while that worker finishes independent work
(`combined-skip-busy`). These checks run with priority disabled.

**Check why a worker lost its turn or authority.** Both the roster and
combined models check `WorkerEvidence` on every step. A new missed mark
requires that worker's hint to clear, that worker to leave, or the host to
go down. A new revocation requires an occupied slot and either its owner's
departure or a host outage. Cancelling or replacing a key invalidates that
key through `Fenced`. Other workers keep their status.

Suppose A fails stream 3, then takes the parent. B is next for the retry.
The parent is cancelled and A reports a late stop. If this marks B as
unresponsive, A can immediately take stream 3 again. With disjoint resources,
B can instead have a successful report awaiting collection when the late
stop arrives. A spurious revocation makes collection discard B's success.
Both errors can happen just once and leave all future progress intact.
`RetryOrder` and `Returned` alone would trust the corrupted marks.

**Check the worker as well as the job.** Suppose only stream 3 remains.
A can repeatedly collect successful work while B never gets a hint, has
a hint stuck forever, or gets an empty reply even on a valid first pull.
The stream still makes progress in all three cases.

* `WakeCoverage` checks recurring opportunities independently of the
  choice of worker. If dependency-ready work with free resources keeps
  recurring, each continuously present worker must keep getting hints.
  If the roster stays nonempty but its members keep changing, the pool
  must still see hints. This check allows every hint to time out.
* `WakeResolved` checks that each pending hint eventually clears. A call,
  timeout, departure or crash can clear it. Only weak fairness of that
  worker's poll is assumed. If an incorrect guard keeps disabling the
  poll, weak fairness alone would permit the hint to stick forever.
* `JustifiedEmpty` checks calls that consume a hint without a grant.
  `ClaimDue` uses queue positions, occupied resources and cyclic distance
  independently of `Offers`. A higher-ranked job assigned by retry order
  to another worker can justify an empty response. Another outstanding
  hint on its own cannot. A timeout or departure is not a call.

These checks ensure opportunities to compete. They do not require an
equal share of successful grants. The three fault cases keep the peer
productive and target each obligation separately.

`QuietPool` checks that empty polls stop when the queue and roster settle
and no new timeouts occur after recovery. It allows a stuck owner and
continued priority edits. To see why polls stop, count available jobs
outside the urgent set and add one. Use zero when protected. Each edit
that can request a scan decreases this count. A promotion removes a job
from the count and a demotion sets protection. A scan consumes its
request and each empty response consumes one hint. This argument needs
no counter in the scheduler. Quiet alone would also allow stranded work,
so `Pickup` checks service separately.

The model checks queue conservation, current dependencies, resource
exclusion, claim authority and protection on every transition. Progress
assumes eventual host uptime and weak fairness of scans, per-worker
polls (including timeouts), stop confirmation and collection.
`Pickup` also requires recurring escapes from the all-missed state.
A nonempty roster alone allows every hint to expire forever.
`Turns` checks rotation for each worker that eventually stays and responds.
`Finish` and `Chain` need a worker that eventually succeeds for each relevant
job. An unrepaired cancellation may leave the child queued. `Progress`
requires repeated collection of authorized successes on a stream with a
capable resident worker. A success report followed by revocation before
collection earns no credit.

### What if one old writer never stops?

[StalledQueue.tla](StalledQueue.tla) starts from the ordinary batch.
Worker 1 takes parent 1, leaves and never confirms termination. The
replacement 5 must wait for its lock. Streams 3 and 4 use other resources.
The child waits for 5. The queue can now read `2, 5, 3, 4`.

* If either stream can go first, granting 4 and appending its next job
  restores the same order. One healthy worker can run 4 forever.
* Picking the caller's earliest job still fails when 3 is a retry for a
  peer. The caller can keep taking 4 just before the peer asks for 3.
  With a shared lock the peer always finds the resource busy.
* Always waiting for the peer would also reject 4 when the two streams
  have disjoint resources. `JustifiedEmpty` checks this case by queue
  position, resource overlap and retry distance.

`IndependentPickup` requires both streams to get repeated grants. It
assumes fair wakes, responses or timeouts, collection and stop confirmation
for the other workers. It allows every execution to fail. The usual
`Host` assumption would require worker 1 to stop and exclude the example.
The focused runs keep the host and peers online, allow arbitrary peer
failures, and use two or three workers. The guarantee requires the stalled
worker to leave retry rotation. A worker that remains trusted can still
hold the next retry turn. None of these rules releases its lock early.
Successful delivery also needs a capable worker among the remaining peers.

[CombinedJourney.tla](CombinedJourney.tla) checks reachability of one
execution in which an urgent grant bypasses the parent, the parent starts,
its worker leaves, and the parent is cancelled and replaced. The worker
rejoins and reports a late success. Only the replacement unlocks the child.
The child and an urgent job then run together on disjoint resources.

The opt-in `combined-recovery` witness follows a running parent through
two replacements with a promotion between them. After a crash and restart
the host discards the original worker's late success. Stream 3 succeeds
while job 5 waits, then 5 completes and unlocks job 2. The witness checks
reachability. `combined-evolve` checks the properties without imposing
that sequence.

## Permanent agent failure

[AgentFailure.tla](AgentFailure.tla) checks failure handling in the shared model.
An ID identifies one agent incarnation. Each failure has two points in time.

1. `LoseAgent(w)` is an environmental change. A silent agent stops answering
   hints. A broken agent can still request work and return failures. Neither
   can produce a new authorized success. The scheduler cannot inspect
   `lost` to predict an outcome. A loss can occur during a host outage.
2. `Confirm(w)` supplies evidence. In the same step, `AgentFailed(w)`
   appends one durable event and removes the agent from the roster and
   retry order. A previous departure does not suppress the event. Replaying
   evidence cannot append another event, and the old ID cannot rejoin.

| Event field | Meaning at commit |
| --- | --- |
| `agent` | The failed incarnation, also the deduplication key |
| `job` | Its occupied slot's job key, or 0 for no current job |
| `needsStaff` | True when this failure leaves no surviving admitted member |

A failed attempt, a missed wake and a temporary departure each leave
room for recovery. None can establish a permanent loss on its own.
`Reported` assumes eventual host uptime and fair processing of terminal
evidence for every lost incarnation. That assumption requires a supervisor
that can obtain the evidence after a restart. The model does not infer
permanence from a retry count or prescribe a timeout.

**Can the event actually happen?** Suppose everyone has left and the
controller receives proof of a permanent loss. If the composed transition
filters out the confirmation while `Confirm(w)` stays enabled, weak fairness
on `Confirm(w)` excludes a run that waits forever. A progress check under
that assumption can then pass even though the event cannot be recorded.

The following invariants check possible next states of `SwarmStep` without
fairness. They apply to both fixed and replaceable teams.

| Check | Required opportunity |
| --- | --- |
| `LossReady`, `ConfirmationReady` | Each admitted agent can fail invisibly, even during an outage. Online, each unconfirmed loss can be recorded even when the roster is empty. |
| `HostReady` | The controller can restart. An outstanding scan can wake an idle resident when unblocked work exists and a hint is due. |
| `PollReady` | Each pending hint can time out. Unless its worker has fallen silent, the worker can also respond. |
| `SettlementReady` | Supervision can report a stopped attempt as failed. A qualified, authorized owner without a loss can report success. Each reported slot can be collected. |

These are opportunities. A permanently stuck execution can still keep its
resources if no stop is ever confirmed. Eventual processing needs the
separate fairness assumptions.

**Result ordering.** Collection can still commit an already reported
success before the failure decision. If the failure decision wins, the
occupied slot loses authority immediately. A delayed success can confirm
termination but cannot complete the job. Resources stay held until
collection. The unfinished job returns to the tail unless explicitly
cancelled or replaced. Committed successes remain final.

**Recovery.** `Journal` checks the append, identity, job, exhaustion flag
and preservation of earlier events. `AtomicExit` checks that the same
step removes exactly this ID from the roster and pending wakes, marks
it missed, adds its vacancy and preserves all occupied slots.
`Isolated` checks membership and revocation. `NoDeadCredit` checks
the outcome of collection.
`Reclaimed` needs fair stop confirmation and collection. With those
assumptions and fair scans and pulls, `Handoff` requires pickup when a
responsive survivor remains. `Recovered` additionally requires a survivor
capable of finishing the particular job. It excludes failed agents even
if they never reported a failure on that job.

The last failure signals an empty team immediately, even if a writer has yet to
stop. Once cleanup is possible, `AllDown` requires empty slots and all
unfinished current work back in the queue. `agent-journey` witnesses a
failed owner of job 1, successful takeover, loss of the second agent and
job 2 still queued. This case uses a fixed population.

## Replacing failed agents

[AgentStaffing.tla](AgentStaffing.tla) checks teams with `Seats` initial members and a
finite reserve of fresh IDs. It uses the same queue, resource checks,
retry order, priority rule and collection protocol. Each ID denotes one
incarnation for its entire lifetime. The model separates three decisions.

| Decision | Durable change | What can still be pending |
| --- | --- | --- |
| `Confirm(w)` | Record the failure, revoke authority and open a ticket keyed by `w`. Set `needsStaff` when the last admitted member fails. | The old process may still hold resources. A peer can remain at work. |
| `Admit(w)` | Fulfill the ticket for predecessor `w` by admitting a fresh ID. | The new member still has to poll. It can take disjoint work while an old writer drains. |
| `Warn` | Record the job, team and team revision when an outstanding job has no qualified member. | Work stays outstanding. A later hire can supply the missing skill. |

**Open positions.** The manager reconstructs `Tickets` by subtracting
the predecessors in `hires` from the failed IDs in `events`. A failure
creates a vacancy even when a peer remains. An admission removes exactly
its predecessor from this set. Recovery needs no separately mutable ticket
list. The event field `needsStaff` describes exhaustion at the time of
failure. The current view `NeedsStaff` clears as soon as anyone joins
as a replacement. Temporary absence cannot set it.

A position can change hands repeatedly. For example, with one seat,
`hires = <<1, 2>>` means that 2 replaced 1 and 3 replaced 2. Admissions
commit one at a time. Each ticket authorizes one admission, even across a
restart. The model represents delivery delays as time spent waiting for
that decision. Once the ticket is consumed, retries have no effect.
Provider internals and external notification delivery are outside this
boundary.

**Which result counts?** A late report for a revoked slot can still
establish that the old writer stopped. After collection, `Replay(w)` can
deliver a stale success while a different incarnation holds that key.
The new owner may be an existing peer or a replacement and may already
have reported failure or success. `ReplayReady` checks that the composed
step permits delivery in each such online state. `NoAlias` checks that
only the delivery observer bit changes. In particular, a stale success
cannot overwrite a failure awaiting collection. Lease identity within a single
incarnation is checked separately by the lease models.

**When is a warning justified?** The watched key is the original parent
1. Its qualification set is declared per incarnation. Unqualified members
can attempt it and fail, and can still complete other jobs. The team counts
all admitted members without a confirmed loss, including temporarily
absent members. An empty team already has a staffing signal. A nonempty
team with no declared specialist for this pending key needs a separate
warning, even if nobody polls. Each admission or confirmed loss creates a
new revision. Restart, missed calls and retries preserve the current
revision. Cancellation, replacement or success ends monitoring of this
key. Repeated errors alone cannot prove that a qualified worker will
never succeed.

For example, keep the initial member in `staff` responsive and let it
succeed on stream 3 and fail on every attempt at job 1. The stream keeps
advancing, job 1 keeps returning to the queue and the child waits forever.
There is no terminal agent failure to trigger a hire. The warning makes
this condition visible without cancelling any job.

The checks reconstruct the outstanding job from queued and active work,
check the roster against the two histories, and look for a matching notice
in the entire log. They count failed and replaced IDs to check the revision
independently of the manager's counter. In `staff-gap` neither incarnation
has the skill. Suppose the first member fails after a warning. Admitting
its replacement creates another uncovered team. A continuing gap requires a new
warning even if everyone is temporarily away. The completion premise of
`Resumed` requires a qualified final worker and does not apply in this case.

| Check | Obligation |
| --- | --- |
| `PositionsOK`, `StaffHistory` | The number of members without a confirmed failure plus open tickets equals the seat count. Only admitted IDs participate. Events describe the cohort at commit and every admission consumes one outstanding ticket. |
| `DemandOK` | The current team is empty exactly when every seat has an outstanding ticket. |
| `AdmissionReady`, `AlertReady` | Online with a reserve, every open position can be filled even while its old execution runs. An outstanding capability warning can be recorded even when all members are away. |
| `QualifiedResult`, `AlertHistory` | Only a qualified owner can complete job 1. Warnings are accurate, durable and unique per revision. |
| `Escalated` | With eventual uptime and fair warning processing, a persistent capability gap is reported. |
| `Restaffed` | With eventual uptime, terminal evidence and fair provisioning, each loss is recorded and replaced or the supply of fresh IDs is exhausted. This check requires no worker response or cleanup. |
| `Exhausted` | After losing every incarnation, fair stop confirmation and collection leave all current unfinished work queued and every seat awaiting staff. |
| `Resumed` | After enough losses to need the final ID, fair service and an eventually responsive, resident and capable final incarnation ensure completion of job 1 unless explicitly cancelled or replaced. Admission and pickup are checked along the way. |

[StaffingJourney.tla](StaffingJourney.tla) connects these decisions in
one execution. A request survives a crash. The first replacement joins
before the old slot is collected. A warning is recorded and stream 3 succeeds
while job 1 lacks a specialist. A delayed success cannot settle the new
attempt. The second owner also fails holding job 1, then a third incarnation
finishes it. This is a reachability check. `staff-chain` checks the contract
over all paths in its bounded configuration.

## Optimistic concurrency reference

This alternative explores speculative grants, editor snapshots and conflicts.
Those mechanisms are specific to this model. The bridge already serializes
queue mutations in its store. Both policies share graph decisions and public
safety checks in [QueueCore.tla](QueueCore.tla).

[ConcurrentQueue.tla](ConcurrentQueue.tla) puts two workers and one editor on
the same durable queue. Each case supplies a finite sequence of requests via
`Commands`. An editor can add child 2, link it to parent 1, cancel the parent
or replace it with a fresh key. Four-key cases start with independent work on
key 3. Each position is a distinct request, even if its payload repeats.
Historical retries of a single request are covered by the journal.

* Check admission at publication. Only a queued child can gain a dependency.
  A cancelled parent can be replaced. A retired parent cannot be linked,
  cancelled or replaced again. A rejected edit leaves the graph unchanged.
  An independent check derives valid reasons for rejection from the public
  graph, so an editor that rejects every request fails the contract.
* Both workers may select the same waiter. Recheck the oldest runnable job
  at grant. For example, one worker can fail and return the job to the tail
  while another worker still holds an offer for its former position.
* The editor snapshots the queue, then publishes. An intervening grant or
  collection invalidates the snapshot even if the queue later looks identical.
  After a conflict, serialize one retry. Repeated failures and reclaims can
  otherwise prevent publication forever. Host stops and crashes remain possible.
* The concurrent model records whether a private draft survives a crash.
  Fragment order and torn writes belong to `GraphJournal`. A restart discards
  the draft and preserves the committed queue and outstanding decision. Worker
  commits must also preserve this receipt.
* Key 1 and its replacement share a resource. Crash revocation must survive
  restart until the host confirms the old attempt has stopped and collection
  releases the slot. A cancelled or superseded attempt can only release its
  slot. Failed or revoked work still in scope returns to the tail, even if a
  revoked worker reports success.

Progress assumes eventual uptime and weak fairness for each enabled editor step.
Even a failed publication counts as a step. With fair stop confirmation and
collection, each slot drains. With fair offer selection as a whole and grant
processing per worker, every continuously eligible job is eventually claimed
or explicitly cancelled or replaced, even under permanent execution failure.
A new unmet dependency suspends eligibility. After execution faults end and
the editor finishes, the queue must eventually contain only jobs blocked by
an explicit cancellation. Repairing the parent removes this exception.

[ConcurrentJourney.tla](ConcurrentJourney.tla) observes a single execution
through a publication conflict, a crash with a private draft and both slots
busy, an old success pending across replacement, discard of that report, a
second crash before acknowledgement and completion of all current jobs.
It uses the unrestricted transitions to check that these races can occur together.

## Checking the checks

`./check.sh /path/to/results mutations` runs the healthy graph, journal,
concurrent, pull, roster, lineage, priority, combined, cross-queue, stalled, agent and staffing cases, their
default witnesses and the fault matrix in [mutations.sh](mutations.sh). Each mutant runs against its named guarantee
in isolation. The runner requires a matching violation
and trace, including a loop or stuttering step for a liveness counterexample.
A surviving mutant, missing target, duplicate fault, unrelated error or missing
trace fails the run. Successful detections are recorded in `detected.tsv`.

The manager fault cases use [SwarmFaults.tla](SwarmFaults.tla). Each
of these configurations substitutes one operator. For example,
`NeedsStaff <- StaleSignal` makes a replacement inherit the old exhaustion
flag. `staff-stale` must then violate `DemandOK`. Healthy cases have no
dependency on this fault module.

When adding a guarantee to these models, declare it in the corresponding
invariant or property list and add a fault that violates it. The runner checks
coverage before launching the checker. The default suite includes these cases.
[Queue model checks](../../../.github/workflows/queue-model.yml) runs the focused
suite on GitHub when model files or that workflow change. The model job has a
20-minute timeout.

## Run the checks

Use Java 17 and the TLA+ tools jar (tested with TLC from tla2tools 1.8.0).
From this directory, choose an output directory outside the checkout.

```sh
export TLA2TOOLS=/absolute/path/to/tla2tools.jar
export JAVA=/absolute/path/to/java
./check.sh /path/to/results
./check.sh /path/to/results flapping keep-rank commit zero-retry
./check.sh /path/to/results lease-journey lease-turnover skip-busy
./check.sh /path/to/results monitor-failover silent-retry expired-stream
./check.sh /path/to/results mutations
./check.sh /path/to/results pull pull-race pull-shared pull-journey
./check.sh /path/to/results pull-one pull-trio pull-four pull-trio-shared
./check.sh /path/to/results pull-any-peer pull-partial pull-skip-retry pull-prepend pull-instant
./check.sh /path/to/results pull-stream pull-repair pull-wait-peer pull-lost-wake pull-spin
./check.sh /path/to/results concurrent-wide concurrent-repair-wide concurrent-journey
./check.sh /path/to/results concurrent-cancel concurrent-obsolete concurrent-arrivals
./check.sh /path/to/results roster roster-trio roster-eager
./check.sh /path/to/results lineage lineage-diamond lineage-journey lineage-forget
./check.sh /path/to/results priority priority-background priority-retry priority-chain
./check.sh /path/to/results combined-fifo combined combined-child
./check.sh /path/to/results combined-first-free combined-skip-busy
./check.sh /path/to/results combined-fifo-wide combined-mixed combined-wide
./check.sh /path/to/results combined-split combined-journey
./check.sh /path/to/results combined-live combined-evolve combined-recovery
./check.sh /path/to/results combined-switch combined-passive combined-edit-spin
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results combined-evolve-all
./check.sh /path/to/results combined-local combined-skip combined-churn
./check.sh /path/to/results pull-forget-turn combined-forget-turn combined-inherit
./check.sh /path/to/results combined-omit combined-defer combined-reserve
./check.sh /path/to/results combined-miss-peers combined-revoke-peers
./check.sh /path/to/results stalled-pair stalled stalled-apart
./check.sh /path/to/results stalled-any stalled-local stalled-serial
./check.sh /path/to/results agent agent-solo agent-journey
./check.sh /path/to/results agent-transient agent-absent agent-revive agent-credit agent-strand
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results agent-live agent-trio
./check.sh /path/to/results staff staff-pair staff-gap staff-journey
./check.sh /path/to/results agent-offline-loss agent-no-peer staff-busy staff-away-alert
./check.sh /path/to/results agent-wait-loss agent-no-wake agent-no-poll agent-no-timeout
./check.sh /path/to/results agent-no-stop agent-no-success agent-no-collection
./check.sh /path/to/results agent-no-replay staff-after-report staff-overwrite
./check.sh /path/to/results staff-version staff-old-warning staff-absent
./check.sh /path/to/results agent-split staff-stale staff-away staff-partial
./check.sh /path/to/results staff-alias staff-amnesia staff-once staff-speculate staff-mute
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results staff-chain staff-pool
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results combined-unlocked combined-contended combined-four
./check.sh /path/to/results combined-trio
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results combined-stress
./check.sh /path/to/results graph-wide
./check.sh /path/to/results wide lease-parallel lease-shared
./check.sh /path/to/results lease-pipeline
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results lease-pipeline
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results lease-trio
TLAV=/absolute/path/to/tlav ./check.sh /path/to/results monitor-shared monitor-parallel monitor-pipeline
```

The runner defaults to TLC. Setting `TLAV` selects a compatible native executable
and requires no Java installation or jar. Both use 16 workers and `-lncheck final`.
Each run writes the source, configuration, exit code and log for each case in a fresh
directory. For comparisons use identical copies of the model and configuration,
check the final state counts and temporal checks, and measure elapsed time and peak
resident memory separately.

Twenty-eight additional cases are opt-in, including `staff-chain`, `staff-pool`,
`agent-live`, `agent-trio`, `pull-stream`, `pull-repair`,
`pull-four`, `pull-trio-shared`, `combined-wide`, `combined-fifo-wide`,
`combined-mixed`, `combined-trio`, `combined-stress`, `combined-evolve`,
`combined-evolve-all`, `combined-recovery`, `combined-unlocked`,
`combined-contended` and `combined-four`. TLC heap limits
are 6 GiB for `pull-shared`, `combined-wide`, `combined-fifo-wide`,
`combined-mixed`, `combined-trio`, `combined-evolve` and `combined-recovery`,
8 GiB for `graph-wide`, `lease-shared`, `pull-stream` and `pull-repair`, 12 GiB for
`wide`, 16 GiB for `lease-parallel`, 24 GiB for `lease-pipeline`,
`pull-trio-shared`, `combined-stress`, `combined-evolve-all`, `combined-unlocked`,
`combined-contended` and `combined-four`, and 48 GiB for `lease-trio`. The three corresponding `monitor-` cases use the same
limits as their `lease-` counterparts.
The runner allows 8 GiB for `agent-live`, `staff-chain`, `staff-journey` and `staff-once`,
and 32 GiB for `agent-trio` and `staff-pool`.
All other cases use a 2 GiB heap. These limits apply only to the Java
heap. Allow extra memory for the process and ample disk for the state graph.

The general queue cases start from every initial order and the service cases also
vary the initial roster and budget. The focused `flapping` scenario starts from a
single order and roster. [QueueCases.tla](QueueCases.tla) defines
the finite resource, eligibility and capability assignments.

| Cases | What they exercise |
| --- | --- |
| solo, specialists | One worker under continuous arrivals, then three jobs each requiring a different worker for success |
| contention, failures | Two infinite streams competing with one job for two resources, including a run where nobody can succeed |
| dependency, mixed | Prerequisites, restricted workers, and up to four jobs with two streams and three workers |
| unstaffed | One job has no eligible worker and must not block ready jobs |
| fence | Revocation, delayed replies and reassigning the same worker |
| rotation, transfers | Retry rotation under changing rosters in one or two queues |
| pressure, flapping | Cross-queue resource contention and changing protection of older jobs |
| replenish, unavailable | Dependencies with refills, then repeated pickup when no worker can succeed |
| release | Each claim resolves even after the entire roster leaves |
| exhausted | Two outstanding claims can drain without another credit |
| commit | Checkpoint handoff, duplicate requests, crash recovery and lost replies |
| lease-failure, lease-handoff | Failed attempts with no capable worker, then worker rotation with two credits |
| lease-chain, lease-turnover | A dependent job and a permanently staffed worker alongside a departing worker |
| lease-parallel, lease-shared | Concurrent writers on independent jobs, then two queues competing for one resource under continuous arrivals |
| lease-pipeline | Two workers on two queues, a dependent pair and a background stream competing for one resource, with a single credit per refill and a specialist per job |
| lease-trio | The same dependency and contention with three workers in one queue, each the only capable worker for one job |
| monitor-silent, monitor-survivor | A worker that cannot succeed, then two workers with one specialist. Either can remain silent indefinitely. |
| monitor-chain, monitor-island | A dependency chain alone and alongside an unrelated job nobody can finish |
| monitor-failover | A silent first owner, independent fencing and handoff to a capable late arrival |
| monitor-shared, monitor-parallel, monitor-pipeline | Repeat the corresponding lease cases with independent supervision and arbitrary agent silence |
| graph, graph-wide | Live edits, replacement and cancellation with three or four distinct keys |
| journal | Partial graph commits, replay across generations and eventual acknowledgement |
| concurrent, concurrent-repair | Two workers race with dependency edits and replacement, with and without prior cancellation |
| concurrent-wide, concurrent-repair-wide | Add the child during service while a third job competes for the two slots |
| concurrent-empty | Dispatch, crash and recover with no edits |
| concurrent-cancel | Cancel a parent without a repair and keep its blocked child queued |
| concurrent-obsolete | Try linking, cancelling and replacing an already retired parent |
| concurrent-arrivals | Request a link before admission, repeat admission, then link and replace |
| concurrent-cancel-first | Repeat cancellation, then link to the cancelled parent and repair it |
| pull | Two consumers, one editor, timeouts before a claim and recovery after a claim |
| pull-one, pull-trio | Retry alone or rotate across three workers while an editor links and replaces |
| pull-four | Four workers and two initial jobs without edits |
| pull-trio-shared | Three workers, two editors and a stream sharing the parent's resource |
| pull-race | Two editors request the same replacement |
| pull-shared | Two editors and a continuous stream sharing the parent's resource |
| pull-stream, pull-repair | Two editors and an independent stream with alternative request orderings |
| roster, roster-trio | Two or three workers leaving and rejoining during pulls, retries and recovery |
| lineage, lineage-diamond | Two replacements in a chain or diamond, with cancellation and late reports |
| priority, priority-background | Urgent streams competing for both resources, then one competing and one disjoint stream |
| priority-retry, priority-chain | Two workers with specialist retries, then a dependency and resource conflicts |
| combined-fifo, combined-child | One recurring stream with no priority, then with only the dependent child marked urgent |
| combined-fifo-wide, combined-mixed | Two recurring streams with neither urgent, then only stream 3 urgent |
| combined, combined-split | Two workers with a replaceable parent, its child and one urgent stream competing with the parent or the child |
| combined-trio, combined-wide | Three workers with one urgent stream, then two workers with two streams contending for opposite sides of a two-resource request |
| combined-live | Repeated priority changes to stream 3 with one possible parent replacement |
| combined-evolve, combined-evolve-all | Two possible replacements with live priority edits to the stream, then to any current unfinished key |
| combined-unlocked | Three workers with no resource conflicts and live changes to stream priority |
| combined-contended | Two streams can change priority independently and need a common third resource as well as different resources of the parent |
| combined-four | Four workers competing for retries while stream priority, membership and the parent can change |
| combined-stress | Three workers and both streams with arbitrary roster changes, crashes and repair |
| cross | Four queues share slots, workspaces and locks across a parent fault and continuing arrivals |
| stalled-pair, stalled | A departed writer retains its lock while one or two peers serve two streams sharing another lock |
| stalled-apart | Two peers retry streams on disjoint resources while the old writer drains indefinitely |
| agent, agent-solo | A silent failure with or without a peer that can permanently fail while still responding |
| agent-journey | An agent fails holding the parent, a peer completes it, then every agent is lost |
| agent-live, agent-trio | Permanent loss during stream priority changes, or with three agent identities |
| staff | One seat, two incarnations and a specialist in reserve |
| staff-pair | Two initial members with one specialist and no reserve, separating partial vacancies from total loss |
| staff-gap | The initial member and the replacement both lack the watched skill. Check warnings across team revisions |
| staff-journey | Loss, restart, admission before cleanup, a capability warning, stale success, another loss and eventual completion |
| staff-chain | One seat with two replacements, only the last incarnation qualified for job 1 |
| staff-pool | Two seats sharing one spare, with concurrent work, departures and outages |
| wide | Three workers, two queues, two streams and a specialist per job, with arbitrary moves and restarts |

The negative controls must produce the expected counterexample. The runner treats
parse failures, unrelated violations and unexpected successes as failures.

| Case | Mutation or stronger claim | Expected violation |
| --- | --- | --- |
| drop | Remove a failed job | Conservation |
| greedy | Allow the same worker to reclaim the job forever | AfterRecovery |
| bypass | Let younger jobs take resources that the head needs | Pickup |
| recycle | Reuse a retired claim key for the same worker | NoStaleCommit |
| early | Hand out a new claim before the old writer has stopped | NoOverlap |
| cross-early | Drop the parent's claim at revocation before its process stops | Exclusive |
| cross-priority | Permit a second conflicting urgent grant during protection | Protected |
| cross-hidden | Hide an older queue while another worker holds its workspace | Finish |
| cross-hog | Let a long turn keep the last slot despite an older disjoint job | Refill |
| cross-late | Commit an obsolete result on exit | Fence |
| queue-bias | Always prefer queue 1 when it has work | ServicePickup |
| premature | Count a worker whose previous writer is still stopping | ServicePickup |
| keep-rank | Preserve rank across repeated loss of staffing | ServicePickup |
| rejoin | Restore authority on rejoining | Fence |
| mint | Restore spent credits on restart | CrashSafe |
| coverage | Assert completion under continuous coverage alone | CoverageAlone |
| orphan | Require a worker to remain on the roster for reclamation | Released |
| stuck-claim | Require credit to settle an existing attempt | NoStranded |
| lost-record | Lose an unacknowledged receipt on crash | Consistent |
| double-save | Apply a retried checkpoint twice | Consistent |
| zero-retry | Check the cost of a claim before looking up its receipt | Recovered |
| stale-reply | Return the latest state for a historical request | OriginalReply |
| expire-offer | Expire an undelivered offer | Started |
| skip-busy | Skip the resident worker after a timeout | Started |
| charge-retry | Require a positive balance to deliver an existing grant | Released |
| debit-again | Charge a second credit on retry | DebitOnce |
| release-early | Release a reservation with its writer still live | BoundWriters |
| skip-fence | Reclaim a lost grant before the host has fenced it | FencedRelease |
| old-stop | Accept an old stop by worker name alone | SoundStop |
| trust-receipt | Use a historical receipt to start a new attempt | ReplaySafe |
| forget-save, forget-receipt | Lose a checkpoint or a retained receipt on crash | CrashDurable |
| rewind | Omit saved progress from a new grant | Handoff |
| reply-latest | Return the current grant for a retired identity | OriginalReply |
| accept-expired | Commit a success after lease expiry | ExpiredFence |
| rejudge | Recompute success at collection after an earlier failure | ResultHistory |
| cancelled-parent | Require even a child of a cancelled job to finish or be cancelled | NoBlockedChildren |
| expired-stream | Accept a late success from an expired stream writer and clear the retry cursor | RetryHistory |
| no-start-timer, no-run-timer | Disable the deadline before launch or during execution | Reclaimed |
| no-stop | Remove the supervisor's ability to confirm a stop independently | Reclaimed |
| roster-only | Expect actual launch solely from continuous assignment despite unlimited pre-launch timeouts | RosterAlone |
| silent-retry | Allow the silent worker to take every retry after the capable worker joins | FailoverDone |
| graph-drop | Release a failed attempt without putting the job back | Accounted |
| graph-cycle | Accept a transitive cycle through an edit or replacement | Acyclic |
| graph-not-ready | Start a child before its prerequisites have succeeded | InOrder |
| graph-live-edit | Edit a running job's dependencies | Frozen |
| graph-reuse | Free the old execution slot as part of replacement | SlotHeld |
| graph-forget | Erase the admitted keys and their history | Identity |
| graph-missing-edge | Drop an incoming edge when redirecting a child | Replacement |
| graph-cascade | Implicitly cancel the children of a cancelled parent | ExplicitCancel |
| graph-late | Accept the old writer's success after replacement | NoLateResult |
| graph-no-drain | Leave a fenced writer in the slot forever | Drain |
| graph-bypass | Repeatedly grant a younger ready job | Pickup |
| graph-forever | Keep failing attempts even after execution recovers | Progress |
| journal-marker | Publish before the dependency edges are durable | WholeImage |
| journal-ticket | Commit without the original receipt | Receipted |
| journal-promote, journal-rollback | Expose staging or roll back the committed generation on restart | Durable |
| journal-reapply | Restore an earlier graph when receiving an old request | ReadOnlyRetry |
| journal-early | Send a response before publication | NoEarlyAck |
| journal-latest | Return the newest graph to a historical request | OriginalReply |
| journal-wait | Require prior acknowledgement before re-reading a lost receipt | Acknowledged |
| concurrent-duplicate | Grant two offers for the same job without rechecking | Unique |
| concurrent-overlap | Start the replacement while the old worker still holds its resource | Exclusion |
| concurrent-stale | Grant an old offer after a new dependency blocks the job | Coherent |
| concurrent-torn | Publish a replacement with the old dependency graph | Coherent |
| concurrent-discard | Erase a failed job from the queue and admission history | Retained |
| concurrent-edge | Silently drop the dependency during replacement | Rewired |
| concurrent-overwrite | Publish a snapshot invalidated by a worker commit | EditIsolation |
| concurrent-refuse | Reject every edit, including valid requests | EditIsolation |
| concurrent-old-key | Accept a link to a retired parent | EditIsolation |
| concurrent-amnesia | Lose crash revocations on restart | SlotSafety |
| concurrent-early | Release a revoked slot without confirmation | SlotSafety |
| concurrent-cut | Grant a still-eligible offer after the job moved behind another waiter | GrantOrder |
| concurrent-promote, concurrent-forget | Recover an unpublished queue fragment or lose a committed decision | Durable |
| concurrent-clobber | Clear the pending edit receipt during a worker commit | ReceiptStable |
| concurrent-late, concurrent-unfence | Commit success after replacement or revocation on crash | Authorized |
| concurrent-spin | Keep retrying optimistically under continuous interference | Edited |
| concurrent-strand | Never collect a revoked worker | Drained |
| concurrent-bypass | Repeatedly choose a younger job over a ready head | Picked |
| concurrent-fail | Permit execution failures after recovery | Finished |
| pull-any-peer | Let two workers alternate retries forever and bypass a third | Rotation |
| pull-partial | Contact just one worker after everyone times out | Renotify |
| pull-skip-retry | Omit timed-out workers whenever only one waiting job remains and a peer is responsive | Renotify |
| pull-prepend | Insert a new job ahead of pending work | EditIsolation |
| pull-instant | Manufacture a success report in the claim step | SlotSafety |
| pull-forget-turn | Clear all retry records on a committed queue change | RetryState |
| pull-reverse | Rotate backwards after failure with three workers | RetryOrder |
| pull-warm | Treat all workers as responsive on recovery without new calls | Reentry |
| pull-auto | Grant ownership during notification | ClaimOnly |
| pull-wait-peer | Keep waiting for a consumer that never calls | Picked |
| pull-lost-wake | Omit the rescan after pre-claim timeout | Renotify |
| pull-spin | Rearm every scan even when a pull finds nothing | Quiet |
| pull-double | Grant the same job to both workers | Unique |
| pull-overlap | Ignore a busy resource | Exclusion |
| pull-torn | Replace a key without publishing the redirected edges | Coherent |
| pull-discard | Drop a failed job from both history and the queue | Retained |
| pull-edge | Delete a dependency on replacement | Rewired |
| pull-cross-reply | Answer every pending editor using one decision | EditIsolation |
| pull-forget | Reopen a committed decision after restart | Durable |
| pull-bad-ack | Forget a reply without advancing the sequence | ReceiptStable |
| pull-amnesia | Forget revoked slots on restart | SlotSafety |
| pull-cut | Grant a younger free job first | GrantOrder |
| pull-unfence | Accept a revoked success | Authorized |
| pull-bias | Postpone edits while jobs are ready or running | Answered |
| pull-no-ack | Disable reading a decision | Edited |
| pull-strand | Ignore a revoked slot forever | Drained |
| pull-bypass | Let younger work repeatedly bypass the head | Picked |
| pull-stop-refill | Permanently retire a successful stream | Replenished |
| pull-front | Send failed work to the front | Returned |
| pull-greedy | Always allow the same worker to retry | Specialist |
| pull-lose-success | Requeue every successful ordinary job | Finished |
| roster-eager | Restore retry preference on rejoin before a pull | Served |
| roster-ghost | Let a departing worker keep its claim authority | MembershipOK |
| roster-rejoin | Restore an old claim's authority on rejoin | Authority |
| roster-no-scan | Omit the new scan on departure | Contacted |
| roster-greedy | Allow a failing worker to monopolize retries | Rotates |
| roster-lose-success | Return successful work to the queue | Completes |
| lineage-forget | Drop the prerequisites of the replaced job | Exact |
| lineage-stale | Stop dispatch because an obsolete version was cancelled | Finishable |
| priority-sticky | Permanently disable urgent preference after one grant | Debt |
| priority-strict | Always favor runnable urgent jobs | Picked |
| priority-forget | Clear the protection bit after disjoint work | Picked |
| priority-no-drain | Allow new conflicts while the oldest job waits | Picked |
| priority-ignore | Use ordinary order even when preference is due | Preferred |
| priority-first | Put blocked urgent jobs ahead of runnable urgent jobs | Preferred |
| priority-greedy | Skip worker rotation on retry | Finished |
| stalled-any | Let one recurring job repeatedly pass an older alternative behind a blocked head | IndependentPickup |
| stalled-local | Pick the caller's first alternative even when it blocks an older retry assigned to a peer | IndependentPickup |
| stalled-serial | Deny independent work while a peer has the retry turn for an older alternative | JustifiedEmpty |
| agent-transient | Treat a missed response as proof of permanent failure | Journal |
| agent-duplicate | Record a terminal notification twice | Journal |
| agent-forget | Lose the failure journal on restart | Journal |
| agent-job | Report an occupied slot as idle | Journal |
| agent-no-signal | Suppress the request for staff on the last failure | Journal |
| agent-offline-loss | Allow latent failure only while the controller is online | LossReady |
| agent-no-peer | Drop confirmations when no worker is present | ConfirmationReady |
| agent-wait-loss | Require every admitted agent to fail before restart | HostReady |
| agent-no-wake | Suppress new hints after a confirmed failure | HostReady |
| agent-no-poll | Allow only timeouts or departures to clear hints after a confirmed failure | PollReady |
| agent-no-timeout | Block timeouts after a latent loss | PollReady |
| agent-no-stop | Prevent supervision from reporting a failed owner's stop | SettlementReady |
| agent-no-success | Suppress successful reports from current members | SettlementReady |
| agent-no-collection | Keep all occupied slots after a confirmed failure | SettlementReady |
| agent-no-replay | Disable stale delivery when the original team has no reserves | ReplayReady |
| agent-split | Publish the failure while leaving the owner on the roster | AtomicExit |
| agent-revive | Allow a failed incarnation to rejoin | Isolated |
| agent-absent | Ignore terminal evidence after a departure | Reported |
| agent-wait | Require a failed agent to confirm its own termination | Reclaimed |
| agent-credit | Accept a failed owner's success after revocation | NoDeadCredit |
| agent-skip | Keep waiting for the failed agent's retry turn | Handoff |
| agent-requeue | Return a survivor's successful job to the queue | Recovered |
| agent-strand | Never collect revoked slots after the last failure | AllDown |
| staff-stale | Keep the last failure's exhaustion flag after admitting a replacement | DemandOK |
| staff-away | Treat a temporarily absent team as permanently lost | DemandOK |
| staff-partial | Report an empty team when only one of two seats is vacant | DemandOK |
| staff-drop | Confirm a loss without opening a ticket | PositionsOK |
| staff-amnesia | Forget admissions on restart and reopen fulfilled tickets | StaffHistory |
| staff-bypass | Admit a reserve through an ordinary rejoin | PositionsOK |
| staff-duplicate | Reuse an already fulfilled ticket | StaffHistory |
| staff-busy | Block every admission while any execution holds a slot | AdmissionReady |
| staff-away-alert | Drop capability warnings when no worker is present | AlertReady |
| staff-after-report | Disable stale delivery once the current owner reports a result | ReplayReady |
| staff-overwrite | Replace a pending failure report with another incarnation's success | NoAlias |
| staff-alias | Credit a stale success to another owner of the same key | NoAlias |
| staff-pretend | Let an unqualified member complete the watched job | QualifiedResult |
| staff-speculate | Treat temporary silence as a missing qualification | AlertHistory |
| staff-version | Advance the warning revision only on loss and skip admissions | AlertHistory |
| staff-old-warning | Let an earlier team's warning suppress the current one | Escalated |
| staff-absent | Delay reporting a missing skill until someone is present | Escalated |
| staff-repeat | Duplicate a warning in one team revision | AlertHistory |
| staff-forget | Forget recorded warnings on restart | AlertHistory |
| staff-mute | Suppress every capability warning | Escalated |
| staff-wait | Require the old execution to drain before admission | Restaffed |
| staff-once | Stop provisioning after the first replacement | Restaffed |
| staff-strand | Leave revoked slots occupied after the supply runs out | Exhausted |
| staff-requeue | Requeue the final specialist's successful result | Resumed |
| combined-miss-peers | A late stop for a fenced key marks idle peers as unresponsive | WorkerEvidence |
| combined-revoke-peers | A late stop for a fenced key revokes a peer's pending success on a disjoint resource | WorkerEvidence |
| combined-omit | Repeatedly notify only one idle worker on fresh stream work | WakeCoverage |
| combined-defer | Disable a worker's poll whenever a peer also has a hint for fresh work | WakeResolved |
| combined-reserve | Return empty because another worker has a hint, even though that worker has no claim | JustifiedEmpty |
| combined-forget-turn | Clear unrelated retries on parent cancellation or replacement | RetryState |
| combined-inherit | Copy a failed parent's retry record into its replacement | RetryState |
| combined-switch | Rescan on priority changes but let the next promotion undo a demotion before a grant | Pickup |
| combined-passive | Change priority without requesting a fresh scan | Pickup |
| combined-edit-spin | Rescan on every priority change even when selection is protected | QuietPool |
| combined-reset | Forget live priority changes on restart | RankEdit |
| combined-short | Leave the child pointing to the intermediate parent on the second replacement | Linked |
| combined-leak | Give a recurring stream priority when the urgent set is empty | Protected |
| combined-cascade | Cancel the child with its parent | HistoryOK |
| combined-local | Consider only the caller when deciding urgent preference | Priority |
| combined-skip | Ignore a protected job that a different worker can start | Protected |
| combined-first-free | Take the first runnable job even if it delays a blocked head forever | Pickup |
| combined-skip-busy | Skip responsive workers in retry order while they are busy | Turns |
| combined-early | Release resources on cancellation or replacement before the writer stops | Exclusive |
| combined-stale | Keep the child dependent on the retired parent | Linked |
| combined-spin | Keep scanning after empty polls on an unchanged queue and roster | QuietPool |
| combined-churn | Clear protection on membership changes | Pickup |
| combined-greedy | Let one worker keep taking retries | Turns |
| combined-lost | Requeue successful ordinary jobs | Finish |
| combined-blocked | Block the child forever after repairing a cancellation | Chain |
| combined-refill | Remove a stream on its first successful collection | Progress |

## Limits and later implementation work

The checkers explore finite instances. Worker IDs, permission sets, routing
and resources come from fixed finite sets. The staffing model admits
fresh IDs from a bounded reserve and watches one job for missing skills. The lease models vary membership and service availability
with fixed dependencies. The general dynamic graph uses one execution slot.
The concurrent model uses a finite command sequence, one editor, three or
four keys and one possible dependency edge. It assumes atomic worker commits and atomic publication of a
complete generation, and tracks one outstanding edit receipt. Arbitrary
fragment order and historical retries are checked separately in the journal.
The pull model varies the worker count and adds a second editor and a recurring
stream. The focused extensions check roster changes without graph edits,
two successive replacements with one slot, and two priority classes with a
fixed pool. The combined model permits arbitrary roster changes among
fixed worker IDs. It checks one parent-child edge with either two streams
and one replacement or one stream and up to two replacements. Live edits
can repeat without bound within two priority classes. Each edit is atomic.
Cancellation of the parent is modeled only while a fresh key remains.
Multi-editor commit recovery and supervision budgets are checked separately.
Arbitrary editor counts, unbounded replacement chains, more priority levels,
real time, physical storage durability and external effects remain outside
these checks.

The lease model tracks a checkpoint milestone and one arbitrarily retained grant for job 1.
Other jobs participate in dispatch, execution and resource contention. Key values
encode equality with the retained key. Real identities must stay unique while
messages can still arrive. The checks give no guarantee of exactly-once external
effects or conformance of the current bridge implementation.

A later implementation must identify which committed events correspond to the
public steps. Only an explicit external request can introduce a cancellation.
Administrative steps may leave the public state unchanged, but infinite internal
activity must not prevent a grant or reclamation. Checking those obligations requires
implementation traces and a progress argument in addition to these model checks.
