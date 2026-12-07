# Stratos — Mini Cloud Platform

A compact, self-contained PaaS written in **Rust + Tokio**: deploy applications from a
source directory, manage apps and environments, stream logs live, and monitor running
services with real CPU/RAM metrics and TCP health checks.

Deployments are **real local processes** — Stratos detects your project type, runs the
build, allocates a port, supervises the process (auto-restart with backoff), health-checks
it, and tears it down gracefully.

```
 ┌────────────┐   deploy    ┌──────────────────────────────────────────┐
 │  stratos   │ ──────────► │  Stratos API server (axum + tokio)       │
 │    CLI     │             │                                          │
 └────────────┘             │  build pipeline (npm/cargo/pip/static)   │
                            │  supervisor (spawn · restart · SIGTERM)  │
                            │  health checks + sysinfo metrics         │
                            │  SQLite (WAL): apps · envs · logs ·      │
                            │    deployments · metrics · env vars      │
                            └──────────────────────────────────────────┘
```

## Live demo

[**stratos-wydv.onrender.com**](https://stratos-wydv.onrender.com) runs this repo on Render's free plan.

- Open to everyone: [`GET /api`](https://stratos-wydv.onrender.com/api) (endpoint index) and [`GET /api/health`](https://stratos-wydv.onrender.com/api/health).
- Everything else needs the `X-API-Key` header, because the API runs build and start commands.
- Free instances sleep when idle, so the first request can take about a minute. The SQLite
  database lives on the instance's disk and resets on every redeploy.
- Apps deployed there run inside the instance on internal ports, so only the Stratos API is
  reachable from outside. The Docker driver isn't available on Render.

To host your own: build with `cargo build --release`, start with
`./target/release/stratos serve --bind 0.0.0.0 --port $PORT`, point the health check at
`/api/health`, and set `STRATOS_API_KEY`.

## Quick start

```bash
# 1. Run the platform
stratos serve
# → API on http://127.0.0.1:7100, app ports from 18080

# 2. Deploy the example Node service (auto-detects package.json)
stratos deploy examples/demo-node --app demo --env prod
# status     queued → building → starting → running
# url        http://127.0.0.1:18080

curl http://127.0.0.1:18080/health

# 3. Watch it
stratos status
stratos logs <deployment-id> -f
stratos status <deployment-id>          # + latest CPU/RAM metrics

# 4. Lifecycle
stratos stop <deployment-id>
stratos start <deployment-id>           # restart from recorded config
```

### Deploying to multiple environments

```bash
stratos deploy examples/demo-node --app demo --env staging
stratos deploy examples/demo-node --app demo --env prod
# env vars apply per environment and are injected into the process:
stratos set-var demo prod APP_NAME=demo-prod
```

### Supported project types (auto-detected)

| Marker files                    | Build                                   | Start                            |
|---------------------------------|-----------------------------------------|----------------------------------|
| `package.json`                  | `npm ci/install` + `npm run build` (if any) | `npm start` or `node <main>` |
| `Cargo.toml`                    | `cargo build --release`                 | `target/release/<bin>`           |
| `requirements.txt`/`pyproject.toml` | `python3 -m venv .venv` + pip install | `.venv/bin/python <entry>`     |
| `index.html` only               | —                                       | `python3 -m http.server {PORT}`  |

Explicit overrides: `--build-command "make build" --start-command "./run.sh"`.
The placeholder `{PORT}` in a start command is replaced with the allocated port.

### Docker deployments

Add `--docker` (or `"driver": "docker"` in the API body) to build a Docker image and
run the app as a container instead of a local process:

```bash
stratos deploy examples/demo-node --app demo --env prod --docker
# → generates a Dockerfile, runs `docker build` (streamed into deployment logs),
#   then `docker run` mapped to the allocated host port
```

- **Dockerfile generation**: if the source has no `Dockerfile`, one is generated from
  the detected stack — Node (`node:22-alpine`), Rust multi-stage
  (`rust:1-alpine` → `alpine`), Python (`python:3.12-slim`), static (`nginx:alpine`).
  An existing `Dockerfile` in the source is used as-is.
- **Same lifecycle everywhere**: containers get the same port allocation, health
  checks, auto-restart with backoff, replace-on-redeploy and graceful stop as
  process deployments (`docker stop` → `docker rm`).
- **Logs**: `docker logs -f` is piped into the same log pipeline (SSE, polling, CLI).
- **Metrics**: sampled from `docker stats` instead of `/proc`.
- **Images** are tagged `stratos-local:<deploy-id-8>`; deleting a deployment removes
  its container and image. Restarting reuses the build cache.
- **Server restarts**: the Docker daemon outlives Stratos, so boot reconciliation
  force-removes containers left behind by a previous run (images are kept).
- Note for containerized apps: bind `0.0.0.0`, not `127.0.0.1`, or the port mapping
  can't reach the app (the process driver doesn't have this constraint).
- The server-wide default can be changed with `stratos serve --driver docker`
  (env `STRATOS_DRIVER`); per-deploy `driver: "process"` overrides it back.

## Deployment lifecycle

```
queued → building → starting → running ⇄ unhealthy
                    │             │
                    ▼             ├─ auto-restart ×3 (backoff 2s·4s·8s) → crashed
                 failed           └─ stop (SIGTERM → SIGKILL after 5s) → stopped
```

- **Port allocation**: scans upward from `--port-base` (18080), skipping ports used by
  live deployments and ports that fail a bind probe.
- **Supervisor**: owns the child process; unexpected exits restart with exponential
  backoff up to 3 times, then the deployment is marked `crashed`.
- **Replacing**: deploying again into the same environment stops the previous
  deployment first (blue/green-lite replacement).
- **Health checks**: every 10 s, TCP connect to the app port; failure flips the status
  to `unhealthy`, recovery flips it back.
- **Metrics**: every 5 s, CPU % and RSS (MB) — via sysinfo for processes, `docker stats`
  for containers; points retained 24 h.
- **Boot reconciliation**: on server start, previously "live" deployments are marked
  `stopped`; orphaned app processes are killed and leftover containers force-removed.
  Restart with `stratos start`.

## API

```
GET    /api                              endpoint index
GET    /api/health                       platform health

POST   /api/apps                         {name, description}
GET    /api/apps
GET    /api/apps/{id}                    app + environments
DELETE /api/apps/{id}                    stops all deployments, cascades
POST   /api/apps/{id}/environments       {name}
GET    /api/apps/{id}/environments

GET    /api/environments/{id}/vars       values masked
PUT    /api/environments/{id}/vars       {key, value} — applies on next deploy
DELETE /api/environments/{id}/vars/{key}

POST   /api/deployments                  {app, env, source_dir, build_command?, start_command?}
                                         → 202, app/env auto-created
GET    /api/deployments?app=&env=&status=
GET    /api/deployments/{id}             detail + latest metrics + url
DELETE /api/deployments/{id}
POST   /api/deployments/{id}/stop        graceful (SIGTERM)
POST   /api/deployments/{id}/start       restart from recorded config
GET    /api/deployments/{id}/logs?limit=&after_id=&stream=
GET    /api/deployments/{id}/logs/stream Server-Sent Events (live tail)
GET    /api/deployments/{id}/metrics?points=60
```

### Auth

Set `STRATOS_API_KEY=...` on the server (or `--api-key`); every `/api` request must then
carry `X-API-Key: ...`, except `GET /api` (the endpoint index) and `GET /api/health`, which
stay open for load balancers and health checks. The CLI sends the key from its own
`STRATOS_API_KEY` environment variable (the older `MINICLOUD_API_KEY` still works).

### Live logs via SSE

```bash
curl -N http://127.0.0.1:7100/api/deployments/<id>/logs/stream
# data: {"deployment_id":"...","stream":"stdout","message":"...","ts":"..."}
```

## Configuration

| Env var            | Flag           | Default              | Meaning                                   |
|--------------------|----------------|----------------------|-------------------------------------------|
| `STRATOS_PORT`     | `--port`       | `7100`               | API listen port                           |
| `STRATOS_DB`       | `--db`         | `data/stratos.db`    | SQLite file                               |
| `STRATOS_API_KEY`  | `--api-key`    | (none)               | require `X-API-Key` on all /api requests  |
| `STRATOS_PORT_BASE`| `--port-base`  | `18080`              | first port for deployed apps              |
| `STRATOS_DRIVER`   | `--driver`     | `process`            | default deployment driver (`process`/`docker`) |
| `STRATOS_BIND`     | `--bind`       | `127.0.0.1`          | address the API listens on (`0.0.0.0` on Render or in a container) |

## CLI reference

```
stratos serve [--port] [--bind] [--db] [--api-key] [--port-base] [--driver process|docker]
stratos deploy <dir> --app NAME [--env prod] [--build-command] [--start-command] [--docker] [--host]
stratos status [deployment-id] [--host]
stratos logs <id> [-f] [--tail N] [--host]
stratos stop <id> [--host]
stratos start <id> [--host]
stratos apps [--create NAME] [--host]
stratos set-var <app> <env> KEY=VALUE [--host]
```

## Tests

```bash
cargo test     # project-type detection
cargo build    # release: cargo build --release
```

## Example apps

- `examples/demo-node` — Node http service with a build script (exercises the pipeline)
- `examples/demo-static` — static site served by python http.server (or nginx under Docker)
- `examples/demo-rust` — plain-TCP Rust binary; binds `HOST` (defaults to `0.0.0.0`, container-safe)
