--------------------------- MODULE QueueChoice ---------------------------
EXTENDS Naturals, Sequences

\* The caller supplies a snapshot. Only the order of the line and the
\* previous failed owner of a retry carry history into these choices.
FirstIn(line, jobs) == SelectSeq(line, LAMBDA j : j \in jobs)[1]

\* New work goes to the caller. For retries, start after the last failure.
\* The caller has just responded. A busy peer keeps its place in the ring.
RetryTurn(n, previous, caller, responsive) ==
    IF previous = 0 THEN caller
    ELSE LET ring == [i \in 1..n |-> 1 + ((previous + i - 1) % n)]
         IN FirstIn(ring, responsive \cup {caller})

DisjointFrom(uses, jobs, key) == {j \in jobs : uses[j] \cap uses[key] = {}}

\* Head is the oldest dependency-ready job. Pool contains jobs that can
\* start now. Mine is the subset whose turn belongs to this caller.
FifoChoice(line, uses, head, pool, mine) ==
    IF head \in pool THEN {head} \cap mine
    ELSE LET spare == DisjointFrom(uses, pool, head)
         IN IF spare \cap mine = {} THEN {}
            ELSE LET first == FirstIn(line, spare)
                     allowed == mine \cap ({first} \cup DisjointFrom(uses, spare, first))
                 IN IF allowed = {} THEN {} ELSE {FirstIn(line, allowed)}
=============================================================================
