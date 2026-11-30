# architecture

the port keeps the TypeScript bot's boundaries so behaviour can be compared module by module.
Rust types replace the dynamic layers; where a constraint was runtime-only in TypeScript
(snowflake shape, decimal strings) it stays a runtime validation here.

## layers

| file | typeScript source | responsibility |
| --- | --- | --- |
| `src/config.rs` | `src/utils/config.ts`, `src/types/index.ts` | env parsing, status/activity enums, runtime owner metadata |
| `src/logger.rs` | `src/utils/logger.ts` | console output plus batched, best-effort Discord mirroring |
| `src/storage/model.rs` | `src/modules/storage/validation.ts`, `src/modules/reaction_roles/types.ts` | datasets, keys, validation |
| `src/storage/db.rs` | `src/modules/storage/database.ts` | `DATABASE_URL` parsing, sqlx pool construction |
| `src/storage/relational.rs` | `src/modules/storage/relational.ts` | row mapping to the shared schema |
| `src/storage/mod.rs` | `src/modules/storage/config.ts` | lifecycle, per-key serialisation, failure latch |
| `src/bin/import_legacy.rs` | pre-2.0 JSON persistence | import `data/legacy/*.json` |

not implemented yet: `src/client.rs`, `src/modules/{google,voice,level_system,reaction_roles,track_upload}/`,
`src/commands/`, `src/events/`, `src/handlers/`.

## lifecycle

mirrors `src/index.ts`:

1. load `.env`, parse and validate configuration, parse `DATABASE_URL`.
2. initialise storage and fail fast if the database is unreachable.
3. create the Discord client, load events/modules/commands, initialise modules that run before
   login (storage, google), then log in.
4. after `ready`: refresh owner metadata, initialise `post_ready` modules (voice), register
   commands, set presence.
5. on `SIGINT`/`SIGTERM`, failed storage or a fatal module error: shut modules down in reverse
   initialisation order, close storage, close the logger sink, then exit.

## storage

- `StorageKey` owns every dataset; child rows cascade on delete. replacement therefore deletes
  the key row and reinserts, in one transaction.
- mutations are serialised per key by a `tokio::sync::Mutex` held for the whole transaction.
  `update` runs a synchronous read-modify-write closure inside that critical section, which is
  what the TypeScript updater callback achieved with a promise queue.
- validation mirrors `validation.ts`: `channels`/`roles`/`google` are string maps (`roles` must
  not contain `add_funny_command`); `level_system` ids and totals are checked; reaction-role
  timestamps are integers by type.
- a connection failure latches `StorageError::Unavailable`, logs once, invokes the registered
  shutdown callback (on a spawned task, so a caller holding a key lock cannot deadlock) and is
  never cleared while the process runs. `set`/`update` return `Ok(false)` when validation
  rejects a value; they do not raise.
- transactions are bounded by 30 s. a timeout rolls back and returns `Err(Timeout)` without
  latching: one stuck statement must not take the bot down, and `close()` must never wait on a
  key lock forever.
- isolation relies on the server default (`REPEATABLE READ` on MariaDB and MySQL). if a
  deployment changes that, set it explicitly around `begin`.

## logger

console is authoritative. records are also queued (200 entries / 256 KiB, lossy) and drained to
the Discord log channel in batches every 3 s, wrapped in ```` ```ansi ```` blocks. the queue is a
synchronous mutex: logging never awaits, the sink is called only after the queue is unlocked, and
lengths are measured in UTF-16 units because that is what Discord counts. a full queue drops the
oldest records. shutdown drains for at most 2 s, then discards. discord's own debug output uses a
non-mirroring scope to avoid feedback.

## intended module system

the TypeScript modules are plain objects with `name`, `dependencies`, `postReady`,
`initialize`, `shutdown`. the Rust equivalent keeps that contract as a trait and a registry that
resolves dependencies topologically; a module initialised before `ready` is not re-initialised
after it. commands stay data-first (serenity `CreateCommand` + a dispatch map keyed by command
name), events stay one handler per Discord event.

## known differences from the TypeScript bot

- music dashboard and its `music` channel handling are not ported. the `music` key stays in
  existing `channels` data so the TypeScript bot can still read the same row set.
- default `BOT_ACTIVITY` is `with Rust` instead of `with Bun & TypeScript`.
- unknown `BOT_STATUS` logs a warning and falls back to `online`; the TypeScript bot forwarded
  the raw value and let Discord reject it.
- `socket_timeout` and `connect_timeout` are validated but sqlx exposes neither a per-socket
  read timeout nor a TCP-connect timeout, so they do not alter driver behaviour. pool
  acquisition defaults to 10 s (the mariadb driver default) unless `pool_timeout` is set.
- `sslaccept=strict` maps to full verification including hostname; the mariadb driver verifies
  the chain without relying on a servername. rust is stricter here.
- sqlx cannot classify MariaDB errnos; only pool/TLS/I/O failures and SQLSTATE class 08 latch.
  other fatal server errors surface as per-call failures. this is narrower than the TypeScript
  `connectionFailure()` code/errno list.

## verification

pure logic (URL parsing, validation, logger sanitising, later opus duration and level maths) is
covered by `cargo test`. Discord, Drive and voice behaviour cannot be proven by unit tests; those
modules need a staging guild and a live verification pass before they are called done.
