-- Manual rollback for the Stage 1 device-hash migrations:
--   migrations/202608231200000_driver_device_hash.sql
--   migrations/202608231200001_driver_device_hash_idx.sql
--
-- Lives outside `migrations/` for the same reason as the other rollback here:
-- the runner (packages/api/src/migrations.rs:43) only ever calls `apply`, and
-- mixing reversible and simple migrations makes MigrationSource::resolve reject
-- the whole directory.
--
-- Run by hand, then:
--   DELETE FROM _sqlx_migrations WHERE version IN
--     (202608231200000, 202608231200001);
--
-- THIS ONE DOES LOSE DATA, unlike the Stage 0 rollback. `device_hash` cannot be
-- recomputed from anything the database holds -- it comes from an identifier
-- only the handset knows, arriving at login. Dropping the column discards every
-- observation collected so far and restarts the Stage 2 clock from zero.
-- Dump the tables first if the intent is to roll back code rather than to
-- abandon the experiment:
--
--   \copy (SELECT * FROM device_collisions) TO 'device_collisions.csv' CSV HEADER
--   \copy (SELECT id, encode(device_hash,'hex'), device_seen_at FROM driver
--          WHERE device_hash IS NOT NULL) TO 'device_hashes.csv' CSV HEADER
--
-- The index drop is CONCURRENTLY and cannot run inside a transaction, so this
-- file has no BEGIN/COMMIT. Run the statements one at a time.

DROP INDEX CONCURRENTLY IF EXISTS drivers_device_hash_idx;

DROP TABLE IF EXISTS device_collisions;

ALTER TABLE driver
    DROP COLUMN IF EXISTS device_hash,
    DROP COLUMN IF EXISTS device_seen_at;
