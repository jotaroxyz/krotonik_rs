# krotonik

Discord bot for slodziaki. Rust port of [slodziaki_bot](https://github.com/jotaroxyz/slodziaki_bot):
same MariaDB schema, same commands, same datasets. the music dashboard is intentionally not ported.

## status

| area | state |
| --- | --- |
| config, logger, MariaDB storage | ported |
| legacy JSON import | ported |
| Discord client, presence, module registry, gateway events | ported |
| slash command registry and interaction dispatch | ported |
| level system and `/level` | ported |
| reaction roles and `/rr` | ported |
| nicknames and `/nick` | ported |
| Google Drive module | ported |
| `/add` (track, funny_image) and `/funny_image` | ported |
| log forwarding to `channels.logs`, owner metadata | ported |
| voice playback | intentionally not ported |

ported commands: `/level`, `/rr` (create/list/delete/add/remove), `/nick`
(clear_all/cringe_me/cringe_user/cringe_all/niglet), `/add` (track/funny_image) and
`/funny_image`. the level system needs
`channels.scoreboard` configured and distinct from `channels.music`; it tracks message XP, voice
minutes and maintains the leaderboard message. `/rr create` is an interactive wizard
(buttons, role/string selects, modals) whose component ids expire with the session.

**warning:** registration overwrites the application's command list. this build registers the
same five roots as the TypeScript bot (`/add`, `/funny_image`, `/level`, `/nick`, `/rr`), so an
application used by both bots is fine, but any command added there by hand is removed.
see [docs/architecture.md](docs/architecture.md) for the layout and the porting map.

## prerequisites

- Rust 1.85+ (edition 2024).
- a C toolchain. on Windows with the default `x86_64-pc-windows-gnu` host there is no `gcc`
  preinstalled; `ring` (sqlx TLS) and later `libopus` need one:
  `winget install -e --id BrechtSanders.WinLibs.POSIX.UCRT`, then put
  `%LOCALAPPDATA%\Microsoft\WinGet\Packages\BrechtSanders.WinLibs.POSIX.UCRT_*\mingw64\bin`
  on `PATH`.
- MariaDB 10.11+ (same schema as the TypeScript bot).
- `yt-dlp` and `ffmpeg` on `PATH` for `/add track` (`YTDLP_PATH` / `FFMPEG_PATH` override the
  executable). the TypeScript bot shipped a static ffmpeg; this build uses the system one.
- Google OAuth credentials with Drive access (client id, secret, refresh token). Drive uploads
  and voice playback use the configured subfolders.

## setup

1. create the schema (an existing database from the TypeScript bot needs no migration):

   ```sh
   mariadb <database> < sql/0001_relational_storage.sql
   ```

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

- the shared dataset tables (`StorageKey` and its children) hold the live configuration,
  including data written by the TypeScript bot. both implementations can read the same database.
- `data/legacy/*.json` is the pre-2.0 JSON persistence, preserved verbatim. import it into a
  fresh database with:

  ```sh
  cargo run --bin import-legacy -- data/legacy
  ```

  the importer replaces those datasets; run it against an empty database with the bot stopped.

## working on it

```sh
cargo fmt
cargo clippy --all-targets
cargo test
cargo check --all-targets
```

module layout, porting map and design constraints: [docs/architecture.md](docs/architecture.md).
