--------------------------- MODULE LeaseProtocol ---------------------------
EXTENDS ServiceQueue

\* Job 1 is the observed ordinary job. We retain one arbitrary retired
\* receipt, as in ClaimFence. Other fresh keys are equivalent relative to it.
CONSTANT Fault
ASSUME /\ 1 \in Jobs \ Streams
       /\ Fault \in {"Normal", "ChargeRetry", "ReleaseEarly", "OldStop",
                      "TrustReceipt", "ForgetSave", "Rewind", "ForgetReceipt",
                      "ExpireOffer", "ReplyLatest", "SkipBusy", "SkipFence",
                      "DebitAgain", "AcceptExpired", "AcceptStream", "Rejudge"}

VARIABLES live, quiet, lost, expired, succeeded, saved, grant, archive, wire
host == <<live, quiet, lost, expired, succeeded>>
journal == <<saved, grant, archive>>
state == <<system, host, journal, wire>>

Receipt(w, k, p, b) == [worker |-> w, key |-> k, progress |-> p, balance |-> b]
EmptyReceipt == Receipt(0, 0, FALSE, 0)
Fresh == IF archive = EmptyReceipt THEN 1 ELSE 2
Retiring == revoked \cup requested \cup expired
Waiting == C!Active \ (live \cup quiet \cup Retiring)

Begin ==
    /\ Start
    /\ live = {} /\ quiet = {} /\ lost = {} /\ expired = {} /\ succeeded = {}
    /\ saved = FALSE /\ grant = EmptyReceipt /\ archive = EmptyReceipt
    /\ wire = EmptyReceipt

\* Claim, debit and receipt commit together. No process has started yet.
Publish ==
    /\ Admit
    /\ grant' = IF 1 \in C!Active' \ C!Active
                THEN Receipt(owner'[1], Fresh, saved /\ Fault # "Rewind", credits')
                ELSE grant
    /\ UNCHANGED <<host, saved, archive, wire>>

Lose(j) ==
    /\ online /\ j \in Waiting \ lost
    /\ lost' = lost \cup {j}
    /\ UNCHANGED <<system, live, quiet, expired, succeeded, journal, wire>>

\* A lost reply can be retried directly from the committed receipt. Further
\* losses stutter. A receipt alone cannot grant permission to start.
Launch(j) ==
    /\ online /\ j \in Waiting
    /\ j \notin lost \/ Fault # "ChargeRetry" \/ credits > 0
    /\ j # 1 \/ grant.worker = owner[j]
    /\ live' = live \cup {j} /\ lost' = lost \ {j}
    /\ credits' = IF Fault = "DebitAgain" /\ j \in lost /\ credits > 0
                  THEN credits - 1 ELSE credits
    /\ UNCHANGED <<vars, roster, online, revoked, quiet, expired, succeeded, journal, wire>>

\* One durable checkpoint milestone. Repeated saves of it stutter.
Save ==
    /\ online /\ 1 \in live \ Retiring /\ ~saved /\ saved' = TRUE
    /\ UNCHANGED <<system, host, grant, archive, wire>>

Invalidate(j) ==
    \* Losing execution authority does not transfer the worker. Skipping
    \* it in the retry rotation can starve another job in the same queue.
    /\ IF Fault = "SkipBusy"
       THEN /\ revoked' = revoked \cup {j} /\ UNCHANGED expired
       ELSE /\ expired' = expired \cup {j} /\ UNCHANGED revoked
    /\ UNCHANGED <<vars, roster, credits, online, live, quiet, lost, succeeded, journal, wire>>

\* Expiry revokes authority. The host can still be writing. After recovery
\* transient expiries stop, while moves and controller crashes remain possible.
Expire(j) ==
    /\ online /\ ~stable /\ j \in C!Active \ Retiring
    \* Only a launched process has an execution lease. Expiring a pending
    \* offer can starve a worker even with fair dispatch and delivery.
    /\ j \in live \/ Fault = "ExpireOffer"
    /\ Invalidate(j)

\* The host either stopped a writer or fenced an undelivered launch.
\* It can confirm this again after the controller loses the notification.
RecordStop(j, ok) ==
    /\ online /\ j \in C!Active \ quiet
    /\ succeeded' = IF ok THEN succeeded \cup {j} ELSE succeeded
    /\ live' = live \ {j} /\ quiet' = quiet \cup {j}
    /\ UNCHANGED <<system, lost, expired, journal, wire>>

