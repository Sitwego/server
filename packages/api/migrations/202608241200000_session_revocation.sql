-- Session revocation: a way to make a JWT stop working before it expires.
--
-- There was none. Tokens live 90 days (`auth_token.rs`), carry no server-side
-- state, and are checked only for signature and expiry — so:
--
--   * logging out did not log anybody out. The token kept working for the rest
--     of its 90 days, which matters most on a shared or resold handset.
--   * revoking a driver's activation left them full read access to their
--     profile PII, earnings and ride history for the same 90 days.
--   * a stolen phone could not be cut off at all. The only lever was rotating
--     JWT_SECRETE_KEY, which signs every driver out of the entire fleet.
--
-- WHY AN EPOCH AND NOT A DENYLIST
--
-- The usual shape is a denylist of revoked token ids, which needs a `jti` claim
-- — and no token in circulation has one, so it could only ever revoke tokens
-- issued after the change. Every token already carries `iat`. Recording the
-- moment an account's sessions were cut, and rejecting any token issued before
-- it, therefore works on the ~90 days of tokens ALREADY in the wild, with no
-- change to the token format and no flag day.
--
-- The granularity is per account rather than per token: "sign this person out
-- everywhere". That is what all three cases above actually want, and a driver
-- has one handset anyway.
--
-- On `profile` rather than `driver` because `Claims.sub` is the profile id and
-- the same middleware authenticates riders. `driver.id` REFERENCES profile(id),
-- so it covers both with one column and one lookup.
--
-- NULL means "never revoked", which is every row today and the overwhelmingly
-- common case forever. Nothing changes for anyone until something writes here.

ALTER TABLE profile
    ADD COLUMN tokens_valid_from TIMESTAMPTZ;

COMMENT ON COLUMN profile.tokens_valid_from IS
    'Tokens issued before this instant are rejected. NULL = never revoked.';
