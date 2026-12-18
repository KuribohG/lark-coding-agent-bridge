-------------------------- MODULE LeaseSupervision --------------------------
EXTENDS LeaseProtocol

\* The agent may ignore a grant, hang after launch or never send a report.
\* Only the controller and the host's independent stop mechanism are fair.
CONSTANT Monitor
ASSUME Monitor \in {"Normal", "NoStartTimer", "NoRunTimer", "NoStop"}

\* A deadline invalidates authority. It cannot certify that a writer has
\* stopped, free its slot or start another attempt. Even a capable worker
\* may time out after all other faults have ended.
Deadline(j) ==
    /\ online /\ j \in C!Active \ Retiring
    /\ \/ j \in Waiting /\ Monitor # "NoStartTimer"
       \/ j \in live /\ Monitor # "NoRunTimer"
    /\ Invalidate(j)

\* A supervisor can fence an unstarted launch or terminate a live process
\* without any cooperation from the agent. It cannot report success.
Stop(j) ==
    /\ Monitor # "NoStop" /\ j \in Retiring
    /\ RecordStop(j, FALSE)

SupervisedStep ==
    \/ OrdinaryStep
    \/ \E j \in Jobs : Deadline(j) \/ Stop(j)
Supervised == Begin /\ [][SupervisedStep]_state

\* No fairness on Launch or Confirm, and no demand for a new credit.
Supervision ==
    /\ <>[]online
    /\ \A j \in Jobs :
        WF_state(Deadline(j)) /\ WF_state(Stop(j)) /\ WF_state(Collect(j))
Opportunities == Supervision /\ WF_state(Publish) /\ []<>(credits > 0)
Reclaimed == Supervision => AllReleased
Reoffered == Opportunities => AllPicked

\* A pre-launch timeout is visible before quiet. After a running timeout
\* live persists until the host confirms a stop. Neither signal is used by
\* the scheduler to predict which worker will respond.
PromptStart(j, w) ==
    <>[](w \in Eligible[j] /\ roster[w] = Route[j] /\
         ~(owner[j] = w /\ j \in expired \ (live \cup quiet)))
PromptFinish(j, w) ==
    <>[](w \in CanFinish[j] /\ roster[w] = Route[j] /\ ~(owner[j] = w /\ j \in expired))
Launched == Opportunities => \A j \in Jobs :
    (\E w \in Workers : PromptStart(j, w)) =>
        ((j \in pending /\ C!Ready(j)) ~> (j \in live \/ j \in C!Cancelled))

\* The smallest prerequisite-closed set containing j. An unrelated queue
\* can remain without a capable worker forever.
Cone(j) ==
    LET closed == {S \in SUBSET (Jobs \ Streams) :
                   j \in S /\ \A k \in S : Requires[k] \subseteq S}
    IN {k \in Jobs \ Streams : \A S \in closed : k \in S}
Served(j) == \E w \in Workers : PromptFinish(j, w)
RecoveredService == Opportunities /\ <>stable
Finished == RecoveredService => \A j \in Jobs \ Streams :
    Served(j) => (C!Ready(j) ~> (j \in done \/ j \in C!Cancelled))
Settled(j) ==
    \/ j \in done \cup C!Cancelled
    \/ j \in pending /\ (Cone(j) \ {j}) \cap C!Cancelled # {}
Independent == RecoveredService => \A j \in Jobs \ Streams :
    (\A k \in Cone(j) : Served(k)) => <>[]Settled(j)

\* Negative control. Staffing itself does not imply a timely launch.
RosterAlone == Opportunities => \A j \in Jobs :
    (\E w \in Eligible[j] : <>[](roster[w] = Route[j])) =>
        ((j \in pending /\ C!Ready(j)) ~> (j \in live \/ j \in C!Cancelled))

\* Force a silent first owner. Worker 1 joins only after worker 2 holds
\* the last credit. Worker 2 may start and hang or never start. Only
\* worker 1 can reply. There is no worker-specific fairness premise.
FailoverStep ==
    \/ /\ ~stable
       /\ IF owner[1] = 0 THEN Publish
          ELSE IF roster[1] = 0 THEN Admin /\ roster'[1] = 1
          ELSE Admin /\ stable'
    \/ /\ stable /\ 1 \notin done
       /\ \/ Publish \/ (Admin /\ credits' > credits) \/ Collect(1)
          \/ /\ owner[1] = 1 /\ (Launch(1) \/ Confirm(1))
          \/ /\ owner[1] = 2
             /\ (Lose(1) \/ Launch(1) \/ Deadline(1) \/ Stop(1))
    \/ /\ 1 \in done /\ UNCHANGED state
Failover ==
    /\ Begin /\ roster = <<0, 1>> /\ credits = 1
    /\ [][FailoverStep]_state
FailoverDone == WF_state(FailoverStep) => <>(1 \in done)

\* The third ordinary job has no capable worker. A batch-wide premise
\* would make all completion checks for this case vacuous.
Partial == [j \in Jobs |-> IF j = 3 THEN {} ELSE Workers]
=============================================================================
