-- Immutable releases, rollback, resume-after-restart, gateway traffic metrics

ALTER TABLE deployments ADD COLUMN release_id TEXT;                  -- deployment whose build produced the artifact
ALTER TABLE deployments ADD COLUMN release_dir TEXT;                 -- snapshot the app runs from (process driver)
ALTER TABLE deployments ADD COLUMN built INTEGER NOT NULL DEFAULT 0; -- artifact exists; relaunch without rebuilding
ALTER TABLE deployments ADD COLUMN in_place INTEGER NOT NULL DEFAULT 0;
ALTER TABLE deployments ADD COLUMN resume INTEGER NOT NULL DEFAULT 0; -- was serving when the platform shut down

CREATE INDEX IF NOT EXISTS idx_deployments_release ON deployments(release_id);

ALTER TABLE metrics ADD COLUMN requests INTEGER NOT NULL DEFAULT 0;
ALTER TABLE metrics ADD COLUMN errors INTEGER NOT NULL DEFAULT 0;
ALTER TABLE metrics ADD COLUMN p95_ms REAL;
