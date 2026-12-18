--------------------------- MODULE ClaimRelease ----------------------------
EXTENDS ServiceQueue
CONSTANTS AllowRefill, ReleasePolicy
ASSUME /\ AllowRefill \in BOOLEAN
       /\ ReleasePolicy \in {"Normal", "WaitForCredit", "RequireMember"}

\* The two broken variants disable settlement. Use the actual guard for
\* fairness, or the disabled action could rule out the trace we need.
MayResolve(w) ==
    CASE ReleasePolicy = "WaitForCredit" -> credits > 0
      [] ReleasePolicy = "RequireMember" -> roster[w] # 0
      [] OTHER -> TRUE
ReleaseStep ==
    /\ Step
    /\ (AllowRefill \/ credits' <= credits)
    /\ \A j \in C!Active \ C!Active' : MayResolve(owner[j])
ReleaseRun == Start /\ [][ReleaseStep]_system
FairRelease ==
    /\ <>[]online
    /\ \A w \in Workers : WF_system(MayResolve(w) /\ Settle(w))

\* Even with no capable worker, no more grants and no cancellation,
\* the job must keep returning to the queue if it never succeeds.
Released == FairRelease => \A j \in Jobs :
    (j \in C!Active) ~> (j \in pending \/ j \in done \/ j \in C!Cancelled)

\* With no refills, every claim must eventually drain together.
NoStranded == FairRelease => ((credits = 0) ~> (C!Active = {}))
=============================================================================
