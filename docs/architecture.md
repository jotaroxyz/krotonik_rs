# architecture

A single Discord process: one gateway client, one MariaDB-backed dataset store, a set of
feature modules that subscribe to gateway events, and a slash-command registry.

## crate layout

`src/lib.rs` exposes the crate so both binaries and the unit tests share it.

| target | role |
| --- | --- |
| `src/main.rs` | the bot: startup, lifecycle, shutdown |
| `src/bin/import_legacy.rs` | one-shot import of operator-supplied legacy JSON into MariaDB |

Where things live:

| path | contents |
| --- | --- |
| `src/config.rs` | environment parsing, owner display metadata |
| `src/logger.rs` | console output, batched Discord mirror queue |
| `src/discord.rs` | shared interaction, deadline, snowflake and embed helpers |
| `src/rng.rs` | deterministic RNG |
| `src/app.rs` | `App`: config, modules, commands, cooldowns, hooks, services |
| `src/client.rs` | gateway client, event handlers, member-join welcome |
| `src/storage/` | `db` (URL parsing, pool), `model` (keys, values, validation), `relational` (queries), `mod` (lifecycle, API, failure latch) |
| `src/modules/mod.rs` | `Module`/`GatewayEvents` traits, ordered registry |
| `src/modules/storage.rs` | storage as a module |
| `src/modules/level_system/` | `state` (maths, totals, ranking), `service` (tracking, scoreboard, notices) |
| `src/modules/reaction_roles/` | `emoji`, `messages` (persistence), `handler` (reaction → role), `wizard` |
| `src/modules/google/` | Drive client, snapshot scan, uploads, media streaming |
| `src/modules/music/` | `ytdlp` (metadata, `yt-dlp`\|`ffmpeg` pipeline), `dashboard` (embeds, controls, stale sweep), `player` (songbird input), `mod` (module, service, queue actor) |
| `src/modules/discord_log.rs` | log mirror sink |
| `src/commands/mod.rs` | command metadata, validation, registration, option readers |
| `src/commands/dispatch.rs` | routing, authorisation, cooldowns, replies |
| `src/commands/level.rs`, `src/commands/add.rs` | `/level`, `/add funny_image`, `/funny_image` |
| `src/commands/music.rs` | `/music` queue and playback controls |
| `src/commands/nicknames/` | command metadata, word pools, generator, renames |
| `src/commands/reaction_roles/` | command metadata, embed rendering, wizard flow, crud |

## startup and shutdown

`main` builds everything in a fixed order, because each step validates before the next runs:

1. `.env` via `dotenvy`, then `config::load` (fails fast on missing variables).
2. `storage::parse_database_url`, then the service values (`Google`, `LevelSystem`,
   `ReactionRolesHandler`) — these are `Arc`s that outlive their module wrappers.
3. `Modules::new`, which rejects duplicates, missing dependencies and cycles, then
   topologically sorts.
4. `Commands::new`, which validates command metadata before anything is registered.
5. `App`, then the storage failure callback, then `client::build` (intents, presence, songbird
   voice manager, handler).
6. `modules.initialize(pre-ready)`, then the gateway task starts, then a `select!` waits for
   either `ready` or an early exit.

The gateway `ready` handler then initialises the `post_ready` modules and registers commands;
only after both succeed does it signal readiness to `main`. From then on `main` waits on
ctrl-c, a latched storage failure, or gateway exit, and shuts down the same way in all three
cases: modules in reverse initialisation order (storage and logger last), then the shard
manager.

## module lifecycle

`modules::Module` is the unit of feature wiring:

| method | purpose |
| --- | --- |
| `name` | identity; also the key for dependencies and shutdown ordering |
| `dependencies` | names that must be initialised first |
| `post_ready` | initialise after the gateway reports ready instead of before |
| `initialize` | subscribe to events, publish services, start background tasks |
| `shutdown` | unsubscribe, stop tasks, flush state |

