-- Stage 0 of DEVICE_IDENTITY: one human being, one approved driver account.
--
-- Phone-number uniqueness cannot see the case that costs the most: the same
-- person with a new SIM, a new handset and a new email address. The national ID
-- number can. This migration adds the canonical form of that number; the unique
-- indexes that enforce it are the NEXT migration, deliberately split so that a
-- failed index build re-runs only the index build.
--
-- WHY THE KEY LIVES ON `driver` AND NOT ON THE DOCUMENT ROW
--
-- The obvious design -- a partial unique index over
-- driver_identity_documents WHERE review_status = 'APPROVED' -- is wrong here,
-- and would block legitimate drivers:
--
--   * Identity documents are versioned (trigger set_identity_doc_version), and
--     doc_status::derive treats a document as approved once it has EVER been
--     approved. A driver who replaces a damaged ID card keeps the same number,
--     so an approved v2 alongside an approved v1 is two rows with the same
--     canonical value for ONE driver -- a 23505 fired at the rightful holder.
--     That is precisely the case document_resubmission_grants exists to serve.
--
--   * Narrowing with `AND is_active = TRUE` swaps that for something worse:
--     uploading a replacement clears is_active on the approved row, so the
--     number drops out of the index entirely and an impostor can claim it in
--     the window before the replacement is reviewed.
--
-- A person-level column on `driver` has neither problem. One row per driver,
-- updated in place at approval: re-approving the same number for the same
-- driver is a no-op, a different driver is a constraint violation.
--
-- WHY NORMALISATION IS A GENERATED COLUMN
--
-- The raw value the driver typed is never overwritten -- canonical sits beside
-- it. Computing it in Rust would mean re-implementing the same rules in every
-- backfill and census query, and any drift between the two silently disables
-- the index. Postgres owning the definition removes that failure mode.

-- RUN THE CENSUS BEFORE DEPLOYING THIS
--
-- The unique indexes in the next two migrations FAIL if duplicates already
-- exist, and migrations run at API startup -- so a duplicate that nobody looked
-- for first does not show up as a failed migration, it shows up as an API that
-- will not boot. Run this read-only query against production first and resolve
-- every row it returns by hand:
--
--   WITH latest_approved AS (
--       SELECT DISTINCT ON (driver_id, document_subtype)
--              driver_id, document_subtype, id_number
--         FROM driver_identity_documents
--        WHERE review_status = 'APPROVED'
--        ORDER BY driver_id, document_subtype, version DESC
--   )
--   SELECT canonical, count(*) AS drivers, array_agg(driver_id) AS driver_ids
--     FROM (
--       SELECT driver_id,
--              NULLIF(regexp_replace(regexp_replace(
--                translate(id_number, 'OoIiLl', '001111'),
--                '[^0-9]', '', 'g'), '^0+', ''), '') AS canonical
--         FROM latest_approved
--        WHERE document_subtype = 'national_id'
--     ) t
--    WHERE canonical IS NOT NULL
--    GROUP BY canonical
--   HAVING count(*) > 1;
--
-- Repeat for 'passport', swapping in that subtype's rule:
--   NULLIF(regexp_replace(upper(id_number), '[^A-Z0-9]', '', 'g'), '')
--
-- Keep the output. It is the first real measurement of how many duplicate
-- driver accounts exist, and the number this control is judged against later.

-- ------------------------------------------------------- canonical form ----
-- Two rules, because the two subtypes are not the same kind of string.
--
-- national_id: Kenyan ID numbers arrive with leading zeros eaten by
-- spreadsheets, spaces inserted by hand, and O/0 and I/1 confused by whoever
-- transcribed the card. Fold those, keep only digits, drop leading zeros --
-- so 01234567, 1234567, "1 234 567" and I234567 are one person.
--
-- passport: letters are REAL. AK0123456 is not AK0123456 with the letters
-- folded away, and folding O to 0 there would manufacture collisions between
-- unrelated people. Uppercase and strip punctuation, nothing more.
--
-- NULLIF at the end: a value that normalises to nothing (blank, punctuation
-- only) becomes NULL and is excluded from the unique index rather than
-- colliding with every other junk value.

ALTER TABLE driver_identity_documents
    ADD COLUMN id_number_canonical TEXT
    GENERATED ALWAYS AS (
        CASE
            WHEN document_subtype = 'national_id' THEN
                NULLIF(
                    regexp_replace(
                        regexp_replace(
                            translate(id_number, 'OoIiLl', '001111'),
                            '[^0-9]', '', 'g'),
                        '^0+', ''),
                    '')
            ELSE
                NULLIF(
                    regexp_replace(upper(id_number), '[^A-Z0-9]', '', 'g'),
                    '')
        END
    ) STORED;

-- ------------------------------------------------------ the person keys ----
-- Nullable, and NULL is the overwhelmingly common state: the column is written
-- only when an identity document is APPROVED. That is what makes rejected and
-- abandoned applications stop reserving an ID number -- they never set it, so
-- they never block a later legitimate application with the same number.
--
-- Both subtypes get a column. Enforcing only the national ID leaves the
-- obvious bypass: a driver blocked on their ID re-registers on a passport.

ALTER TABLE driver
    ADD COLUMN national_id_canonical TEXT,
    ADD COLUMN passport_no_canonical TEXT;

-- ----------------------------------------------------------- backfill ----
-- "The approved version of record" is the highest-versioned APPROVED row, which
-- is the same rule doc_status::derive applies at every read site. Deliberately
-- NOT `is_active = TRUE`: an approved document whose replacement is in flight
-- has is_active = FALSE and is still the version that counts.

WITH latest_approved AS (
    SELECT DISTINCT ON (driver_id, document_subtype)
           driver_id, document_subtype, id_number_canonical
      FROM driver_identity_documents
     WHERE review_status = 'APPROVED'
       AND id_number_canonical IS NOT NULL
     ORDER BY driver_id, document_subtype, version DESC
)
UPDATE driver d
   SET national_id_canonical = la.id_number_canonical
  FROM latest_approved la
 WHERE d.id = la.driver_id
   AND la.document_subtype = 'national_id';

WITH latest_approved AS (
    SELECT DISTINCT ON (driver_id, document_subtype)
           driver_id, document_subtype, id_number_canonical
      FROM driver_identity_documents
     WHERE review_status = 'APPROVED'
       AND id_number_canonical IS NOT NULL
     ORDER BY driver_id, document_subtype, version DESC
)
UPDATE driver d
   SET passport_no_canonical = la.id_number_canonical
  FROM latest_approved la
 WHERE d.id = la.driver_id
   AND la.document_subtype = 'passport';
