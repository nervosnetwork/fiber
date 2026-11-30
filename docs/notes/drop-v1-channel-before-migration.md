# Dropping a V1 channel before the V2-only migration

The V2-only migration refuses to run while any V1 channel is not safely closed.
A V1 channel in `AwaitingChannelReady` can block the upgrade indefinitely, for
example when the peer never delivered its `CommitmentSigned` and the channel has
no usable local commitment transaction.

`fnn drop-v1-channel` is an offline, pre-migration tool for that case. It copies
the selected V1 channel records under the archived-V1 prefix and removes them
from the active store. If the selected channel has no actor, it checks for orphan
local V1 watchtower records and offers to **delete them without archiving**.

## Warning

This is an **abandon**, not a close:

- it does not broadcast a commitment or closing transaction;
- it does not recover funds;
- it removes local channel state and the watchtower rows for the channel;
- if the funding transaction is already on chain, the funds can remain locked
  or be lost.

Back up the store first. Use the tool only when the funding transaction can no
longer confirm, or when you explicitly accept that the channel cannot be
recovered.

## Usage

Stop the node, then run:

```text
fnn drop-v1-channel \
  --store-path <base>/fiber/store \
  --channel-id 0x<channel-id> \
  --dry-run
```

`--dry-run` validates the selected channels and prints their state, funding
transaction/outpoint, and either the number of keys to archive or the exact
orphan watchtower keys to delete. It does not
change any records.

Without flags, the command runs the preview and asks for confirmation only if
the checks pass. With `--yes`, it applies directly without a preview or prompt;
for orphan watchtower records this skips the evidence checks described below:

```text
fnn drop-v1-channel \
  --store-path <base>/fiber/store \
  --channel-id 0x<channel-id> \
  --yes
```

Start the node afterwards to run the normal migration. The database version is
not changed by this tool.

## Missing actor but local V1 watchtower entry exists

Do **not** infer that a channel settled because its actor is missing or its
opening status is `Failed`. With the node stopped and a backup available,
inspect **one ID at a time**:

```text
fnn drop-v1-channel --store-path <base>/fiber/store \
  --channel-id 0x<channel-id> --dry-run
```

The preview checks for opening, settlement, replay and peer-index state, and
compares the funding outpoints in the index and replay template. If they
conflict, it reports both and stops. `--dry-run --yes` is still a checked,
read-only preview.

**`--yes` without `--dry-run` skips these evidence checks**, even after a
failed preview. It does not verify on-chain settlement. It still requires the
released database version, absence of an active, immutable or archived actor
record, and an exact local V1 watchtower row matching the specified ID.
It does not force removal of a non-V1 channel or client-owned watchtower row.

On the **correct CKB network**, independently verify the funding transaction
and its spends, including all commitment/TLC settlements. A spent funding
output alone is not proof. If anything is unknown, keep the backup and the
0.10 watchtower protection; do not apply. Only after verification, repeat the
command with `--yes` to abandon that protection despite a failed evidence check. Only the
local V1 watchtower row and its local superseded settlement history are
permanently deleted. No archive copy is created. Client rows, funding indexes, opening/replay evidence and the
database version are untouched. One invalid ID rejects the entire batch.
Startup migration never performs this deletion.

During upgrade, the V2-only scan precedes P2P and RPC startup. Enable
`RUST_LOG=fnn::migration=info` (or add that directive to your existing filter)
to see the preflight/apply phase, table and progress every 10,000 rows.

## What is archived when the actor exists

- the V1 actor record;
- the pubkey and funding-outpoint indexes;
- the opening record;
- the shutdown-settlement and pending-commit-diff records;
- the local watchtower channel and superseded-settlement rows. Client-owned
  watchtower rows (keys with an extra node id) are left untouched.

Every removed key is copied under `ARCHIVED_V1_PREFIX` before deletion.

## Availability

The subcommand is part of the `fnn` binary, so release archives and the Docker
image include it. It uses the store backend the binary was built with: RocksDB
by default, or SQLite when the binary is built with the `sqlite` feature.

The native CLI cannot open the browser store used by the WASM build. For WASM,
`fiber-wasm` exposes the archive-only operation (no orphan deletion) as:

```text
archive_v1_channels(config, database_prefix, channel_ids, apply)
```

Call it before `fiber()` so the browser database is opened without the
migration first; the subsequent `fiber()` call runs the normal migration. This
requires a custom worker: it must call `set_shared_array` before the archive
function. The bundled `fiber-js` worker calls `fiber()` directly and does not
expose this pre-migration step yet.

## Docker

The release image contains the subcommand in `/usr/local/bin/fnn`. The
entrypoint skips node setup for it, so no node password or `-d`/`-c` options are
needed:

```text
docker run --rm -it \
  -v /host/fiber:/fiber \
  nervos/fiber:<release-tag> \
  fnn drop-v1-channel \
  --store-path /fiber/fiber/store \
  --channel-id 0x... \
  --dry-run
```

The default container base directory is `/fiber`; adjust `--store-path` if your
mounted config uses a different base directory.

You can also bypass the entrypoint entirely:

```text
docker run --rm -it \
  -v /host/fiber:/fiber \
  --entrypoint fnn \
  nervos/fiber:<release-tag> \
  drop-v1-channel --store-path /fiber/fiber/store --channel-id 0x... --dry-run
```
