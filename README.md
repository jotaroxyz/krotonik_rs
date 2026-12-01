# krotonik

Discord bot for slodziaki: slash commands backed by one MariaDB database, a Google Drive media
pool, and a YouTube music player that stays in the configured voice channel.

## commands

| command | behaviour |
| --- | --- |
| `/level` | your live activity profile: XP, level, remaining XP, voice minutes, ranks |
| `/music play <url>` `/music remove id:<number>` | queue a YouTube track or remove an upcoming track by its current queue position |
| `/music pause` `/music resume` `/music skip` | control the current track |
| `/rr create` | interactive wizard to build a reaction-role message (buttons, role/string selects, modals); component ids expire with the session |
| `/rr list` `/rr delete` `/rr add` `/rr remove` | manage stored reaction-role messages |
| `/nick clear_all` `/nick cringe_me` `/nick cringe_user` `/nick cringe_all` `/nick niglet` | rename one member, yourself, or everyone |
| `/add funny_image` | upload an image to the pool |
| `/funny_image` | post a random image group from the pool |

The level system needs `channels.scoreboard` configured and distinct from `channels.music`; it
tracks message XP and voice minutes and maintains the leaderboard message. `/rr` is owner-only.

The music player needs `channels.voice` and `channels.music`. It joins the voice channel once and
stays there, renders the dashboard and queue as two embeds in `channels.music`, and only answers
music controls from members connected to `channels.voice`. Upcoming tracks are numbered from 1,
excluding the current track. Within a run, a dropdown selection still refers to the same track
if its position changes. Playback shells out to `yt-dlp` and `ffmpeg`.

**warning:** registration overwrites the application's command list. This build registers six
roots (`/add`, `/funny_image`, `/level`, `/music`, `/nick`, `/rr`); anything else registered on
the same Discord application is removed.

Layout, module lifecycle and design constraints: [docs/architecture.md](docs/architecture.md).

## prerequisites

- Rust 1.85+ (edition 2024).
- a C toolchain. on Windows with the default `x86_64-pc-windows-gnu` host there is no `gcc`
  preinstalled; `ring` (sqlx TLS) needs one:
  `winget install -e --id BrechtSanders.WinLibs.POSIX.UCRT`, then put
  `%LOCALAPPDATA%\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_*\mingw64\bin`
  on `PATH`.
- MariaDB 10.11+.
- Google OAuth credentials with Drive access (client id, secret, refresh token). Drive uploads
  use the configured subfolders.
- `yt-dlp` and `ffmpeg` on `PATH`; the music player spawns them for every track.

## setup

1. create the schema:

   ```sh
   mariadb <database> < sql/0001_relational_storage.sql
   ```

   a database created from this file needs no further migration.

2. copy `.env.example` to `.env` and fill in the values. `GUILD_ID` stays empty for global
   command registration; the bot then works in any guild it is invited to.
3. run:

   ```sh
   cargo run
   ```

## environment

| variable | required | behaviour |
| --- | --- | --- |
| `DISCORD_TOKEN` | yes | bot token |
| `CLIENT_ID` | yes | Discord application id |
| `GOOGLE_CLIENT_ID` | yes | OAuth client id |
| `GOOGLE_CLIENT_SECRET` | yes | OAuth client secret |
| `GOOGLE_REFRESH_TOKEN` | yes | OAuth refresh token with Drive scope |
| `DATABASE_URL` | yes | `mysql://` URL; query options accepted: `sslaccept`, `connection_limit`, `connect_timeout`, `pool_timeout`, `socket_timeout`. unknown, duplicate or invalid options are rejected |
| `GUILD_ID` | no | empty/omitted registers commands globally |
| `OWNER_ID` | no | display metadata for embeds; does not grant owner-only commands |
| `BOT_STATUS` | no | `online` (default), `idle`, `dnd`, `invisible` |
| `BOT_ACTIVITY` | no | default `with Rust` |
| `BOT_ACTIVITY_TYPE` | no | `PLAYING` (default), `WATCHING`, `LISTENING`, `STREAMING`, `COMPETING` |
| `LOG_LEVEL` | no | `debug`, `info` (default), `warn`, `error` |

discord intents required in the developer portal: server members and message content. presence
is not requested (it is only an outbound status).

### troubleshooting

`Gateway exited: DisallowedGatewayIntents` means the application in the developer portal has not
enabled the privileged intents this bot asks for: Bot -> Privileged Gateway Intents -> Server
Members and Message Content.

## data

MariaDB is authoritative for runtime datasets. the dataset tables (`StorageKey` and its
children) hold channel and role ids, reaction-role messages, level totals, and other runtime
configuration. every dataset is read and written as a whole.

this repository no longer ships legacy JSON snapshots. to import your own, pass the directory
containing the five JSON files:

```sh
cargo run --bin import_legacy -- /path/to/legacy
```

the importer replaces those datasets; run it against an empty database with the bot stopped.

## working on it

```sh
cargo fmt
cargo clippy --all-targets
cargo test
cargo check --all-targets
```
