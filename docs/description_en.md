# pgcram — Functional Characteristics & Overview

**Version:** 1.0.0  
**License:** Business Source License 1.1 (BSL 1.1)  
**Author & Copyright Holder:** Ilya Aleksandrovich Iukhnovskii  

---

## 1. Purpose

**pgcram** is a high-performance userspace virtual block device for Linux built on `ublk` and `io_uring`. It provides transparent, real-time inline data reduction (deduplication and compression) for transactional database management systems (DBMS), virtualized workloads, and enterprise Data Storage Subsystems (DSS).

## 2. Key Capabilities

* **Inline Block Deduplication (BLAKE3):** Computes cryptographic BLAKE3 hashes on the fly prior to physical storage writes, eliminating duplicate database pages, write-ahead logs, and backup blocks across the volume.
* **Real-Time Stream Compression (Zstd / LZ4):** Applies low-latency adaptive compression to data extents, maximizing storage density without degrading random I/O throughput.
* **Write Amplification Factor (WAF) Reduction:** Uses log-structured extent packing and aligned sequential writes to minimize physical flash wear and extend NVMe SSD lifespan.
* **Zero-Copy Data Path in Rust:** Implements the critical I/O data plane in Rust without garbage collection pauses, interacting directly with the Linux kernel block layer via `io_uring` and `ublk`.
* **Instant Copy-on-Write (CoW) Snapshots:** Creates space-efficient clones and point-in-time snapshots of multi-terabyte volumes within milliseconds without physical data copying.
* **Formal Verification (TLA+):** Includes formal TLA+ specifications (`pgcram.tla`, `pgcram_ops.tla`, `pgcram_state.tla`) verifying extent allocation invariants, crash consistency, and state transitions.
* **Zero-Code Application Integration:** Exposes standard Linux block devices (`/dev/ublkb*`) requiring zero modifications to database engines or client applications.

## 3. System Requirements

* **Architecture:** `x86_64`
* **Operating System:** Linux with kernel version 6.0 or higher (`ublk_drv` and `io_uring` enabled), including NixOS, Astra Linux, RED OS, ALT Linux, Ubuntu, and Debian.
* **Hardware:** Minimum 4 CPU cores, 8 GB RAM (for in-memory hash index and extent metadata), and NVMe SSD or SAN/NAS block LUN backing storage.
* **Build Toolchain (from source):** Rust toolchain (edition 2024) or Nix with Flakes enabled.

## 4. Licensing & Commercial Terms

**pgcram** is distributed under a dual-licensing model (**Business Source License 1.1**):
* **Non-Production & Evaluation:** Free of charge for internal evaluation, benchmarking, development, and testing.
* **Commercial Production & OEM Integration:** Requires a separate commercial license agreement executed with the Copyright Holder (**Ilya Aleksandrovich Iukhnovskii**).
