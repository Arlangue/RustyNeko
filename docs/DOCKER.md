# Docker deployment

RustyNeko ships a Linux container for the headless service. Use Docker Engine
with Compose on Linux or Docker Desktop with Linux containers on Windows and
macOS. Build for the host CPU architecture or use a compatible Linux image.

## Quick start

To use the prebuilt AMD64 image, download and unzip the
`rustyneko-docker-linux-amd64` artifact from a successful
[GitHub Actions run](https://github.com/Arlangue/RustyNeko/actions/workflows/rust-native.yml).
Load the image and start Compose from the repository root.

```sh
docker load -i rustyneko-docker-linux-amd64.tar.gz
docker compose up -d --no-build
```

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
On Linux, give the container's UID/GID `10001:10001` read and write access to
the mounted directories. Back up these directories to preserve the bookmarks,
cached data, and downloads.

| Compose setting | Default | Effect |
| --- | --- | --- |
| `HOST_BIND_ADDRESS` | `127.0.0.1` | Host address that publishes the web port |
| `RUSTYNEKO_POLL_SECONDS` | `21600` | Initial interval, in seconds. Use `0` for manual checks only. The interval saved under Admin takes precedence. |
| `RUSTYNEKO_AUTO_DOWNLOAD` | `false` | Set to `true` to download new chapters found during checks |
| `RUSTYNEKO_EXPORT_CBZ` | `true` | Package downloaded chapters as CBZ archives |
| `RUSTYNEKO_REQUEST_DELAY_MS` | `1200` | Legacy base delay; per-connector variables take precedence |
| `RUSTYNEKO_WEEBCENTRAL_DELAY_MS` | `2500` | WeebCentral pacing (same default as the desktop app) |
| `RUSTYNEKO_MANGADEX_DELAY_MS` | `1600` | MangaDex pacing, 1,600 ms floor |
| `RUSTYNEKO_MANGAPILL_DELAY_MS` | `1200` | MangaPill pacing, 900 ms floor |
| `RUSTYNEKO_MANGADOT_DELAY_MS` | `1200` | MangaDot pacing, 900 ms floor |
| `RUSTYNEKO_AUTH_TOKEN` | unset | Shared secret required by the dashboard and API |
| `RUSTYNEKO_AUTH_TOKEN_FILE` | unset | Read the token from a file (Docker secret); takes precedence over the variable |
| `RUSTYNEKO_ALLOWED_HOSTS` | unset | Extra comma-separated `Host` values for a reverse proxy |
| `RUSTYNEKO_COOKIE_SECURE` | `false` | Add `Secure` to the auth cookie when served over TLS |

The headless server uses the same `RUSTYNEKO_*` environment settings when run
directly. Set `RUSTYNEKO_DATA_DIR` and `RUSTYNEKO_DOWNLOAD_DIR` to the desired
directories in that mode. Checks report updates in the web dashboard and
`GET /api/activity`.

Without `RUSTYNEKO_AUTH_TOKEN` the HTTP API has no authentication. Keep the
published port on loopback or use an authenticated reverse proxy with TLS for
remote access. With a token, open `http://127.0.0.1:8765/?token=<token>` once:
the server stores an `HttpOnly; SameSite=Strict` cookie and strips the token
from the URL. Scripts can send `Authorization: Bearer <token>` or
`X-Auth-Token: <token>`.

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
root filesystem, a writable 512 MiB `/tmp` tmpfs, all Linux capabilities dropped
and `no-new-privileges` enabled. Keep `/config` and `/downloads` writable through
their volume mounts. The image exposes a public `GET /healthz` endpoint and a
`HEALTHCHECK`; it does not require the API token.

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

Use the [agent guide](../AGENT.md#3-operating-rustyneko-from-an-agent) for more
operations. `docker compose exec rustyneko rustyneko --help` also lists the CLI
commands available inside the running container.

## Builds and updates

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

See the [Docker multi-platform build documentation](https://docs.docker.com/build/building/multi-platform/).
