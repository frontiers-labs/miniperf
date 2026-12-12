------------------------ MODULE CollectorShutdown -------------------------
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Producers,  \* Set of producer thread IDs, e.g. {1, 2}
    NumBufs,    \* Total buffers in the BufferQueue pool
    BufCap,     \* Maximum allocation records per buffer
    MaxAllocs   \* Maximum allocations attempted per producer

\* A full producer slot must be able to submit while no buffer is free.
ASSUME MaxAllocs > BufCap /\ NumBufs <= Cardinality(Producers)

VARIABLES
    \* Dekker shutdown protocol state
    accepting,          \* AtomicBool: true while accepting new records
    active_producers,   \* AtomicU64: count of producers inside ProducerGuard
    paused,             \* AtomicBool: whether recording is paused

    \* Buffer ownership: every buffer id in 1..NumBufs is owned by exactly one
    \* location: free_pool, full_queue, slot_buf[p], or writer_buf.
    free_pool,          \* Subset of 1..NumBufs
    full_queue,         \* Sequence of buffer ids
    queue_closed,       \* BufferQueue closed flag
    slot_buf,           \* [Producers -> 0..NumBufs] (0 = None)
    writer_buf,         \* 0..NumBufs (0 = None)
    buf_count,          \* [1..NumBufs -> 0..BufCap] records currently in buffer

    \* Allocation accounting counters
    produced,           \* collector.allocation_sequence
    producer_dropped,   \* collector.allocation_dropped
    paused_count,       \* collector.allocation_paused
    channel_dropped,    \* channel drops + decode == None drops
    delivered,          \* records successfully sent over shmem channel

    \* Thread program counters
    prod_pc,            \* [Producers -> {"idle", "entered", "writing", "acquiring", "done"}]
    prod_attempts,      \* [Producers -> 0..MaxAllocs]
    shutdown_pc,        \* "running" | "closing_accept" | "flushing" | "joined"
    writer_pc           \* "running" | "processing" | "done"

vars == <<
    accepting, active_producers, paused,
    free_pool, full_queue, queue_closed, slot_buf, writer_buf, buf_count,
    produced, producer_dropped, paused_count, channel_dropped, delivered,
    prod_pc, prod_attempts, shutdown_pc, writer_pc
>>

BufIds == 1..NumBufs

SumBufs(S) ==
    LET RECURSIVE SumSet(_)
        SumSet(T) ==
            IF T = {} THEN 0
            ELSE LET b == CHOOSE x \in T : TRUE
                 IN buf_count[b] + SumSet(T \ {b})
    IN SumSet(S)

SeqToSet(s) == { s[i] : i \in 1..Len(s) }

