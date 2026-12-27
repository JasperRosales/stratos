# Stratos — Mini Cloud Platform

A compact, self-contained PaaS in one **Rust + Tokio** binary: give it a git link and it
fetches the app, builds it, runs it, gives it a stable address, replaces it without downtime,
and shows you what it is doing.

![The Stratos dashboard: live CPU, memory, traffic and latency of a service, its log and its deployment history](docs/dashboard.png)

- **Deploy from a link.** Paste a repository's address, or the address of a folder in it. Every
  deploy records the commit it came from.
- **Zero-downtime deploys.** The new version takes traffic only once it accepts connections;
  the old one finishes its requests, then stops. A deploy that fails changes nothing.
- **Instant rollback.** Every deploy is an immutable release. The previous one is kept ready;
  going back further builds the same commit again.
- **A stable address per environment.** A built-in gateway serves `http://<app>.localhost:7100`
  (WebSockets included), whichever deployment is behind it.
- **A live dashboard**, compiled into the binary: metrics, logs, history, variables, deploys.
- **Real supervision.** Apps that crash, freeze or use too much memory are restarted, whole
  process trees are stopped cleanly, and running apps come back when the server restarts.
- **Apps are kept apart.** On Linux, an app can't read the platform's data or other apps' files
  and variables, even without Docker.
- **Survives a wiped disk.** With a GitHub token, all settings are backed up encrypted, and an
  empty server rebuilds everything from them.
- **Local processes or Docker containers**, with the same lifecycle for both.

```
 ┌────────────┐  deploy   ┌───────────────────────────────────────────────────┐
 │ stratos CLI│ ────────► │  Stratos server (axum + tokio)                    │
 │ dashboard  │           │                                                   │
 └────────────┘           │  git fetch → build → start → ready? ┐             │
                          │                                     ▼ switch      │
 ┌────────────┐  request  │  gateway ──► app.localhost ──► current deployment │
 │  visitors  │ ────────► │                            └─► previous (draining)│
 └────────────┘           │                                                   │
                          │  supervisor · health checks · metrics · logs      │
                          │  SQLite (WAL) + data/releases/                    │
                          └───────────────────────────────────────────────────┘
```

## Live demo

