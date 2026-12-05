# pgcram

**pgcram** is a high-performance Linux userspace virtual block device engine (`ublk` / `io_uring`) written in Rust. It provides transparent, real-time inline deduplication (BLAKE3), streaming compression (Zstd / LZ4), and instant Copy-on-Write (CoW) snapshots to maximize storage density and minimize Write Amplification Factor (WAF) on NVMe SSDs and enterprise Data Storage Subsystems.

* **Documentation & Website:** https://juhnowski.github.io/pgcram/
* **Docker Hub (Production Engine):** https://hub.docker.com/r/juhnowski/pgcram
* **Docker Hub (OLTP Benchmark Sandbox):** https://hub.docker.com/r/juhnowski/pgcram-pgbench

---

## Key Features

* **Inline Block Deduplication (BLAKE3):** Computes cryptographic BLAKE3 hashes on the fly prior to physical storage writes, eliminating duplicate database pages, write-ahead logs, and backup blocks.
* **Real-Time Stream Compression (Zstd / LZ4):** Low-latency adaptive compression of data extents without degrading random I/O throughput.
* **Write Amplification Factor (WAF) Reduction:** Log-structured extent packing and aligned sequential writes minimize physical flash wear and extend NVMe SSD lifespan.
* **Zero-Copy Data Path in Rust:** Implemented without garbage collection pauses, interacting directly with the Linux kernel block layer via `io_uring` and `ublk`.
* **Instant Copy-on-Write (CoW) Snapshots:** Space-efficient clones and point-in-time snapshots of multi-terabyte volumes within milliseconds.
* **Formal Verification (TLA+):** Includes formal TLA+ specifications (`pgcram.tla`, `pgcram_ops.tla`, `pgcram_state.tla`) verifying extent allocation invariants and crash consistency.
* **Zero-Code Application Integration:** Exposes standard Linux block devices (`/dev/ublkb*`) requiring zero modifications to database engines or client applications.

---

## Quick Start via Docker Hub

Ensure the host Linux kernel (6.0+) has the `ublk_drv` module loaded:

```bash
sudo modprobe ublk_drv
```

### 1. Production / Integration Engine (`juhnowski/pgcram:1.0.0`)

Run the `pgcram-ublk` userspace block device driver over a backing file or raw NVMe partition:

```bash
mkdir -p /var/lib/pgcram
truncate -s 10G /var/lib/pgcram/volume.img

docker run -d   --name pgcram-engine   --privileged   --ulimit memlock=-1:-1   -v /dev:/dev   -v /var/lib/pgcram:/var/lib/pgcram   juhnowski/pgcram:1.0.0   --backing /var/lib/pgcram/volume.img --size-mb 10240
```

Inspect real-time deduplication and compression statistics:

```bash
docker exec pgcram-engine pgcram-cli stats --backing /var/lib/pgcram/volume.img
```

### 2. Interactive OLTP Benchmark Sandbox (`juhnowski/pgcram-pgbench:1.0.0`)

Run an automated end-to-end OLTP benchmark (`ublk` volume creation -> `ext4` mount -> database initialization -> `pgbench` workload -> `pgcram-cli stats`):

```bash
docker run --rm -it   --privileged   --ulimit memlock=-1:-1   -v /dev:/dev   juhnowski/pgcram-pgbench:1.0.0
```

Customize benchmark parameters via environment variables:

```bash
docker run --rm -it   --privileged   --ulimit memlock=-1:-1   -v /dev:/dev   -e SIZE_MB=8192   -e PG_SCALE=50   -e PG_CLIENTS=16   -e PG_DURATION=60   juhnowski/pgcram-pgbench:1.0.0
```

* `SIZE_MB`: Logical virtual block device capacity in MiB (default: `4096`).
* `PG_SCALE`: `pgbench` scale factor (default: `20`).
* `PG_CLIENTS`: Concurrent client threads (default: `8`).
* `PG_DURATION`: Benchmark duration in seconds (default: `30`).

> **Note for Windows / WSL 2 Users:** The default Microsoft WSL 2 kernel is compiled without `CONFIG_BLK_DEV_UBLK`. To run full block device tests on Windows under Docker Desktop, attach a custom WSL 2 kernel (`bzImage`) built with `CONFIG_BLK_DEV_UBLK=y` via `.wslconfig`.

---

## Building from Source

### Using Cargo (Linux x86_64, Kernel 6.0+)

```bash
git clone https://github.com/juhnowski/pgcram.git
cd pgcram
cargo build --release --workspace --bins
```

### Using Nix Flakes

```bash
# Build release binaries (pgcram-ublk, pgcram-cli)
nix build .#default

# Build production OCI/Docker image
nix build .#docker

# Build OLTP benchmark OCI/Docker image
nix build .#pg-bench
```

---

## Manual Deployment

```bash
# 1. Load ublk kernel module
sudo modprobe ublk_drv

# 2. Allocate backing storage (or use a raw NVMe partition)
truncate -s 10G /var/lib/pgcram/volume.img

# 3. Start the userspace block driver
sudo ./target/release/pgcram-ublk --backing /var/lib/pgcram/volume.img --size-mb 10240 &

# 4. Format (use -E nodiscard on sparse backing files) and mount
sudo mkfs.ext4 -F -E nodiscard /dev/ublkb0
sudo mkdir -p /mnt/pgcram
sudo mount /dev/ublkb0 /mnt/pgcram

# 5. View storage efficiency metrics
sudo ./target/release/pgcram-cli stats --backing /var/lib/pgcram/volume.img
```

---

## Licensing & Copyright

* **Author & Copyright Holder:** Ilya Aleksandrovich Iukhnovskii (Юхновский Илья Александрович)
* **License:** Business Source License 1.1 (`BUSL-1.1`). See the `LICENSE` file for full terms.
* Non-production evaluation, research, and benchmarking are permitted free of charge. Commercial production deployment or integration into Data Storage Subsystems requires a commercial license agreement with the Licensor.
