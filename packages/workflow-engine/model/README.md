# Work queue specification

This is a proposed contract for a scheduler. The models run independently of the bridge.
Changing a scheduling policy should require a new check against the same contract.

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

## One scheduling policy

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

## Run the checks

Use Java 17 and the TLA+ tools jar (tested with TLC from tla2tools 1.8.0).
From this directory, choose an output directory outside the checkout.

```sh
export TLA2TOOLS=/absolute/path/to/tla2tools.jar
export JAVA=/absolute/path/to/java
./check.sh /path/to/results
./check.sh /path/to/results contention bypass
```

The runner uses 16 TLC workers per case and writes a fresh directory with the source,
configuration, exit code and log for each case. Omitting case names runs the full suite.
The queue cases start from every initial order. [QueueCases.tla](QueueCases.tla) defines
the finite resource, eligibility and capability assignments.

| Cases | What they exercise |
| --- | --- |
| solo, specialists | One worker under continuous arrivals, then three jobs each requiring a different worker for success |
| contention, failures | Two infinite streams competing with one job for two resources, including a run where nobody can succeed |
| dependency, mixed | Prerequisites, restricted workers, and up to four jobs with two streams and three workers |
| unstaffed | One job has no eligible worker and must not block ready jobs |
| fence | Revocation, delayed replies and reassigning the same worker |

Five negative controls must produce the expected counterexample. The runner treats
parse failures, unrelated violations and unexpected successes as failures.

| Case | Deliberately broken rule | Expected violation |
| --- | --- | --- |
| drop | Remove a failed job | Conservation |
| greedy | Allow the same worker to reclaim the job forever | AfterRecovery |
| bypass | Let younger jobs take resources that the head needs | Pickup |
| recycle | Reuse a retired claim key for the same worker | NoStaleCommit |
| early | Hand out a new claim before the old writer has stopped | NoOverlap |

## Limits and later implementation work

The checked instances have static worker eligibility, dependencies and resource sets.
They abstract available execution capacity as workers. They do not model priority,
membership changes, budgets, storage durability, network transport or side effects
outside the queue. The claim fence is a separate safety check. Composition with a
durable scheduler remains to be verified.

A later implementation must identify which committed events correspond to the
public steps. Only an explicit external request can introduce a cancellation.
Administrative steps may leave the public state unchanged, but infinite internal
activity must not prevent a grant or reclamation. Checking those obligations requires
implementation traces and a progress argument in addition to these model checks.
