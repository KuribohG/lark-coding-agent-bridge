----------------------------- MODULE PullQueue ----------------------------
EXTENDS QueueCore

\* The bridge serializes queue changes. Each editor has one request
\* identified by (producer, acknowledged count + 1). Execution stays parallel.
CONSTANT Programs, Refill
Editors == DOMAIN Programs
Streams == IF Refill THEN 3..(Size - 1) ELSE {}
ASSUME /\ Size \in {3, 4, 5} /\ Refill \in BOOLEAN /\ (Refill => Size >= 4)
       /\ (Size = 5 => Refill /\ Programs = <<NoEdits>>)
       /\ Len(Programs) \in {1, 2}
       /\ \A e \in Editors : \A i \in DOMAIN Programs[e] :
             Programs[e][i] \in {"add", "link", "cancel", "replace"}
       /\ Fault \in {"Normal", "Bias", "CrossReply", "Forget", "Amnesia",
                      "Greedy", "Overlap", "Discard", "Front", "Unfence",
                      "DropEdge", "Bypass", "Strand", "LoseSuccess",
                      "Auto", "NoRetry", "WaitPeer", "Spin", "Double", "Cut",
                      "Torn", "BadAck", "NoAck", "StopRefill", "AnyPeer",
                      "Prepend", "Instant", "Partial", "SkipRetry", "Warm", "Reverse", "ForgetTurn"}

NoChanges == <<NoEdits>>
Solo == <<Forward>>
Pair == << Load \o <<"link">>, <<"cancel", "replace">> >>
Race == << Load \o <<"link", "replace">>, <<"replace">> >>
RepairPair == << <<"add", "cancel">>, <<"link", "replace">> >>
SharedResource(j) == IF j = 2 THEN 2 ELSE 1
Replies == {"ok", "rejected"}
VARIABLES ack, box, last, awake, missed, scan
durable == <<q, ack, box, last>>
vars == <<core, ack, box, last, awake, missed, scan>>
InitCallsWith(absent) ==
    /\ scan = TRUE /\ awake = {} /\ missed = absent /\ last = [j \in Keys |-> 0]
    /\ ack = [e \in Editors |-> 0] /\ box = [e \in Editors |-> "idle"]
InitCalls == InitCallsWith({})
Init == Begin /\ InitCalls

\* Clients independently submit and acknowledge. Pending input and the
\* committed reply survive restart. A slow reader occupies only its own box.
Client(e) ==
    /\ online
    /\ IF box[e] = "idle"
       THEN /\ ack[e] < Len(Programs[e])
            /\ box' = [box EXCEPT ![e] = "pending"] /\ UNCHANGED ack
       ELSE /\ box[e] \in Replies /\ Fault # "NoAck"
            /\ box' = [box EXCEPT ![e] = "idle"]
            /\ ack' = IF Fault = "BadAck" THEN ack ELSE [ack EXCEPT ![e] = @ + 1]
    /\ UNCHANGED <<core, last, awake, missed, scan>>
Command(e) == Programs[e][ack[e] + 1]
Apply(e) ==
    /\ \E r \in Replies :
         /\ Decide(q, Command(e), r)
         /\ box' = IF Fault = "CrossReply"
                   THEN [k \in Editors |-> IF box[k] = "pending" THEN r ELSE box[k]]
                   ELSE [box EXCEPT ![e] = r]
    /\ UNCHANGED <<reports, revoked>>

\* No item identity in a wake. A scan can notify several idle consumers.
\* Repeated hints coalesce. The bridge can repeat a scan after a lost wake.
IdleWorkers == {w \in Workers : q.running[w] = 0}
Targets ==
    CASE Fault = "Partial" /\ missed = Workers -> awake \cup {1}
      [] Fault = "SkipRetry" /\ Len(q.line) = 1 /\ Active(q) = {} /\ missed # Workers ->
             awake \cup (IdleWorkers \ missed)
      [] OTHER -> IdleWorkers
Signal(targets) ==
    /\ online /\ scan /\ targets \ awake # {}
    /\ awake' = targets /\ scan' = (Fault = "Spin")
    /\ IF Fault = "Auto" THEN \E w \in IdleWorkers, j \in Choices : Reserve(w, j)
       ELSE UNCHANGED q
    /\ UNCHANGED <<ack, box, last, missed, online, reports, revoked>>
Notify == Positions # {} /\ Signal(Targets)

\* Recompute the head in claim_work. A timeout before a call grants no
\* authority. A live peer may retry if the preferred consumer went silent.
\* Start after the last failed worker and wrap once. A caller is
\* responsive now, even if its last wake expired. Busy peers keep their
\* place until they drain, so two fast failures cannot bypass a third.
Turn(w, j) ==
    IF last[j] = 0 \/ Fault = "Greedy" THEN w
    ELSE LET step(i) == IF Fault = "Reverse" THEN WorkerCount - i ELSE i
             ring == [i \in Workers |-> 1 + ((last[j] + step(i) - 1) % WorkerCount)]
         IN SelectSeq(ring, LAMBDA v : v = w \/ v \notin missed \/ Fault = "WaitPeer")[1]