Confirm(j) ==
    /\ j \in live \/ j \in Retiring
    \* Freeze the actual result before the controller can recover. A stop
    \* without a running process is never evidence of success.
    /\ \E ok \in (IF j \in live THEN Outcomes(j) ELSE {FALSE}) :
        RecordStop(j, ok)

Collect(j) ==
    /\ j \in C!Active
    /\ \/ j \in quiet
       \/ Fault = "ReleaseEarly" /\ j \in revoked \cap live
       \/ Fault = "SkipFence" /\ j \in lost \cap revoked
    /\ ReleaseSlot(owner[j])
    /\ LET result == j \in succeeded \/
                  (Fault = "Rejudge" /\ stable /\ owner[j] \in CanFinish[j])
           valid == j \notin revoked /\
                    (j \notin expired \/ Fault = "AcceptExpired" \/
                     (Fault = "AcceptStream" /\ j \in Streams))
       IN ApplyOutcome(j, result /\ valid)
    /\ succeeded' = succeeded \ {j}
    /\ expired' = expired \ {j}
    /\ quiet' = quiet \ {j} /\ lost' = lost \ {j}
    /\ grant' = IF j = 1 THEN EmptyReceipt ELSE grant
    /\ IF j = 1 /\ archive = EmptyReceipt THEN archive' \in {archive, grant}
       ELSE UNCHANGED archive
    /\ UNCHANGED <<live, saved, wire>>

\* Keep one historical reply in transit across arbitrary commits, including
\* another grant to the same worker. Reading it must not re-open a lease.
ReadArchive ==
    /\ online /\ archive # EmptyReceipt /\ wire = EmptyReceipt
    /\ wire' = IF Fault = "ReplyLatest" /\ grant # EmptyReceipt THEN grant ELSE archive
    /\ UNCHANGED <<system, host, journal>>

Delayed ==
    /\ online /\ wire # EmptyReceipt /\ wire' = EmptyReceipt
    /\ UNCHANGED <<system, journal, expired, succeeded>>
    /\ LET same == wire.worker = owner[1]
           valid == same /\ wire.key = grant.key
       IN IF 1 \in live /\ (valid \/ (same /\ Fault = "OldStop"))
          THEN /\ quiet' = quiet \cup {1} /\ UNCHANGED <<live, lost>>
          ELSE IF 1 \in Waiting /\ (valid \/ (same /\ Fault = "TrustReceipt"))
               THEN /\ live' = live \cup {1} /\ lost' = lost \ {1} /\ UNCHANGED quiet
               ELSE UNCHANGED <<live, quiet, lost>>

PowerLoss ==
    /\ Crash
    /\ quiet' = {} /\ lost' = {} /\ expired' = {} /\ succeeded' = {}
    /\ saved' = IF Fault = "ForgetSave" THEN FALSE ELSE saved
    /\ archive' = IF Fault = "ForgetReceipt" THEN EmptyReceipt ELSE archive
    /\ UNCHANGED <<live, grant, wire>>

Admin ==
    /\ \/ Restart \/ Refill
       \/ \E w \in Workers, q \in Queues \cup {0} : Move(w, q)
       \/ /\ online /\ (Recover \/ \E j \in Jobs \ Streams : Cancel(j))
          /\ UNCHANGED <<roster, credits, online, revoked>>
    /\ expired' = expired \ revoked'
    /\ UNCHANGED <<live, quiet, lost, succeeded, journal, wire>>

OrdinaryStep ==
    \/ ReadArchive \/ Delayed
    \/ Publish \/ PowerLoss \/ Admin \/ Save
    \/ \E j \in Jobs : Launch(j) \/ Lose(j) \/ Confirm(j) \/ Collect(j)
ProtocolStep == OrdinaryStep \/ \E j \in Jobs : Expire(j)
Protocol == Begin /\ [][ProtocolStep]_state

