-- Stratos schema v1

CREATE TABLE IF NOT EXISTS apps (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL UNIQUE,
    description TEXT NOT NULL DEFAULT '',
    created_at  TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS environments (
    id         TEXT PRIMARY KEY,
    app_id     TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    name       TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (app_id, name)
);

CREATE TABLE IF NOT EXISTS deployments (
    id            TEXT PRIMARY KEY,
    app_id        TEXT NOT NULL REFERENCES apps(id) ON DELETE CASCADE,
    env_id        TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
    status        TEXT NOT NULL DEFAULT 'queued',
    -- queued | building | starting | running | unhealthy | stopped | crashed | failed
    source_dir    TEXT NOT NULL,
    build_command TEXT,
    start_command TEXT,
    port          INTEGER,
    pid           INTEGER,
    restarts      INTEGER NOT NULL DEFAULT 0,
    created_at    TEXT NOT NULL,
    started_at    TEXT
);

CREATE INDEX IF NOT EXISTS idx_deployments_env ON deployments(env_id, created_at);
CREATE INDEX IF NOT EXISTS idx_deployments_status ON deployments(status);

CREATE TABLE IF NOT EXISTS env_vars (
    id         TEXT PRIMARY KEY,
    env_id     TEXT NOT NULL REFERENCES environments(id) ON DELETE CASCADE,
    key        TEXT NOT NULL,
    value      TEXT NOT NULL DEFAULT '',
    UNIQUE (env_id, key)
);

CREATE TABLE IF NOT EXISTS logs (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    deployment_id TEXT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
    stream        TEXT NOT NULL, -- stdout | stderr | build | system
    message       TEXT NOT NULL,
    ts            TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_logs_dep ON logs(deployment_id, id);

CREATE TABLE IF NOT EXISTS metrics (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    deployment_id TEXT NOT NULL REFERENCES deployments(id) ON DELETE CASCADE,
    cpu_percent   REAL NOT NULL,
    mem_mb        REAL NOT NULL,
    ts            TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_metrics_dep ON metrics(deployment_id, id);
