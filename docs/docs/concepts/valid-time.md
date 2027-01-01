---
sidebar_position: 5
---

# Valid Time (Bitemporal Data)

rstmdb records the order in which it **learned** things: every event gets a place in the WAL. It has no built-in way to record **when that thing was true in the world**, such as when a court decision took effect or when a bet was resolved. This page describes a convention for carrying that second time axis in event payloads. The server does not know about it and does not enforce it; it relies only on existing behavior.

## The Convention

Put `valid_from` and, if known, `valid_to` at the **top level of the event payload**, as **Unix epoch milliseconds** (a JSON integer, `i64`).

```bash
rstmdb-cli apply-event -i case-417 -e DECIDE -p '{
  "ruling": "upheld",
  "valid_from": 1714521600000
}'
```

| Field | Type | Required | Meaning |
|-------|------|----------|---------|
| `valid_from` | integer (Unix ms) | Yes, on every event that uses the convention | When the fact the event records became true |
| `valid_to` | integer (Unix ms) | No | When it stopped being true. Omit it while the end is unknown or open |

`valid_from` is inclusive and `valid_to` is exclusive: the fact holds for `valid_from <= t < valid_to`.

Optionally, write a human-readable mirror such as `"valid_from_iso": "2024-05-01T00:00:00Z"`. It is not part of the convention: never parse it, and when it disagrees with `valid_from`, `valid_from` wins.

## Why It Works Without Server Changes

### Top-level payload keys land in the context

An event's payload is [shallow-merged](./events#payload-merging) into the instance context. A top-level `valid_from` therefore ends up in two places:

```
event payload {"valid_from": T, ...}
     ├──▶ the event itself (WAL entry, WATCH stream)   one value per event
     └──▶ instance ctx.valid_from                       the latest value only
```

The context always holds the valid time of the **latest** event. To keep the full history (every value each instance has had), see [Querying by Valid Time](#querying-by-valid-time).

Nested placement, such as `{"meta": {"valid_from": T}}`, also merges, but a later event that sets `meta` without `valid_from` replaces the whole object and drops it. Keep the fields at the top level.

### Guards compare numbers only

[Guards](./guards) support `>`, `>=`, `<` and `<=` for **numbers only**; strings support only `==` and `!=`. Epoch milliseconds keep valid time usable in a guard:

```json
{"from": "decided", "event": "APPEAL", "to": "appealed", "guard": "ctx.valid_from >= 1704067200000"}
```

Here `APPEAL` is allowed only if the decision recorded by the earlier `DECIDE` event took effect in 2024 or later.

An ISO-8601 string in `valid_from` would never satisfy an ordering comparison. Integers also sort and compare without parsing in every client language.

## Sharp Edges

### Guards see the previous event's valid time

Guards run **before** the payload is merged. A guard on `ctx.valid_from` therefore checks the value written by the **previous** event, never the incoming one. A guard such as `ctx.valid_from >= ...` on `DECIDE` does not validate the `valid_from` that `DECIDE` carries; it looks as if it does, which makes it a trap. Validate the incoming value in the client (see [Validating on the Client](#validating-on-the-client)).

### Omit `valid_to` for open-ended validity; don't use a sentinel

Shallow merge makes every context key **sticky**: once written, it stays in the context for every later event until an event overwrites it. An "end of time" sentinel such as `"valid_to": 9223372036854775807` would be carried forward silently, so "unknown end" turns into "asserted to last forever".

The same stickiness applies to omission. If one event sets `valid_to` and a later one does not, the context still shows the old `valid_to`. **Set both fields on every event of a machine that uses the convention, or on none**, and close an interval explicitly by sending `valid_to` in an event.

To clear a `valid_to` that is already in the context, send `"valid_to": null`. Code that reads the context must then treat `null` and a missing key the same way: open-ended.

### Nothing enforces the convention

The server accepts any JSON. A client can write a string, use seconds instead of milliseconds, or misspell the key, and rstmdb stores it without complaint. Seconds versus milliseconds is the most likely mistake: `1714521600` is a date in 1970 when read as milliseconds.

### Don't use `created_at` / `updated_at` as transaction time

Instances carry `created_at` and `updated_at` (Unix milliseconds), but they are wall-clock times **of the node that loaded the instance**, not durable history:

- after a restart that replays the WAL, `created_at` is the time of the replay, and replayed events do not move `updated_at`;
- an instance restored from a snapshot gets the snapshot's creation time for both;
- each replica sets its own values when it applies an entry.

The durable record of **when rstmdb learned something** is the order of events (`wal_offset`, and the event's position in a `WATCH_ALL` stream). If you need wall-clock transaction time, record it where events are consumed (for example, the time your `WATCH_ALL` consumer received each event) or put a client-side `recorded_at` field in the payload.

## Querying by Valid Time

rstmdb has no query by context field, so range queries over valid time ("which cases had an upheld ruling in force on 2024-06-01?") belong in the application.

The usual pattern is a consumer that follows [`WATCH_ALL`](../api/subscriptions#watch_all) and writes one row per event into a store that can index it:

| instance_id | event | valid_from | valid_to | wal_offset |
|-------------|-------|------------|----------|------------|
| case-417 | DECIDE | 1714521600000 | | 1048 |
| case-417 | REVERSE | 1722470400000 | | 2311 |

A query "as of valid time `t`" picks, per instance, the latest row (by `wal_offset`) with `valid_from <= t` and either no `valid_to` or `valid_to > t`.

Keep this history outside rstmdb. Compaction deletes WAL segments once snapshots cover them, so [`WAL_READ`](../api/storage#wal_read) and `WATCH_ALL` with `from_offset` cannot return events from compacted history. A consumer that stores each event as it arrives, and resumes from the last `wal_offset` it stored, keeps the complete history.

## Validating on the Client

Because the server does not check the fields, validate them before sending the event. A minimal check, shown in Python:

```python
MIN_MS = 946_684_800_000      # 2000-01-01: rejects values in seconds
MAX_MS = 4_102_444_800_000    # 2100-01-01

def check_valid_time(payload: dict) -> None:
    vf = payload.get("valid_from")
    if not isinstance(vf, int) or isinstance(vf, bool) or not MIN_MS <= vf < MAX_MS:
        raise ValueError(f"valid_from must be Unix milliseconds, got {vf!r}")
    vt = payload.get("valid_to")
    if vt is not None:
        if not isinstance(vt, int) or isinstance(vt, bool) or not vf < vt < MAX_MS:
            raise ValueError(f"valid_to must be Unix milliseconds after valid_from, got {vt!r}")
```

Adjust the bounds to your data: historical sources may need dates before 1970, which are negative millisecond values.