\* Check both ownership and host state. A credit or a cached receipt can
\* never substitute for stopping the old writer.
BoundWriters == live \subseteq C!Active
SoundStop == quiet \cap live = {} /\ succeeded \subseteq quiet
ResultHistory == [][
    /\ succeeded' \ succeeded \subseteq live \cap (quiet' \ quiet)
    /\ succeeded \ succeeded' \subseteq quiet \ quiet'
    /\ \A j \in (C!Active \ C!Active') \ Retiring :
        (j \in succeeded) <=> (IF j \in Streams THEN last'[j] = 0 ELSE j \in done')
    ]_state
\* Both a stream replacement and a failed attempt put the job back in
\* pending. Check the retry cursor and queue position independently.
RetryHistory == [][
    \A j \in (C!Active \ C!Active') \ requested :
        IF j \in succeeded \ Retiring
        THEN /\ last'[j] = 0
             /\ (j \in Streams => line' = Append(line, j))
        ELSE /\ last'[j] = owner[j] /\ line' = Append(line, j)
    ]_state
DebitOnce == [][credits' < credits => C!Active' \ C!Active # {}]_state
FencedRelease == [][C!Active \ C!Active' \subseteq quiet]_state
ExpiredFence == [][\A j \in expired :
    j \notin done' /\ (owner'[j] = 0 \/ j \in expired' \cup revoked')]_state
JournalOK ==
    /\ grant.worker = owner[1]
    /\ (1 \in C!Active => grant.key \notin {0, archive.key})
    /\ (1 \notin C!Active => grant = EmptyReceipt)
CrashDurable == [][(~online \/ ~online') => UNCHANGED journal]_state
JournalStep == [][(online /\ online') =>
    /\ (saved => saved')
    /\ (~saved /\ saved' => 1 \in live \ Retiring)
    /\ (archive' # archive => archive = EmptyReceipt /\ archive' = grant /\ owner'[1] = 0)
    /\ (owner[1] # 0 /\ owner'[1] = owner[1] => grant' = grant)]_state
Handoff == [][1 \in C!Active' \ C!Active =>
    grant' = Receipt(owner'[1], Fresh, saved, credits')]_state
AuthorizedStart == [][\A j \in live' \ live :
    online /\ j \in Waiting /\ j \notin lost']_state
OriginalReply == [][wire = EmptyReceipt /\ wire' # EmptyReceipt => wire' = archive]_state
ReplaySafe == [][wire # EmptyReceipt /\ wire' = EmptyReceipt =>
    UNCHANGED <<system, host, journal>>]_state

\* Only concrete, enabled host actions get fairness. Abstract Settle is
\* deliberately absent. In particular we do not assume a lost claim drains.
HostFair ==
    /\ <>[]online
    /\ \A j \in Jobs :
        WF_state(Launch(j)) /\ WF_state(Confirm(j)) /\ WF_state(Collect(j))
DispatchFair == HostFair /\ WF_state(Publish) /\ []<>(credits > 0)
AllReleased == \A j \in Jobs :
    (j \in C!Active) ~> (j \in pending \/ j \in done \/ j \in C!Cancelled)
AllPicked == \A j \in Jobs :
    Staffed(j) => ((j \in pending /\ C!Ready(j)) ~> (j \in C!Active \/ j \in C!Cancelled))
Released == HostFair => AllReleased
Picked == DispatchFair => AllPicked
Started == DispatchFair => \A j \in Jobs :
    (\E w \in Eligible[j] : <>[](roster[w] = Route[j])) =>
        ((j \in pending /\ C!Ready(j)) ~> (j \in live \/ j \in C!Cancelled))
Completed == (DispatchFair /\ <>stable) => \A j \in Jobs \ Streams :
    Reliable(j) => (C!Ready(j) ~> (j \in done \/ j \in C!Cancelled))
\* Requires is a finite DAG of ordinary jobs. If every remaining waiter
\* has an unmet prerequisite, every such chain ends at a cancellation.
\* Without cancellations this forces the entire ordinary batch to succeed.
SettledBatch == \A j \in Jobs \ Streams :
    j \in done \cup C!Cancelled \/ (j \in pending /\ Requires[j] \ done # {})
BatchSupply == DispatchFair /\ <>stable /\ (\A j \in Jobs \ Streams : Reliable(j))
Batch == BatchSupply => <>[]SettledBatch

\* Stronger claim for a control. A cancelled prerequisite never succeeded.
NoBlockedChildren == BatchSupply =>
    <>(Jobs \ Streams \subseteq done \cup C!Cancelled)
=============================================================================
