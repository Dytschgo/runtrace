-- These secondary ART indexes predate the dashboard read model. On legacy
-- DuckDB stores, replayed changes to them can invalidate the next checkpoint.
-- Leave the record identity constraints and dashboard indexes in place.
BEGIN;
DROP INDEX IF EXISTS records_kind_time;
DROP INDEX IF EXISTS records_thread;
COMMIT;
