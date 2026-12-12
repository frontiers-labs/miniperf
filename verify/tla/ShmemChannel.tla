--------------------------- MODULE ShmemChannel ---------------------------
EXTENDS Naturals, Sequences

CONSTANTS
    Cap,        \* Ring capacity in messages
    MaxMsgs     \* Total messages producer attempts to send before closing

VARIABLES
    ring,       \* Sequence of queued message IDs (Len(ring) <= Cap)
    sem,        \* Wake semaphore token count
    finish_sem, \* Close semaphore token count (0 = open, 1 = closed)
    sent,       \* Number of messages producer has attempted to send
    dropped,    \* Number of messages dropped because ring was full
    received,   \* Sequence of message IDs delivered to consumer
    prod_pc,    \* Producer program counter
    cons_pc     \* Consumer program counter

vars == <<ring, sem, finish_sem, sent, dropped, received, prod_pc, cons_pc>>

TypeOK ==
    /\ ring \in Seq(1..MaxMsgs)
    /\ Len(ring) <= Cap
    /\ sem \in Nat
    /\ finish_sem \in 0..1
    /\ sent \in 0..MaxMsgs
    /\ dropped \in 0..MaxMsgs
    /\ received \in Seq(1..MaxMsgs)
    /\ prod_pc \in {"idle", "published", "closing", "closed"}
    /\ cons_pc \in {
            "idle", "try_read", "recv_read",
            "checked_empty", "waiting", "recheck_closed", "eof"
       }

Init ==
    /\ ring = <<>>
    /\ sem = 0
    /\ finish_sem = 0
    /\ sent = 0
    /\ dropped = 0
    /\ received = <<>>
    /\ prod_pc = "idle"
    /\ cons_pc = "idle"

\* Producer: write record and publish tail (Release), or drop if full.
ProdEnqueue ==
    /\ prod_pc = "idle"
    /\ sent < MaxMsgs
    /\ IF Len(ring) < Cap THEN
           /\ ring' = Append(ring, sent + 1)
           /\ sent' = sent + 1
           /\ prod_pc' = "published"
           /\ UNCHANGED dropped
       ELSE
           /\ dropped' = dropped + 1
           /\ sent' = sent + 1
           /\ UNCHANGED <<ring, prod_pc>>
    /\ UNCHANGED <<sem, finish_sem, received, cons_pc>>

\* Producer: sem.post() after publishing tail.
ProdPostData ==
    /\ prod_pc = "published"
    /\ sem' = sem + 1
    /\ prod_pc' = "idle"
    /\ UNCHANGED <<ring, finish_sem, sent, dropped, received, cons_pc>>

\* Producer: close() step 1: finish_sem.post().
ProdCloseBegin ==
    /\ prod_pc = "idle"
    /\ sent = MaxMsgs
    /\ finish_sem = 0
    /\ finish_sem' = 1
    /\ prod_pc' = "closing"
    /\ UNCHANGED <<ring, sem, sent, dropped, received, cons_pc>>

\* Producer: close() step 2: sem.post() to wake a blocked receiver.
ProdClosePost ==
    /\ prod_pc = "closing"
    /\ sem' = sem + 1
    /\ prod_pc' = "closed"
    /\ UNCHANGED <<ring, finish_sem, sent, dropped, received, cons_pc>>

\* Consumer: non-blocking try_recv() reads a queued item, then calls try_wait().
ConsTryRead ==
    /\ cons_pc = "idle"
    /\ Len(ring) > 0
    /\ received' = Append(received, Head(ring))
    /\ ring' = Tail(ring)
    /\ cons_pc' = "try_read"
    /\ UNCHANGED <<sem, finish_sem, sent, dropped, prod_pc>>

\* Consumer: opportunistic sem.try_wait() after reading an item (try_recv or recv_sync).
ConsTryWait ==
    /\ cons_pc \in {"try_read", "recv_read"}
    /\ sem' = IF sem > 0 THEN sem - 1 ELSE sem
    /\ cons_pc' = "idle"
    /\ UNCHANGED <<ring, finish_sem, sent, dropped, received, prod_pc>>

