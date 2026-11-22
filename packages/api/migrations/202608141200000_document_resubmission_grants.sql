-- Admin unlocks for approved documents.
--
-- An approved document is frozen: the driver cannot replace it (see
-- `doc_status::can_resubmit`). That is the point — a document an admin verified
-- must not be swappable afterwards, or the approval says nothing about what the
-- account is actually holding.
--
-- Freezing needs an escape hatch, because some approved documents never expire
-- and so never thaw on their own: the national ID, the passport, the profile
-- photo, the KRA PIN. A driver who genuinely replaces their ID would otherwise
-- be stuck forever, and an admin could not help them — `review_document`
-- refuses to re-review a row that already has a decision, so there is no way to
-- un-approve the old version either.
--
-- A grant is ONE-SHOT. `used_at` is stamped in the same transaction as the
-- submission it permits, so an unlock buys exactly one replacement rather than
-- a standing exemption. Without that, one unlock would reopen the document
-- permanently and the freeze would quietly stop meaning anything.

CREATE TABLE document_resubmission_grants (
    id            BIGSERIAL PRIMARY KEY,
    -- Unbounded VARCHAR to match `driver.id`. Deliberately not VARCHAR(26):
    -- that width is what made every promotions create from the dashboard fail
    -- with "value too long", because admin ids are 36-char UUIDs.
    driver_id     VARCHAR NOT NULL REFERENCES driver(id) ON DELETE CASCADE,
    -- Which store the document lives in, mirroring `DriverDocKind`. Documents
    -- are spread over three tables and a grant has to name one of them.
    kind          TEXT NOT NULL CHECK (kind IN ('DOCUMENT', 'IDENTITY', 'PHOTO')),
    -- The typed document's variant name, the identity document's subtype, or
    -- 'ProfilePhoto'. Same vocabulary the driver documents list reports.
    document_type TEXT NOT NULL,
    -- The admin id the BFF forwards in X-Acting-Admin.
    granted_by    TEXT NOT NULL,
    reason        TEXT,
    granted_at    TIMESTAMPTZ NOT NULL DEFAULT now(),
    -- NULL means the grant is still open; set when it is spent.
    used_at       TIMESTAMPTZ
);

-- At most one OPEN grant per document, so unlocking twice is idempotent rather
-- than stacking two replacements. Spent grants are left alone: they are the
-- record of who reopened what, and why.
CREATE UNIQUE INDEX one_open_grant_per_document
    ON document_resubmission_grants (driver_id, kind, document_type)
    WHERE used_at IS NULL;

-- The read on every document upload is "is there an open grant for this
-- driver", so that is the index the hot path needs.
CREATE INDEX idx_open_grants_by_driver
    ON document_resubmission_grants (driver_id)
    WHERE used_at IS NULL;
