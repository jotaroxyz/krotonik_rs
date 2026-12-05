# krotonik

Discord bot for slodziaki: slash commands backed by one MariaDB database, a Google Drive media
pool, and a music player that stays in the configured voice channel.

## commands

| command | behaviour |
| --- | --- |
| `/level` | your live activity profile: XP, level, remaining XP, voice minutes, ranks |
| `/music play <url>` `/music remove id:<track or position>` | queue a YouTube, SoundCloud or Spotify track link, or remove an upcoming track |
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
excluding the current track. For `/music remove`, search by title or position prefix, or enter
a number to remove that position in the live queue. Autocomplete and dashboard picks use the
Discord interaction ID that added the track, not its position. A stale pick removes nothing,
even after a restart. Playback uses `yt-dlp` and `ffmpeg`.

Only single tracks are supported, including `on.soundcloud.com` short links. Short links must
redirect to a full SoundCloud track URL.
Spotify links play audio from YouTube, not Spotify. The bot picks the closest match by title,
artist and duration, which doesn't guarantee the same recording. If there is no close match or
the chosen video has no playable audio, the track isn't queued.

**warning:** registration overwrites the application's command list. This build registers six
roots (`/add`, `/funny_image`, `/level`, `/music`, `/nick`, `/rr`); anything else registered on
the same Discord application is removed.

Layout, module lifecycle and design constraints: [docs/architecture.md](docs/architecture.md).

## Docker on Windows

install WSL 2 from an administrator PowerShell. Docker Desktop manages its own Linux environment;
a separate Ubuntu distribution is not required:

```powershell
wsl --install --no-distribution --web-download
wsl --update
```

restart Windows if prompted. then install Docker Desktop from PowerShell:

```powershell
winget install --id Docker.DockerDesktop --exact --source winget --accept-source-agreements --accept-package-agreements --override 'install --quiet --accept-license --backend=wsl-2 --user'
```

open Docker Desktop from the Start menu and wait until the engine is running. use the WSL 2
backend and Linux containers. open a new PowerShell so the Docker CLI is on `PATH`, then verify:

```powershell
wsl --version
docker version
docker run --rm hello-world
```

complete the [database and environment setup](#setup). in `.env`, use
`host.docker.internal` instead of `localhost` or `127.0.0.1` in `DATABASE_URL` when MariaDB runs
on Windows. use the database server's hostname for a remote database. MariaDB must accept TCP
connections and allow the bot account from the container network. `--env-file` takes literal
`KEY=value` lines without shell expansion or surrounding quotes.

stop any native bot instance using the same database. from this repository's root in PowerShell:

```powershell
docker build -t krotonik .
docker run -d --name krotonik --init --stop-timeout 60 --env-file .env krotonik
docker logs -f krotonik
```

no published ports or host networking are needed. `Ctrl+C` exits the log follower, leaving the
bot running. look for `Startup complete` in the logs.

```powershell
docker stop krotonik
docker start krotonik
```

after changing `.env` or rebuilding the image, stop and remove the container with
`docker stop krotonik` and `docker rm krotonik`, then repeat `docker run`. restarting the existing
container keeps its original environment and image. Docker Desktop must be running while the
bot is in use.

## Docker on Linux

from the repository root, build the image (Linux amd64 or arm64). no credentials are needed to build:

```sh
docker build -t krotonik .
```

complete the [database and environment setup](#setup). `--env-file` takes literal `KEY=value`
lines: don't quote values or use shell expansion. `DATABASE_URL` must point to a reachable
MariaDB TCP listener. `--network host` shares the Linux host's network, so `localhost` works
for a local database. no ports need publishing.

connections are unencrypted by default. for a remote database, add `sslaccept=strict` to
`DATABASE_URL` with `?` for the first option or `&` after an existing option. strict TLS
verifies that the server certificate matches the database hostname and chains to a public CA
trusted by SQLx's bundled WebPKI roots.

stop any other bot instance using the same database before starting this one:

```sh
docker run -d --name krotonik --init --stop-timeout 60 --network host --env-file .env krotonik
```

```sh
docker logs --tail 100 krotonik
docker logs -f krotonik
```

`Ctrl+C` exits the log follower, not the bot. at the default log level, look for `Startup complete`;
after startup, `docker stop` sends `SIGINT` for graceful shutdown (`Shutting down...` in the logs).

```sh
docker stop krotonik
docker start krotonik
```

after editing `.env` or rebuilding the image, stop the container, run `docker rm krotonik`,
then repeat `docker run` above. `docker start` reuses the old environment and image.

## prerequisites

- Rust 1.94+ for the locked dependencies (the Docker build uses 1.100.1).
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

1. before starting the bot, create a MariaDB database and a bot account with read/write access
   to it. the schema file only creates tables and constraints. apply it from the repository root
   if it isn't already installed:

   ```sh
   mariadb -u schema_admin -p krotonik < sql/0001_relational_storage.sql
   ```

   replace `schema_admin` with an account allowed to apply the schema and `krotonik` with the
   database name you created, as needed.

2. copy `.env.example` to `.env` and fill in the [environment variables](#environment). use the
   database name and bot account credentials in `DATABASE_URL`. leave `GUILD_ID` empty for global
   command registration; the bot then works in any guild it is invited to.
3. for a native install, run:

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

### music extraction

metadata lookup and playback both use yt-dlp's standard configuration under the bot's OS
account. for native installs, install yt-dlp with its EJS challenge solver and a supported
JavaScript runtime such as Deno; see the [yt-dlp EJS instructions](https://github.com/yt-dlp/yt-dlp/wiki/EJS).
the Docker image already includes these components.

on Linux, put yt-dlp options in `$HOME/.config/yt-dlp/config`. for the container, mount an
operator-owned file at `/home/krotonik/.config/yt-dlp/config`, for example by adding this to
`docker run`:

```sh
--mount type=bind,src=/absolute/path/yt-dlp.conf,dst=/home/krotonik/.config/yt-dlp/config,readonly
```

for a YouTube bot challenge, test from the bot's account or running container. these commands
check metadata and audio separately without changing installed versions:

```sh
yt-dlp --version
deno --version
yt-dlp --simulate --no-playlist -f bestaudio -- 'https://www.youtube.com/watch?v=Y767LSz8-Us'
yt-dlp --no-playlist -f bestaudio -o - -- 'https://www.youtube.com/watch?v=Y767LSz8-Us' | ffmpeg -hide_banner -loglevel error -i pipe:0 -t 5 -f null -
```

inspect challenge-solver warnings before choosing a runtime update or authentication remedy.
if cookies are required, configure `--cookies /path/to/cookies.txt` or
`--cookies-from-browser BROWSER` in yt-dlp's config; see the
[yt-dlp cookie instructions](https://github.com/yt-dlp/yt-dlp/wiki/FAQ#how-do-i-pass-cookies-to-yt-dlp).
a container needs an accessible cookie file at the configured container path, writable by the
bot account because yt-dlp may save the cookie jar. keep credentials outside the image and
repository. cookies may expire and do not guarantee YouTube access.

music logs retain bounded, redacted extractor warnings; interaction errors refer to those logs.
the dashboard shows `Starting` until source audio reaches the mixer. a bounded audio buffer
isolates pipe reads from the mixer; a download underrun inserts silence while the buffer refills.
inserted silence does not advance displayed progress or reset the source-stall watchdog.
local progress does not confirm audible delivery to listeners. terminal voice failures trigger
a fresh connection and restart the interrupted track from the beginning.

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
