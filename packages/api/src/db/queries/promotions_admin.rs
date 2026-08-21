//! Admin-plane operations on promotions.
//!
//! The rule that shapes this module: **once a campaign is activated its rules
//! are frozen.** A live campaign has riders who were quoted a discount and
//! reservations already holding budget against its terms; editing the discount
//! type or the window underneath them would retroactively change what those
//! bookings agreed to. So editing is confined to `draft`, and afterwards only
//! `status` and an *upward* `budget_cap` revision are permitted.

use chrono::Utc;
use db_store::Database;
use redis_store::r_types::AppError;
use sea_orm::{
    ActiveValue, DbBackend, EntityTrait, FromQueryResult, QueryOrder,
    QuerySelect, Statement, Value,
};
use serde::{Deserialize, Serialize};
use utils::{Result, gen_strings::ulid_string};

use crate::promotions::rules::parse_code;
use crate::queries::promotions::PromotionQueries;
use crate::schemas::promotions::{
    self, PromotionChannel, PromotionDiscountType, PromotionStatus,
};
use crate::schemas::promotions_audit;

/// Fields accepted when creating a campaign. Everything the discount math
/// needs; counters and status are server-controlled.
#[derive(Debug, Clone, Deserialize)]
pub struct CreatePromotion {
    /// Omitted, a code is generated.
    pub code: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub discount_type: PromotionDiscountType,
    pub value: i64,
    pub max_discount: Option<i64>,
    #[serde(default)]
    pub min_fare: i64,
    #[serde(default)]
    pub ride_types: Vec<String>,
    pub valid_from: chrono::DateTime<chrono::FixedOffset>,
    pub valid_until: chrono::DateTime<chrono::FixedOffset>,
    pub max_total_redemptions: Option<i32>,
    #[serde(default = "default_max_per_rider")]
    pub max_per_rider: i32,
    #[serde(default)]
    pub first_ride_only: bool,
    pub budget_cap: Option<i64>,
    #[serde(default)]
    pub auto_apply: bool,
    #[serde(default)]
    pub channel: PromotionChannel,
    /// GeoJSON polygon bounding the service area. Omitted, the campaign is
    /// city-wide.
    pub geo_scope_polygon: Option<serde_json::Value>,
}

fn default_max_per_rider() -> i32 {
    1
}

/// How many times to reroll a generated code before giving up.
///
/// The collision probability is 31⁻⁸ ≈ 10⁻¹², so this loop realistically never
/// runs twice. It exists because a collision would otherwise surface to the
/// operator as *"that code is taken"* naming a code they never chose, which is
/// a support ticket nobody can close.
const CODE_GENERATION_ATTEMPTS: usize = 5;

/// Whether a `DbErr` is Postgres `23505 unique_violation`.
///
/// On `promotions` the only unique constraints are the primary key and `code`
/// (plus the redundant `idx_promotions_code_upper` covering the same column),
/// and ids are freshly minted ULIDs — so a 23505 here can only mean the code.
///
/// Matched on SQLSTATE rather than by hunting for a constraint name in the
/// error text: the name is a schema detail that a future migration is free to
/// change, the SQLSTATE is in the standard.
fn is_duplicate_code(err: &sea_orm::DbErr) -> bool {
    err.sql_err().is_some_and(|e| {
        matches!(e, sea_orm::SqlErr::UniqueConstraintViolation(_))
    })
}

/// The sentence an operator sees when the code they picked is spoken for.
/// Shared by the pre-check and the constraint backstop so which one fired is
/// invisible from outside.
fn code_taken(code: &str) -> AppError {
    AppError::ValidationError(format!(
        "Promotion code {code} is already taken by another campaign"
    ))
}

/// A generated code no campaign currently holds.
async fn generate_unused_code(db: &Database) -> Result<String, AppError> {
    for _ in 0..CODE_GENERATION_ATTEMPTS {
        let code = crate::promotions::generate_promotion_code();
        if db.find_promotion_by_code(&code).await?.is_none() {
            return Ok(code);
        }
    }
    Err(AppError::InternalError(format!(
        "Could not generate an unused promotion code in \
         {CODE_GENERATION_ATTEMPTS} attempts"
    )))
}

