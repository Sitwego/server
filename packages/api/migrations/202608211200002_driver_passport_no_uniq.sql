-- no-transaction
-- ^^ MUST be the first line, byte for byte -- see the sibling migration
-- 202608211200001_driver_national_id_uniq.sql for why, and for the recovery
-- procedure if this fails.
--
-- ONE STATEMENT ONLY. The runner uses the simple query protocol, which puts
-- multiple statements in an implicit transaction, and CREATE INDEX
-- CONCURRENTLY cannot run inside one.
--
-- Passports are enforced as well as national IDs because enforcing only the
-- national ID leaves the obvious way round it: a driver blocked on their ID
-- registers again on a passport. The two are separate columns and separate
-- namespaces -- a passport number that happens to read like an ID number is a
-- different person's key, not a collision.

CREATE UNIQUE INDEX CONCURRENTLY driver_passport_no_canonical_uniq
    ON driver (passport_no_canonical)
 WHERE passport_no_canonical IS NOT NULL;
