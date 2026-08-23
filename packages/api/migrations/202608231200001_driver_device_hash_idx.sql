-- no-transaction
-- ^^ MUST be the first line, byte for byte, and this file MUST hold exactly one
-- statement. The runner hands the whole file to conn.execute(&str), the simple
-- query protocol, and Postgres wraps multiple statements sent that way in an
-- implicit transaction -- which CREATE INDEX CONCURRENTLY refuses to enter.
-- See 202608211200001_driver_national_id_uniq.sql for the full reasoning.
--
-- NOT UNIQUE, on purpose. This index makes "who else has this hash" cheap; it
-- must not make it impossible. Stage 1 observes, Stage 3 is where a decision
-- about blocking gets made, and only if the data justifies it.

CREATE INDEX CONCURRENTLY drivers_device_hash_idx
    ON driver (device_hash)
 WHERE device_hash IS NOT NULL;