/// Fields a draft campaign may be edited with. All optional — absent means
/// "leave alone".
#[derive(Debug, Clone, Default, Deserialize)]
pub struct UpdatePromotion {
    /// Rename the campaign's code. Draft only — a code that has been printed
    /// on anything is not a thing to move. There is no delete endpoint, so
    /// without this a typo'd hand-picked code would hold that code forever.
    pub code: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    pub discount_type: Option<PromotionDiscountType>,
    pub value: Option<i64>,
    pub max_discount: Option<i64>,
    pub min_fare: Option<i64>,
    pub ride_types: Option<Vec<String>>,
    pub valid_from: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub valid_until: Option<chrono::DateTime<chrono::FixedOffset>>,
    pub max_total_redemptions: Option<i32>,
    pub max_per_rider: Option<i32>,
    pub first_ride_only: Option<bool>,
    /// Also editable on a LIVE campaign, but only upward — see
    /// [`PromotionAdminQueries::update_promotion`].
    pub budget_cap: Option<i64>,
    pub auto_apply: Option<bool>,
}

/// Campaign performance for the admin dashboard.
#[derive(Debug, Clone, Serialize)]
pub struct PromotionMetrics {
    pub promotion_id: String,
    pub code: String,
    pub status: PromotionStatus,
    pub budget_cap: Option<i64>,
    pub budget_spent: i64,
    pub redemption_count: i32,
    pub reserved: i64,
    pub applied: i64,
    pub released: i64,
    /// Discount actually settled, i.e. money genuinely spent (as opposed to
    /// `budget_spent`, which also counts reservations still in flight).
    pub settled_discount: i64,
    /// Average KES of budget consumed per day since the campaign opened.
    pub daily_burn_rate: f64,
    /// When the budget is projected to run out at the current burn rate.
    /// `None` for an uncapped campaign or one with no spend yet.
    pub projected_exhaustion: Option<chrono::DateTime<chrono::FixedOffset>>,
    /// Redemptions per day, oldest first.
    pub daily_redemptions: Vec<DailyRedemptions>,
}

#[derive(Debug, Clone, Serialize, FromQueryResult)]
pub struct DailyRedemptions {
    pub day: chrono::NaiveDate,
    pub count: i64,
    pub discount: i64,
}

pub trait PromotionAdminQueries {
    /// Create a campaign in `draft`. Never live on creation: an operator has
    /// to look at it and activate it deliberately.
    fn create_promotion(
        &self,
        input: CreatePromotion,
        actor: &str,
    ) -> impl std::future::Future<Output = Result<promotions::Model, AppError>> + Send;

    /// Edit a campaign. Rules may only change while `draft`; after that the
    /// only permitted change is raising `budget_cap`.
    fn update_promotion(
        &self,
        promotion_id: &str,
        input: UpdatePromotion,
        actor: &str,
    ) -> impl std::future::Future<Output = Result<promotions::Model, AppError>> + Send;

    /// Move a campaign between `draft`/`active`/`paused`.
    fn set_promotion_status(
        &self,
        promotion_id: &str,
        status: PromotionStatus,
        actor: &str,
    ) -> impl std::future::Future<Output = Result<promotions::Model, AppError>> + Send;

    fn get_promotion(
        &self,
        promotion_id: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<promotions::Model>, AppError>,
    > + Send;

    fn list_promotions(
        &self,
        limit: u64,
        offset: u64,
    ) -> impl std::future::Future<
        Output = Result<Vec<promotions::Model>, AppError>,
    > + Send;

    fn promotion_metrics(
        &self,
        promotion_id: &str,
    ) -> impl std::future::Future<
        Output = Result<Option<PromotionMetrics>, AppError>,
    > + Send;

    /// Append an audit row. Called for every admin mutation.
    fn write_audit(
        &self,
        entry: AuditEntry<'_>,
    ) -> impl std::future::Future<Output = Result<(), AppError>> + Send;
}

/// One admin action, as recorded. Grouped into a struct rather than passed
/// positionally so a call site cannot silently swap `promotion_id` and
/// `redemption_id`, or `before` and `after`.
#[derive(Debug, Default)]
pub struct AuditEntry<'a> {
    pub actor: &'a str,
    /// Dotted action name, e.g. `promotion.activate`.
    pub action: &'a str,
    pub promotion_id: Option<&'a str>,
    pub redemption_id: Option<&'a str>,
    /// `None` for a create — there was no prior state.
    pub before: Option<serde_json::Value>,
    pub after: Option<serde_json::Value>,
    pub reason: Option<&'a str>,
}

