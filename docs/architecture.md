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
| `src/app.rs` | `ExtendedClient` custom properties | process-wide config + module registry |
| `src/modules/mod.rs` | `src/handlers/modules.ts` | module trait, dependency sort, staging, reverse shutdown |
| `src/modules/storage.rs` | `src/modules/storage/index.ts` | storage as a module |
| `src/client.rs` | `src/index.ts`, `src/events/*` | client build, intents, presence, gateway events |
| `src/main.rs` | `src/index.ts` | startup, lifecycle, signal/failure shutdown |
| `src/commands/mod.rs` | `src/handlers/commands.ts`, `src/types/index.ts` | metadata contract, validation, registration |
| `src/commands/dispatch.rs` | `src/events/interactionCreate.ts` | routing, owner/permission checks, cooldowns, ephemeral replies |
| `src/commands/level.rs` | `src/commands/level.ts` | `/level` profile embed |
| `src/modules/level_system/state.rs` | `src/modules/level_system/state.ts` | level maths, totals, ranking, scoreboard text |
| `src/modules/level_system/service.rs` | `src/modules/level_system/service.ts` | voice/message tracking, scoreboard, level-up notices |
| `src/modules/reaction_roles/emoji.rs` | `src/modules/reaction_roles/emoji.ts` | emoji parsing/equality |
| `src/modules/reaction_roles/messages.rs` | `src/modules/reaction_roles/messages.ts` | config persistence (add/update/remove/list) |
| `src/modules/reaction_roles/handler.rs` | `src/modules/reaction_roles/handler.ts` | reaction add/remove -> role changes |
| `src/modules/reaction_roles/wizard.rs` | `src/modules/reaction_roles/wizard.ts` | collector-driven interaction wizard |
| `src/commands/reaction_roles.rs` | `src/commands/reaction_roles.ts` | `/rr create/list/delete/add/remove` |
| `src/commands/nicknames.rs` | `src/commands/cringe_nicknamer.ts` | `/nick` renames and the nickname generator |
| `src/modules/google/mod.rs` | `src/modules/google/index.ts` | Drive REST client, snapshot scan, media, uploads, trash guard |
| `src/modules/track_upload/mod.rs` | `src/utils/trackUpload.ts` | yt-dlp/ffmpeg download, size checks, mkv mux, upload |
| `src/commands/add.rs` | `src/commands/add_track.ts`, `src/commands/funny.ts` | `/add track`, `/add funny_image`, `/funny_image` |
| `src/modules/discord_log.rs` | `src/modules/logger/index.ts` | log forwarding to `channels.logs` |

serenity's `EventHandler` is a single struct rather than one listener per event, so
`src/events/*` becomes methods on `client::Handler`. modules that need gateway events (reaction
roles) receive them from that struct, not by registering listeners themselves.

not ported on purpose: `src/modules/voice/` (voice playback), the music dashboard and the audio
migration helper (`src/utils/migrateAudio.ts`).

## google drive

the module talks to the Drive REST API through `reqwest` instead of a generated client
(`google-drive3`): the behaviour that matters here is bounded deadlines, cancellation on
shutdown, snapshot atomicity, range-validated suffix reads and uploads from an opened file with
a byte bound. a generated crate adds API churn without helping those.

- the root folder is a source constant; only discovered folders may be referenced.
- the snapshot is replaced only after a full recursive scan succeeds; concurrent refreshes share
  one in-flight scan through a watch channel.
- uploads use a resumable session (metadata POST, then body PUT) rather than multipart media;
  the resulting file and permissions are identical.
- `trash_file` refuses the root, requires a single parent, and compares identity fields before
  trashing.
- media downloads hand out chunks; a chunk already in flight is not cancelled on shutdown, the
  next request is.

## track upload and images

- `yt-dlp` and `ffmpeg` come from `PATH` (env overrides). track downloads keep the original
  fixed argument list, file/temp byte bounds, 10 minute deadline, metadata extraction into
  matroska tags, artwork conversion, and a one-frame decode check before upload.
- cancellation kills the direct child process (plus a Windows process-tree kill); the temporary
  directory is removed afterwards.
- image uploads keep the per-folder filename reservation, so concurrent uploads cannot collide;
  a failed create releases the name, an ambiguous outcome keeps it. discovery refresh runs two
  sequential scans so the new file is visible even if a scan was already in flight.
- `/funny_image` keeps the server-grouped pool (`name`, `name2`, `name3` are one group), the
  no-repeat bag and the two-transfer concurrency bound.

