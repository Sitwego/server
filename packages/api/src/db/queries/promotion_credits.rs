//! What the driver is owed for discounted rides, and whether they have had it.
//!
//! `platform_funded_credits` records the platform's share of every discounted
//! ride — the money the rider did not hand over and Sitwego therefore owes the
//! driver. Settlement pays it into the wallet immediately, so "has the driver
//! been compensated?" is not a question about that table: it is a question
//! about whether the money has since **left the wallet for M-Pesa**.
//!
//! That is awkward, because the wallet is a single pooled balance. It receives
//! promotion credits *and* referral rewards, and a payout drains the pool
//! rather than any particular ride. Attributing a withdrawal back to rides
//! needs a FIFO watermark, and — this is the part that is easy to get wrong —
//! the ladder has to run over **every** credit, not just promotion ones. A
//! driver who earned a referral reward first and then withdrew has been paid
//! that reward; a ladder built from `platform_funded_credits` alone would bill
//! the withdrawal against their oldest discounted ride instead and report a
//! debt as settled.

use db_store::Database;
use redis_store::r_types::AppError;
use rust_decimal::Decimal;
use sea_orm::{DbBackend, FromQueryResult, Statement, Value};
use serde::Serialize;
use utils::Result;

/// How far along the pipeline a ride's platform share has got.
///
/// The distinction between [`InTransit`] and [`PaidOut`] is load bearing: a
/// payout that has been requested has left the wallet but can still fail and
/// reverse, so calling it paid would tell a driver they have been compensated
/// for money that may yet come back.
///
/// [`InTransit`]: CreditStatus::InTransit
/// [`PaidOut`]: CreditStatus::PaidOut
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditStatus {
    /// In the wallet, withdrawable. This is what "not yet compensated" means.
    AwaitingPayout,
    /// Inside a payout that M-Pesa has not resolved yet.
    InTransit,
    /// Reached the driver's phone.
    PaidOut,
    /// A legacy credit that was netted off the subscription bill rather than
    /// paid into the wallet. It was never wallet money, so no withdrawal can
    /// ever discharge it — it stays visible but out of the count.
    SettledOffBill,
}

impl CreditStatus {
    fn from_sql(raw: &str) -> Self {
        match raw {
            "paid_out" => CreditStatus::PaidOut,
            "in_transit" => CreditStatus::InTransit,
            "settled_off_bill" => CreditStatus::SettledOffBill,
            _ => CreditStatus::AwaitingPayout,
        }
    }

    /// Whether Sitwego still owes this to the driver in some form.
    fn is_outstanding(&self) -> bool {
        matches!(self, CreditStatus::AwaitingPayout | CreditStatus::InTransit)
    }
}

/// One discounted ride, as the driver's payout screen shows it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiscountedRide {
    pub ride_id: String,
    /// The full, pre-discount fare — what the driver EARNED. Never the
    /// discounted amount the rider handed over (invariant D1).
    pub fare: Decimal,
    /// The platform's share: what Sitwego owes for this ride.
    pub discount: Decimal,
    pub currency: String,
    pub created_at: sea_orm::prelude::DateTimeWithTimeZone,
    pub estimated_distance: Option<f64>,
    pub estimated_duration: Option<i32>,
    pub to_ward: Option<String>,
    pub to_city: Option<String>,
    pub status: CreditStatus,
}

/// Counts across ALL the driver's discounted rides, not just the page.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiscountedRidesSummary {
    pub total_rides: i64,
    /// The figure the payout screen shows next to "Discounted rides".
    pub awaiting_payout: i64,
    pub in_transit: i64,
    pub paid_out: i64,
    /// Sum of everything not yet in the driver's hands — `awaiting_payout`
    /// plus `in_transit`.
    pub total_discount: Decimal,
    pub currency: &'static str,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct DiscountedRidesReport {
    pub summary: DiscountedRidesSummary,
    pub rides: Vec<DiscountedRide>,
}

/// Raw projection of the classification query.
#[derive(Debug, FromQueryResult)]
struct ClassifiedRow {
    ride_id: String,
    discount: i64,
    fare: Option<Decimal>,
    currency: String,
    created_at: sea_orm::prelude::DateTimeWithTimeZone,
    estimated_distance: Option<f64>,
    estimated_duration: Option<i32>,
    to_ward: Option<String>,
    to_city: Option<String>,
    status: String,
}