impl<'a> AuditEntry<'a> {
    /// An action against a campaign.
    pub fn promotion(actor: &'a str, action: &'a str, id: &'a str) -> Self {
        Self {
            actor,
            action,
            promotion_id: Some(id),
            ..Default::default()
        }
    }

    pub fn with_states(
        mut self,
        before: Option<serde_json::Value>,
        after: Option<serde_json::Value>,
    ) -> Self {
        self.before = before;
        self.after = after;
        self
    }
}

impl PromotionAdminQueries for Database {
    async fn create_promotion(
        &self,
        input: CreatePromotion,
        actor: &str,
    ) -> Result<promotions::Model, AppError> {
        // A percentage campaign without a cap is refused here as well as by the
        // CHECK constraint, so the operator gets a sentence instead of a
        // constraint-violation string.
        if input.discount_type == PromotionDiscountType::Percentage
            && input.max_discount.is_none()
        {
            return Err(AppError::ValidationError(
                "A percentage promotion needs max_discount: without a cap, one \
                 anomalous fare can consume the whole budget"
                    .to_string(),
            ));
        }
        if input.valid_until <= input.valid_from {
            return Err(AppError::ValidationError(
                "valid_until must be after valid_from".to_string(),
            ));
        }
        if input.max_per_rider < 1 {
            return Err(AppError::ValidationError(
                "max_per_rider must be at least 1".to_string(),
            ));
        }

        // A hand-picked code is checked for shape here and for availability
        // just below; a generated one is rerolled until it is free. Either way
        // what comes out is a code no other campaign holds *as of this moment*
        // — the insert carries the real guarantee (see `is_duplicate_code`).
        let code = match input.code {
            Some(raw) => {
                let code = parse_code(&raw).map_err(|err| {
                    AppError::ValidationError(err.to_string())
                })?;
                if self.find_promotion_by_code(&code).await?.is_some() {
                    return Err(code_taken(&code));
                }
                code
            }
            None => generate_unused_code(self).await?,
        };

        let id = ulid_string();
        let now = Utc::now().fixed_offset();
        let code_for_error = code.clone();
        let model = promotions::ActiveModel {
            id: ActiveValue::Set(id.clone()),
            code: ActiveValue::Set(code),
            name: ActiveValue::Set(input.name),
            description: ActiveValue::Set(input.description),
            discount_type: ActiveValue::Set(input.discount_type),
            value: ActiveValue::Set(input.value),
            max_discount: ActiveValue::Set(input.max_discount),
            min_fare: ActiveValue::Set(input.min_fare),
            ride_types: ActiveValue::Set(input.ride_types),
            valid_from: ActiveValue::Set(input.valid_from),
            valid_until: ActiveValue::Set(input.valid_until),
            max_total_redemptions: ActiveValue::Set(
                input.max_total_redemptions,
            ),
            max_per_rider: ActiveValue::Set(input.max_per_rider),
            first_ride_only: ActiveValue::Set(input.first_ride_only),
            budget_cap: ActiveValue::Set(input.budget_cap),
            budget_spent: ActiveValue::Set(0),
            redemption_count: ActiveValue::Set(0),
            // Always draft: activation is a separate, deliberate act.
            status: ActiveValue::Set(PromotionStatus::Draft),
            auto_apply: ActiveValue::Set(input.auto_apply),
            stackable: ActiveValue::Set(false),
            channel: ActiveValue::Set(input.channel),
            created_by: ActiveValue::Set(actor.to_string()),
            created_at: ActiveValue::Set(now),
            updated_at: ActiveValue::Set(now),
        };

        let created = promotions::Entity::insert(model)
            .exec_with_returning(self.conn())
            .await
            .map_err(|err| {
                // The check above is a TOCTOU window: two admins submitting the
                // same code in the same instant both pass it, and one of the
                // two inserts then loses to the unique index. That is the
                // layer actually enforcing uniqueness — the pre-check only
                // exists to give the common case a sentence instead of a 500.
                if is_duplicate_code(&err) {
                    code_taken(&code_for_error)
                } else {
                    AppError::DatabaseError(err.to_string())
                }
            })?;

        // The geography column lives outside the entity, so it is written
        // separately when supplied.
        if let Some(geojson) = input.geo_scope_polygon {
            set_geo_scope(self, &created.id, &geojson).await?;
        }

        self.write_audit(
            AuditEntry::promotion(actor, "promotion.create", &created.id)
                .with_states(None, serde_json::to_value(&created).ok()),
        )
        .await?;

        Ok(created)
    }

