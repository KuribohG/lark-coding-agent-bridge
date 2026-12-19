-------------------------- MODULE SwarmFaults ----------------------------
EXTENDS AgentStaffing

\* Negative controls only. Each case replaces one operator via its TLC
\* configuration. Neither the healthy model nor the checks import faults.
\* Drop inputs in the composition while leaving the fair actions enabled.
OnlineOnly == WorkStep \/ (online /\ EventStep)
RequirePeer == WorkStep \/ (EventStep /\ (present # {} \/ events' = events))
WaitIdle == WorkStep \/ (EventStep /\ (Active(q) = {} \/ hires' = hires))
MuteAway == WorkStep \/ (EventStep /\ (present # {} \/ alerts' = alerts))

WaitLoss == EventStep \/ (WorkStep /\ (online \/ lost = Admitted))
NoWake == EventStep \/ (WorkStep /\ (Failed = {} \/ awake' \subseteq awake))
NoPoll == EventStep \/ (WorkStep /\ (Failed = {} \/ awake \subseteq awake' \cup missed'))
NoTimeout ==
    EventStep \/ (WorkStep /\ (lost = {} \/ ~online' \/ (awake \ awake') \cap present' \cap missed' = {}))
NoStop == EventStep \/ (WorkStep /\ \A w \in Failed : reports[w] = 0 => reports'[w] = 0)
NoSuccess == EventStep \/ (WorkStep /\ \A w \in Team : reports[w] = 0 => reports'[w] # 2)
NoCollection == EventStep \/ (WorkStep /\ (Failed = {} \/ Active(q) \subseteq Active(q')))

Transient(w) == w \in lost \cup missed
Duplicate(w) == w \in Admitted /\ Len(events) < WorkerCount
Absent(w) == w \in Team \cap present
WrongJob(w, job) == [agent |-> w, job |-> 0, needsStaff |-> Team = {w}]
NoSignal(w, job) == [agent |-> w, job |-> job, needsStaff |-> FALSE]
SplitExit(w) == UNCHANGED system
Revive == Admitted
WaitAgent(w) ==
    /\ w \notin Failed /\ Report(w, FALSE)
    /\ UNCHANGED <<durable, awake, missed, online, scan>>

Forget ==
    /\ events' = IF online THEN events ELSE <<>>
    /\ UNCHANGED <<hires, alerts>>
Amnesia ==
    /\ hires' = IF online THEN hires ELSE <<>>
    /\ UNCHANGED <<events, alerts>>
ForgetAlert ==
    /\ alerts' = IF online THEN alerts ELSE <<>>
    /\ UNCHANGED membership

StaleSignal == Len(events) > 0 /\ events[Len(events)].needsStaff
Away == present = {}
AnyVacancy == Tickets # {}
Drop == {}
Bypass == Workers \ Failed
Reuse(w) == w \in Failed /\ FreshID \in Workers
WaitDrain(w) == w \in Tickets /\ FreshID \in Workers /\ q.running[w] = 0
FirstOnly(w) == w \in Tickets /\ FreshID \in Workers /\ hires = <<>>
ReserveOnly(w) == Seats < WorkerCount /\ UNCHANGED reports
InFlightOnly(w) == reports[w] = 0 /\ UNCHANGED reports
Overwrite(w) == reports' = IF reports[w] = 1 THEN [reports EXCEPT ![w] = 2] ELSE reports
Alias(fresh) == reports' = [reports EXCEPT ![fresh] = 2]
Pretend == TRUE
Speculate == Pending /\ Team # {} /\ (Team \ missed) \cap Qualified = {}
WaitPresent == Pending /\ present # {} /\ Team \cap Qualified = {}
AnyWarning == Len(alerts) > 0
LossClock == Len(events)
Repeat == NoExpert /\ Len(alerts) < 2 * WorkerCount
Mute == FALSE
=============================================================================
