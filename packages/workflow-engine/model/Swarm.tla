------------------------------ MODULE Swarm ------------------------------
EXTENDS SwarmManager

\* Environment and composition. Only this layer sees the latent failure
\* set. No assumption bounds the delay before evidence reaches the manager.
CONSTANT Silent
ASSUME Silent \subseteq Workers
VARIABLES lost, late
swarm == <<managed, lost, late>>
SwarmStart == StartManager /\ lost = {} /\ late = FALSE
LoseAgent(w) ==
    /\ w \in Admitted \ lost /\ lost' = lost \cup {w}
    /\ UNCHANGED <<managed, late>>
Evidence(w) == w \in lost
Confirm(w) ==
    /\ Evidence(w)
    /\ AgentFailed(w) /\ UNCHANGED <<lost, late>>

\* A broken worker can poll and fail. A silent one can only time out.
\* Prior successes can win the race to commit. A revoked success is
\* evidence of termination only, regardless of who can perform the job.
SkillRespected == \A w \in Workers \ Qualified :
    q.running[w] = 1 /\ w \notin revoked => reports'[w] # 2
WorkerBehavior ==
    /\ \A w \in lost :
         /\ (w \in Silent \cap (awake \ awake') => w \in missed')
         /\ (reports[w] = 0 /\ reports'[w] # 0 =>
               reports'[w] = 1 \/ w \in revoked)
    /\ SkillRespected

\* An old success can arrive after a peer or a replacement took the key,
\* including between the new owner's stop report and collection.
LateReport(w) == UNCHANGED reports
Replay(w) ==
    /\ online /\ q.running[w] # 0
    /\ \E i \in DOMAIN events :
         events[i].job = q.running[w] /\ q.running[events[i].agent] = 0
    /\ LateReport(w) /\ late' = ~late
    /\ UNCHANGED <<durable, online, awake, missed, scan, present,
                   owed, high, lost, membership, alerts>>

Hire == (\E w \in Workers : Admit(w)) /\ UNCHANGED <<lost, late>>
EventStep ==
    \/ \E w \in Workers : LoseAgent(w) \/ Confirm(w) \/ Replay(w)
    \/ Hire
    \/ Warn /\ UNCHANGED <<lost, late>>
WorkStep == Serve /\ WorkerBehavior /\ UNCHANGED <<lost, late>>
SwarmStep == EventStep \/ WorkStep
SwarmSpec == SwarmStart /\ [][SwarmStep]_swarm
=============================================================================
