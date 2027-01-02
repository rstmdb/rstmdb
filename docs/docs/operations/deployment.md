---
sidebar_position: 1
---

# Deployment

Guide for deploying rstmdb in various environments.

## System Requirements

### Minimum Requirements

| Resource | Minimum | Recommended |
|----------|---------|-------------|
| CPU | 1 core | 2+ cores |
| Memory | 512 MB | 2+ GB |
| Disk | 1 GB | 10+ GB SSD |
| OS | Linux, macOS | Linux (Ubuntu 22.04+) |

### Memory Sizing

rstmdb keeps all state in memory: every instance (including deleted ones
until their tombstone is purged), every cached idempotency result, and every
machine definition. Events do not add memory: an event updates its instance
in place, and history lives in the WAL on disk.

Measured heap cost of each item (64-bit, from
`cargo test -p rstmdb-core --test memory_footprint -- --nocapture`, which also
fails in CI if a figure grows well past these):

| Item | Heap bytes |
|---|---:|
| Instance, empty ctx (`{}`) | 440 |
| Instance, ctx of 11 short fields (314 B as JSON) | 1,320 |
| Instance, ctx of 21 fields (1.1 KB as JSON) | 4,030 |
| Instance, ctx with one 4 KB string (4.1 KB as JSON) | 5,180 |
| Idempotency record, empty ctx | 390 |
| Idempotency record, ctx of 11 short fields | 1,270 |
| Event without an idempotency key | 0 |
| Machine definition (5 states, 6 transitions) | 3,000 |

How to read it:

- **Context.** In memory a ctx takes between about 1× (a few long strings)
  and 3× (many short fields) its JSON size. Objects grow in steps: each
  block of 11 fields is one node, so going from 11 to 12 fields costs about
  a kilobyte.
- **Idempotency records** each hold a copy of the instance's ctx at the
  time of the request, so they cost about as much as the instance.
  `storage.max_idempotency_keys_per_instance` (default 1000) caps them per
  instance: an instance that receives keyed events all the time settles at
  up to 1000 copies of its ctx (about 1.3 MB for the 11-field ctx above).
  Lower the limit to the retry window you need, if clients send a key with
  every event.
- **Deleted instances** keep all of their memory, idempotency records
  included, until the tombstone sweep purges them
  (`storage.tombstone_retention_secs`).
- **Resident memory** is higher than heap: allocator overhead and
  fragmentation add roughly 30% (200,000 instances with empty ctx: 88 MB of
  heap, 111 MB RSS), plus a few MB for the idle server.

Estimate:

```
RSS ≈ 1.3 × ( instances × instance_cost
            + keyed_events_kept × record_cost
            + machine_versions × 3 KB )
```

Examples, with the 11-field ctx above:

| Instances | Idempotency keys kept per instance | Approx. RSS |
|---:|---:|---:|
| 100,000 | 0 | 170 MB |
| 1,000,000 | 0 | 1.7 GB |
| 1,000,000 | 10 | 18 GB |
| 100,000 | 1000 (default, all used) | 165 GB |

The last row is the case to avoid: with keyed writes, the idempotency limit,
not the instance count, decides the memory.

#### When memory runs out

There is no admission limit: the server accepts instances and keys until the
operating system refuses memory, and then it is killed (on Linux, by the OOM
killer). Acknowledged writes are safe in the WAL, but recovery rebuilds the
same state in memory, so the server cannot restart on the same machine until
it has more memory. Recovery itself adds little on top of that state: it
reads the WAL one segment at a time, however long the WAL is. A lower `max_idempotency_keys_per_instance` shrinks the
idempotency cache once the server is up, but recovery loads the kept keys
first.

Watch it before it happens:

- `process_resident_memory_bytes` (Linux) against the memory limit of the
  host or container; alert at about 70%;
- `rstmdb_instances_total` and `rstmdb_tombstones` for growth.

## Installation Methods

### From Source

```bash
# Install Rust
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Clone and build
git clone https://github.com/rstmdb/rstmdb.git
cd rstmdb
cargo build --release

# Install binaries
sudo cp target/release/rstmdb /usr/local/bin/
sudo cp target/release/rstmdb-cli /usr/local/bin/
```

### Using Docker

```bash
docker pull rstmdb/rstmdb:latest
```

### From Package (Coming Soon)

```bash
# Debian/Ubuntu
sudo apt install rstmdb

# macOS
brew install rstmdb
```

## Systemd Service

Create `/etc/systemd/system/rstmdb.service`:

```ini
[Unit]
Description=rstmdb State Machine Database
After=network.target

[Service]
Type=simple
User=rstmdb
Group=rstmdb
ExecStart=/usr/local/bin/rstmdb
Restart=always
RestartSec=5

# Environment
Environment=RSTMDB_CONFIG=/etc/rstmdb/config.yaml
Environment=RUST_LOG=info

# Security hardening
NoNewPrivileges=true
ProtectSystem=strict
ProtectHome=true
ReadWritePaths=/var/lib/rstmdb
PrivateTmp=true

[Install]
WantedBy=multi-user.target
```

Setup:

```bash
# Create user and directories
sudo useradd -r -s /bin/false rstmdb
sudo mkdir -p /var/lib/rstmdb /etc/rstmdb
sudo chown rstmdb:rstmdb /var/lib/rstmdb

# Create config
sudo cat > /etc/rstmdb/config.yaml << 'EOF'
network:
  bind_addr: "0.0.0.0:7401"

storage:
  data_dir: "/var/lib/rstmdb"
  fsync_policy: every_write

auth:
  required: true
  secrets_file: "/etc/rstmdb/tokens"

metrics:
  enabled: true
  bind_addr: "0.0.0.0:9090"
EOF

# Enable and start
sudo systemctl daemon-reload
sudo systemctl enable rstmdb
sudo systemctl start rstmdb
```

## Directory Structure

```
/etc/rstmdb/
├── config.yaml       # Main configuration
├── tokens            # Token hashes
├── server.pem        # TLS certificate
└── server-key.pem    # TLS private key

/var/lib/rstmdb/
├── wal/              # WAL segments
│   ├── 0000000000000001.wal
│   └── ...
└── snapshots/        # Snapshots
    ├── index.json
    └── ...

/var/log/rstmdb/      # Logs (if file logging enabled)
└── rstmdb.log
```

## Network Configuration

### Firewall Rules

```bash
# Allow rstmdb port
sudo ufw allow 7401/tcp

# Allow metrics port (internal only)
sudo ufw allow from 10.0.0.0/8 to any port 9090
```

### Load Balancer

For TCP load balancing (HAProxy example):

```
frontend rstmdb_front
    bind *:7401
    mode tcp
    default_backend rstmdb_back

backend rstmdb_back
    mode tcp
    balance roundrobin
    option tcp-check
    server rstmdb1 10.0.1.10:7401 check
    server rstmdb2 10.0.1.11:7401 check backup
```

**Note:** rstmdb is currently single-node. Use backup server for failover only.

## Health Checks

### TCP Health Check

```bash
nc -zv localhost 7401
```

### Application Health Check

```bash
rstmdb-cli -s localhost:7401 ping
```

### HTTP Health Check (via metrics)

```bash
curl -f http://localhost:9090/health
```

## Log Management

### Structured Logging

Configure JSON logging for log aggregation:

```yaml
logging:
  format: "json"
```

Output:
```json
{"timestamp":"2024-01-15T10:30:00Z","level":"INFO","message":"Server started","bind_addr":"0.0.0.0:7401"}
```

### Log Rotation

Using logrotate (`/etc/logrotate.d/rstmdb`):

```
/var/log/rstmdb/*.log {
    daily
    rotate 7
    compress
    delaycompress
    missingok
    notifempty
    create 640 rstmdb rstmdb
    postrotate
        systemctl reload rstmdb
    endscript
}
```

## Backup Strategy

### WAL Backup

```bash
#!/bin/bash
# Backup WAL and snapshots

BACKUP_DIR="/backup/rstmdb/$(date +%Y%m%d)"
DATA_DIR="/var/lib/rstmdb"

mkdir -p "$BACKUP_DIR"

# Stop writes temporarily or use filesystem snapshot
rsync -av "$DATA_DIR/wal/" "$BACKUP_DIR/wal/"
rsync -av "$DATA_DIR/snapshots/" "$BACKUP_DIR/snapshots/"

# Compress
tar -czf "$BACKUP_DIR.tar.gz" -C /backup/rstmdb "$(date +%Y%m%d)"
rm -rf "$BACKUP_DIR"
```

### Restore

```bash
#!/bin/bash
# Restore from backup

BACKUP_FILE="/backup/rstmdb/20240115.tar.gz"
DATA_DIR="/var/lib/rstmdb"

# Stop server
systemctl stop rstmdb

# Clear and restore
rm -rf "$DATA_DIR"/*
tar -xzf "$BACKUP_FILE" -C "$DATA_DIR" --strip-components=1

# Fix permissions
chown -R rstmdb:rstmdb "$DATA_DIR"

# Start server
systemctl start rstmdb
```

## Upgrade Procedure

```bash
# 1. Build new version
cd rstmdb
git pull
cargo build --release

# 2. Stop service
sudo systemctl stop rstmdb

# 3. Backup current binary
sudo cp /usr/local/bin/rstmdb /usr/local/bin/rstmdb.bak

# 4. Install new binary
sudo cp target/release/rstmdb /usr/local/bin/

# 5. Start service
sudo systemctl start rstmdb

# 6. Verify
rstmdb-cli info
```

## Troubleshooting

### Server Won't Start

Check logs:
```bash
journalctl -u rstmdb -f
```

Common issues:
- Port already in use: `ss -tlnp | grep 7401`
- Permission denied: Check file ownership
- Config syntax error: Validate YAML

### Connection Refused

```bash
# Check if server is running
systemctl status rstmdb

# Check if port is open
ss -tlnp | grep 7401

# Check firewall
sudo ufw status
```

### High Memory Usage

Memory follows instances, tombstones and cached idempotency results (see
[Memory Sizing](#memory-sizing)). Compaction frees disk, not memory.

- Check `rstmdb_instances_total` and `rstmdb_tombstones`.
- If clients send an idempotency key with every event, lower
  `storage.max_idempotency_keys_per_instance`.
- If deleted instances pile up, set or shorten
  `storage.tombstone_retention_secs`.

### Slow Performance

- Check disk I/O: `iostat -x 1`
- Check CPU: `top -p $(pgrep rstmdb)`
- Consider adjusting fsync policy