Modules are registered in `main` only. A module that needs gateway events implements
`GatewayEvents` (`message`, `voice_state_update`, `reaction_add`, `reaction_remove`), subscribes
itself in `initialize` and unsubscribes in `shutdown`; serenity has a single event handler
struct, so there is no per-module listener registration.

`BotContext` (`app`, `http`, `cache`) is what a module receives during `initialize`/`shutdown`.
A feature that needs to run in the gateway process stores the `http`/`cache` handles it needs in
a `OnceLock` at that point.

## process state

`App` is the only ambient state:

| field | contents |
| --- | --- |
| `config` | parsed environment |
| `modules` | the ordered registry |
| `commands` | the validated command tree |
| `cooldowns` | per-user command cooldowns |
| `hooks` | subscribed `GatewayEvents` |
| `services` | services published by modules, keyed by type |

A module publishes a service with `app.provide(Arc<T>)`; commands and other modules fetch it
with `app.service::<T>()`. `None` means the module is not initialised (or is post-ready and the
gateway is not ready yet), so every consumer has to decide what to do in that case.

## commands

A `Command` carries its Discord metadata (`name`, `description`, `options`, `dm_permission`,
`member_permissions`, `owner_only`), an optional `run`, and optional `autocomplete`. Containers
hold subcommands and have no handler of their own; leaves hold a handler. `Commands::new`
enforces the shape: name charset and length, description presence and length, handler presence
on leaves, no options or handler on containers, no nesting, no duplicate names.

`commands::register` **overwrites** the application's command list — global by default, or
scoped to `GUILD_ID` when set. An empty registry skips registration on purpose, so a partially
built binary cannot wipe a live bot's commands.

Interaction flow: `client::Handler::interaction_create` spawns a task, `dispatch::route`
resolves the leaf exactly once, `dispatch::denial` checks `owner_only` and `member_permissions`
on the root and then the leaf, the per-user cooldown (3 s, keyed by command path) is applied,
and the leaf handler runs. A handler error is logged and answered with a generic ephemeral
message. Autocomplete follows the same routing and denies with an empty choice list.

Command handlers receive `(Context, Arc<App>, CommandInteraction)`; most ignore the `App` and
get what they need from the cache, the storage API, or a published service.

## storage

MariaDB is authoritative for runtime datasets. One row in `StorageKey` owns each dataset;
children cascade, so replacing a dataset deletes and reinserts within one transaction.

| dataset (`Key`) | tables | `Value` variant |
| --- | --- | --- |
| `channels`, `roles`, `google` | `ChannelConfig`, `RoleConfig`, `GoogleFolder` | `Map` (name → id, in `position` order) |
| `reaction_roles` | `ReactionMessage`, `ReactionEntry` | `ReactionRoles` |
| `level_system` | `LevelIdentity`, `LevelUser` | `Level` |

API: `get`, `set`, `update`, `remove`, `map`. `update` runs a synchronous closure inside the
per-key critical section, so read-modify-write cannot interleave; `set` is `update` ignoring the
current value. Writes are whole-dataset replacements — there is no row-level merge, and the
per-key mutex is in-process only.

Every transaction is bounded by a 30 s timeout. Before commit, `Value::validate_for` checks the
dynamic invariants the type system cannot (snowflake shape, decimal strings, safe timestamps,
the reserved `roles.add_funny_command` key); a rejected value rolls back and reports `Ok(false)`.
Connection-class errors latch a terminal state, log once, and request shutdown through the same
path as a signal; the latch is never cleared while the process runs.

Storage is process-global (`static STATE`, one mutex per key). Everything else is injected, so
this is the one subsystem the unit tests cannot fake.

## logging

`logger` writes to the console and forwards a sanitised copy to a batched queue; a sink
installed by the log module drains it to `channels.logs` in 3 s batches. The console is
authoritative: a failed delivery is dropped, and the queue is bounded (200 entries / 256 KiB).
`LOG_LEVEL` sets the root level; per-scope loggers inherit it.

## features

### level system