    async fn update_promotion(
        &self,
        promotion_id: &str,
        input: UpdatePromotion,
        actor: &str,
    ) -> Result<promotions::Model, AppError> {
        let Some(current) = self.get_promotion(promotion_id).await? else {
            return Err(AppError::NotFound("Promotion not found".to_string()));
        };

        let before = serde_json::to_value(&current).ok();
        let is_draft = current.status == PromotionStatus::Draft;

        // A live campaign has riders holding quotes and reservations holding
        // budget under its current terms. The only safe change is more money.
        if !is_draft {
            let touches_rules = input.code.is_some()
                || input.name.is_some()
                || input.description.is_some()
                || input.discount_type.is_some()
                || input.value.is_some()
                || input.max_discount.is_some()
                || input.min_fare.is_some()
                || input.ride_types.is_some()
                || input.valid_from.is_some()
                || input.valid_until.is_some()
                || input.max_total_redemptions.is_some()
                || input.max_per_rider.is_some()
                || input.first_ride_only.is_some()
                || input.auto_apply.is_some();
            if touches_rules {
                return Err(AppError::ValidationError(
                    "An activated promotion's rules are frozen; only status \
                     and budget_cap can change. Create a new campaign instead."
                        .to_string(),
                ));
            }
        }

        if let Some(new_cap) = input.budget_cap {
            // Lowering the cap below what is already committed would put the
            // campaign instantly over budget and strand live reservations.
            if new_cap < current.budget_spent {
                return Err(AppError::ValidationError(format!(
                    "budget_cap cannot go below the {} already committed",
                    current.budget_spent
                )));
            }
            if !is_draft && current.budget_cap.is_some_and(|cap| new_cap < cap)
            {
                return Err(AppError::ValidationError(
                    "An activated promotion's budget_cap can only be raised"
                        .to_string(),
                ));
            }
        }

        let effective_type =
            input.discount_type.unwrap_or(current.discount_type);
        let effective_cap = input.max_discount.or(current.max_discount);
        if effective_type == PromotionDiscountType::Percentage
            && effective_cap.is_none()
        {
            return Err(AppError::ValidationError(
                "A percentage promotion needs max_discount".to_string(),
            ));
        }

        let valid_from = input.valid_from.unwrap_or(current.valid_from);
        let valid_until = input.valid_until.unwrap_or(current.valid_until);
        if valid_until <= valid_from {
            return Err(AppError::ValidationError(
                "valid_until must be after valid_from".to_string(),
            ));
        }

        let mut model = promotions::ActiveModel {
            id: ActiveValue::Unchanged(current.id.clone()),
            updated_at: ActiveValue::Set(Utc::now().fixed_offset()),
            ..Default::default()
        };
        // Kept for the error message if the update loses the same race
        // `create_promotion` guards against.
        let mut renamed_to = None;
        if let Some(raw) = input.code {
            let code = parse_code(&raw)
                .map_err(|err| AppError::ValidationError(err.to_string()))?;
            // Submitting the code the campaign already has is a no-op, not a
            // conflict — an admin re-saving an unchanged form must not be told
            // the campaign has taken its own code.
            if code != current.code {
                if self.find_promotion_by_code(&code).await?.is_some() {
                    return Err(code_taken(&code));
                }
                renamed_to = Some(code.clone());
                model.code = ActiveValue::Set(code);
            }
        }
        if let Some(v) = input.name {
            model.name = ActiveValue::Set(v);
        }
        if let Some(v) = input.description {
            model.description = ActiveValue::Set(Some(v));
        }
        if let Some(v) = input.discount_type {
            model.discount_type = ActiveValue::Set(v);
        }
        if let Some(v) = input.value {
            model.value = ActiveValue::Set(v);
        }
        if input.max_discount.is_some() {
            model.max_discount = ActiveValue::Set(input.max_discount);
        }
        if let Some(v) = input.min_fare {
            model.min_fare = ActiveValue::Set(v);
        }
        if let Some(v) = input.ride_types {
            model.ride_types = ActiveValue::Set(v);
        }
        if let Some(v) = input.valid_from {
            model.valid_from = ActiveValue::Set(v);
        }
        if let Some(v) = input.valid_until {
            model.valid_until = ActiveValue::Set(v);
        }
        if input.max_total_redemptions.is_some() {
            model.max_total_redemptions =
                ActiveValue::Set(input.max_total_redemptions);
        }
        if let Some(v) = input.max_per_rider {
            model.max_per_rider = ActiveValue::Set(v);
        }
        if let Some(v) = input.first_ride_only {
            model.first_ride_only = ActiveValue::Set(v);
        }
        if input.budget_cap.is_some() {
            model.budget_cap = ActiveValue::Set(input.budget_cap);
        }
        if let Some(v) = input.auto_apply {
            model.auto_apply = ActiveValue::Set(v);
        }

        let updated = promotions::Entity::update(model)
            .exec(self.conn())
            .await
            .map_err(|err| match renamed_to {
                Some(code) if is_duplicate_code(&err) => code_taken(&code),
                _ => AppError::DatabaseError(err.to_string()),
            })?;

        self.write_audit(
            AuditEntry::promotion(actor, "promotion.update", &updated.id)
                .with_states(before, serde_json::to_value(&updated).ok()),
        )
        .await?;

        Ok(updated)
    }