Take(w, jobs) ==
    /\ missed' = missed \ {w}
    /\ IF jobs = {} THEN UNCHANGED <<q, last>>
       ELSE \E j \in jobs :
           /\ IF Fault = "Double" THEN q' = [Claim(q, j) EXCEPT !.running = [k \in Workers |-> j]]
              ELSE Reserve(w, j)
           /\ last' = [last EXCEPT ![j] = 0]
\* A poll consumes the hint even if no job remains. Only a timeout or
\* queue change can ask for another scan. Restart always requests one.
RespondTo(w, jobs) ==
    /\ online /\ w \in awake /\ w \in IdleWorkers
    /\ awake' = awake \ {w}
    /\ (\/ /\ Take(w, jobs) /\ scan' = (scan \/ q' # q)
        \/ /\ missed' = missed \cup {w} /\ UNCHANGED <<q, last>>
           /\ scan' = (scan \/ Fault # "NoRetry"))
    /\ reports' = IF Fault = "Instant" /\ q' # q THEN [reports EXCEPT ![w] = 2] ELSE reports
    /\ UNCHANGED <<ack, box, online, revoked>>

Respond(w) ==
    LET heads == IF Fault = "Cut" THEN {q.line[i] : i \in Positions} ELSE Choices
    IN RespondTo(w, {j \in heads :
        Turn(w, j) = w \/ (Fault = "AnyPeer" /\ w # last[j])})

CommitEdit ==
    /\ online
    /\ (Fault # "Bias" \/ (Choices = {} /\ Active(q) = {}))
    /\ \E e \in Editors : box[e] = "pending" /\ Apply(e)
    /\ scan' = (scan \/ q' # q)
    /\ last' = IF Fault = "ForgetTurn" /\ q' # q THEN [j \in Keys |-> 0]
               ELSE [j \in Keys |-> IF j \in Queued(q') THEN last[j] ELSE 0]
    /\ UNCHANGED <<ack, awake, missed, online>>
Succeeded(w) == reports[w] = 2 /\ w \notin revoked
Collect(w) ==
    /\ online /\ CanCollect(w) /\ scan' = TRUE
    /\ Resolve(w, IF Fault = "StopRefill" THEN {} ELSE Streams)
    /\ LET j == q.running[w] IN
       last' = [last EXCEPT ![j] = IF j \in Queued(q') /\ ~Succeeded(w) THEN w ELSE 0]
    /\ UNCHANGED <<ack, box, awake, missed, online>>
Stop(w) == Report(w, FALSE) /\ UNCHANGED <<durable, awake, missed, online, revoked, scan>>
\* Forget all evidence of responsiveness. Recovery can issue fresh hints
\* immediately, but a peer must actually poll before it can delay a retry.
Crash ==
    /\ PowerLoss /\ scan' = TRUE /\ awake' = {} /\ UNCHANGED durable
    /\ missed' = IF Fault = "Warm" THEN {} ELSE Workers
Restart ==
    /\ ResumeHost /\ UNCHANGED <<q, ack, reports, awake, missed, last, scan>>
    /\ box' = IF Fault = "Forget" THEN [e \in Editors |->
                 IF box[e] \in Replies THEN "pending" ELSE box[e]] ELSE box
Next == Notify \/ CommitEdit \/ Crash \/ Restart \/ (\E e \in Editors : Client(e))
        \/ (\E w \in Workers : Respond(w) \/ Stop(w) \/ Collect(w))
Spec == Init /\ [][Next]_vars

RetryStartsClear == \A j \in Keys : last[j] = 0
\* Returned checks the worker recorded on collection. Between attempts
\* the same queued key must retain that record. New keys start fresh.
RetryState == [][
    /\ \A j \in Keys \ Queued(q') : last'[j] = 0
    /\ \A j \in Queued(q') \ Active(q) :
        last'[j] = IF j \in Queued(q) THEN last[j] ELSE 0
    ]_vars

\* Check the actual grant by cyclic distance, independently of Turn.
Distance(prev, w) == (w + WorkerCount - prev - 1) % WorkerCount
NextInOrder(w, j, peers) ==
    last[j] = 0 \/ \A v \in peers : Distance(last[j], w) <= Distance(last[j], v)
RetryOrder == [][\A w \in IdleWorkers :
    LET j == q'.running[w] IN j # 0 => NextInOrder(w, j, Workers \ missed)]_vars

Reentry == [][
    /\ (~online' => missed' = Workers)
    /\ \A w \in missed \ missed' : online /\ online' /\ w \in awake \ awake'
    ]_vars
ClaimOnly == [][
    /\ (awake' \ awake # {} => UNCHANGED durable)
    /\ (missed' \ missed # {} => UNCHANGED durable)
    /\ \A w \in Workers : (q.running[w] = 0 /\ q'.running[w] # 0) =>
           /\ w \in awake \ awake' /\ w \notin missed'
           /\ q'.line = SelectSeq(q.line, LAMBDA j : j # q'.running[w])
    ]_vars

Published(e) == box[e] = "pending" /\ box'[e] \in Replies
Accepted(cmd) == \E e \in Editors : Published(e) /\ box'[e] = "ok" /\ Command(e) = cmd
Retained == [][History(Accepted("cancel"), Accepted("replace"))]_vars
EditIsolation == [][\A e \in Editors : Published(e) =>
    /\ DecisionOK(Command(e), box'[e])
    /\ \A k \in Editors \ {e} : box'[k] = box[k]
    ]_vars
Durable == [][(~online \/ ~online') => UNCHANGED durable]_vars
ReceiptStable == [][\A e \in Editors :
    /\ (ack'[e] # ack[e] => ack'[e] = ack[e] + 1 /\ box[e] \in Replies /\ box'[e] = "idle")
    /\ (box[e] \in Replies /\ ack'[e] = ack[e] => box'[e] = box[e])
    /\ (box[e] = "idle" => box'[e] \in {"idle", "pending"})
    /\ (box[e] = "pending" => box'[e] # "idle")
    ]_vars

\* Observe the public queue, without calling the release or cursor logic.
Returned == [][\A w \in Workers :
    LET j == q.running[w] IN
    (j # 0 /\ q'.running[w] = 0) =>
        IF j \in Fenced(q) THEN q'.line = q.line
        ELSE IF j \notin Streams /\ reports[w] = 2 /\ w \notin revoked
             THEN j \in q'.done /\ q'.line = q.line
             ELSE /\ q'.line = Append(q.line, j)
                  /\ last'[j] = IF reports[w] = 2 /\ w \notin revoked THEN 0 ELSE w
    ]_vars

\* No fairness on a successful pull, an individual job or an agent reply.
Uptime == <>[]online
Host == Uptime /\ \A w \in Workers : WF_vars(Stop(w)) /\ WF_vars(Collect(w))
RepliesHandled == \A w \in Workers : WF_vars(Respond(w))
Service == Host /\ WF_vars(Notify) /\ RepliesHandled
\* Observe future timeouts directly. Requiring a stale missed bit to
\* clear first would excuse a scheduler that never tries that worker again.
Responsive(w) == <>[][(online' /\ w \in awake \ awake') => w \notin missed']_vars
\* Even with a stuck owner, empty pulls alone cannot keep waking workers.
Quiet == (Uptime /\ RepliesHandled /\ (\A w \in Workers : Responsive(w))
          /\ <>[][UNCHANGED q]_vars)
         => <>[](awake = {})
\* A failed attempt can briefly empty the queue on every cycle. Check
\* recurring opportunities, even if no job stays free continuously.
Renotify == Service /\ []<>(Positions # {}) =>
    \A w \in Workers : []<>(w \notin IdleWorkers \/ w \in awake)
Staffed == Service /\ []<>(missed # Workers)
Complete == \A e \in Editors : ack[e] = Len(Programs[e])
Answered == (Uptime /\ WF_vars(CommitEdit)) =>
    \A e \in Editors : (box[e] = "pending") ~> (box[e] \in Replies)
Edited == (Uptime /\ WF_vars(CommitEdit) /\ \A e \in Editors : WF_vars(Client(e))) => <>Complete
Drained == Host => SlotsDrain
Picked == Staffed => WaitersServed
\* A continuously responsive worker gets a turn on every persistently
\* failing job. No capability assumption, even for the other workers.
Rotation == Service => \A w \in Workers : Responsive(w) =>
    \A j \in Keys : (j \in Queued(q) /\ Eligible(q, j)) ~>
        (q.running[w] = j \/ j \in q.done \cup Fenced(q) \/ ~Eligible(q, j)
         \/ (j \in Streams /\ \E u \in Workers : q.running[u] = j /\ Succeeded(u)))
Reliable(j) == \E w \in Workers :
    Responsive(w) /\ <>[](q.running[w] = j => reports[w] # 1)
Specialist == Service => \A j \in Keys \ Streams :
    Reliable(j) => ((j \in Queued(q) /\ Eligible(q, j)) ~>
        (j \in q.done \/ j \in Fenced(q) \/ ~Eligible(q, j)))
Replenished == Staffed => \A j \in Streams :
    /\ []<>(j \in Active(q))
    /\ (Reliable(j) => []<>(\E w \in Workers : q.running[w] = j /\ Succeeded(w)))
Finished == (Service /\ \A j \in Keys \ Streams : Reliable(j)) => <>[]Settled(Streams)
=============================================================================
