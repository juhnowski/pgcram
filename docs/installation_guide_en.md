# pgcram — Installation & Quick Start Guide

**Version:** 1.0.0  

---

## 1. Prerequisites

Ensure that your Linux kernel supports `ublk` and `io_uring`:

```bash
uname -r
# Must be Linux 6.0+

sudo modprobe ublk_drv
lsmod | grep ublk_drv
```

To load `ublk_drv` automatically on system boot:

```bash
echo "ublk_drv" | sudo tee /etc/modules-load.d/ublk.conf
```

## 2. Building from Source

### Option A: Using Cargo (Standard Rust Toolchain)

```bash
# 1. Clone the repository
git clone https://github.com/juhnowski/pgcram.git
cd pgcram

# 2. Build optimized release binaries
cargo build --release

# 3. Install binaries to system path
sudo install -m 0755 target/release/pgcram-cli /usr/local/bin/
sudo install -m 0755 target/release/pgcram-ublk /usr/local/bin/
```

### Option B: Using Nix / NixOS

```bash
git clone https://github.com/juhnowski/pgcram.git
cd pgcram
nix build
```

## 3. Initializing a Virtual Block Device

1. Prepare an unmounted backing block device or LUN (for example, `/dev/nvme1n1`):

```bash
sudo pgcram-cli create \
  --backing /dev/nvme1n1 \
  --device-id 0 \
  --compression zstd \
  --dedup blake3
```

2. Verify that the virtual block device `/dev/ublkb0` is active:

```bash
lsblk /dev/ublkb0
sudo pgcram-cli status --device-id 0
```

3. Format and mount `/dev/ublkb0` for your database storage directory:

```bash
sudo mkfs.xfs -f /dev/ublkb0
sudo mkdir -p /var/lib/db_data
sudo mount -o noatime,discard /dev/ublkb0 /var/lib/db_data
```

## 4. Verifying Data Reduction Metrics

Run `pgcram-cli stats` during I/O workloads to inspect logical vs. physical writes, deduplication ratio, compression savings, and Write Amplification Factor (WAF):

```bash
sudo pgcram-cli stats --device-id 0
```