/// Upper bound on rows classified in one pass.
///
/// The whole set is classified and summarised in memory rather than paged in
/// SQL, because the alternative — an aggregate query beside the list query —
/// means writing the FIFO `CASE` twice, and two copies of that expression are
/// exactly how a count ends up disagreeing with the list beneath it. A driver
/// would need 500 discounted rides for this to bite.
const MAX_CLASSIFIED_ROWS: u64 = 500;

/// Classify every one of a driver's discounted rides against what has actually
/// been withdrawn.
///
/// `paid` / `sent` are watermarks on the money that has left: `paid` is what
/// reached the driver, `sent` additionally includes payouts still in flight.
/// `earned` is the FIFO ladder — a running total over every credit the wallet
/// has ever received, oldest first. A credit is discharged once the ladder
/// reaches it, i.e. `cumulative <= watermark`.
///
/// `payout_reversal` rows are excluded from the ladder deliberately: a reversal
/// is money coming back, not money earned, and counting it would advance the
/// ladder past credits nobody was ever paid.
///
/// The comparison is `<=` on the *running total including this row*, so a
/// partially-covered credit reads as unpaid. That errs toward the driver.
const CLASSIFY_SQL: &str = r#"
WITH paid AS (
    SELECT COALESCE(SUM(amount), 0) AS total
      FROM driver_payouts
     WHERE driver_id = $1
       AND state = 'paid'
),
sent AS (
    SELECT COALESCE(SUM(amount), 0) AS total
      FROM driver_payouts
     WHERE driver_id = $1
       AND state IN ('paid', 'requested', 'acked')
),
earned AS (
    SELECT reference,
           reference_id,
           SUM(amount) OVER (ORDER BY created_at, id) AS cumulative
      FROM wallet_transactions
     WHERE driver_id = $1
       AND amount > 0
       AND reference <> 'payout_reversal'
)
SELECT
    pfc.ride_id                                  AS ride_id,
    pfc.amount                                   AS discount,
    COALESCE(r.original_fare, r.fare)            AS fare,
    COALESCE(r.currency, 'KES')                  AS currency,
    pfc.created_at                               AS created_at,
    rr.estimated_distance                        AS estimated_distance,
    rr.estimated_duration                        AS estimated_duration,
    tl.ward                                      AS to_ward,
    tl.city                                      AS to_city,
    CASE
      WHEN pfc.settlement_state <> 'credited_to_wallet'
           THEN 'settled_off_bill'
      WHEN e.cumulative IS NULL
           THEN 'awaiting_payout'
      WHEN e.cumulative <= (SELECT total FROM paid)
           THEN 'paid_out'
      WHEN e.cumulative <= (SELECT total FROM sent)
           THEN 'in_transit'
      ELSE 'awaiting_payout'
    END                                          AS status
  FROM platform_funded_credits pfc
  LEFT JOIN earned e          ON e.reference_id = pfc.ride_id
                             AND e.reference    = 'promotion_credit'
  LEFT JOIN ride r            ON r.id  = pfc.ride_id
  LEFT JOIN ride_requests rr  ON rr.id = pfc.ride_id
  LEFT JOIN location tl       ON tl.id = rr.to_location_id
 WHERE pfc.driver_id = $1
 ORDER BY pfc.created_at DESC, pfc.id DESC
 LIMIT $2
"#;

pub trait DriverCreditQueries {
    /// The driver's discounted rides, newest first, each carrying whether its
    /// platform share has reached them yet — plus counts over the whole set,
    /// not just the requested page.
    fn get_discounted_rides(
        &self,
        driver_id: &str,
        limit: u64,
        offset: u64,
    ) -> impl std::future::Future<
        Output = Result<DiscountedRidesReport, AppError>,
    > + Send;
}

