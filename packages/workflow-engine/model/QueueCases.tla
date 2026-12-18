---------------------------- MODULE QueueCases -----------------------------
EXTENDS FairQueue

All == [j \in Jobs |-> Workers]
Empty == [j \in Jobs |-> {}]
Specialists == [j \in Jobs |-> {1 + ((j - 1) % Cardinality(Workers))}]
BothSides == [j \in Jobs |-> CASE j = 1 -> {1, 2} [] j = 2 -> {1} [] OTHER -> {2}]
Chain == [j \in Jobs |-> IF j = 2 THEN {1} ELSE {}]
Restricted == [j \in Jobs |-> IF j = 1 THEN {1} ELSE Workers]
Unstaffed == [j \in Jobs |-> IF j = 1 THEN {} ELSE Workers]
Shared == [j \in Jobs |-> CASE j = 1 -> {1, 2} [] j = 2 -> {} [] j = 3 -> {1} [] OTHER -> {2}]
Pool == [j \in Jobs |-> IF j = 1 THEN {1, 3} ELSE Workers]
OneQueue == [j \in Jobs |-> 1]
TwoQueues == [j \in Jobs |-> IF j = 2 THEN 2 ELSE 1]
Mutex == [j \in Jobs |-> {1}]
=============================================================================
