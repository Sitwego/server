-- Promotion credits are paid into the driver's wallet, not netted off their bill.
--
-- The original model (202607261200003) discharged a platform-funded credit by
-- subtracting it from `subscriptions.amount_due`. That is not compensation:
-- there is no path from a subscription balance to cash, so a driver who handed
-- over KES 50 of fare at the roadside received a cheaper future invoice. Worse,
-- three common cases paid them nothing at all:
--
--   * no subscription row  -> the credit was marked 'pending', and nothing in
--                             the codebase ever read that state again;
--   * is_plan_active=false -> the offset landed on a subscription the nightly
--                             accrual skips forever;
--   * active free trial    -> accrual skips those drivers entirely.
--
-- Settlement now calls queries::wallet::credit_wallet in the same transaction,
-- writing a `promotion_credit` row to wallet_transactions — the ledger that
-- already holds real payout money (referral rewards). credit_wallet
-- get-or-creates the wallet, so there is no driver the credit cannot reach and
-- no dead-letter state to drain.
--
-- Adding a label is safe inside sqlx's migration transaction: PostgreSQL only
-- forbids *using* a new enum value in the transaction that added it.

ALTER TYPE credit_settlement_state ADD VALUE IF NOT EXISTS 'credited_to_wallet';

-- 'applied_to_subscription' and 'pending' are deliberately retained so rows
-- written under the old model still parse. Nothing writes them any more.
