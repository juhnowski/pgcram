\* File: pgcram_state.tla
\* Project: pgcram
\* Author: Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
\* Copyright (c) 2026 Natalia Nikolaevna Iukhnovskaia (Юхновская Наталья Николаевна). All rights reserved.
\* SPDX-License-Identifier: BUSL-1.1
\*
\* Licensed under the Business Source License 1.1 (see LICENSE file in the root directory).
\* Non-production evaluation and benchmarking are permitted.
\* Commercial production use or integration into Data Storage Subsystems requires a commercial license from the Licensor.
---------------------------- MODULE pgcram_state ----------------------------
EXTENDS Integers, Sequences, FiniteSets

CONSTANTS
    LBA,        \* Множество логических адресов, например {1, 2}
    PBA,        \* Множество физических секторов, например {"p1", "p2", "p3", "p4"}
    Values,     \* Множество значений блоков, например {"v1", "v2"}
    MaxLSN      \* Ограничение глубины журнала

VARIABLES
    \* --- Абстрактный эталон ---
    idealDisk, flushedDisk,

    \* --- Волатильное состояние в RAM (S_mem) ---
    memMap, memIndex, memRefCount,
    pendingData, pendingJournal, deferredFree, nextLSN,

    \* --- Энергонезависимое состояние на физическом SSD ---
    diskData, diskJournal, sb, activeSB, cowTrees,

    \* --- Состояние процесса восстановления и чекпоинта ---
    status, cpStage, cpSnapshot, recTail

vars == <<idealDisk, flushedDisk, memMap, memIndex, memRefCount,
          pendingData, pendingJournal, deferredFree, nextLSN,
          diskData, diskJournal, sb, activeSB, cowTrees,
          status, cpStage, cpSnapshot, recTail>>

CountRefs(m, v) == Cardinality({l \in LBA : m[l] = v})

AllocatedPBA ==
    {memIndex[v] : v \in {x \in Values : memIndex[x] # "BOT"}}
    \cup {w.p : w \in pendingData}
    \cup deferredFree

Init ==
    /\ idealDisk      = [l \in LBA |-> "ZERO"]
    /\ flushedDisk    = [l \in LBA |-> "ZERO"]
    /\ memMap         = [l \in LBA |-> "BOT"]
    /\ memIndex       = [v \in Values |-> "BOT"]
    /\ memRefCount    = [v \in Values |-> 0]
    /\ pendingData    = {}
    /\ pendingJournal = <<>>
    /\ deferredFree   = {}
    /\ nextLSN        = 1
    /\ diskData       = [p \in PBA |-> "FREE"]
    /\ diskJournal    = <<>>
    /\ cowTrees       = [g \in {0} |-> [
                            map   |-> [l \in LBA |-> "BOT"],
                            index |-> [v \in Values |-> "BOT"],
                            refc  |-> [v \in Values |-> 0]
                        ]]
    /\ sb             = [i \in {0, 1} |-> [gen |-> 0, cpLSN |-> 0, valid |-> (i = 0)]]
    /\ activeSB       = 0
    /\ status         = "RUNNING"
    /\ cpStage        = "IDLE"
    /\ cpSnapshot     = [gen |-> 0, cpLSN |-> 0]
    /\ recTail        = <<>>

=============================================================================
