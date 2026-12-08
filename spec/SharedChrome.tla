--------------------------- MODULE SharedChrome ---------------------------
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS Handles, Owners, MaxTabs, Workers, None
ASSUME /\ Cardinality(Handles) > MaxTabs
       /\ MaxTabs >= 2 /\ Workers >= 2
       /\ None \notin Handles \cup Owners

Kinds == {"create", "execute", "close"}
Phases == {"unused", "reserved", "creating", "attached", "executing",
           "closing", "uncertainCreate", "uncertainExecute", "uncertainClose",
           "failed", "closed"}
VARIABLES tabs, mode, lastEffect, lastConsumed, reused
vars == <<tabs, mode, lastEffect, lastConsumed, reused>>

Empty == [owner |-> None, phase |-> "unused", live |-> FALSE,
          connection |-> None, session |-> None, writer |-> None,
          sent |-> <<>>, queued |-> None]
Occupied == {h \in Handles : tabs[h].phase \notin {"unused", "closed"}}
Writing == {h \in Handles : tabs[h].writer # None}
Authorized(o, h) == h \in Handles /\ tabs[h].owner = o /\ o \in Owners
Available == Cardinality(Writing) < Workers
AppendSend(h, k) == Append(tabs[h].sent, k)
Effect(o, h, k) == [owner |-> o, handle |-> h, kind |-> k,
                    connection |-> tabs[h].connection]

Init == /\ tabs = [h \in Handles |-> Empty]
        /\ mode = "running"
        /\ lastEffect = None /\ lastConsumed = None /\ reused = FALSE

\* Reservation admits capacity before handshake or any browser creation send.
Reserve(o, h) ==
    /\ mode = "running" /\ o \in Owners /\ h \in Handles
    /\ tabs[h].phase = "unused" /\ Cardinality(Occupied) < MaxTabs
    /\ tabs' = [tabs EXCEPT ![h].owner = o, ![h].phase = "reserved"]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

\* Handshake/admission failed before any create send. Release capacity in any
\* shutdown mode, but retire the handle; Reserve only accepts unused handles.
CancelBeforeLaunch(h) ==
    /\ tabs[h].phase = "reserved" /\ tabs[h].writer = None
    /\ tabs[h].connection = None /\ tabs[h].session = None
    /\ tabs[h].sent = <<>> /\ ~tabs[h].live /\ tabs[h].queued = None
    /\ tabs' = [tabs EXCEPT ![h].phase = "closed"]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

\* Launch abstracts handshake success plus the admission-locked initial send.
\* Shutdown cannot interleave between its running check and that send settling.
\* The permit is released before the response wait represented by writer=create.
Launch(h) ==
    /\ mode = "running" /\ tabs[h].phase = "reserved" /\ Available
    /\ tabs' = [tabs EXCEPT ![h].phase = "creating", ![h].live = TRUE,
                  ![h].connection = h, ![h].writer = "create",
                  ![h].sent = AppendSend(h, "create")]
    /\ lastEffect' = [owner |-> tabs[h].owner, handle |-> h,
                       kind |-> "create", connection |-> h]
    /\ reused' = reused \/ "create" \in {tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}
    /\ UNCHANGED <<mode, lastConsumed>>

\* A finite queue has one waiting slot per handle. A close can wait behind execute.
Queue(o, h, k) ==
    /\ mode = "running" /\ Authorized(o, h)
    /\ k \in {"execute", "close"} /\ tabs[h].queued = None
    /\ tabs[h].phase \in {"attached", "executing"}
    /\ k \notin {tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}
    /\ tabs' = [tabs EXCEPT ![h].queued = k]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

Start(h) ==
    /\ mode = "running" /\ tabs[h].phase = "attached" /\ Available
    /\ tabs[h].writer = None /\ tabs[h].queued # None
    /\ LET k == tabs[h].queued IN
       /\ k \notin {tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}
       /\ tabs' = [tabs EXCEPT ![h].phase = IF k = "close" THEN "closing" ELSE "executing",
                     ![h].writer = k, ![h].queued = None,
                     ![h].sent = AppendSend(h, k)]
       /\ lastEffect' = Effect(tabs[h].owner, h, k)
       /\ reused' = reused \/ k \in {tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}
    /\ UNCHANGED <<mode, lastConsumed>>