Owns one scoreboard message and the live activity totals. Every message earns 1 XP; the length
bonus `len(content_utf16) * (100 + level) / 10000` applies to at most two messages per second
per user, and level is `isqrt(xp / 100)`. Voice minutes are floored from wall-clock sessions with
sub-minute remainders kept in memory until they settle. A ticker settles and persists every
60 s.

The scoreboard guard is durable: `creationPending` is persisted before the send, so a timed-out
send cannot silently duplicate the message, and a failed creation keeps the flag for operator
reconciliation. Level-ups are queued (bounded at 16) and delivered by a separate notifier task
as a reaction plus a DM. Requires `channels.scoreboard` to be a text channel in the configured
guild, distinct from `channels.music`, with view/send/embed/history permissions.

### reaction roles

Reaction add/remove is serialised per `(guild, user)` through an unbounded channel with one
worker, retired after 30 s idle, so rapid toggling cannot interleave role changes. Each job
reads the whole `reaction_roles` dataset; a match on message and emoji yields the role, which
must sit below the bot's highest role and be assignable (the bot needs `Manage Roles`). The
wizard additionally rejects managed roles and `@everyone`. `/rr create` is an interaction
wizard whose custom ids carry a session, step and action, so stale components from an earlier
render are ignored.

### music

One voice connection to `channels.voice`, kept alive for the process lifetime. the actor starts
playback only after a Songbird driver-ready event. cached channel membership detects moves and
kicks but does not establish readiness. terminal driver failure or changed voice-server details
requeue the interrupted track once, preserving its ID, and renew the gateway session off the
actor with throttled retries. connection generations and session identity reject obsolete events.
Songbird handles session-only reconnects transparently. a single actor task owns the queue,
the current track and the dashboard message; commands and controls only send messages.

Playback is `yt-dlp -f bestaudio | ffmpeg -f f32le 48k stereo`. a pipe worker feeds a bounded
PCM queue; the mixer reads packets without waiting on the pipe. startup prefill runs off the
actor, and underruns insert silence until the reserve rebuilds, preserving source audio order.
progress and the stall watchdog count delivered source frames, excluding inserted silence.
stopping a track cancels the producer and kills/reaps both pipeline processes.
YouTube and SoundCloud metadata comes from `yt-dlp` using only the matching single-track extractor.
SoundCloud short links expand through a bounded, validated redirect chain before extraction;
only canonical track URLs reach playback. both yt-dlp paths share standard configuration
discovery and retain bounded, redacted diagnostics. Spotify metadata comes from the public track
embed. the resolver ranks up to six YouTube search results by exact title, complete artist
credits and duration. featured and producer credits may appear around the title in a different
order. it checks only the chosen video for an audio-only format in a `yt-dlp` simulation and
queues the canonical video URL.
The actor resolves `/music remove id:<number>` by position in the live queue. Autocomplete
searches upcoming tracks without playback maintenance or dashboard updates. Each track uses
its `/music play` or dashboard Add modal interaction snowflake as its ID. Autocomplete sends
`track:<id>` and the dashboard sends a decimal ID string, so position changes do not retarget
selections. A stale selection removes nothing, even after a restart.

`channels.music` holds one bot message with two embeds ("Starting" / "Now playing" / "Paused" /
"Idle", and the queue) plus a button row (resume, pause, skip, add) and a select menu that removes
a queued track. playback is promoted from starting only after nonzero local progress; driver and
track errors are distinct from ordinary completion. local progress does not prove remote audio
delivery. every control and every `/music` subcommand requires the caller to be connected to
`channels.voice`. The dashboard updates every 5 s while a track plays and is recreated when
deleted. Startup sweeps stale dashboards from previous runs on a best-effort basis.
Initialisation fails when the configured channels are missing, wrong-typed, in another guild,
or lack the bot permissions; missing keys disable the module instead.

### google drive

A REST client for the Drive API, used for the funny-image pool. The root folder is a source
constant; only folders discovered by the recursive scan may be referenced. The snapshot is
replaced only after a full scan succeeds, and concurrent refreshes share one in-flight scan
through a watch channel. Uploads use a resumable session (metadata POST, then body PUT) and are
made public afterwards; a file that exists but failed to publish is reported as a
`PublicationError` instead of being retried. Scans run at startup and every 30 min; an initial
failure is logged and non-fatal.