SlotBufSet == { slot_buf[p] : p \in { q \in Producers : slot_buf[q] # 0 } }

WriterBufSet == IF writer_buf = 0 THEN {} ELSE { writer_buf }

WritingProducers == Cardinality({ p \in Producers : prod_pc[p] \in {"writing", "acquiring"} })

InFlightAllocs ==
    WritingProducers + SumBufs(SlotBufSet) + SumBufs(SeqToSet(full_queue)) + SumBufs(WriterBufSet)

Init ==
    /\ accepting = TRUE
    /\ active_producers = 0
    /\ paused = FALSE
    /\ free_pool = BufIds
    /\ full_queue = <<>>
    /\ queue_closed = FALSE
    /\ slot_buf = [p \in Producers |-> 0]
    /\ writer_buf = 0
    /\ buf_count = [b \in BufIds |-> 0]
    /\ produced = 0
    /\ producer_dropped = 0
    /\ paused_count = 0
    /\ channel_dropped = 0
    /\ delivered = 0
    /\ prod_pc = [p \in Producers |-> "idle"]
    /\ prod_attempts = [p \in Producers |-> 0]
    /\ shutdown_pc = "running"
    /\ writer_pc = "running"

\* Producer step 1 (Dekker): increment active_producers (SeqCst).
ProdEnter(p) ==
    /\ prod_pc[p] = "idle"
    /\ prod_attempts[p] < MaxAllocs
    /\ active_producers' = active_producers + 1
    /\ prod_pc' = [prod_pc EXCEPT ![p] = "entered"]
    /\ UNCHANGED <<
           accepting, paused, free_pool, full_queue, queue_closed,
           slot_buf, writer_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_attempts, shutdown_pc, writer_pc
       >>

\* Producer step 2 (Dekker): check accepting (SeqCst).
ProdCheckAccepting(p) ==
    /\ prod_pc[p] = "entered"
    /\ IF ~accepting THEN
           /\ active_producers' = active_producers - 1
           /\ prod_pc' = [prod_pc EXCEPT ![p] = "done"]
           /\ UNCHANGED <<produced, prod_attempts>>
       ELSE
           /\ prod_pc' = [prod_pc EXCEPT ![p] = "writing"]
           /\ produced' = produced + 1
           /\ prod_attempts' = [prod_attempts EXCEPT ![p] = @ + 1]
           /\ UNCHANGED active_producers
    /\ UNCHANGED <<
           accepting, paused, free_pool, full_queue, queue_closed,
           slot_buf, writer_buf, buf_count,
           producer_dropped, paused_count, channel_dropped, delivered,
           shutdown_pc, writer_pc
       >>

Leave(p) ==
    /\ active_producers' = active_producers - 1
    /\ prod_pc' = [prod_pc EXCEPT ![p] = IF prod_attempts[p] = MaxAllocs THEN "done" ELSE "idle"]

\* Submit and acquire lock the pool separately. A writer can recycle a
\* buffer or another producer can claim it between those operations.
ProdWrite(p) ==
    /\ prod_pc[p] = "writing"
    /\ IF paused THEN
           /\ Leave(p)
           /\ paused_count' = paused_count + 1
           /\ UNCHANGED <<full_queue, slot_buf, buf_count>>
       ELSE IF slot_buf[p] # 0 /\ buf_count[slot_buf[p]] < BufCap THEN
           /\ Leave(p)
           /\ buf_count' = [buf_count EXCEPT ![slot_buf[p]] = @ + 1]
           /\ UNCHANGED <<full_queue, slot_buf, paused_count>>
       ELSE
           /\ full_queue' = IF slot_buf[p] # 0 THEN Append(full_queue, slot_buf[p]) ELSE full_queue
           /\ slot_buf' = [slot_buf EXCEPT ![p] = 0]
           /\ prod_pc' = [prod_pc EXCEPT ![p] = "acquiring"]
           /\ UNCHANGED <<active_producers, buf_count, paused_count>>
    /\ UNCHANGED <<
           accepting, paused, free_pool, queue_closed, writer_buf,
           produced, producer_dropped, channel_dropped, delivered,
           prod_attempts, shutdown_pc, writer_pc
       >>

ProdAcquire(p) ==
    /\ prod_pc[p] = "acquiring"
    /\ Leave(p)
    /\ IF free_pool = {} THEN
           /\ producer_dropped' = producer_dropped + 1
           /\ UNCHANGED <<free_pool, slot_buf, buf_count>>
       ELSE
           LET b == CHOOSE x \in free_pool : TRUE
           IN /\ free_pool' = free_pool \ {b}
              /\ slot_buf' = [slot_buf EXCEPT ![p] = b]
              /\ buf_count' = [buf_count EXCEPT ![b] = 1]
              /\ UNCHANGED producer_dropped
    /\ UNCHANGED <<
           accepting, paused, full_queue, queue_closed, writer_buf,
           produced, paused_count, channel_dropped, delivered,
           prod_attempts, shutdown_pc, writer_pc
       >>

\* Toggle pause while collector is running.
TogglePause ==
    /\ shutdown_pc = "running"
    /\ paused' = ~paused
    /\ UNCHANGED <<
           accepting, active_producers, free_pool, full_queue, queue_closed,
           slot_buf, writer_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_pc, prod_attempts, shutdown_pc, writer_pc
       >>

\* Shutdown step 1 (Dekker): accepting := FALSE (SeqCst).
ShutdownBegin ==
    /\ shutdown_pc = "running"
    /\ accepting' = FALSE
    /\ shutdown_pc' = "closing_accept"
    /\ UNCHANGED <<
           active_producers, paused, free_pool, full_queue, queue_closed,
           slot_buf, writer_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_pc, prod_attempts, writer_pc
       >>

\* Shutdown step 2 (Dekker): wait until active_producers = 0, then flush all slots and close queue.
ShutdownFlushAndClose ==
    /\ shutdown_pc = "closing_accept"
    /\ active_producers = 0
    /\ LET non_empty == { p \in Producers : slot_buf[p] # 0 }
       IN IF non_empty # {} THEN
              LET p == CHOOSE q \in non_empty : TRUE
              IN /\ full_queue' = Append(full_queue, slot_buf[p])
                 /\ slot_buf' = [slot_buf EXCEPT ![p] = 0]
                 /\ UNCHANGED <<queue_closed, shutdown_pc>>
          ELSE
              /\ queue_closed' = TRUE
              /\ shutdown_pc' = "flushing"
              /\ UNCHANGED <<full_queue, slot_buf>>
    /\ UNCHANGED <<
           accepting, active_producers, paused, free_pool, writer_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_pc, prod_attempts, writer_pc
       >>

\* Shutdown step 3: join writer once writer has finished.
ShutdownJoin ==
    /\ shutdown_pc = "flushing"
    /\ writer_pc = "done"
    /\ shutdown_pc' = "joined"
    /\ UNCHANGED <<
           accepting, active_producers, paused,
           free_pool, full_queue, queue_closed, slot_buf, writer_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_pc, prod_attempts, writer_pc
       >>

\* Writer step 1: take next full buffer from BufferQueue, or exit once closed and empty.
WriterNext ==
    /\ writer_pc = "running"
    /\ IF Len(full_queue) > 0 THEN
           /\ writer_buf' = Head(full_queue)
           /\ full_queue' = Tail(full_queue)
           /\ writer_pc' = "processing"
       ELSE IF queue_closed THEN
           /\ writer_pc' = "done"
           /\ UNCHANGED <<writer_buf, full_queue>>
       ELSE
           FALSE
    /\ UNCHANGED <<
           accepting, active_producers, paused,
           free_pool, queue_closed, slot_buf, buf_count,
           produced, producer_dropped, paused_count, channel_dropped, delivered,
           prod_pc, prod_attempts, shutdown_pc
       >>

\* Writer step 2: decode and send records (modeling both delivery and channel/decode drops), then recycle buffer.
WriterProcessAndRecycle ==
    /\ writer_pc = "processing"
    /\ \E drop \in 0..buf_count[writer_buf] :
           /\ channel_dropped' = channel_dropped + drop
           /\ delivered' = delivered + (buf_count[writer_buf] - drop)
    /\ free_pool' = free_pool \cup {writer_buf}
    /\ buf_count' = [buf_count EXCEPT ![writer_buf] = 0]
    /\ writer_buf' = 0
    /\ writer_pc' = "running"
    /\ UNCHANGED <<
           accepting, active_producers, paused,
           full_queue, queue_closed, slot_buf,
           produced, producer_dropped, paused_count,
           prod_pc, prod_attempts, shutdown_pc
       >>

Done ==
    /\ shutdown_pc = "joined"
    /\ \A p \in Producers : prod_pc[p] \in {"idle", "done"}
    /\ UNCHANGED vars

Next ==
    \/ \E p \in Producers : ProdEnter(p) \/ ProdCheckAccepting(p) \/ ProdWrite(p) \/ ProdAcquire(p)
    \/ TogglePause
    \/ ShutdownBegin
    \/ ShutdownFlushAndClose
    \/ ShutdownJoin
    \/ WriterNext
    \/ WriterProcessAndRecycle
    \/ Done

Fairness ==
    /\ \A p \in Producers :
           WF_vars(ProdCheckAccepting(p)) /\ WF_vars(ProdWrite(p)) /\ WF_vars(ProdAcquire(p))
    /\ WF_vars(ShutdownBegin)
    /\ WF_vars(ShutdownFlushAndClose)
    /\ WF_vars(ShutdownJoin)
    /\ WF_vars(WriterNext)
    /\ WF_vars(WriterProcessAndRecycle)

Spec == Init /\ [][Next]_vars /\ Fairness

\* Safety 1: BufferQueue conservation — no buffer is ever lost or duplicated.
BufferConservation ==
    LET qset == SeqToSet(full_queue)
        sset == SlotBufSet
        wset == WriterBufSet
    IN /\ free_pool \cup qset \cup sset \cup wset = BufIds
       /\ free_pool \cap qset = {}
       /\ free_pool \cap sset = {}
       /\ free_pool \cap wset = {}
       /\ qset \cap sset = {}
       /\ qset \cap wset = {}
       /\ sset \cap wset = {}
       /\ Cardinality(qset) = Len(full_queue)
       /\ \A p1, p2 \in Producers :
              (p1 # p2 /\ slot_buf[p1] # 0) => slot_buf[p1] # slot_buf[p2]
       /\ \A b \in free_pool : buf_count[b] = 0

\* Safety 2: Allocation accounting conservation holds in every reachable state.
AllocationConservation ==
    produced = delivered + paused_count + producer_dropped + channel_dropped + InFlightAllocs

\* Safety 3: Dekker handshake prevents any producer from writing after queue closes.
DekkerNoPostCloseWrite ==
    queue_closed => WritingProducers = 0

\* Safety 4: After shutdown joins the writer, all buffers are free and zero allocations are in flight.
FinalAccountingExact ==
    shutdown_pc = "joined" =>
        /\ InFlightAllocs = 0
        /\ free_pool = BufIds
        /\ produced = delivered + paused_count + producer_dropped + channel_dropped

\* Liveness: shutdown always finishes without deadlock.
ShutdownCompletes ==
    <>(shutdown_pc = "joined")

=============================================================================