\* A completion names all three transport identities. Create and Target.closeTarget
\* use the root connection (no session); only execute uses the flattened session.
Matches(h, c, s, r) ==
    /\ tabs[h].writer # None /\ c = tabs[h].connection
    /\ r = tabs[h].writer
    /\ s = IF r = "execute" THEN tabs[h].session ELSE None
    /\ tabs[h].phase \in {"creating", "executing", "closing"}

Complete(h, c, s, r) ==
    /\ Matches(h, c, s, r)
    /\ tabs' = [tabs EXCEPT
          ![h].phase = IF r = "close" THEN "closed" ELSE "attached",
          ![h].writer = None,
          ![h].session = IF r = "create" THEN h ELSE @,
          ![h].live = IF r = "close" THEN FALSE ELSE @]
    /\ lastConsumed' = [handle |-> h, connection |-> c, session |-> s,
                          request |-> r, expectedConnection |-> tabs[h].connection,
                          expectedSession |-> IF r = "execute" THEN tabs[h].session ELSE None,
                          expectedRequest |-> tabs[h].writer]
    /\ UNCHANGED <<mode, lastEffect, reused>>

\* Failure settles the local worker, not the remote uncertainty. No retry action
\* leaves these states. A late response is stale and cannot publish a result.
LoseResponse(h, stillLive) ==
    /\ tabs[h].writer # None /\ stillLive \in BOOLEAN
    /\ tabs' = [tabs EXCEPT
          ![h].phase = CASE tabs[h].writer = "create" -> "uncertainCreate"
                         [] tabs[h].writer = "execute" -> "uncertainExecute"
                         [] OTHER -> "uncertainClose",
          ![h].live = IF tabs[h].writer = "close" THEN stillLive ELSE @,
          ![h].writer = None, ![h].queued = None]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

Detach(h) ==
    /\ tabs[h].phase \in {"creating", "attached", "executing", "closing",
                          "uncertainCreate", "uncertainExecute", "uncertainClose"}
    /\ tabs' = [tabs EXCEPT ![h].phase = "failed", ![h].writer = None,
                  ![h].queued = None]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

\* Unsolicited detach events use the tab's own connection/session fence too.
Event(h, c, s) ==
    /\ c = tabs[h].connection /\ s = tabs[h].session /\ c # None
    /\ Detach(h)

\* Explicit reconciliation observes closure of this exact owned browser, never
\* another target. This is evidence of closure, not a replay of Target.closeTarget.
ConfirmClosed(h) ==
    /\ tabs[h].phase \in {"failed", "uncertainCreate", "uncertainExecute", "uncertainClose"}
    /\ tabs[h].writer = None
    /\ tabs' = [tabs EXCEPT ![h].phase = "closed", ![h].live = FALSE]
    /\ UNCHANGED <<mode, lastEffect, lastConsumed, reused>>

Shutdown ==
    /\ mode = "running" /\ mode' = "draining"
    /\ tabs' = [h \in Handles |-> [tabs[h] EXCEPT !.queued = None]]
    /\ UNCHANGED <<lastEffect, lastConsumed, reused>>

ChoosePolicy(p) ==
    /\ mode = "draining" /\ Writing = {} /\ p \in {"keep", "closeOwned"}
    /\ mode' = p
    /\ UNCHANGED <<tabs, lastEffect, lastConsumed, reused>>

\* Only an attached owned transport can send shutdown close. Failed/uncertain
\* tabs stay quarantined until ConfirmClosed supplies closure evidence.
PolicyClose(h) ==
    /\ mode = "closeOwned" /\ Writing = {} /\ tabs[h].phase = "attached"
    /\ "close" \notin {tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}
    /\ tabs' = [tabs EXCEPT ![h].phase = "closing", ![h].writer = "close",
                  ![h].sent = AppendSend(h, "close")]
    /\ lastEffect' = Effect(tabs[h].owner, h, "close")
    /\ UNCHANGED <<mode, lastConsumed, reused>>

