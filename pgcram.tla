\* File: pgcram.tla
\* Project: pgcram
\* Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
\* Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
\* SPDX-License-Identifier: BUSL-1.1
\*
\* Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
\* Non-production evaluation and benchmarking are permitted.
\* Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
------------------------------- MODULE pgcram -------------------------------
EXTENDS pgcram_ops

Next ==
    \/ \E l \in LBA, v \in Values : WriteReq(l, v)
    \/ \E l \in LBA : DiscardReq(l)
    \/ \E v \in Values : GCMove(v)
    \/ PersistOneDataBlock
    \/ FlushBarrier
    \/ CheckpointWriteTree
    \/ CheckpointSwitchSB
    \/ PowerCrash
    \/ RecoverStart
    \/ RecoverStep
    \/ RecoverFinish

Spec == Init /\ [][Next]_vars

\* =========================================================================
\* ИНВАРИАНТЫ КОРРЕКТНОСТИ
\* =========================================================================

Inv_I1_ReadTransparency ==
    (status = "RUNNING") =>
        \A l \in LBA :
            IF memMap[l] = "BOT"
            THEN idealDisk[l] = "ZERO"
            ELSE /\ memIndex[memMap[l]] # "BOT"
                 /\ LET p == memIndex[memMap[l]]
                    IN (p \in {w.p : w \in pendingData}) \/ (diskData[p] = idealDisk[l])

Inv_I3_NoDanglingPointers ==
    (status = "RUNNING") =>
        \A l \in LBA :
            memMap[l] # "BOT" => (memIndex[memMap[l]] # "BOT" /\ memRefCount[memMap[l]] >= 1)

Inv_I4_RefCountSoundness ==
    (status = "RUNNING") =>
        \A v \in Values : memRefCount[v] = CountRefs(memMap, v)

Inv_I5_DisjointAllocation ==
    (status = "RUNNING") =>
        \A v1, v2 \in Values :
            (v1 # v2 /\ memIndex[v1] # "BOT" /\ memIndex[v2] # "BOT") => (memIndex[v1] # memIndex[v2])

Inv_I6_CrashConsistency ==
    (status = "RUNNING") =>
        \A l \in LBA :
            (pendingJournal = <<>>) => (idealDisk[l] = flushedDisk[l])

Inv_I7_ActiveSuperblockValid ==
    sb[activeSB].valid /\ (sb[activeSB].gen \in DOMAIN cowTrees)

=============================================================================