### funny images

`/funny_image` picks an image group (names sharing a base name, numbered suffixes grouped) using
a no-repeat bag over the pool, and never the same group twice in a row. `/add funny_image`
uploads to the configured folder with a per-folder filename reservation held under one global
lock, so concurrent uploads cannot collide; a proven failure releases the name, an ambiguous
outcome keeps it. At most two media transfers run at once.

### nicknames

`/nick` renames one user, self, or everyone. It skips the bot itself, the guild owner, and any
member whose highest role is at or above the bot's, and waits 750 ms between renames. Progress
edits the ephemeral response, keeping the newest lines that fit 2000 UTF-16 units.

### log forwarding and owner metadata

The log module installs the Discord mirror only when `channels.logs` is a valid, sendable text
channel distinct from `channels.music`; otherwise mirroring stays disabled. Owner display
metadata (nickname, avatar) is fetched at `ready` and refreshed every 6 h for embed footers.

## configuration keys

Environment variables are documented in `README.md`. The datasets hold these keys; all are
optional and each reader treats a missing key as "feature unconfigured":

| key | read by | effect |
| --- | --- | --- |
| `channels.logs` | log module | log mirror destination |
| `channels.scoreboard` | level system | leaderboard channel, required to start the module |
| `channels.music` | music, log module, level system | music dashboard and queue; must differ from `channels.voice` and (for the other modules) the scoreboard |
| `channels.voice` | music | voice channel the bot joins and stays in; required to start the module |
| `channels.welcome`, `channels.verify` | gateway member-join handler | welcome message target and channel link |
| `google.funny` | `/add funny_image`, `/funny_image` | Drive folder, defaults to the root constant |
| `roles.add_funny_image` | `/add funny_image` | role allowed to upload |

## adding things

- **a command**: define it in its own module under `src/commands/`, add the root to the
  `vec!` in `main`. Options on a leaf stay in `options`; a container must not carry a handler.
- **a module**: implement `Module` (and `GatewayEvents` if it needs events), register it in the
  `vec!` in `main`, and declare its dependencies by name. Publish any service it owns in
  `initialize`, and unsubscribe/stop tasks in `shutdown`.
- **a dataset**: add a `Key` variant, its `Key::ALL` entry, a `Value` variant, the read/write
  arms in `storage/relational.rs`, the validation arm in `storage/model.rs`, and the SQL in
  `sql/`. `Key::ALL` is a hand-maintained list and the per-key lock array is a fixed-size
  literal, so a new dataset that misses either panics at runtime instead of failing to compile.
- **a config key**: add it to the relevant dataset reader and to the table above.
- **an environment variable**: add it to `Config`, to `.env.example`, and to the `README.md`
  table.

## constraints worth knowing

- Gateway handlers only enqueue or spawn; serenity dispatches events sequentially, so an awaited
  slow call there would stall every later event on the shard.
- Cache guards are not `Send`: extract owned data in a scoped block, never across an `await`.
- Command and event work runs in spawned tasks, so a task may outlive a shutdown; modules check
  their own stopped flag before writing state or sending messages.
- Datasets are replaced wholesale. Two processes writing the same dataset will each clobber the
  other; the in-process per-key mutex does not help across processes.
- `cargo run --bin import_legacy -- /path/to/legacy` replaces the five datasets. the repository
  does not ship snapshots. the importer needs only `DATABASE_URL` and is meant for an empty
  database with the bot stopped.

## tests

`cargo test` runs unit tests, mostly on the pure layers: level maths and totals, storage
validation and URL parsing, command registry validation and routing, embed rendering, emoji
parsing, and filename/image grouping. Nothing exercises a live gateway, a real database, or the
module lifecycle. `storage::*` and the service state machines under `modules/*/service.rs` are
therefore untested, and storage is global, so it cannot be faked without changing its shape.

Verify a change with `cargo fmt`, `cargo clippy --all-targets`, `cargo test`.
