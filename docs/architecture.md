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
| `src/commands/add.rs` | `src/commands/add_track.ts`, `src/commands/funny.ts` | `/add funny_image`, `/funny_image` |
| `src/modules/discord_log.rs` | `src/modules/logger/index.ts` | log forwarding to `channels.logs` |

serenity's `EventHandler` is a single struct rather than one listener per event, so
`src/events/*` becomes methods on `client::Handler`. modules that need gateway events (reaction
roles) receive them from that struct, not by registering listeners themselves.

not ported on purpose: `src/modules/voice/` (voice playback), the music dashboard, track upload
(`/add track`) and the audio migration helper (`src/utils/migrateAudio.ts`).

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

## funny images

- image uploads keep the per-folder filename reservation, so concurrent uploads cannot collide;
  a failed create releases the name, an ambiguous outcome keeps it. discovery refresh runs two
  sequential scans so the new file is visible even if a scan was already in flight.
- `/funny_image` keeps the server-grouped pool (`name`, `name2`, `name3` are one group), the
  no-repeat bag and the two-transfer concurrency bound.
- track upload (`src/utils/trackUpload.ts`, `/add track`) was removed on purpose, together with
  voice playback and the music dashboard.
