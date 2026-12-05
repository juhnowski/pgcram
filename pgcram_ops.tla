\* File: pgcram_ops.tla
\* Project: pgcram
\* Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
\* Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
\* SPDX-License-Identifier: BUSL-1.1
\*
\* Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
\* Non-production evaluation and benchmarking are permitted.
\* Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
----------------------------- MODULE pgcram_ops -----------------------------
EXTENDS pgcram_state, TLC

\* 1. Запись блока Write(l, v)
WriteReq(l, v) ==
    /\ status = "RUNNING"
    /\ nextLSN <= MaxLSN
    /\ LET oldV == memMap[l]
           isDup == (memIndex[v] # "BOT")
           freePBAs == PBA \ AllocatedPBA
       IN
       /\ (~isDup => freePBAs # {})
       /\ LET newP == IF isDup THEN memIndex[v] ELSE CHOOSE p \in freePBAs : TRUE
              rcAfterOld == IF oldV # "BOT" THEN [memRefCount EXCEPT ![oldV] = @ - 1] ELSE memRefCount
              rcFinal    == [rcAfterOld EXCEPT ![v] = @ + 1]
              freedP     == IF (oldV # "BOT" /\ oldV # v /\ rcAfterOld[oldV] = 0) THEN {memIndex[oldV]} ELSE {}
              idxAfterOld == IF (oldV # "BOT" /\ oldV # v /\ rcAfterOld[oldV] = 0) THEN [memIndex EXCEPT ![oldV] = "BOT"] ELSE memIndex
              idxFinal    == IF isDup THEN idxAfterOld ELSE [idxAfterOld EXCEPT ![v] = newP]
              rec == [lsn |-> nextLSN, op |-> "WRITE", l |-> l, h_old |-> oldV, h_new |-> v, ptr |-> newP]
          IN
          /\ idealDisk'      = [idealDisk EXCEPT ![l] = v]
          /\ memMap'         = [memMap EXCEPT ![l] = v]
          /\ memIndex'       = idxFinal
          /\ memRefCount'    = rcFinal
          /\ pendingData'    = IF isDup THEN pendingData ELSE pendingData \cup {[p |-> newP, val |-> v]}
          /\ pendingJournal' = Append(pendingJournal, rec)
          /\ deferredFree'   = deferredFree \cup freedP
          /\ nextLSN'        = nextLSN + 1
          /\ UNCHANGED <<flushedDisk, diskData, diskJournal, sb, activeSB, cowTrees, status, cpStage, cpSnapshot, recTail>>

\* 2. Освобождение блока Discard(l)
DiscardReq(l) ==
    /\ status = "RUNNING"
    /\ nextLSN <= MaxLSN
    /\ memMap[l] # "BOT"
    /\ LET oldV == memMap[l]
           newRC == memRefCount[oldV] - 1
           freedP == IF newRC = 0 THEN {memIndex[oldV]} ELSE {}
           rec == [lsn |-> nextLSN, op |-> "DISCARD", l |-> l, h_old |-> oldV, h_new |-> "BOT", ptr |-> "BOT"]
       IN
       /\ idealDisk'      = [idealDisk EXCEPT ![l] = "ZERO"]
       /\ memMap'         = [memMap EXCEPT ![l] = "BOT"]
       /\ memRefCount'    = [memRefCount EXCEPT ![oldV] = newRC]
       /\ memIndex'       = IF newRC = 0 THEN [memIndex EXCEPT ![oldV] = "BOT"] ELSE memIndex
       /\ deferredFree'   = deferredFree \cup freedP
       /\ pendingJournal' = Append(pendingJournal, rec)
       /\ nextLSN'        = nextLSN + 1
       /\ UNCHANGED <<flushedDisk, pendingData, diskData, diskJournal, sb, activeSB, cowTrees, status, cpStage, cpSnapshot, recTail>>

\* 3. Сборщик мусора: Copy-Before-Free GC_MOVE
GCMove(v) ==
    /\ status = "RUNNING"
    /\ nextLSN <= MaxLSN
    /\ memIndex[v] # "BOT"
    /\ memRefCount[v] >= 1
    /\ LET oldP == memIndex[v]
           freePBAs == PBA \ AllocatedPBA
       IN
       /\ freePBAs # {}
       /\ LET newP == CHOOSE p \in freePBAs : TRUE
              rec == [lsn |-> nextLSN, op |-> "GC_MOVE", l |-> 0, h_old |-> v, h_new |-> v, ptr |-> newP]
          IN
          /\ memIndex'       = [memIndex EXCEPT ![v] = newP]
          /\ pendingData'    = pendingData \cup {[p |-> newP, val |-> v]}
          /\ pendingJournal' = Append(pendingJournal, rec)
          /\ deferredFree'   = deferredFree \cup {oldP}
          /\ nextLSN'        = nextLSN + 1
          /\ UNCHANGED <<idealDisk, flushedDisk, memMap, memRefCount, diskData, diskJournal, sb, activeSB, cowTrees, status, cpStage, cpSnapshot, recTail>>

\* 4. Асинхронный сброс блока данных на физический SSD
PersistOneDataBlock ==
    /\ status = "RUNNING"
    /\ pendingData # {}
    /\ \E w \in pendingData :
        /\ diskData'    = [diskData EXCEPT ![w.p] = w.val]
        /\ pendingData' = pendingData \ {w}
        /\ UNCHANGED <<idealDisk, flushedDisk, memMap, memIndex, memRefCount, pendingJournal, deferredFree, nextLSN, diskJournal, sb, activeSB, cowTrees, status, cpStage, cpSnapshot, recTail>>

\* 5. Барьер Flush() / Group Commit
FlushBarrier ==
    /\ status = "RUNNING"
    /\ pendingData = {}
    /\ diskJournal'    = diskJournal \o pendingJournal
    /\ pendingJournal' = <<>>
    /\ flushedDisk'    = idealDisk
    /\ deferredFree'   = {}
    /\ UNCHANGED <<idealDisk, memMap, memIndex, memRefCount, pendingData, nextLSN, diskData, sb, activeSB, cowTrees, status, cpStage, cpSnapshot, recTail>>

\* 6. Двухбарьерный чекпоинтинг
CheckpointWriteTree ==
    /\ status = "RUNNING"
    /\ cpStage = "IDLE"
    /\ pendingData = {}
    /\ pendingJournal = <<>>
    /\ Len(diskJournal) > 0
    /\ LET newGen == sb[activeSB].gen + 1
           cpLSN  == diskJournal[Len(diskJournal)].lsn
       IN
       /\ cowTrees'   = cowTrees @@ (newGen :> [map |-> memMap, index |-> memIndex, refc |-> memRefCount])
       /\ cpSnapshot' = [gen |-> newGen, cpLSN |-> cpLSN]
       /\ cpStage'    = "TREE_WRITTEN"
       /\ UNCHANGED <<idealDisk, flushedDisk, memMap, memIndex, memRefCount, pendingData, pendingJournal, deferredFree, nextLSN, diskData, diskJournal, sb, activeSB, status, recTail>>

CheckpointSwitchSB ==
    /\ status = "RUNNING"
    /\ cpStage = "TREE_WRITTEN"
    /\ LET inactiveIdx == 1 - activeSB
       IN
       /\ sb'       = [sb EXCEPT ![inactiveIdx] = [gen |-> cpSnapshot.gen, cpLSN |-> cpSnapshot.cpLSN, valid |-> TRUE]]
       /\ activeSB' = inactiveIdx
       /\ cpStage'  = "IDLE"
       /\ UNCHANGED <<idealDisk, flushedDisk, memMap, memIndex, memRefCount, pendingData, pendingJournal, deferredFree, nextLSN, diskData, diskJournal, cowTrees, status, cpSnapshot, recTail>>

\* 7. Сбой питания и пошаговое восстановление
PowerCrash ==
    /\ status \in {"RUNNING", "RECOVERING"}
    /\ memMap'         = [l \in LBA |-> "BOT"]
    /\ memIndex'       = [v \in Values |-> "BOT"]
    /\ memRefCount'    = [v \in Values |-> 0]
    /\ pendingData'    = {}
    /\ pendingJournal' = <<>>
    /\ deferredFree'   = {}
    /\ cpStage'        = "IDLE"
    /\ recTail'        = <<>>
    /\ status'         = "CRASHED"
    /\ UNCHANGED <<idealDisk, flushedDisk, nextLSN, diskData, diskJournal, sb, activeSB, cowTrees, cpSnapshot>>

RecoverStart ==
    /\ status = "CRASHED"
    /\ LET bestIdx == IF sb[1].valid /\ (sb[1].gen > sb[0].gen) THEN 1 ELSE 0
           baseSB  == sb[bestIdx]
           tree    == cowTrees[baseSB.gen]
           tailSeq == SelectSeq(diskJournal, LAMBDA r : r.lsn > baseSB.cpLSN)
       IN
       /\ activeSB'    = bestIdx
       /\ memMap'      = tree.map
       /\ memIndex'    = tree.index
       /\ memRefCount' = tree.refc
       /\ recTail'     = tailSeq
       /\ status'      = "RECOVERING"
       /\ UNCHANGED <<idealDisk, flushedDisk, pendingData, pendingJournal, deferredFree, nextLSN, diskData, diskJournal, sb, cowTrees, cpStage, cpSnapshot>>

RecoverStep ==
    /\ status = "RECOVERING"
    /\ recTail # <<>>
    /\ LET rec  == Head(recTail)
           oldV == rec.h_old
           newV == rec.h_new
       IN
       /\ IF rec.op = "GC_MOVE" THEN
              /\ memIndex'    = [memIndex EXCEPT ![newV] = rec.ptr]
              /\ memMap'      = memMap
              /\ memRefCount' = memRefCount
          ELSE
              LET rc1  == IF oldV # "BOT" THEN [memRefCount EXCEPT ![oldV] = @ - 1] ELSE memRefCount
                  idx1 == IF (oldV # "BOT" /\ oldV # newV /\ rc1[oldV] = 0) THEN [memIndex EXCEPT ![oldV] = "BOT"] ELSE memIndex
              IN
              IF rec.op = "WRITE" THEN
                  /\ memRefCount' = [rc1 EXCEPT ![newV] = @ + 1]
                  /\ memIndex'    = IF idx1[newV] = "BOT" THEN [idx1 EXCEPT ![newV] = rec.ptr] ELSE idx1
                  /\ memMap'      = [memMap EXCEPT ![rec.l] = newV]
              ELSE
                  /\ memRefCount' = rc1
                  /\ memIndex'    = idx1
                  /\ memMap'      = [memMap EXCEPT ![rec.l] = "BOT"]
       /\ recTail' = Tail(recTail)
       /\ UNCHANGED <<idealDisk, flushedDisk, pendingData, pendingJournal, deferredFree, nextLSN, diskData, diskJournal, sb, activeSB, cowTrees, status, cpStage, cpSnapshot>>

RecoverFinish ==
    /\ status = "RECOVERING"
    /\ recTail = <<>>
    /\ LET baseSB == sb[activeSB]
           maxL   == IF Len(diskJournal) > 0 THEN diskJournal[Len(diskJournal)].lsn ELSE baseSB.cpLSN
       IN
       /\ nextLSN'   = maxL + 1
       /\ idealDisk' = [l \in LBA |-> IF memMap[l] = "BOT" THEN "ZERO" ELSE memMap[l]]
       /\ status'    = "RUNNING"
       /\ UNCHANGED <<flushedDisk, memMap, memIndex, memRefCount, pendingData, pendingJournal, deferredFree, diskData, diskJournal, sb, activeSB, cowTrees, cpStage, cpSnapshot, recTail>>

=============================================================================
