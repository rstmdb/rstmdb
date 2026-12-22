---
sidebar_position: 2
---

# Instances

Instances are individual occurrences of a state machine. Each instance has its own state, context, and history.

## Instance Structure

An instance contains:

```json
{
  "id": "order-123",
  "machine": "order",
  "version": 1,
  "state": "paid",
  "context": {
    "customer": "alice",
    "total": 99.99,
    "items": ["item-1", "item-2"]
  },
  "created_at": 1705314600000,
  "updated_at": 1705319100000
}
```

### Fields

| Field | Type | Description |
|-------|------|-------------|
| `id` | `string` | Unique identifier (client-provided or generated) |
| `machine` | `string` | Name of the state machine |
| `version` | `integer` | Version of the state machine |
| `state` | `string` | Current state |
| `context` | `object` | Arbitrary JSON data |
| `created_at` | `integer` | When this node created or loaded the instance (Unix ms). Not durable history: see [Valid Time](./valid-time#dont-use-created_at--updated_at-as-transaction-time) |
| `updated_at` | `integer` | When this node last changed the instance (Unix ms). Same caveat as `created_at` |

## Creating Instances

### Basic Creation

```bash
rstmdb-cli create-instance -m order -V 1 -i order-001 -c '{"customer": "alice"}'
```

### With Initial Context

The context is a JSON object that can contain any data:

```bash
rstmdb-cli create-instance -m order -V 1 -i order-002 -c '{
  "customer": "bob",
  "email": "bob@example.com",
  "items": [
    {"sku": "SKU-001", "qty": 2, "price": 29.99},
    {"sku": "SKU-002", "qty": 1, "price": 49.99}
  ],
  "total": 109.97
}'
```

### Idempotent Creation

Use an idempotency key to safely retry creation:

```bash
# First call creates the instance
rstmdb-cli create-instance -m order -V 1 -i order-003 -c '{}' --idempotency-key "create-order-003"

# Retry with same key returns existing instance (no error)
rstmdb-cli create-instance -m order -V 1 -i order-003 -c '{}' --idempotency-key "create-order-003"
```

## Getting Instances

### Get by ID

```bash
rstmdb-cli get-instance order-001
```

### List Instances

```bash
# List all instances
rstmdb-cli list-instances

# Filter by machine
rstmdb-cli list-instances --machine order

# Filter by state
rstmdb-cli list-instances --machine order --state paid

# Pagination
rstmdb-cli list-instances --limit 100 --offset 0
```

## Instance Context

The context is mutable JSON data that travels with the instance. It's used for:

1. **Storing business data** - Order details, user preferences, etc.
2. **Guard evaluation** - Conditions can reference context fields
3. **Event payload merging** - Event payloads are merged into context

### Context Merging

When an event is applied, the payload is shallow-merged into the context:

```bash
# Initial context: {"customer": "alice"}
rstmdb-cli create-instance -m order -V 1 -i order-001 -c '{"customer": "alice"}'

# Apply event with payload
rstmdb-cli apply-event -i order-001 -e PAY -p '{"payment_id": "pay-123", "amount": 99.99}'

# Context is now: {"customer": "alice", "payment_id": "pay-123", "amount": 99.99}
```

### Nested Context

Context supports nested objects:

```json
{
  "customer": {
    "id": "cust-001",
    "name": "Alice",
    "tier": "gold"
  },
  "shipping": {
    "address": "123 Main St",
    "method": "express"
  }
}
```

Guards can access nested fields: `ctx.customer.tier == "gold"`

## Deleting Instances

Instances support soft deletion:

```bash
rstmdb-cli delete-instance order-001
```

Deleted instances:
- Are marked as deleted but not immediately removed
- Return `INSTANCE_NOT_FOUND` on `GET_INSTANCE` and `APPLY_EVENT`
- Are excluded from `LIST_INSTANCES` results
- Are kept as a tombstone for the [tombstone retention](#tombstone-retention) window (24 hours by default), then purged
- Deleting an already-deleted instance is idempotent

### Re-creating Deleted Instances

By default, you can re-create an instance with the same ID after deletion. The new instance starts fresh in the initial state:

```bash
# Create, use, and delete
rstmdb-cli create-instance -m order -V 1 -i order-001 -c '{"customer": "alice"}'
rstmdb-cli apply-event -i order-001 -e PAY -p '{"amount": 99.99}'
rstmdb-cli delete-instance order-001

# Re-create with the same ID — starts fresh
rstmdb-cli create-instance -m order -V 1 -i order-001 -c '{"customer": "bob"}'
# State is back to "created", context is {"customer": "bob"}
```

This behavior can be disabled in the server configuration:

```yaml
storage:
  allow_instance_recreate: false
```

Or via environment variable:
```bash
export RSTMDB_ALLOW_INSTANCE_RECREATE=false
```

When disabled, attempting to create an instance with a previously used ID returns `INSTANCE_EXISTS`, even after deletion, for as long as its tombstone is kept. With `allow_instance_recreate: false` and no explicit `tombstone_retention_secs`, tombstones are kept forever, so an ID is never reused. See [Tombstone Retention](#tombstone-retention).

### Tombstone Retention

A deleted instance stays in memory as a tombstone. Every node runs a sweep once a minute that purges tombstones older than `storage.tombstone_retention_secs`:

| `tombstone_retention_secs` | `allow_instance_recreate` | Tombstones are kept |
|----------------------------|---------------------------|---------------------|
| not set | `true` (default) | 24 hours (86400 seconds) |
| not set | `false` | Forever; IDs are never reused |
| `0` | any | Forever |
| `N` | any | `N` seconds |

On the primary or a standalone server, the sweep also deletes the tombstone's snapshot file, so the next compaction can release the WAL behind it. Once it has, a restart does not bring the instance back. Until then (for example on a low-traffic server whose WAL has not filled a segment, or with auto-compaction disabled), a restart restores it as a tombstone. The delete record in the WAL carries the delete time, so the restored tombstone keeps its original retention clock and the first sweep after the restart purges it again. Until that sweep runs (up to a minute), the ID behaves as deleted again: `CREATE_INSTANCE` with it returns `INSTANCE_EXISTS` when re-creation is disabled. Deletes written by earlier versions carry no time; those tombstones get the restart time instead.

Use the same `storage.allow_instance_recreate` and `storage.tombstone_retention_secs` on every node. Each node derives its retention from its own settings, so a replica left at defaults while the primary disables re-creation purges tombstones after 24 hours, and after it is promoted, deleted IDs can be reused.

After a tombstone is purged, the server no longer knows the ID was ever used:

- `DELETE_INSTANCE` on that ID returns `INSTANCE_NOT_FOUND`.
- `CREATE_INSTANCE` with that ID succeeds, **even with `allow_instance_recreate: false`**.
- A `CREATE_INSTANCE` retry that arrives after the delete and the purge creates a new instance instead of returning the old one. Its idempotency key was purged with the tombstone.

:::warning Explicit retention with re-creation disabled
If you set `allow_instance_recreate: false` **and** an explicit non-zero `tombstone_retention_secs`, deleted IDs **can be reused** once the window has passed. To block reuse forever, leave `tombstone_retention_secs` unset or set it to `0`. Tombstones then accumulate in memory for the lifetime of the data.
:::

Retention is measured with the server's wall clock. A clock that jumps forward can purge tombstones early.

On replicas, the sweep purges memory only; the snapshot files belong to the primary. See [Replication limitations](../operations/replication#limitations) for the replica-specific caveats.

## Instance Lifecycle

```
┌─────────────┐
│   Create    │
└──────┬──────┘
       │
       ▼
┌─────────────┐     ┌─────────────┐
│   Initial   │────▶│   State 2   │────▶ ...
│   State     │     │             │
└─────────────┘     └─────────────┘
                          │
                          ▼
                    ┌─────────────┐
                    │  Terminal   │
                    │   State     │
                    └──────┬──────┘
                           │
                           ▼
                    ┌─────────────┐
                    │   Delete    │
                    │  (optional) │
                    └─────────────┘
```

## Best Practices

### Use Meaningful IDs

```bash
# Good - includes context
rstmdb-cli create-instance ... -i "order-2024-01-001"
rstmdb-cli create-instance ... -i "user-alice-session-abc123"

# Bad - opaque random IDs make debugging harder
rstmdb-cli create-instance ... -i "a1b2c3d4"
```

### Initialize with Required Context

Include all context needed for guards at creation:

```bash
# If guards check ctx.tier, include it at creation
rstmdb-cli create-instance -m approval -V 1 -i req-001 -c '{
  "amount": 5000,
  "tier": "standard",
  "requester": "alice"
}'
```

### Keep Context Focused

Store only what's needed for state management:

```json
// Good - relevant state data
{
  "order_id": "ORD-001",
  "total": 99.99,
  "paid": true
}

// Bad - excessive detail better stored elsewhere
{
  "order_id": "ORD-001",
  "total": 99.99,
  "items": [/* 500 line items */],
  "audit_log": [/* 1000 entries */]
}
```

### Handle Idempotency

For critical operations, use idempotency keys:

```bash
# Generate a unique key per logical operation
IDEMP_KEY="create-order-$(uuidgen)"
rstmdb-cli create-instance ... --idempotency-key "$IDEMP_KEY"
```