\* Invalid ownership, unknown handles, stale replies and mismatched events are
\* explicit no-effect transitions. They cannot reserve capacity or send CDP.
Reject(o, h) ==
    /\ ~Authorized(o, h)
    /\ UNCHANGED vars
IgnoreCompletion(h, c, s, r) == /\ ~Matches(h, c, s, r) /\ UNCHANGED vars
IgnoreEvent(h, c, s) ==
    /\ (c # tabs[h].connection \/ s # tabs[h].session \/ c = None)
    /\ UNCHANGED vars

\* Quantifying Reject over Owners x (Handles U {None}), IgnoreCompletion over
\* Handles x (Handles U {None})^2 x Kinds, and IgnoreEvent over
\* Handles x (Handles U {None})^2 yields only UNCHANGED vars. Unknown handle None
\* always enables Reject, so their union is exactly the one stutter below.
\* Keep the predicates above as the input-rejection contract without generating
\* hundreds of identical successors per state.
Next == \/ \E o \in Owners, h \in Handles : Reserve(o, h)
        \/ \E h \in Handles : CancelBeforeLaunch(h) \/ Launch(h) \/ Start(h) \/ Detach(h) \/ ConfirmClosed(h) \/ PolicyClose(h)
        \/ \E o \in Owners, h \in Handles, k \in {"execute", "close"} : Queue(o, h, k)
        \/ \E h \in Handles, b \in BOOLEAN : LoseResponse(h, b)
        \/ \E h \in Handles, c \in Handles \cup {None}, s \in Handles \cup {None}, r \in Kinds :
              Complete(h, c, s, r)
        \/ \E h \in Handles, c \in Handles \cup {None}, s \in Handles \cup {None} :
              Event(h, c, s)
        \/ UNCHANGED vars
        \/ Shutdown \/ (\E p \in {"keep", "closeOwned"} : ChoosePolicy(p))

TypeOK ==
    /\ DOMAIN tabs = Handles
    /\ mode \in {"running", "draining", "keep", "closeOwned"}
    /\ \A h \in Handles :
          /\ tabs[h].owner \in Owners \cup {None}
          /\ tabs[h].phase \in Phases /\ tabs[h].live \in BOOLEAN
          /\ tabs[h].connection \in {h, None} /\ tabs[h].session \in {h, None}
          /\ tabs[h].writer \in Kinds \cup {None}
          /\ tabs[h].queued \in {"execute", "close", None}
          /\ tabs[h].sent \in Seq(Kinds) /\ Len(tabs[h].sent) <= 3
Capacity == Cardinality(Occupied) <= MaxTabs
WorkerBound == Cardinality(Writing) <= Workers
OwnedWriters == \A h \in Handles : tabs[h].writer # None =>
    /\ tabs[h].owner \in Owners /\ h \in Occupied
    /\ tabs[h].connection = h
    /\ (tabs[h].writer = "execute" => tabs[h].session = h)
NoForeignEffects == lastEffect # None =>
    /\ lastEffect.owner = tabs[lastEffect.handle].owner
    /\ lastEffect.owner \in Owners
    /\ lastEffect.connection = lastEffect.handle
NoCrossSessionConsumption == lastConsumed # None =>
    /\ lastConsumed.connection = lastConsumed.expectedConnection
    /\ lastConsumed.session = lastConsumed.expectedSession
    /\ lastConsumed.request = lastConsumed.expectedRequest
NoRequestReuse == /\ ~reused
    /\ \A h \in Handles : Cardinality({tabs[h].sent[i] : i \in 1..Len(tabs[h].sent)}) = Len(tabs[h].sent)
StableHandles == \A h \in Handles :
    /\ (tabs[h].phase # "unused" => tabs[h].owner \in Owners)
    /\ (tabs[h].connection # None => tabs[h].connection = h)
    /\ (tabs[h].session # None => tabs[h].session = h)
    /\ (tabs[h].phase \in {"closed", "failed", "uncertainCreate", "uncertainExecute", "uncertainClose"}
          => tabs[h].writer = None /\ tabs[h].queued = None)
    /\ (tabs[h].phase = "closed" => ~tabs[h].live)
ShutdownFence == mode # "running" => \A h \in Handles : tabs[h].queued = None

Spec == Init /\ [][Next]_vars
=============================================================================