    async fn set_promotion_status(
        &self,
        promotion_id: &str,
        status: PromotionStatus,
        actor: &str,
    ) -> Result<promotions::Model, AppError> {
        let Some(current) = self.get_promotion(promotion_id).await? else {
            return Err(AppError::NotFound("Promotion not found".to_string()));
        };

        // `expired` and `exhausted` are consequences, not decisions — they are
        // set by the system when a window closes or a cap is hit. Letting an
        // operator set them by hand would make the campaign's own counters
        // disagree with its status.
        if !matches!(
            status,
            PromotionStatus::Draft
                | PromotionStatus::Active
                | PromotionStatus::Paused
        ) {
            return Err(AppError::ValidationError(
                "Only draft, active and paused can be set by hand; expired \
                 and exhausted are set by the system"
                    .to_string(),
            ));
        }

        // Activating a campaign whose window has already closed would create
        // something that can never be redeemed.
        if status == PromotionStatus::Active
            && current.valid_until <= Utc::now().fixed_offset()
        {
            return Err(AppError::ValidationError(
                "Cannot activate a promotion whose validity window has closed"
                    .to_string(),
            ));
        }

        let before = serde_json::to_value(&current).ok();
        let updated = promotions::Entity::update(promotions::ActiveModel {
            id: ActiveValue::Unchanged(current.id.clone()),
            status: ActiveValue::Set(status),
            updated_at: ActiveValue::Set(Utc::now().fixed_offset()),
            ..Default::default()
        })
        .exec(self.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        let action = match status {
            PromotionStatus::Active => "promotion.activate",
            PromotionStatus::Paused => "promotion.pause",
            _ => "promotion.status",
        };
        self.write_audit(
            AuditEntry::promotion(actor, action, &updated.id)
                .with_states(before, serde_json::to_value(&updated).ok()),
        )
        .await?;

        Ok(updated)
    }

    async fn get_promotion(
        &self,
        promotion_id: &str,
    ) -> Result<Option<promotions::Model>, AppError> {
        promotions::Entity::find_by_id(promotion_id)
            .one(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }

    async fn list_promotions(
        &self,
        limit: u64,
        offset: u64,
    ) -> Result<Vec<promotions::Model>, AppError> {
        promotions::Entity::find()
            .order_by_desc(promotions::Column::CreatedAt)
            .limit(limit)
            .offset(offset)
            .all(self.conn())
            .await
            .map_err(|err| AppError::DatabaseError(err.to_string()))
    }

    async fn promotion_metrics(
        &self,
        promotion_id: &str,
    ) -> Result<Option<PromotionMetrics>, AppError> {
        let Some(promo) = self.get_promotion(promotion_id).await? else {
            return Ok(None);
        };

        #[derive(Debug, FromQueryResult)]
        struct StateTotals {
            reserved: i64,
            applied: i64,
            released: i64,
            settled_discount: i64,
        }

        let totals = StateTotals::find_by_statement(
            Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"
                SELECT
                    COUNT(*) FILTER (WHERE state = 'reserved')::bigint AS reserved,
                    COUNT(*) FILTER (WHERE state = 'applied')::bigint  AS applied,
                    COUNT(*) FILTER (WHERE state = 'released')::bigint AS released,
                    COALESCE(SUM(final_discount) FILTER (WHERE state = 'applied'), 0)::bigint
                        AS settled_discount
                FROM promotion_redemptions
                WHERE promotion_id = $1
                "#,
                vec![Value::String(Some(Box::new(promotion_id.to_string())))],
            ),
        )
        .one(self.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?
        .unwrap_or(StateTotals {
            reserved: 0,
            applied: 0,
            released: 0,
            settled_discount: 0,
        });

        let daily_redemptions = DailyRedemptions::find_by_statement(
            Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"
                SELECT
                    reserved_at::date AS day,
                    COUNT(*)::bigint AS count,
                    COALESCE(SUM(
                        CASE state
                            WHEN 'applied' THEN COALESCE(final_discount, estimated_discount)
                            WHEN 'reserved' THEN estimated_discount
                            ELSE 0
                        END
                    ), 0)::bigint AS discount
                FROM promotion_redemptions
                WHERE promotion_id = $1
                GROUP BY day
                ORDER BY day
                "#,
                vec![Value::String(Some(Box::new(promotion_id.to_string())))],
            ),
        )
        .all(self.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;

        // Burn rate is measured from when the campaign opened, not from its
        // first redemption: a campaign nobody uses is burning zero, and that is
        // the useful signal.
        let now = Utc::now().fixed_offset();
        let elapsed_days =
            (now - promo.valid_from).num_seconds() as f64 / 86_400.0;
        let daily_burn_rate = if elapsed_days > 0.0 {
            promo.budget_spent as f64 / elapsed_days
        } else {
            0.0
        };

        // Only meaningful with a cap AND actual spend; otherwise there is
        // nothing to run out of, or no rate to project from.
        let projected_exhaustion = promo.budget_cap.and_then(|cap| {
            if daily_burn_rate <= 0.0 {
                return None;
            }
            let remaining = (cap - promo.budget_spent).max(0) as f64;
            let days_left = remaining / daily_burn_rate;
            chrono::Duration::try_seconds((days_left * 86_400.0) as i64)
                .map(|d| now + d)
        });

        Ok(Some(PromotionMetrics {
            promotion_id: promo.id.clone(),
            code: promo.code.clone(),
            status: promo.status,
            budget_cap: promo.budget_cap,
            budget_spent: promo.budget_spent,
            redemption_count: promo.redemption_count,
            reserved: totals.reserved,
            applied: totals.applied,
            released: totals.released,
            settled_discount: totals.settled_discount,
            daily_burn_rate,
            projected_exhaustion,
            daily_redemptions,
        }))
    }

    async fn write_audit(&self, entry: AuditEntry<'_>) -> Result<(), AppError> {
        promotions_audit::Entity::insert(promotions_audit::ActiveModel {
            id: ActiveValue::Set(ulid_string()),
            actor: ActiveValue::Set(entry.actor.to_string()),
            action: ActiveValue::Set(entry.action.to_string()),
            promotion_id: ActiveValue::Set(
                entry.promotion_id.map(str::to_string),
            ),
            redemption_id: ActiveValue::Set(
                entry.redemption_id.map(str::to_string),
            ),
            before_state: ActiveValue::Set(entry.before),
            after_state: ActiveValue::Set(entry.after),
            reason: ActiveValue::Set(entry.reason.map(str::to_string)),
            created_at: ActiveValue::Set(Utc::now().fixed_offset()),
        })
        .exec(self.conn())
        .await
        .map_err(|err| AppError::DatabaseError(err.to_string()))?;
        Ok(())
    }
}

/// Writes the PostGIS service-area polygon from GeoJSON. Separate from the
/// entity write because the geography column is not part of the SeaORM model.
async fn set_geo_scope(
    db: &Database,
    promotion_id: &str,
    geojson: &serde_json::Value,
) -> Result<(), AppError> {
    use sea_orm::ConnectionTrait;

    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE promotions
               SET geo_scope_polygon = ST_GeomFromGeoJSON($2)::geography
             WHERE id = $1
            "#,
            vec![
                Value::String(Some(Box::new(promotion_id.to_string()))),
                Value::String(Some(Box::new(geojson.to_string()))),
            ],
        ))
        .await
        .map_err(|err| {
            AppError::ValidationError(format!(
                "Invalid geo_scope_polygon GeoJSON: {err}"
            ))
        })?;
    Ok(())
}
