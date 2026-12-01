-- Checkpoint can invalidate an instance when WAL-replayed changes remove
-- duplicate thread IDs through these ART indexes. The derived rollup rows
-- and their ordering are independent of the indexes.
BEGIN;
DROP INDEX IF EXISTS analytics_thread_cost_id;
DROP INDEX IF EXISTS analytics_status_thread_cost_id;
COMMIT;
