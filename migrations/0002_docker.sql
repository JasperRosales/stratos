-- Docker deployment driver support

ALTER TABLE deployments ADD COLUMN driver TEXT NOT NULL DEFAULT 'process';
ALTER TABLE deployments ADD COLUMN container_id TEXT;
