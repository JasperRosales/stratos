-- When a release was first deployed. Rebuilding or restarting one doesn't make
-- it newer, so "roll back" can keep going further back.

ALTER TABLE deployments ADD COLUMN released_at TEXT NOT NULL DEFAULT '';
UPDATE deployments SET released_at = COALESCE(
    (SELECT MIN(first.created_at) FROM deployments first WHERE first.release_id = deployments.release_id), created_at);