[**stratos-wydv.onrender.com**](https://stratos-wydv.onrender.com) runs this repo on Render's free plan.

- Open to everyone: [`GET /api`](https://stratos-wydv.onrender.com/api) (endpoint index) and [`GET /api/health`](https://stratos-wydv.onrender.com/api/health).
- Everything else needs the `X-API-Key` header, because the API runs build and start commands.
  Set `STRATOS_DEMO=1` to deploy the example apps on first boot and let visitors browse the
  dashboard read-only (environment variables stay hidden).
- Free instances sleep when idle, so the first request can take about a minute. Their disk is
  wiped on every restart: [set up the backup](#surviving-a-wiped-disk) to keep your apps.
- Apps deployed there are public at `/run/<app>/<env>/`, without the API key. The Docker driver
  isn't available on Render.

To host your own: build with `cargo build --release`, start with
`./target/release/stratos serve --bind 0.0.0.0 --port $PORT`, point the health check at
`/api/health`, and set `STRATOS_API_KEY`. The server needs `git`, and whatever your apps are
built with (Node, Python, Rust or Docker).

## Quick start

```bash
# 1. Run the platform
stratos serve
# → dashboard, API and apps on http://127.0.0.1:7100

# 2. Deploy an app: here, one of the examples in this repository
stratos deploy https://github.com/JasperRosales/stratos/tree/main/examples/demo-node --app demo
# status     queued → building → starting → running
# url        http://demo.localhost:7100/

curl http://demo.localhost:7100/health

# 3. Watch it, in the dashboard or from the terminal
stratos status
stratos logs demo -f

# 4. Push a change and deploy again; visitors don't notice. Regret it?
stratos deploy https://github.com/JasperRosales/stratos/tree/main/examples/demo-node --app demo
stratos rollback demo
```

Or do it all in the dashboard: **Deploy**, paste the link, done. **Redeploy** fetches the newest commit.

Commands take an app (`demo`), an app and environment (`demo/staging`), or a deployment id
(its first characters are enough).

### Adding an app

There is nothing to set up first; the first deploy creates the app.

```bash
stratos deploy https://github.com/you/shop                         # app "shop", newest commit
stratos deploy https://github.com/you/shop --branch v1.2           # a branch, tag or full commit id
stratos deploy https://github.com/you/shop --subdir apps/web       # an app inside a bigger repository
stratos deploy https://github.com/you/shop/tree/main/apps/web      # the same, as copied from the browser
```

- **The app must listen on the port in `PORT`** (e.g. `process.env.PORT` in Node), within 30 seconds.
- Links have to be `https://`. Any git host works; folder links are understood for GitHub and GitLab.
- **Private repositories** work if git on the server can already fetch them, for example through a
  [credential helper](https://git-scm.com/docs/gitcredentials). Links with a token in them are
  refused, because the link is shown on the dashboard and in the log.
- Submodules are fetched too.
- **Files that must outlive a deploy go into the folder in `DATA_DIR`.** Each environment has its own;
  it is deleted with the app.

### Deploying to multiple environments

```bash
stratos deploy https://github.com/you/shop --env staging --branch dev   # http://shop--staging.localhost:7100
stratos deploy https://github.com/you/shop                              # http://shop.localhost:7100
# Variables apply per environment. Both the build and the app see them:
stratos set-var shop prod VITE_API_URL=https://api.example.com
```

Deploy again after changing a variable: tools like Vite and Next.js write the values into the files
they build.

### Where apps are served

| Address                                   | Use it when                                               |
|-------------------------------------------|-----------------------------------------------------------|
| `http://<app>.<domain>:7100/` (`prod`), `http://<app>--<env>.<domain>:7100/` | Wildcard DNS points at the server. The domain is `localhost` by default, which resolves by itself; change it with `--domain`. |
| `/run/<app>/<env>/` on the Stratos server | There is only one hostname, as on Render.                 |

- Every hostname under the domain belongs to an app, so reach Stratos itself at the bare
  domain or at a host outside it.
- **The API key doesn't protect apps.** Whoever can reach the server can reach them, as on any PaaS.
- Under `/run/`, the app has to use relative links (or the `X-Forwarded-Prefix` header), and its
  pages run in a browser sandbox without cookies or storage: they share the dashboard's origin
  and must not be able to read its API key. On a hostname of its own, an app has no such limits.

### Releases

A deploy checks the source out into `data/releases/<id>/`, then builds and runs it there. That is
what lets the current version keep running while the next one is built, and what a rollback returns to.

- The newest 2 releases of each environment are kept (`--keep-releases`). Rolling back to an older
  one, or starting it, builds the same commit again.
- When less than 1 GB of disk space is left (`--min-free-disk`), releases that aren't in use and
  compiler caches are deleted, oldest first.
- The log says how much space each release takes.
- Rust projects keep their compiled dependencies in `data/cache/`, so only the first build is slow.
  What npm, pnpm and Yarn keep of their downloads is deleted after each build.
- `.git` is there during the build and removed afterwards.
- Files an app writes to its working directory stay with that release. `DATA_DIR` is for lasting ones.

### Supported project types (auto-detected)

| Marker files                    | Build                                   | Start                            |
|---------------------------------|-----------------------------------------|----------------------------------|
| `package.json`                  | `npm ci/install` (if there are dependencies) + `npm run build` (if any) | `npm start` or `node <main>` |
| `Cargo.toml`                    | `cargo build --release`                 | `target/release/<bin>`           |
| `requirements.txt`/`pyproject.toml` | a virtual environment + `uv pip install` if the server has [uv](https://docs.astral.sh/uv/) (about 5× faster), else `pip install` | `.venv/bin/python <entry>`: `app.py`, `main.py`, `server.py`, `run.py` or the only script |
| `index.html` only               | —                                       | `python3 -m http.server {PORT}`  |

Explicit overrides: `--build-command "make build" --start-command "./run.sh"`.
With a start command, the project doesn't have to be one of these types.
The placeholder `{PORT}` in a start command is replaced with the allocated port.

### Docker deployments

Add `--docker` (or `"driver": "docker"` in the API body) to build a Docker image and
run the app as a container instead of a local process:

```bash
stratos deploy https://github.com/you/shop --docker
# → generates a Dockerfile, runs `docker build` (streamed into deployment logs),
#   then `docker run` mapped to the allocated host port
```

- **Dockerfile generation**: if the repository has no `Dockerfile`, one is generated from
  the detected stack — Node (`node:22-alpine`), Rust multi-stage
  (`rust:1-alpine` → `alpine`), Python (`python:3.12-slim`), static (`nginx:alpine`).
  An existing `Dockerfile` is used as-is.
- **Variables** are passed to the build as build arguments. Your own `Dockerfile` sees those it
  declares with `ARG`. They stay readable in the image's history, on the server.
- **Lasting files**: `DATA_DIR` is `/data`, a folder kept on the server.
- **Same lifecycle everywhere**: containers get the same gateway address, zero-downtime
  replacement, rollback, health checks and auto-restart as processes.
- **Logs**: `docker logs -f` is piped into the same log pipeline (SSE, polling, CLI).
- **Metrics**: sampled from `docker stats` instead of `/proc`.
- **Images** are tagged `stratos-local:<deploy-id-8>` and are the release: restarts and rollbacks
  reuse them, and they are pruned like other releases.
- **Server restarts**: the Docker daemon outlives Stratos, so containers left behind by a
  previous run are removed at boot and started again.
- Note for containerized apps: bind `0.0.0.0`, not `127.0.0.1`, or the port mapping
  can't reach the app (the process driver doesn't have this constraint).
- The server-wide default can be changed with `stratos serve --driver docker`
  (env `STRATOS_DRIVER`); per-deploy `driver: "process"` overrides it back.

## Deployment lifecycle

```
queued → building → starting → running ⇄ unhealthy
            │           │         │
            ▼           ▼         ├─ exit ≠ 0 → restart ×3 (backoff 2s·4s·8s) → crashed
          failed     failed       └─ stop, exit 0 or replaced → stopped
```

- **Taking over**: when a deployment first accepts connections, the environment's traffic
  switches to it. The one it replaces gets up to 10 s to finish the requests it already has.
- **Building**: half as many builds as there are CPU cores run at once (`--max-builds`); the rest
  wait. They run at low priority, so that apps stay responsive meanwhile.
- **Superseding**: a newer deploy cancels any older one that hasn't started serving yet.
- **Stopping**: SIGTERM to the whole process group, SIGKILL after 5 s.
- **Restarting**: up to 3 times in a row; staying up for a minute starts the count afresh.
- **Port allocation**: scans upward from `--port-base` (18080), skipping ports leased to other
  deployments and ports that fail a bind probe.
- **Health checks**: every 10 s Stratos connects to the app, and asks it for an answer (`HEAD /`) if it
  hasn't given any for a minute. Any answer will do, even an error. Failure flips the status to
  `unhealthy`, recovery flips it back.
- **Frozen apps**: a request the app doesn't begin to answer within 60 s (`--response-timeout`) gets a
  504. An app that hasn't reacted to anything for that long is restarted. Uploads, downloads and
  WebSockets may take as long as they like.
- **Memory**: an app that uses more than 75% of the server's memory (`--app-memory`) is restarted.
  Processes are measured every 5 s; for containers, Docker enforces it at once. If memory runs out
  anyway, the kernel is told to end a build first, then an app, and Stratos last.
- **Metrics**: every 5 s, CPU % and memory of the app's whole process tree (or container), and
  the gateway's request count, 5xx count and p95 latency; kept for 24 h.
- **Logs**: kept for 7 days, up to 100,000 lines per running deployment.
- **Server restarts**: on Ctrl-C or SIGTERM all apps are stopped, and the ones that were serving
  come back at the next start (`--no-resume` to leave them stopped). After a crash, leftover
  processes and containers are cleaned up first.

## API

```
GET    /api                              endpoint index
GET    /api/health                       platform health
GET    /api/overview                     every service with its status and recent metrics
GET    /api/events                       Server-Sent Events (status changes, metric samples)

POST   /api/apps                         {name, description}
GET    /api/apps
GET    /api/apps/{id}                    app + environments
DELETE /api/apps/{id}                    stops all deployments, cascades
POST   /api/apps/{id}/environments       {name}
GET    /api/apps/{id}/environments

GET    /api/environments/{id}/vars       values masked
PUT    /api/environments/{id}/vars       {key, value} — deploy again to apply it
DELETE /api/environments/{id}/vars/{key}
POST   /api/environments/{id}/rollback   → 202, back to the previous release
GET    /api/environments/{id}/metrics?seconds=900

POST   /api/deployments                  {repo, branch?, subdir?, app?, env?, build_command?,
                                          start_command?, driver?}
                                         → 202, app/env auto-created
GET    /api/deployments?app=&env=&status=
GET    /api/deployments/{id}             detail + latest metrics + url
DELETE /api/deployments/{id}
POST   /api/deployments/{id}/stop        graceful (SIGTERM)
POST   /api/deployments/{id}/start       run it again, from its release if that still exists
GET    /api/deployments/{id}/logs?limit=&after_id=&stream=
GET    /api/deployments/{id}/logs/stream?tail=50   Server-Sent Events (live tail)
GET    /api/deployments/{id}/metrics?points=60
```

### Auth

Set `STRATOS_API_KEY=...` on the server (or `--api-key`); every `/api` request must then
carry `X-API-Key: ...`, except `GET /api` (the endpoint index) and `GET /api/health`, which
stay open for load balancers and health checks. The CLI sends the key from its own
`STRATOS_API_KEY` environment variable (the older `MINICLOUD_API_KEY` still works).

### Isolation

Apps and builds that run as local processes are confined with
[Landlock](https://docs.kernel.org/userspace-api/landlock.html), a feature of Linux 5.13 and later that
needs neither root nor containers.

- **They can't read** the database, other apps' files, or the server's credentials (`~/.ssh`, `~/.aws`,
  `/etc/secrets` and the like), nor look into or stop processes that aren't theirs.
- **They can write** only to their release, their home directory, `DATA_DIR` and the shared `/tmp`.
  `npm install -g` and `pip install --user` work, and install for that environment only.
- **They can still** use the network, including other apps' ports and the Stratos API: set an API key.
  They also inherit the server's environment variables, apart from its own `STRATOS_*` ones.
- **They can get around it if the server may use Docker**, or runs as root on a machine with systemd:
  those services do whatever its user asks. Run Stratos as an ordinary user, or use `--docker` for the apps.

`isolation` in `GET /api/health` is `full`, `partial` (the last point applies) or `none`, and the
dashboard warns about the last two. `--no-sandbox` turns it off. macOS has no Landlock.

It limits the damage a bad dependency can do, but it isn't a virtual machine: don't let strangers
deploy. **The API key is all-powerful**, and variables are stored unencrypted in the database, which
only the server's user can read. Stratos speaks plain HTTP: on the internet, put it behind something
that adds HTTPS, as Render does.

### Surviving a wiped disk

Some hosts, such as Render's free plan, start every restart with an empty disk. Stratos can keep its
settings on GitHub and rebuild everything from there:

1. [Create a token](https://github.com/settings/tokens/new?scopes=gist&description=Stratos) (classic) with only the `gist` permission.
2. Set `STRATOS_GITHUB_TOKEN` to it on the server, next to `STRATOS_API_KEY`.

- **What is saved**: apps, environments, variables, and which commit of what is running, within seconds
  of every change. An empty server fetches those same commits and builds them again.
- **What isn't**: files the apps wrote (`DATA_DIR` too), logs and metrics. Apps that store data need an
  external database, or a server with a persistent disk (point `STRATOS_DB` at it).
- **Where**: in a secret gist of that account. "Secret" only means unlisted, so it is encrypted with a key
  derived from the API key. Use a long random one, and don't lose it: without it the backup can't be read.
- Several servers on one GitHub account each need their own `STRATOS_BACKUP_NAME`.
- `backup` in `GET /api/health` tells when it was last saved, or what is wrong.

### Live logs via SSE

```bash
curl -N http://127.0.0.1:7100/api/deployments/<id>/logs/stream
# id: 42
# data: {"id":42,"deployment_id":"...","stream":"stdout","message":"...","ts":"..."}
```

Reconnecting with `Last-Event-ID` resumes after that line, without gaps or repeats.

## Configuration

| Env var            | Flag           | Default              | Meaning                                   |
|--------------------|----------------|----------------------|-------------------------------------------|
| `STRATOS_PORT`     | `--port`       | `7100`               | port for the dashboard, API and gateway   |
| `STRATOS_DB`       | `--db`         | `data/stratos.db`    | SQLite file; releases go next to it       |
| `STRATOS_API_KEY`  | `--api-key`    | (none)               | require `X-API-Key` on all /api requests  |
| `STRATOS_PORT_BASE`| `--port-base`  | `18080`              | first port for deployed apps              |
| `STRATOS_DRIVER`   | `--driver`     | `process`            | default deployment driver (`process`/`docker`) |
| `STRATOS_BIND`     | `--bind`       | `127.0.0.1`          | address to listen on (`0.0.0.0` on Render or in a container) |
| `STRATOS_DOMAIN`   | `--domain`     | `localhost`          | apps are served at `<app>.<domain>`       |
| `STRATOS_KEEP_RELEASES` | `--keep-releases` | `2`          | releases kept per environment for rollback |
| `STRATOS_MIN_FREE_DISK` | `--min-free-disk` | `1024`       | MB of disk space below which old releases are deleted |
| `STRATOS_APP_MEMORY` | `--app-memory` | 75% of the server's | MB of memory an app may use               |
| `STRATOS_RESPONSE_TIMEOUT` | `--response-timeout` | `60`   | seconds an app may take to begin an answer |
| `STRATOS_NO_SANDBOX` | `--no-sandbox` | off                 | don't isolate local processes             |
| `STRATOS_GITHUB_TOKEN` | `--github-token` | (none)          | back up the settings to a gist; needs an API key |
| `STRATOS_BACKUP_NAME` | `--backup-name` | `stratos`         | tells the backups of several servers apart |
| `STRATOS_MAX_BUILDS` | `--max-builds` | half the CPU cores | builds that may run at the same time     |
| `STRATOS_RESTART_BACKOFF_MS` | `--restart-backoff-ms` | `2000` | delay before the first restart; doubles each time |
| `STRATOS_NO_RESUME` | `--no-resume` | off                  | don't bring running apps back after a server restart |
| `STRATOS_DEMO`     | `--demo`       | off                  | deploy the examples on first boot; read-only access without a key |

Releases are stored next to the database file. The CLI reads the server's address from `--host`
or `STRATOS_HOST`.

## CLI reference

```
stratos serve    see Configuration
stratos deploy   <link> [--app NAME] [--env prod] [--branch] [--subdir] [--build-command]
                 [--start-command] [--docker]
stratos status   [target]
stratos logs     <target> [-f] [--tail N]
stratos stop     <target>
stratos start    <target>
stratos rollback <app> [--env prod]
stratos apps     [--create NAME]
stratos set-var  <app> <env> KEY=VALUE
```

A target is `<app>`, `<app>/<env>`, or a deployment id or its first characters. All but `serve`
take `--host`.

## Upgrading from 0.3

- Local processes can no longer write outside their own directories. An app that keeps files elsewhere
  should use `DATA_DIR`; `--no-sandbox` restores the old behaviour.
- `HOME` is now a directory of each environment's own.
- Requests that take longer than 60 s to begin answering are cut off (`--response-timeout`).
- 2 releases are kept instead of 5 (`--keep-releases`).

## Upgrading from 0.2

Deploying from a folder is gone, along with `--in-place`, and `source_dir` in the API is now `repo`.
Apps that were deployed from a folder keep running from the release they have, except those
deployed with `--in-place` and static sites in Docker. To change or fix one, deploy it again from a
git link under the same name.

## Development

```bash
cargo test    # unit tests, plus end-to-end tests that deploy real apps (needs git and python3)
```

The dashboard is plain HTML, CSS and JavaScript in `src/ui/`, compiled into the binary: rebuild to
see a change.
