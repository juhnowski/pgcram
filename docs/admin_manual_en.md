# pgcram — Administrator Manual

**Version:** 1.0.0  

---

## 1. Operational Overview

**pgcram** operates as a userspace daemon (`pgcram-ublk`) communicating with the Linux kernel block layer over `io_uring`. All metadata updates and extent allocations are persisted to the backing storage device to ensure crash consistency.

## 2. Managing the Service via systemd

Create `/etc/systemd/system/pgcram@.service` to manage virtual block devices automatically:

```ini
[Unit]
Description=pgcram Virtual Block Device (%i)
After=network.target local-fs.target
Requires=systemd-modules-load.service

[Service]
Type=simple
ExecStart=/usr/local/bin/pgcram-ublk --config /etc/pgcram/%i.toml
ExecStop=/usr/local/bin/pgcram-cli stop --device-id %i
Restart=on-failure
RestartSec=3
LimitMEMLOCK=infinity
LimitNOFILE=1048576

[Install]
WantedBy=multi-user.target
```

Enable and start the service:

```bash
sudo systemctl daemon-reload
sudo systemctl enable --now pgcram@0.service
```

## 3. CLI Reference (`pgcram-cli`)

| Command | Description |
| :--- | :--- |
| `pgcram-cli create` | Initializes metadata on the backing device and attaches `/dev/ublkb<id>`. |
| `pgcram-cli status` | Displays device state, queue depth, active threads, and backing path. |
| `pgcram-cli stats` | Outputs logical bytes written, physical bytes stored, dedup hit rate, and WAF. |
| `pgcram-cli snapshot create` | Creates an instant Copy-on-Write snapshot of the active volume. |
| `pgcram-cli snapshot list` | Lists all existing CoW snapshots and their timestamps. |
| `pgcram-cli gc` | Triggers background extent compaction and dead-block reclamation. |
| `pgcram-cli stop` | Flushes in-flight `io_uring` queues and cleanly detaches `/dev/ublkb<id>`. |

## 4. Backup & Copy-on-Write Snapshots

To create a consistent point-in-time snapshot for backups or dev/test cloning:

1. Freeze database writes or flush filesystem buffers (`fsfreeze -f /var/lib/db_data`).
2. Create the CoW snapshot:
   ```bash
   sudo pgcram-cli snapshot create --device-id 0 --name backup_$(date +%Y%m%d_%H%M)
   ```
3. Unfreeze the filesystem (`fsfreeze -u /var/lib/db_data`). The freeze window takes less than 50 milliseconds.

## 5. Troubleshooting

* **Device fails to attach (`/dev/ublkb0` missing):** Verify that `ublk_drv` is loaded (`lsmod | grep ublk_drv`) and check `journalctl -u pgcram@0.service`.
* **Elevated tail latency:** Ensure `noatime` is set on the mounted filesystem, `LimitMEMLOCK=infinity` is configured in systemd, and CPU frequency scaling is set to `performance`.
* **Unclean shutdown recovery:** On startup, `pgcram-ublk` automatically replays the extent journal and validates BLAKE3 checksums before exposing `/dev/ublkb0`.