\* Consumer: blocking recv_sync() checks ring first.
ConsRecvCheckRing ==
    /\ cons_pc = "idle"
    /\ IF Len(ring) > 0 THEN
           /\ received' = Append(received, Head(ring))
           /\ ring' = Tail(ring)
           /\ cons_pc' = "recv_read"
       ELSE
           /\ cons_pc' = "checked_empty"
           /\ UNCHANGED <<ring, received>>
    /\ UNCHANGED <<sem, finish_sem, sent, dropped, prod_pc>>

\* Consumer: ring appeared empty; check finish_sem.
ConsRecvCheckClosed ==
    /\ cons_pc = "checked_empty"
    /\ cons_pc' = IF finish_sem > 0 THEN "recheck_closed" ELSE "waiting"
    /\ UNCHANGED <<ring, sem, finish_sem, sent, dropped, received, prod_pc>>

\* Consumer: block on sem.wait() until a token is available.
ConsRecvWait ==
    /\ cons_pc = "waiting"
    /\ sem > 0
    /\ sem' = sem - 1
    /\ cons_pc' = "idle"
    /\ UNCHANGED <<ring, finish_sem, sent, dropped, received, prod_pc>>

\* Consumer: after observing finish_sem > 0, re-check ring before declaring EOF.
ConsRecvFinalDrain ==
    /\ cons_pc = "recheck_closed"
    /\ IF Len(ring) > 0 THEN
           /\ received' = Append(received, Head(ring))
           /\ ring' = Tail(ring)
           /\ cons_pc' = "recv_read"
       ELSE
           /\ cons_pc' = "eof"
           /\ UNCHANGED <<ring, received>>
    /\ UNCHANGED <<sem, finish_sem, sent, dropped, prod_pc>>

Done ==
    /\ prod_pc = "closed"
    /\ cons_pc = "eof"
    /\ UNCHANGED vars

Next ==
    \/ ProdEnqueue
    \/ ProdPostData
    \/ ProdCloseBegin
    \/ ProdClosePost
    \/ ConsTryRead
    \/ ConsTryWait
    \/ ConsRecvCheckRing
    \/ ConsRecvCheckClosed
    \/ ConsRecvWait
    \/ ConsRecvFinalDrain
    \/ Done

\* Fairness on producer steps and blocking receive steps ensures progress.
Fairness ==
    /\ WF_vars(ProdEnqueue)
    /\ WF_vars(ProdPostData)
    /\ WF_vars(ProdCloseBegin)
    /\ WF_vars(ProdClosePost)
    /\ WF_vars(ConsTryWait)
    /\ WF_vars(ConsRecvCheckRing)
    /\ WF_vars(ConsRecvCheckClosed)
    /\ WF_vars(ConsRecvWait)
    /\ WF_vars(ConsRecvFinalDrain)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety: EOF is never declared before close or while queued records remain.
NoSpuriousEOF ==
    cons_pc = "eof" => (prod_pc \in {"closing", "closed"} /\ Len(ring) = 0)

\* Safety: no enqueued message is ever lost.
NoDroppedEnqueued ==
    Len(received) + Len(ring) + dropped = sent

\* Safety: delivered messages are strictly ordered (FIFO, no duplicates).
OrderPreserved ==
    \A i \in 1..Len(received) :
        \A j \in (i + 1)..Len(received) :
            received[i] < received[j]

\* Safety: semaphore tokens stay tightly bounded (no unbounded token desync).
\* At most +1 from an in-flight try_recv/post race, +1 from close(), and +1
\* transiently between read_one() and the immediately following try_wait().
BoundedTokens ==
    sem <= Len(ring)
           + (IF prod_pc = "closed" THEN 1 ELSE 0)
           + (IF cons_pc \in {"try_read", "recv_read"} THEN 1 ELSE 0)
           + 1

\* Liveness: no lost wakeups; producer closes and consumer drains to EOF.
EventualTermination ==
    <>(prod_pc = "closed" /\ cons_pc = "eof")

=============================================================================
