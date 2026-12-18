----------------------------- MODULE WriterQueue ----------------------------
EXTENDS QueueCore

\* One writer per workflow. Each producer has one outstanding request,
\* identified by (producer, acknowledged count + 1). Execution stays parallel.
CONSTANT Programs, Refill
Editors == DOMAIN Programs
Streams == IF Refill THEN {3} ELSE {}
ASSUME /\ Size \in {3, 4} /\ Refill \in BOOLEAN /\ (Refill => Size = 4)
       /\ Len(Programs) \in {1, 2}
       /\ \A e \in Editors : \A i \in DOMAIN Programs[e] :
             Programs[e][i] \in {"add", "link", "cancel", "replace"}
       /\ Fault \in {"Normal", "Bias", "CrossReply", "Forget", "Amnesia",
                      "Greedy", "Overlap", "Discard", "Front", "Unfence",
                      "DropEdge", "Bypass", "Strand", "LoseSuccess",
                      "Double", "Cut", "Torn", "BadAck", "NoAck", "StopRefill"}

Solo == <<Forward>>
Pair == << Load \o <<"link">>, <<"cancel", "replace">> >>
Race == << Load \o <<"link", "replace">>, <<"replace">> >>
RepairPair == << <<"add", "cancel">>, <<"link", "replace">> >>
SharedResource(j) == IF j = 2 THEN 2 ELSE 1
Replies == {"ok", "rejected"}
VARIABLES ack, box, turn, last
durable == <<q, ack, box, last>>
vars == <<core, ack, box, turn, last>>
Init ==
    /\ Begin /\ turn = 1 /\ last = [j \in Keys |-> 0]
    /\ ack = [e \in Editors |-> 0] /\ box = [e \in Editors |-> "idle"]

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
    /\ UNCHANGED <<core, turn, last>>
Command(e) == Programs[e][ack[e] + 1]
Apply(e) ==
    /\ \E r \in Replies :
         /\ Decide(q, Command(e), r)
         /\ box' = IF Fault = "CrossReply"
                   THEN [k \in Editors |-> IF box[k] = "pending" THEN r ELSE box[k]]
                   ELSE [box EXCEPT ![e] = r]
    /\ UNCHANGED <<reports, revoked>>

IdleWorkers == {w \in Workers : q.running[w] = 0}
\* An unsuccessful job tries the other worker next. Do not skip
\* that worker just because it is still busy. No capability oracle is used.
Candidates(j) == IF Fault = "Greedy" THEN IdleWorkers ELSE IdleWorkers \ {last[j]}
Grants == {j \in Choices : Candidates(j) # {}}
\* Sources 1 and 2 collect stops, 3 grants work, 3+e processes editor e.
\* Rotate after one commit. Idle sources are skipped, never awaited.
Ready ==
    {w \in Workers : CanCollect(w)}
    \cup (IF Grants # {} THEN {3} ELSE {})
    \cup {3 + e : e \in {k \in Editors : box[k] = "pending"}}
Dispatch ==
    \E j \in (IF Fault = "Cut" THEN {q.line[i] : i \in Positions} ELSE Grants) :
        \E w \in Candidates(j) :
            IF Fault = "Double" THEN q' = [Claim(q, j) EXCEPT !.running = [k \in Workers |-> j]]
            ELSE Reserve(w, j)
\* Only waiting retries remember their previous worker. A replacement
\* and a new stream arrival have new identities.
Succeeded(w) == reports[w] = 2 /\ w \notin revoked
Cursor(i) ==
    last' = [j \in Keys |->
        CASE j \notin Queued(q') -> 0
          [] j \in Active(q) -> IF Succeeded(i) THEN 0 ELSE i
          [] OTHER -> last[j]]
Width == 3 + Len(Programs)
Rank(i) == IF i >= turn THEN i ELSE i + Width
Pump ==
    /\ online
    /\ \E i \in Ready :
        /\ \A k \in Ready : Rank(i) <= Rank(k)
        /\ turn' = IF i = Width \/ Fault = "Bias" THEN 1 ELSE i + 1
        /\ CASE i \in Workers -> /\ Resolve(i, IF Fault = "StopRefill" THEN {} ELSE Streams)
                                 /\ UNCHANGED box
             [] i = 3 -> Dispatch /\ UNCHANGED <<reports, revoked, box>>
             [] OTHER -> Apply(i - 3)
        /\ Cursor(i)
    /\ UNCHANGED <<ack, online>>
Stop(w) == Report(w, FALSE) /\ UNCHANGED <<durable, turn, online, revoked>>
Crash == PowerLoss /\ turn' = 1 /\ UNCHANGED durable
Restart ==
    /\ ResumeHost /\ UNCHANGED <<q, ack, reports, turn, last>>
    /\ box' = IF Fault = "Forget" THEN [e \in Editors |->
                 IF box[e] \in Replies THEN "pending" ELSE box[e]] ELSE box
Next == Pump \/ Crash \/ Restart
        \/ (\E e \in Editors : Client(e)) \/ (\E w \in Workers : Stop(w))
Spec == Init /\ [][Next]_vars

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

\* Only one fairness assumption on the writer, none per job or source.
Writer == <>[]online /\ WF_vars(Pump)
Host == Writer /\ \A w \in Workers : WF_vars(Stop(w))
Clients == Writer /\ \A e \in Editors : WF_vars(Client(e))
Complete == \A e \in Editors : ack[e] = Len(Programs[e])
Answered == Writer => \A e \in Editors : (box[e] = "pending") ~> (box[e] \in Replies)
Edited == Clients => <>Complete
Drained == Host => SlotsDrain
Picked == Host => WaitersServed
\* Even if the other worker always fails, one eventual specialist suffices.
\* This does not assume it is ever selected. A missed assignment must fail.
Reliable(j) == \E w \in Workers : <>[](q.running[w] = j => reports[w] # 1)
Specialist == Host => \A j \in Keys \ Streams :
    Reliable(j) => ((j \in Queued(q) /\ Eligible(q, j)) ~>
        (j \in q.done \/ j \in Fenced(q) \/ ~Eligible(q, j)))
Replenished == Host => \A j \in Streams :
    /\ []<>(j \in Active(q))
    /\ (Reliable(j) => []<>(\E w \in Workers : q.running[w] = j /\ Succeeded(w)))
Finished == (Host /\ \A j \in Keys \ Streams : Reliable(j)) => <>[]Settled(Streams)
=============================================================================
