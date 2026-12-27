-- Deployments come from git repositories instead of folders on the server.
-- Rows from before keep their folder's path in `repo`: they can still run from
-- the release they have, but not be built again.

ALTER TABLE deployments RENAME COLUMN source_dir TO repo;
ALTER TABLE deployments DROP COLUMN in_place;
ALTER TABLE deployments ADD COLUMN branch TEXT;         -- branch, tag or commit; NULL: the default branch
ALTER TABLE deployments ADD COLUMN subdir TEXT;         -- folder of the app inside the repository
ALTER TABLE deployments ADD COLUMN commit_sha TEXT;     -- what was checked out
ALTER TABLE deployments ADD COLUMN commit_message TEXT; -- its first line
ALTER TABLE deployments ADD COLUMN build_override TEXT; -- commands that were asked for; build_command and
ALTER TABLE deployments ADD COLUMN start_override TEXT; -- start_command hold what they resolved to
