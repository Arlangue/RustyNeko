# Docker deployment

RustyNeko ships a Linux container for the headless service. Use Docker Engine
with Compose on Linux or Docker Desktop with Linux containers on Windows and
macOS. The published image covers Linux AMD64 and ARM64; other architectures
need a local build.

## Quick start

`main` publishes a multi-architecture (Linux AMD64 and ARM64) image to the
GitHub Container Registry. Point Compose at it in `.env`:

```ini
RUSTYNEKO_IMAGE=ghcr.io/arlangue/rustyneko:latest
```

Then pull the image and start the container without a local build:

```sh
docker pull ghcr.io/arlangue/rustyneko:latest
docker compose up -d --no-build
```

Tags are `latest` for the newest `main` build and `sha-<short-commit>` for a
pinned build. Published images include provenance and SBOM attestations.

The registry package is private until you make it public in the repository's
package settings. For a private package, authenticate first with a personal
access token that has `read:packages`:

```sh
echo "<personal-access-token>" | docker login ghcr.io --username <your-user> --password-stdin
```

If you prefer an offline archive, the
[Latest Release](https://github.com/Arlangue/RustyNeko/releases/latest) also
publishes `rustyneko-docker-linux-amd64.tar.gz`. That archive contains a single
AMD64 image, so ARM64 hosts must pull the registry image or build locally:

```sh
docker load -i rustyneko-docker-linux-amd64.tar.gz
docker compose up -d --no-build
```

On Linux, create the host folders before the first start. Compose creates
missing bind-mount folders as `root`, and the container runs as UID/GID
`10001`, so the service could not persist bookmarks or downloads:

```sh
mkdir -p config downloads
sudo chown -R 10001:10001 config downloads
```

Alternatively, uncomment `user:` in `docker-compose.yml` and set `PUID`/`PGID`
in `.env` to your own IDs so existing folders stay writable. See
[Storage and settings](#storage-and-settings).

### Build locally

From the repository root, copy `.env.example` to `.env` if you want to override
the defaults. Then run:

```sh
docker compose up -d --build
docker compose logs -f rustyneko
```

Open [the dashboard](http://127.0.0.1:8765) on the Docker host. The service
listens on port 8765 inside the container. Compose publishes it on the host's
loopback interface by default. The dashboard and API share this port.

## Storage and settings

Compose mounts `./config` at `/config` and `./downloads` at `/downloads`.
Set `CONFIG_DIR` and `DOWNLOADS_DIR` in `.env` to use other host directories.
On Linux, the container writes as UID/GID `10001:10001`. Either give the
mounted directories that ownership:

```sh
mkdir -p config downloads
sudo chown -R 10001:10001 config downloads
```

or uncomment `user: "${PUID:-10001}:${PGID:-10001}"` in `docker-compose.yml`
and set `PUID`/`PGID` in `.env` to your own IDs. If the directories already
exist with your ownership, the second option avoids a recursive `chown` (for
example on a large download library).

The container validates writability of `/config`, `/downloads` and the staging
folder at startup. On a fresh Linux install with root-owned bind mounts it now
exits with the `chown`/`PUID`/`PGID` instructions instead of running and losing
bookmark writes.

Back up these directories to preserve the bookmarks, cached data, and
downloads.

Container timestamps are UTC: the JSON API reports Unix seconds, and
`rustyneko.log` uses a `Z` suffix. The dashboard renders times in your
browser's timezone, so no `TZ` setting is needed.

| Compose setting | Default | Effect |
| --- | --- | --- |
| `RUSTYNEKO_IMAGE` | `rustyneko:local` | Image Compose runs. Set it to `ghcr.io/arlangue/rustyneko:latest` (or `sha-<commit>`) to use a published image, and pair it with `docker compose up -d --no-build` |
| `PUID` / `PGID` | `10001` | Host UID/GID used only when the `user:` line in `docker-compose.yml` is uncommented |
| `HOST_BIND_ADDRESS` | `127.0.0.1` | Host address that publishes the web port |
| `RUSTYNEKO_POLL_SECONDS` | `21600` | Initial interval, in seconds. Use `0` for manual checks only, or `60` to `31536000` (one year). An invalid value prevents startup. An interval saved under Admin (`scheduler.json`) takes precedence at startup. |
| `RUSTYNEKO_AUTO_DOWNLOAD` | `false` | Set to `true` to download new chapters found during checks, including scheduled checks |
| `RUSTYNEKO_EXPORT_CBZ` | `true` | Package downloaded chapters as CBZ archives |
| `RUSTYNEKO_STAGING_DIR` | `/downloads/.staging` | Container path for temporary chapter pages before CBZ publication. Point it to a writable mounted path with enough space. When running directly, the default is `<RUSTYNEKO_DOWNLOAD_DIR>/.staging`. |
| `RUSTYNEKO_REQUEST_DELAY_MS` | unset | Optional legacy base delay for every connector without a dedicated value. When empty or unset, each connector keeps its desktop default below. Enforced floors still apply (900 ms for WeebCentral, 1,600 ms for MangaDex, 900 ms for MangaPill and MangaDot). |
| `RUSTYNEKO_WEEBCENTRAL_DELAY_MS` | `2500` | WeebCentral pacing (same default as the desktop app). Empty falls back to the base delay or 2,500 ms; the 900 ms floor still applies. |
| `RUSTYNEKO_MANGADEX_DELAY_MS` | `1600` | MangaDex pacing; the code enforces a 1,600 ms floor. Empty falls back to the base delay or 1,600 ms. |
| `RUSTYNEKO_MANGAPILL_DELAY_MS` | `1200` | MangaPill pacing; the code enforces a 900 ms floor. Empty falls back to the base delay or 1,200 ms. |
| `RUSTYNEKO_MANGADOT_DELAY_MS` | `1200` | MangaDot pacing; the code enforces a 900 ms floor. Empty falls back to the base delay or 1,200 ms. |
| `RUSTYNEKO_MANGADEX_LANG` | `en` | MangaDex translated-language filter. `all` or an empty value includes every language. |
| `RUSTYNEKO_LOG_ENABLED` | `false` | Write `rustyneko.log` under the data directory (`/config` in the container) |
| `RUSTYNEKO_NAMING_TEMPLATE` | unset | Optional download path template, e.g. `{series}/Chapitre {number}`. Placeholders: `{series}`, `{chapter}`, `{number}`, `{provider}`, `{group}`. |
| `RUSTYNEKO_AUTH_TOKEN` | unset | Shared secret required by the dashboard and API; an empty value is treated as unset |
| `RUSTYNEKO_AUTH_TOKEN_FILE` | unset | Read the token from a file (Docker secret); takes precedence over the variable |
| `RUSTYNEKO_ALLOWED_HOSTS` | unset | Extra comma-separated `Host` values for a reverse proxy |
| `RUSTYNEKO_COOKIE_SECURE` | `false` | Add `Secure` to the auth cookie when served over TLS |

The dedicated `RUSTYNEKO_*_DELAY_MS` variables always win over
`RUSTYNEKO_REQUEST_DELAY_MS`. A per-connector value that is empty or unset
inherits the base delay when it is set, otherwise the desktop default shown
above.

The environment supplies the initial server settings. Runtime settings saved
in **Admin** take precedence over their environment defaults at startup
through `settings.json`. The saved scheduler interval has the same precedence
through `scheduler.json`. Compose continues to supply paths and mount settings
through the environment.

The headless server uses the same `RUSTYNEKO_*` environment settings when run
directly. Set `RUSTYNEKO_DATA_DIR` and `RUSTYNEKO_DOWNLOAD_DIR` to the desired
directories in that mode. Checks report updates in the web dashboard and
`GET /api/activity`.

## Automatic downloads and current limits

- The dashboard's **Téléchargement automatique** checkbox is a browser
  preference saved in `localStorage`. It applies to every manual check started
  from that browser. Use **↻** on a followed manga's card to check that one
  series. The arrow spins while the check is active. Scheduled checks use the
  server's active automatic-download setting.
- `GET /api/library` scans `RUSTYNEKO_DOWNLOAD_DIR` only and lists `.cbz`
  archives. The dashboard's library page lists followed series, not CBZ files,
  and folder-mode downloads (`RUSTYNEKO_EXPORT_CBZ=false`) are not listed by
  `/api/library`. CBZ archives stored in per-manga destinations are not listed
  yet.
- After a check without auto-download, new chapters are recorded as seen: the
  series marker moves to the newest chapter, but no file is written. The
  download marker stays behind. Enabling auto-download and running a later
  check downloads the pending gap, so there is no need to enable it before the
  first check. A partial download failure keeps the same resume marker for the
  next check. Bookmarks created before the two-marker migration are sealed to
  their last seen chapter, so their historical gap is not recovered.
- The dashboard footer shows the RustyNeko version and build date.
- Scheduled checks start about 10 seconds after startup; later runs use a
  start-to-start cadence with a small jitter.

## Staging and cover cache

- With `RUSTYNEKO_EXPORT_CBZ=true`, pages are written to a temporary
  `.rustyneko-*` folder under `RUSTYNEKO_STAGING_DIR` (default
  `/downloads/.staging`). This keeps the pages off the container's small
  `/tmp` tmpfs. To use a different volume, mount it read-write and set
  `RUSTYNEKO_STAGING_DIR` to a directory on that volume.
- The temporary CBZ is built and validated beside the final archive. This
  keeps the final rename on the destination filesystem. Normal completion or
  a returned download error removes the chapter's staging folder. On startup
  with CBZ export enabled, the server also attempts to remove `.rustyneko-*`
  staging directories last modified more than 24 hours ago. Use a separate
  staging directory for each concurrently running instance.
- Covers are cached as WebP files under `/config/covers`. The cache key
  includes the cover URL, so a changed source image is fetched again. Cover
  responses carry an `ETag` and honour `If-None-Match` with `304 Not
  Modified`.
- The cover cache is not evicted automatically. Its size is reported by
  `GET /api/health` (`cover_cache_bytes`); delete `/config/covers` while the
  service is stopped to reclaim the space.

Without `RUSTYNEKO_AUTH_TOKEN` the HTTP API has no authentication. Keep the
published port on loopback or use an authenticated reverse proxy with TLS for
remote access. With a token, open `http://127.0.0.1:8765/?token=<token>`: when
no valid cookie is present, the server exchanges the token for an
`HttpOnly; SameSite=Strict` cookie and redirects to the same URL without it. If
the browser already has a valid cookie, the request is served directly and the
token can stay in the address bar. Scripts can send
`Authorization: Bearer <token>` or `X-Auth-Token: <token>`.

Use a long random token (`openssl rand -base64 32`); short values are accepted
for compatibility but produce a warning. The server rejects `Host` values other
than `127.0.0.1`, `localhost` and `[::1]`. When a reverse proxy forwards a public
hostname, add it with `RUSTYNEKO_ALLOWED_HOSTS=rustyneko.example.com`. Set
`RUSTYNEKO_COOKIE_SECURE=true` behind HTTPS. Mutating API routes require a JSON
or binary `Content-Type`; cross-site browser requests (`Sec-Fetch-Site:
cross-site`) and HTML forms are rejected.

For Docker secrets, put the token in `./secrets/rustyneko_auth_token`, follow the
commented `secrets:` block in `docker-compose.yml`, and set
`RUSTYNEKO_AUTH_TOKEN_FILE=/run/secrets/rustyneko_auth_token` in `.env` instead of
`RUSTYNEKO_AUTH_TOKEN`. This keeps the secret out of `docker inspect`.

## Container hardening

`docker-compose.yml` runs the service as UID/GID `10001:10001` with a read-only
root filesystem, a writable 512 MiB `/tmp` tmpfs (`noexec`, `nosuid`, `nodev`),
all Linux capabilities dropped and `no-new-privileges` enabled. Keep `/config`
and `/downloads` writable through their volume mounts. The image exposes a
public `GET /healthz` endpoint and a `HEALTHCHECK`; it does not require the API
token. The health check has a 30 second start period and a 4 second curl
timeout. The service handles `SIGTERM`/Ctrl+C: it stops accepting HTTP requests,
aborts a chapter between pages, and leaves its `.in-progress` marker for the
next check. The Compose `stop_grace_period` of 30 seconds gives it time to
finish the current page.

Container stdout/stderr is capped by the Compose `json-file` driver at 10 MiB
per file with 3 files. The application's own `rustyneko.log` (enabled with
`RUSTYNEKO_LOG_ENABLED=true`) is capped at 512 KiB.

Before binding the dashboard, the service writes and removes a probe file in
the data, download and (when CBZ export is active) staging directories. A
read-only volume therefore fails the container immediately with the
`chown`/`PUID`/`PGID` instructions.

Base images are pinned by digest. Refresh them with Dependabot or
`docker buildx imagetools inspect` instead of editing tags by hand.

## Download destinations

The web dashboard lets you add existing folders under **Admin → Download
destinations**. You can select one when following a manga or change it on a
followed manga's card. The choice applies to future downloads. Existing
chapters stay in their current folders.

`RUSTYNEKO_DOWNLOAD_DIR` is the default destination. To make other mounted
folders available, set `RUSTYNEKO_DESTINATION_ROOTS` to their paths inside the
container, separated by colons on Linux. For example,
`/kavita/mangas:/kavita/mangas-vf:/kavita/degen`. The container user needs write
access to each folder used for downloads. The web settings also accept
existing subfolders of these roots and of the default destination.

## Agent control

Agents can call the HTTP API from a machine that can reach the dashboard. For
example, check the service and inspect the download activity:

```sh
curl -fsS http://127.0.0.1:8765/api/health
curl -fsS http://127.0.0.1:8765/api/activity
```

When `RUSTYNEKO_AUTH_TOKEN` is configured, add
`-H "X-Auth-Token: $RUSTYNEKO_AUTH_TOKEN"` (or use a Bearer token).

Use the [agent guide](../AGENTS.md#3-operating-rustyneko-from-an-agent) for more
operations. `docker compose exec rustyneko rustyneko --help` also lists the CLI
commands available inside the running container.

## Troubleshooting

- **`permission denied` on `/config` or `/downloads`**: the host folders are
  owned by another user. The container fails at startup with this message
  instead of losing writes. Run the `mkdir`/`chown` step above, or set
  `PUID`/`PGID` and uncomment `user:` in `docker-compose.yml`.
- **`401 Unauthorized` from the API**: a token is configured. Send
  `Authorization: Bearer <token>` or `X-Auth-Token: <token>`, or open
  `http://127.0.0.1:8765/?token=<token>` in a browser. An empty
  `RUSTYNEKO_AUTH_TOKEN` means authentication is disabled.
- **`port is already allocated`**: another service uses host port 8765. Change
  the left side of the `ports:` mapping (or stop the other service).
- **`exec format error` or platform warnings**: the archive asset is Linux AMD64
  only. Pull `ghcr.io/arlangue/rustyneko:latest`, which is a multi-architecture
  image index, or build for your host
  (`docker buildx build --platform linux/arm64 ...`).
- **Container is unhealthy**: inspect the probe with
  `docker inspect --format '{{json .State.Health}}' rustyneko` and the logs with
  `docker compose logs rustyneko`. `GET /healthz` should return `ok`.
- **Data did not persist after `docker compose down`**: check that
  `CONFIG_DIR` and `DOWNLOADS_DIR` point at the expected host folders and are
  not changed between runs.

## Builds and updates

With `RUSTYNEKO_IMAGE` pointing at the registry image, pull the newest build and
recreate the container. The host directories retain their contents:

```sh
docker compose pull
docker compose up -d --no-build
```

With the offline archive, stop the service, load the new file and start it again:

```sh
docker compose down
docker load -i rustyneko-docker-linux-amd64.tar.gz
docker compose up -d --no-build
```

Run `docker compose up -d --build` after updating the source. To stop the service,
run `docker compose down`. The two host directories retain their contents.

Use a configured Buildx builder when you need an image for a different CPU.
For example, build and load the Linux ARM64 image:

```sh
docker buildx build --platform linux/arm64 -t rustyneko:local --load .
```

To publish Linux AMD64 and ARM64 variants to a registry you control:

```sh
docker buildx build --platform linux/amd64,linux/arm64 -t example.com/your-user/rustyneko:latest --push .
```

Add `--build-arg RUSTYNEKO_REVISION=$(git rev-parse HEAD)` to record the source
revision in the image labels.

CI validates the Compose file, lints the Dockerfile with
`docker buildx build --check`, builds the image, and runs a hardened container
smoke test that also checks token enforcement. On `main` it additionally pushes
`linux/amd64` and `linux/arm64` images to the GitHub Container Registry with
provenance and SBOM attestations, while the release keeps the AMD64
`docker save` archive for offline loading. The ARM64 binary is compiled under
QEMU emulation, so that job takes longer than the native AMD64 build. Scan a
local build with `docker scout cves rustyneko:local` (or Trivy/Grype) before
publishing it.

See the [Docker multi-platform build documentation](https://docs.docker.com/build/building/multi-platform/).
