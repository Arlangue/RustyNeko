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
| `RUSTYNEKO_POLL_SECONDS` | `900` | Seconds between update checks. Use `0` for manual checks only |
| `RUSTYNEKO_AUTO_DOWNLOAD` | `false` | Set to `true` to download new chapters found during checks |
| `RUSTYNEKO_EXPORT_CBZ` | `true` | Package downloaded chapters as CBZ archives |
| `RUSTYNEKO_REQUEST_DELAY_MS` | `1200` | Delay between requests, subject to connector minimums |
| `RUSTYNEKO_AUTH_TOKEN` | unset | Shared secret required by the dashboard and API |

The headless server uses the same `RUSTYNEKO_*` environment settings when run
directly. Set `RUSTYNEKO_DATA_DIR` and `RUSTYNEKO_DOWNLOAD_DIR` to the desired
directories in that mode. Checks report updates in the web dashboard and
`GET /api/activity`.

Without `RUSTYNEKO_AUTH_TOKEN` the HTTP API has no authentication. Keep the
published port on loopback or use an authenticated reverse proxy with TLS for
remote access. With a token, open `http://127.0.0.1:8765/?token=<token>` once:
the server stores an `HttpOnly` cookie and strips the token from the URL.
Scripts can send `Authorization: Bearer <token>` or `X-Auth-Token: <token>`.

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
