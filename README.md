# pgcram

**pgcram** is a high-performance userspace virtual block device written in Rust (`ublk` / `io_uring`) that provides real-time inline data reduction for transactional databases and storage systems.

* **Website & Documentation:** [https://juhnowski.github.io/pgcram/](https://juhnowski.github.io/pgcram/)
* **Docker Hub Benchmark Sandbox:** `juhnowski/pgcram-pgbench:1.0.0`

---

## Key Features

* **Inline Deduplication (BLAKE3):** Real-time cryptographic hashing on the write path eliminates duplicate data blocks, WAL pages, and backups before physical storage allocation.
* **Streaming Compression (Zstd / LZ4):** Adaptive low-latency compression reducing physical I/O and extending NVMe SSD lifespan.
* **Zero-Copy Data Path:** Built in Rust without garbage collection pauses, interacting directly with the Linux kernel via `ublk` and `io_uring`.
* **Instant Copy-on-Write (CoW) Snapshots:** Instantaneous cloning of multi-terabyte database volumes without physical data duplication.
* **Zero-Code Integration:** Exposes standard Linux block devices (`/dev/ublkb*`) without requiring modifications to database engines or applications.
* **Formal Verification:** Includes TLA+ specifications (`pgcram.tla`, `pgcram_ops.tla`, `pgcram_state.tla`) verifying extent allocation and state invariants.

---

## Architecture

```text
+-------------------------------------------------------------------+
|  Applications & Databases (OLTP / Analytics / S3 / VMs)           |
+-------------------------------------------------------------------+
                                 |  Standard Block I/O
                                 v
+-------------------------------------------------------------------+
|  Linux Virtual Block Device (/dev/ublkb0)                         |
+-------------------------------------------------------------------+
                                 |  Zero-copy io_uring queues
                                 v
+-------------------------------------------------------------------+
|  pgcram-engine (Userspace Rust Data Plane)                        |
|   ├── Inline Deduplication (BLAKE3 Hash Index in RAM)             |
|   ├── Streaming Compression (Zstd / LZ4)                          |
|   └── Log-Structured Extent Packing & CoW Snapshots               |
+-------------------------------------------------------------------+
                                 |  Aligned sequential writes
                                 v
+-------------------------------------------------------------------+
|  Physical Storage: Local NVMe SSD / RAID Array / SAN LUN          |
+-------------------------------------------------------------------+
```

---

## Quick Start with Docker Hub (1-Command OLTP Benchmark)

You can evaluate **pgcram** in under a minute using the prebuilt demonstration container (`juhnowski/pgcram-pgbench:1.0.0`), which automates virtual volume creation, filesystem formatting, database initialization, OLTP load generation, and data reduction reporting.

### Prerequisites
* **Linux Host:** Kernel **6.0+** with the `ublk_drv` module loaded (`sudo modprobe ublk_drv`).
* **Windows (Docker Desktop / WSL 2):** The default Microsoft WSL 2 kernel omits `CONFIG_BLK_DEV_UBLK`. To run the full block device benchmark on Windows, attach a custom WSL 2 kernel compiled with `CONFIG_BLK_DEV_UBLK=y` via `.wslconfig`.

### Run the Automated Benchmark

```bash
# 1. Load the ublk kernel module on the host
sudo modprobe ublk_drv

# 2. Launch the automated benchmark container
docker run --rm -it \
  --privileged \
  --ulimit memlock=-1:-1 \
  -v /dev:/dev \
  juhnowski/pgcram-pgbench:1.0.0
```
For NixOS:
```bash
sudo modprobe ublk_drv
sudo nix-shell -p podman --run '
  podman run --rm -it \
    --privileged \
    --ulimit memlock=-1:-1 \
    -v /dev:/dev \
    docker.io/juhnowski/pgcram-pgbench:1.0.0
'
```

#### Customizable Environment Variables
* `SIZE_MB` — Logical virtual block device capacity in MiB (default: `4096`).
* `PG_SCALE` — Benchmark database scale factor (default: `20`).
* `PG_CLIENTS` — Concurrent client threads (default: `8`).
* `PG_DURATION` — Benchmark duration in seconds (default: `30`).

---

## Building from Source

### Using Cargo (Linux 6.0+)

```bash
# 1. Clone the repository
git clone https://github.com/juhnowski/pgcram.git
cd pgcram

# 2. Build release binaries
cargo build --release --workspace --bins

# 3. Load ublk kernel module
sudo modprobe ublk_drv

# 4. Create a backing image and start the virtual block device
truncate -s 4G /var/lib/pgcram/backing.img
sudo ./target/release/pgcram-ublk --backing /var/lib/pgcram/backing.img --size-mb 4096 &

# 5. Inspect real-time data reduction statistics
sudo ./target/release/pgcram-cli stats --backing /var/lib/pgcram/backing.img
```

### Using Nix Flakes

```bash
# Enter development shell
nix develop

# Build release binaries
nix build .#default

# Build OCI/Docker images declaratively
nix build .#docker
nix build .#pg-bench
```

---

## Documentation

Full bilingual (RU / EN) technical and operational documentation is available on the [project portal](https://juhnowski.github.io/pgcram/):

* [Functional Characteristics & Overview](https://juhnowski.github.io/pgcram/description.html)
* [Installation & Quick Start Guide](https://juhnowski.github.io/pgcram/installation_guide.html)
* [Administrator Manual](https://juhnowski.github.io/pgcram/admin_manual.html)
* [Technical Support & Maintenance Policy](https://juhnowski.github.io/pgcram/support_policy.html)

---

## Licensing & Copyright

Copyright (c) 2026 **Ilya Aleksandrovich Yukhnovsky (Юхновский Илья Александрович)**. All rights reserved.

Licensed under the **Business Source License 1.1 (`BUSL-1.1`)** (see [LICENSE](LICENSE)).
* **Permitted:** Internal evaluation, benchmarking, research, and non-production testing.
* **Commercial Use:** Production deployment or integration into Data Storage Subsystems (SAN/NAS/SDS) requires a separate commercial license from the Licensor.