## owner metadata

`OWNER_ID` is fetched on ready (and every six hours) into `config::owner_info()`, which the level
and reaction-role embeds use for the footer credit and avatar icon. `GUILD_ID` is used to prefer
the member nickname, matching `initializeOwnerInfo`.

## commands

`Command` mirrors the TypeScript metadata: `owner_only`, `member_permissions`,
`default_member_permissions`, `dm_permission`, `subcommands`, `run`. validation rejects bad
names/descriptions, containers without subcommands, nested containers, duplicate names and
leaves without a handler. `dispatch::route` resolves a leaf exactly once (no root fallback);
authorisation checks the root and then the leaf; the 3 s cooldown is keyed by `path-user`.

commands run in their own task so Drive uploads and voice lookups cannot stall the gateway
event loop. unlike the TypeScript bot, shutdown does not wait for a command that is still
running.

options and autocomplete are part of `Command`; subcommand options are nested into the
registered subcommand (a missing nesting silently strips every parameter from slash commands).
the dispatcher answers autocomplete requests with no choices on denial or failure, matching the
TypeScript behaviour. collectors (serenity
`collector` feature) drive the `/rr` wizard: every rendered control gets a session-scoped
custom id, and waiting only accepts ids from the latest render.

## lifecycle

mirrors `src/index.ts`:

1. load `.env`, parse and validate configuration, parse `DATABASE_URL`.
2. initialise storage and fail fast if the database is unreachable.
3. create the Discord client (intents, presence), initialise modules that run before login
   (storage, google), then start the gateway.
4. after `ready`: initialise `post_ready` modules (voice), register commands, then signal
   startup complete.
5. on `SIGINT`/`SIGTERM`, a latched storage failure or a gateway exit: shut modules down in
   reverse initialisation order, close the logger sink, close storage, stop the shards, exit.

serenity has one event handler, so modules that need gateway events implement `GatewayEvents`
and subscribe through `App::subscribe` during initialization. modules also publish services
through `App::provide`; commands look them up by type (`App::service::<LevelSystem>()`).

serenity dispatches gateway events sequentially and awaits the handler, so every handler only
enqueues: message/voice/reaction/member-join work runs on spawned tasks, and interactions already
run on their own task. reaction role jobs are queued per (guild, user) so a role change never
stalls other events while add/remove order is preserved; a worker retires after 30 idle seconds
and re-dispatches a job that arrived during retirement.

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

- the bot only leaves "unexpected" guilds when `GUILD_ID` is set. the TypeScript bot compares
  against an unset id and would leave every guild, which contradicts serving any guild.
- `BOT_ACTIVITY_TYPE=STREAMING` renders as `playing`: serenity requires a Twitch URL for the
  streaming activity type, and the bot has none to offer.
- discord.js `debug`/`warn`/`error` client events have no serenity equivalent; the gateway
  reports transport failures through the start result and shard lifecycle instead.
- `GUILD_PRESENCES` is not requested. the TypeScript bot requested it but never handled presence
  events, so only the outbound status changes, and one privileged intent is dropped.
- owner display metadata is not fetched yet, so the embed footer has no avatar icon.
- the level system skips its scoreboard permission pre-check when the guild is not cached; the
  first send/edit then surfaces any permission error.
- `channels.music` stays in stored data for compatibility even though the dashboard is not
  ported; the level system only requires `scoreboard` to differ from it.
- an empty command registry skips registration; a non-empty one overwrites the application's
  whole command list, so do not point a partial port at a live application.
- reaction-role wizard embeds are validated from the parts the bot builds rather than by
  round-tripping discord.js embed builders. when syncing an existing message, the supported
  embed fields are re-sent; `timestamp` and `url` are not preserved.
- the per-configuration promise queue from `wizard.ts` is not ported: storage serialises
  mutations per dataset key, which gives the same ordering guarantee for these updates.
- shutdown does not wait for detached gateway-event tasks (message, voice, reaction, join). the
  work is idempotent and the affected modules are stopped first.
- the nickname word pool drops one slur from `cringe_nicknamer.ts`. nickname generation is
  otherwise unchanged (same patterns, optional suffix, 32-unit truncation, 750 ms pacing).
- clearing a nickname sends an empty nickname because serenity's `EditMember` cannot express
  `null`; Discord treats an empty nickname as "no nickname". a rejection appears as a failed
  rename in the progress output.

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
