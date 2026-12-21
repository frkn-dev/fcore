# Application Protocol Design

## Overview

Components communicate via **ZeroMQ Pub/Sub**, exchanging binary messages serialized with **rkyv** on specific topics. Subscribers filter by topic and deserialize binary payloads to `Vec<Message>`.

This replaces plain JSON messaging with efficient zero-copy serialization, reducing message size and CPU overhead on the wire.

> **Note:** The actual wire format is rkyv binary, not JSON. JSON examples below are illustrative only.

## Transport

Each ZMQ message is a multipart message:

```
[topic][rkyv_bytes]
```

- `topic` — UTF-8 string, see [Topics](#topics).
- `rkyv_bytes` — serialized `Vec<Message>`.

## Topics

`src/zmq/topic.rs`

| Variant | String | Usage |
|---|---|---|
| `Auth` | `auth` | Hysteria2 token distribution and deletes. Consumed by the `auth` binary. |
| `Metrics` | `metrics` | `MetricEnvelope` batches from nodes/auth to the API. |
| `Entries` | `entries` | Per-client entry observations from nodes to the API. |
| `Updates(Env)` | `updates-<env>` | **Legacy** env-wide broadcast of connection changes. Kept for nodes that predate the families; the api still publishes it next to the family topic. |
| `UpdatesXray(Env)` | `updates-<env>-xray` | vless*/vmess/shadowsocks → the node's `XrayHandlerClient`. |
| `UpdatesWg(Env)` | `updates-<env>-wg` | `Wireguard` → `WgApi`. |
| `UpdatesAwg(Env)` | `updates-<env>-awg` | `AmneziaWg` + `AmneziaWgMobile` → `AwgInterface`. |
| `Init(uuid)` | `init-<uuid>` | Per-node topic: pinned connections and the answers to `POST /connections/sync`. |
| `PeersUpdates(Env, Option<String>)` | `peers-update-<env>[-<pool>]` | Live peer stream, narrowed to one pool when the node has one. |
| `PeersInit(uuid)` | `peers-init-<uuid>` | Authoritative full peer set for one node: apply all, then prune. |

**Family topics (`updates-<env>-xray|wg|awg`) are the target state; `updates-<env>` is the bridge.**
One family = one handler client a node can hold, so a node subscribes only to the families its own
config declares (`connection_family_topics` in `bin/node/node.rs`) and never sees a protocol it
cannot apply. The api publishes a change to the legacy topic **and** the family
(`MemSync::publish_conn_update_broadcast`), which makes the rollout order-independent. Both sides
have to drop the legacy topic in the **same release** once every node is on the family-aware build:

- api: `publish_conn_update_broadcast` stops publishing `updates-<env>`; `delete_topics` stops
  returning it as the primary topic;
- node: `topics` in `bin/node/node.rs` stops pushing `settings.node.env.into()`.

Until that release, do not "clean up" the legacy topic from one side only — a node on the old build
hears nothing else. Every publish point must be checked when the schema changes:
`grep -rn 'send_binary' src/bin/api`.

A node subscribes to `init-<node_uuid>`, the families of its inbounds, `peers-update-<env>-<pool>`
and `peers-init-<node_uuid>`. The `auth` service subscribes to `auth` and `init-<auth_uuid>`. The
api subscribes to `metrics` and `entries`.

### What a publish carries

A delete must go to the family as an `Action::Delete` payload — reuse
`MemSync::publish_family` with the already-serialized delete bytes. Do **not** route a delete
through `publish_conn_update_broadcast`: that helper builds `as_update_message`, and a node treats
`Update` exactly like `Create`, so the peer is re-created milliseconds after being removed.


## Message struct

`src/zmq/message.rs`

```rust
pub struct Message {
    pub conn_id: uuid::Uuid,
    pub action: Action,
    pub tag: ProtoTag,
    pub wg: Option<WgParam>,
    pub password: Option<String>,
    pub token: Option<uuid::Uuid>,
    pub expires_at: Option<RkyvDateTime>,
    pub subscription_id: Option<uuid::Uuid>,
}
```

- `conn_id` — connection UUID, primary key.
- `action` — `Create`, `Update`, `Delete`, `ResetStat`.
- `tag` — protocol type (`ProtoTag`).
- `wg` — WireGuard/AmneziaWG parameters (`keys` + `address`). Populated only for `Wireguard`/`AmneziaWg`.
- `password` — Shadowsocks password.
- `token` — Hysteria2 token (UUID).
- `expires_at` — wrapped as `RkyvDateTime` for rkyv compatibility.
- `subscription_id` — optional owning subscription UUID.

## Action enum

```rust
pub enum Action {
    Create,
    Update,
    Delete,
    ResetStat,
}
```

## ProtoTag / Tag enum

`src/memory/tag.rs`

```rust
pub enum ProtoTag {
    VlessTcpReality,
    VlessGrpcReality,
    VlessXhttpReality,
    VlessXhttpCdn,
    Vmess,
    Shadowsocks,
    Wireguard,
    AmneziaWg,
    Hysteria2,
    Mtproto,          // retired tombstone — see below
    AmneziaWgMobile,  // retiring tombstone — see below
}
```

**Retired variants stay in the enum on purpose.** `rkyv` numbers variants by
declaration order, so deleting one shifts every variant after it and an older
node decodes a *different* protocol from the same bytes — silently, with no
error. `Mtproto` and `AmneziaWgMobile` are therefore tombstones: the variants
remain, their code paths (creation, inbound, config section) are gone.

String form on the wire matches the variant name exactly (`"Wireguard"`, `"VlessTcpReality"`, etc.).

## Payload mapping

| Protocol | `tag` | Payload field | Notes |
|---|---|---|---|
| WireGuard | `Wireguard` | `wg` | `keys.privkey` + `address`. Pubkey is derived from the private key. |
| AmneziaWG | `AmneziaWg` | `wg` | Same shape as WireGuard; applied via netlink. |
| Shadowsocks | `Shadowsocks` | `password` | Handled by the Xray handler. |
| Hysteria2 | `Hysteria2` | `token` | External auth provider validates this token. Messages use the `auth` topic. |
| MTProto | `Mtproto` | `secret` | **Retired.** No inbound in the fleet, no live connection, no creation path; the variant stays for rkyv discriminants only. |
| VLESS/Vmess (Xray) | `VlessTcpReality`, `VlessGrpcReality`, `VlessXhttpReality`, `VlessXhttpCdn`, `Vmess` | `tag` only | The Xray inbound tag selects the handler. No per-connection keys. |

## JSON examples (illustrative)

These are the logical contents of the rkyv structs.

### WireGuard

```json
// Create
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Create",
  "tag": "Wireguard",
  "wg": {
    "keys": { "privkey": "LY8D/CyB/JT1uiFhK1yVKxBB3VMZeA0DzOAJEvgQw50=" },
    "address": { "address": "10.10.0.24", "cidr": 32 }
  },
  "password": null,
  "token": null,
  "expires_at": "2026-07-29T18:21:42Z",
  "subscription_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890"
}

// Update
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Update",
  "tag": "Wireguard",
  "wg": {
    "keys": { "privkey": "NEW_PRIVATE_KEY_BASE64" },
    "address": { "address": "10.10.0.25", "cidr": 32 }
  }
}

// Delete
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Delete",
  "tag": "Wireguard"
}

// ResetStat
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "ResetStat",
  "tag": "Wireguard"
}
```

Expected display output for a Create:

```text
17865be5-e18b-40d6-b5af-e1c4d51ff50a | Create | Wireguard | 10.10.0.24/32 | LY8D/CyB/JT1uiFhK1yVKxBB3VMZeA0DzOAJEvgQw50= | - | - | -
```

### AmneziaWG

```json
// Create
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Create",
  "tag": "AmneziaWg",
  "wg": {
    "keys": { "privkey": "LY8D/CyB/JT1uiFhK1yVKxBB3VMZeA0DzOAJEvgQw50=" },
    "address": { "address": "10.20.0.24", "cidr": 32 }
  }
}

// Update
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Update",
  "tag": "AmneziaWg",
  "wg": {
    "keys": { "privkey": "NEW_PRIVATE_KEY_BASE64" },
    "address": { "address": "10.20.0.25", "cidr": 32 }
  }
}

// Delete
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Delete",
  "tag": "AmneziaWg"
}

// ResetStat
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "ResetStat",
  "tag": "AmneziaWg"
}
```

### Shadowsocks

```json
// Create
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Create",
  "tag": "Shadowsocks",
  "password": "random-password-15"
}

// Update
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Update",
  "tag": "Shadowsocks",
  "password": "new-password"
}

// Delete
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Delete",
  "tag": "Shadowsocks"
}

// ResetStat
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "ResetStat",
  "tag": "Shadowsocks"
}
```

### Hysteria2

```json
// Create
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Create",
  "tag": "Hysteria2",
  "token": "6ba7b810-9dad-11d1-80b4-00c04fd430c8"
}

// Update
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Update",
  "tag": "Hysteria2",
  "token": "6ba7b810-9dad-11d1-80b4-00c04fd430c8"
}

// Delete
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Delete",
  "tag": "Hysteria2"
}

// ResetStat
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "ResetStat",
  "tag": "Hysteria2"
}
```

### Xray protocols (VLESS / Vmess)

```json
// Create
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Create",
  "tag": "VlessTcpReality"
}

// Update
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Update",
  "tag": "VlessTcpReality"
}

// Delete
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "Delete",
  "tag": "VlessTcpReality"
}

// ResetStat
{
  "conn_id": "17865be5-e18b-40d6-b5af-e1c4d51ff50a",
  "action": "ResetStat",
  "tag": "VlessTcpReality"
}
```

## Wire serialization

Do **not** send plain JSON to the ZeroMQ socket. Use rkyv to serialize `Vec<Message>`:

```rust
use rkyv::to_bytes;

let messages: Vec<Message> = vec![msg];
let bytes = to_bytes::<_, 1024>(&messages)?;
publisher.send_binary(&topic, bytes.as_ref()).await?;
```

Subscribers deserialize with:

```rust
use rkyv::{check_archived_root, Archive, Deserialize, Infallible};

let aligned = rkyv::AlignedVec::from(&bytes);
let archived = check_archived_root::<Vec<Message>>(&aligned)?;
let messages: Vec<Message> = archived.deserialize(&mut Infallible)?;
```

## Debugging binary messages

For debugging, the `Message` type implements `Display`. Example output:

```text
17865be5-e18b-40d6-b5af-e1c4d51ff50a | Create | Wireguard | 10.10.0.24/32 | LY8D... | - | - | -
```

Fields in display order: `conn_id | action | tag | address | privkey | password | token | expires_at`.
