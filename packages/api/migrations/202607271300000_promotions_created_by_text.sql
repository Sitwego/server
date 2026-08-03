-- Ride discounts — widen `promotions.created_by` to hold a real admin id.
--
-- The column shipped as VARCHAR(26), the width of a ULID, because every other
-- id in this schema is one. But `created_by` does not hold one of OUR ids: it
-- holds the acting admin forwarded in `X-Acting-Admin`, and admin users live
-- in the BFF's Supabase, where ids are UUIDs — 36 characters. So every create
-- from the dashboard failed on:
--
--   value too long for type character varying(26)
--
-- surfacing to the operator as an opaque `core admin 500: Database error`.
--
-- The sibling column got this right: `promotions_audit.actor` is TEXT, with a
-- comment noting that admin users live in the BFF rather than here. The same
-- reasoning always applied to `created_by` — it just wasn't followed through.
-- TEXT rather than a wider VARCHAR so the next identity provider with a longer
-- id doesn't reopen this.

ALTER TABLE promotions
    ALTER COLUMN created_by TYPE TEXT;