impl DriverCreditQueries for Database {
    async fn get_discounted_rides(
        &self,
        driver_id: &str,
        limit: u64,
        offset: u64,
    ) -> Result<DiscountedRidesReport, AppError> {
        let rows =
            ClassifiedRow::find_by_statement(Statement::from_sql_and_values(
                DbBackend::Postgres,
                CLASSIFY_SQL,
                [
                    Value::String(Some(Box::new(driver_id.to_string()))),
                    Value::BigInt(Some(MAX_CLASSIFIED_ROWS as i64)),
                ],
            ))
            .all(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let rides: Vec<DiscountedRide> = rows
            .into_iter()
            .map(|row| DiscountedRide {
                ride_id: row.ride_id,
                // A discounted ride always has `original_fare`, but the join is
                // LEFT and settlement could in principle be racing us, so fall
                // back to the discount rather than inventing a fare.
                fare: row.fare.unwrap_or(Decimal::from(row.discount)),
                discount: Decimal::from(row.discount),
                currency: row.currency,
                created_at: row.created_at,
                estimated_distance: row.estimated_distance,
                estimated_duration: row.estimated_duration,
                to_ward: row.to_ward,
                to_city: row.to_city,
                status: CreditStatus::from_sql(&row.status),
            })
            .collect();

        let summary = summarize(&rides);

        // Page from the classified set: the summary above already covers
        // everything, so slicing here cannot make the count disagree with it.
        let start = (offset as usize).min(rides.len());
        let end = start.saturating_add(limit as usize).min(rides.len());
        let page = rides[start..end].to_vec();

        Ok(DiscountedRidesReport {
            summary,
            rides: page,
        })
    }
}

/// Counts and outstanding total over the whole classified set.
fn summarize(rides: &[DiscountedRide]) -> DiscountedRidesSummary {
    let count = |status: CreditStatus| {
        rides.iter().filter(|r| r.status == status).count() as i64
    };

    DiscountedRidesSummary {
        total_rides: rides.len() as i64,
        awaiting_payout: count(CreditStatus::AwaitingPayout),
        in_transit: count(CreditStatus::InTransit),
        paid_out: count(CreditStatus::PaidOut),
        total_discount: rides
            .iter()
            .filter(|r| r.status.is_outstanding())
            .map(|r| r.discount)
            .sum(),
        currency: "KES",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ride(discount: i64, status: CreditStatus) -> DiscountedRide {
        DiscountedRide {
            ride_id: "01JRIDE".to_string(),
            fare: Decimal::from(400),
            discount: Decimal::from(discount),
            currency: "KES".to_string(),
            created_at: chrono::Utc::now().fixed_offset(),
            estimated_distance: None,
            estimated_duration: None,
            to_ward: None,
            to_city: None,
            status,
        }
    }

    #[test]
    fn an_empty_history_summarises_to_zero() {
        let summary = summarize(&[]);
        assert_eq!(summary.total_rides, 0);
        assert_eq!(summary.awaiting_payout, 0);
        assert_eq!(summary.total_discount, Decimal::ZERO);
    }

    /// The headline count is what Sitwego still holds, not what it has ever
    /// owed — a driver who has withdrawn everything should see zero.
    #[test]
    fn withdrawn_rides_leave_the_count_but_stay_in_the_history() {
        let summary = summarize(&[
            ride(50, CreditStatus::PaidOut),
            ride(75, CreditStatus::PaidOut),
            ride(40, CreditStatus::AwaitingPayout),
        ]);

        assert_eq!(summary.total_rides, 3);
        assert_eq!(summary.awaiting_payout, 1);
        assert_eq!(summary.paid_out, 2);
        assert_eq!(summary.total_discount, Decimal::from(40));
    }

    /// Money inside an unresolved payout has left the wallet but has not
    /// reached the driver, so it is still owed.
    #[test]
    fn money_in_flight_is_still_owed() {
        let summary = summarize(&[
            ride(50, CreditStatus::InTransit),
            ride(40, CreditStatus::AwaitingPayout),
        ]);

        assert_eq!(summary.in_transit, 1);
        assert_eq!(summary.awaiting_payout, 1);
        assert_eq!(summary.total_discount, Decimal::from(90));
    }

    /// A credit netted off an old subscription bill was discharged, badly, but
    /// discharged. It must not be counted as outstanding or the driver is
    /// promised money twice.
    #[test]
    fn a_legacy_bill_credit_is_not_outstanding() {
        let summary = summarize(&[
            ride(50, CreditStatus::SettledOffBill),
            ride(40, CreditStatus::AwaitingPayout),
        ]);

        assert_eq!(summary.total_rides, 2);
        assert_eq!(summary.awaiting_payout, 1);
        assert_eq!(summary.total_discount, Decimal::from(40));
    }

    #[test]
    fn unknown_status_strings_read_as_still_owed() {
        // Erring toward "we owe you" is the safe direction for a value we do
        // not recognise.
        assert_eq!(
            CreditStatus::from_sql("something_new"),
            CreditStatus::AwaitingPayout
        );
        assert_eq!(CreditStatus::from_sql("paid_out"), CreditStatus::PaidOut);
        assert_eq!(
            CreditStatus::from_sql("in_transit"),
            CreditStatus::InTransit
        );
        assert_eq!(
            CreditStatus::from_sql("settled_off_bill"),
            CreditStatus::SettledOffBill
        );
    }
}
