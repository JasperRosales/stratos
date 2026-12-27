-- Charts ask for one service's last minutes: find those rows directly instead
-- of reading everything the service has recorded.

DROP INDEX IF EXISTS idx_metrics_dep;
CREATE INDEX IF NOT EXISTS idx_metrics_dep_ts ON metrics(deployment_id, ts);
