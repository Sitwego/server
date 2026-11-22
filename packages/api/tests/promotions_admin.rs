//! Admin-plane integration tests.
//!
//! The rule under test throughout: an activated campaign's terms are frozen.
//! Live campaigns have riders holding quotes and reservations holding budget
//! against their current rules, so editing those rules underneath them would
//! retroactively change what was agreed.

mod common;

use api::promotions::eligibility::RideContext;
use api::queries::promotions::{PromotionQueries, ReservationRequest};
use api::queries::promotions_admin::{
    CreatePromotion, PromotionAdminQueries, UpdatePromotion,
};
use api::schemas::promotion_redemptions::ReleaseReason;
use api::schemas::promotions::{
    PromotionChannel, PromotionDiscountType, PromotionStatus,
};
use api::schemas::promotions_audit;
use common::{connect, seed_rider};
use redis_store::r_types::AppError;
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};
use utils::gen_strings::ulid_string;

/// A REAL admin id shape: admin users live in the BFF's Supabase, so this is a
/// 36-char UUID, not one of our 26-char ULIDs.
///
/// This is not incidental detail. These tests originally used `"admin-jane"`,
/// which fit the old VARCHAR(26) `created_by` column and so passed happily
/// while every create from the actual dashboard failed with `value too long
/// for type character varying(26)`. A fixture that is shorter than production
/// data tests nothing about width.
const ACTOR: &str = "980a2509-38f7-40a9-9b9c-795379474be4";
/// Two more admins, for asserting the audit trail names the right one.
const ACTOR_EDITOR: &str = "1c8f4d2e-77b1-42aa-8c3d-0e5b6a9f1122";
const ACTOR_ACTIVATOR: &str = "3f7a1b90-5c62-4d18-9e04-b8d2c6e73a55";
const PICKUP: (f64, f64) = (-1.286389, 36.817223);

fn new_campaign() -> CreatePromotion {
    let now = chrono::Utc::now().fixed_offset();
    CreatePromotion {
        code: None,
        name: "Test campaign".to_string(),
        description: Some("KES 50 off".to_string()),
        discount_type: PromotionDiscountType::FixedAmount,
        value: 50,
        max_discount: None,
        min_fare: 0,
        ride_types: vec![],
        valid_from: now - chrono::Duration::hours(1),
        valid_until: now + chrono::Duration::days(30),
        max_total_redemptions: None,
        max_per_rider: 1,
        first_ride_only: false,
        budget_cap: Some(10_000),
        auto_apply: false,
        channel: PromotionChannel::SitwegoApp,
        geo_scope_polygon: None,
    }
}

/// A hand-picked code that will not collide with another test's.
///
/// Every test in this file shares one database, so a literal `"LAUNCH"` would
/// make the suite order-dependent the moment two tests wanted it. ULID
/// characters are Crockford base32 — uppercase letters and digits — so the
/// suffix is legal in a promotion code by construction.
fn picked_code(tag: &str) -> String {
    format!("{tag}-{}", &ulid_string()[14..])
}

#[tokio::test]
async fn an_operator_can_name_the_campaign_themselves() {
    let db = connect().await;
    let mut input = new_campaign();
    let code = picked_code("LAUNCH");
    input.code = Some(code.clone());

    let created = db.create_promotion(input, ACTOR).await.expect("create");
    assert_eq!(created.code, code);

    // The whole point: a rider typing it finds the campaign. A code stored in
    // a shape the lookup cannot reach is a campaign nobody can redeem.
    let found =
        db.find_promotion_by_code(&code).await.expect("lookup").expect("found");
    assert_eq!(found.id, created.id);
}

#[tokio::test]
async fn a_code_typed_in_lower_case_is_stored_the_way_riders_will_send_it() {
    let db = connect().await;
    let code = picked_code("SWG-SCLR");
    let mut input = new_campaign();
    input.code = Some(format!("  {}  ", code.to_lowercase()));

    let created = db.create_promotion(input, ACTOR).await.expect("create");
    assert_eq!(created.code, code, "stored uppercase and trimmed");
    assert!(
        db.find_promotion_by_code(&code).await.expect("lookup").is_some(),
        "the normalised form is the one the rider path looks up"
    );
}

#[tokio::test]
async fn a_code_another_campaign_holds_is_refused_with_a_sentence() {
    let db = connect().await;
    let code = picked_code("TAKEN");
    let mut first = new_campaign();
    first.code = Some(code.clone());
    db.create_promotion(first, ACTOR).await.expect("first create");

    let mut second = new_campaign();
    second.code = Some(code.clone());
    let err = db
        .create_promotion(second, ACTOR)
        .await
        .expect_err("a duplicate code must be refused");

    // The variant, not the message. This is the actual defect being fixed: the
    // collision used to arrive as a DatabaseError, which renders as a 500 whose
    // body is the literal string "Database error" — the admin is told nothing.
    assert!(
        matches!(err, AppError::ValidationError(_)),
        "a taken code is the operator's mistake, not a server fault: {err:?}"
    );
    assert!(format!("{err}").contains(&code), "the error names the code");
}

#[tokio::test]
async fn a_code_differing_only_in_case_is_the_same_code() {
    let db = connect().await;
    let code = picked_code("CASE");
    let mut first = new_campaign();
    first.code = Some(code.clone());
    db.create_promotion(first, ACTOR).await.expect("first create");

    let mut second = new_campaign();
    second.code = Some(code.to_lowercase());
    let err = db
        .create_promotion(second, ACTOR)
        .await
        .expect_err("case cannot create a second campaign shadowing the first");
    assert!(matches!(err, AppError::ValidationError(_)), "{err:?}");
}

#[tokio::test]
async fn a_malformed_code_is_refused_before_anything_is_written() {
    let db = connect().await;

    for bad in ["@LAUNCH", "RIDE_50", "SWG SCLR", "AB", "-LAUNCH", "SWG-"] {
        let mut input = new_campaign();
        input.code = Some(bad.to_string());
        let err = match db.create_promotion(input, ACTOR).await {
            Err(err) => err,
            Ok(created) => panic!("{bad} was accepted as {}", created.code),
        };
        assert!(
            matches!(err, AppError::ValidationError(_)),
            "{bad} must be refused as a validation error, got {err:?}"
        );
        // Scoped to this code rather than a table count: the suite runs its
        // tests concurrently against one database, so a global count is a race
        // and would fail for reasons that have nothing to do with the code.
        assert!(
            db.find_promotion_by_code(bad).await.expect("lookup").is_none(),
            "{bad} was refused but left a row behind"
        );
    }
}

#[tokio::test]
async fn campaigns_are_created_as_drafts_with_a_generated_code() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");

    // Never live on creation — activation has to be a deliberate second act.
    assert_eq!(created.status, PromotionStatus::Draft);
    assert_eq!(created.budget_spent, 0);
    assert_eq!(created.created_by, ACTOR);
    assert!(created.code.starts_with("SWG-"));
    // Unambiguous alphabet, so a code read off a poster is typeable.
    assert!(!created.code[4..].contains(['0', 'O', '1', 'I', 'L']));
    // v1 never stacks.
    assert!(!created.stackable);
}

#[tokio::test]
async fn a_percentage_campaign_without_a_cap_is_refused_with_an_explanation() {
    let db = connect().await;
    let mut input = new_campaign();
    input.discount_type = PromotionDiscountType::Percentage;
    input.value = 2_500;
    input.max_discount = None;

    let err = db
        .create_promotion(input, ACTOR)
        .await
        .expect_err("uncapped percentage must be refused");
    // The operator should get a sentence, not a constraint-violation string.
    assert!(
        format!("{err}").contains("max_discount"),
        "unhelpful error: {err}"
    );
}

#[tokio::test]
async fn an_inverted_validity_window_is_refused() {
    let db = connect().await;
    let mut input = new_campaign();
    input.valid_until = input.valid_from - chrono::Duration::days(1);
    assert!(db.create_promotion(input, ACTOR).await.is_err());
}

#[tokio::test]
async fn draft_campaigns_are_freely_editable() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");

    let updated = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                value: Some(75),
                min_fare: Some(200),
                name: Some("Renamed".to_string()),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect("update draft");

    assert_eq!(updated.value, 75);
    assert_eq!(updated.min_fare, 200);
    assert_eq!(updated.name, "Renamed");
}

/// `created_at` is when the campaign was created and nothing may move it. It
/// is what `list_promotions` orders by, and what this row reports as its
/// creation date to the admin API and into every audit before/after state.
///
/// Topping up a live campaign's budget is the one edit the runbook actively
/// recommends, which is precisely why an update must not rewrite it.
#[tokio::test]
async fn editing_a_campaign_never_moves_when_it_was_created() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    let opened = created.created_at;

    let renamed = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some(picked_code("AGED")),
                budget_cap: Some(50_000),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect("edit draft");
    assert_eq!(
        renamed.created_at, opened,
        "an edit moved the creation date"
    );
    assert!(
        renamed.updated_at >= opened,
        "updated_at is what should move"
    );

    // Status changes go through a different ActiveModel, built the same way.
    let activated = db
        .set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");
    assert_eq!(
        activated.created_at, opened,
        "activating moved the creation date"
    );
}

#[tokio::test]
async fn a_draft_can_be_renamed_because_a_typo_is_otherwise_permanent() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    let generated = created.code.clone();

    let code = picked_code("SWG-SCLR");
    let updated = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some(code.clone()),
                ..Default::default()
            },
            ACTOR_EDITOR,
        )
        .await
        .expect("rename draft");

    assert_eq!(updated.code, code);
    // The old code is released, not merely shadowed — there is no delete
    // endpoint, so if a rename left the previous code occupied a mistyped
    // campaign would burn that code forever, which is the reason this exists.
    assert!(
        db.find_promotion_by_code(&generated).await.expect("lookup").is_none(),
        "the code the campaign gave up should be free again"
    );

    let audit = promotions_audit::Entity::find()
        .filter(promotions_audit::Column::PromotionId.eq(&created.id))
        .filter(promotions_audit::Column::Action.eq("promotion.update"))
        .all(db.conn())
        .await
        .expect("audit rows");
    assert_eq!(audit.len(), 1, "the rename is on the record");
    assert_eq!(audit[0].actor, ACTOR_EDITOR);
}

#[tokio::test]
async fn resaving_a_campaigns_own_code_is_not_a_conflict() {
    let db = connect().await;
    let code = picked_code("RESAVE");
    let mut input = new_campaign();
    input.code = Some(code.clone());
    let created = db.create_promotion(input, ACTOR).await.expect("create");

    // An admin re-submitting an unchanged form must not be told the campaign
    // has taken its own code.
    let updated = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some(code.to_lowercase()),
                name: Some("Renamed".to_string()),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect("resaving the same code is a no-op");
    assert_eq!(updated.code, code);
    assert_eq!(updated.name, "Renamed");
}

#[tokio::test]
async fn an_activated_campaigns_code_cannot_be_changed() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");

    // Once live the code is on posters and in riders' hands. Moving it would
    // silently invalidate every one of them.
    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some(picked_code("TOOLATE")),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("a live campaign's code is frozen");
    assert!(format!("{err}").contains("frozen"), "unclear error: {err}");

    let reloaded = common::promotion(&db, &created.id).await;
    assert_eq!(reloaded.code, created.code, "nothing moved");
}

#[tokio::test]
async fn a_draft_cannot_be_renamed_onto_a_code_someone_else_holds() {
    let db = connect().await;
    let code = picked_code("HELD");
    let mut held = new_campaign();
    held.code = Some(code.clone());
    db.create_promotion(held, ACTOR).await.expect("create holder");

    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some(code.clone()),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("renaming onto a taken code must be refused");

    assert!(matches!(err, AppError::ValidationError(_)), "{err:?}");
    assert!(format!("{err}").contains(&code));
}

#[tokio::test]
async fn a_draft_cannot_be_renamed_to_something_unreadable() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");

    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                code: Some("@LAUNCH".to_string()),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("the rename path validates like the create path");
    assert!(matches!(err, AppError::ValidationError(_)), "{err:?}");
}

#[tokio::test]
async fn an_activated_campaigns_rules_are_frozen() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");

    // Changing the discount underneath riders who were already quoted it.
    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                value: Some(500),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("a live campaign's rules must be frozen");
    assert!(format!("{err}").contains("frozen"), "unclear error: {err}");

    // Same for the window.
    assert!(
        db.update_promotion(
            &created.id,
            UpdatePromotion {
                valid_until: Some(
                    chrono::Utc::now().fixed_offset()
                        + chrono::Duration::days(90)
                ),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .is_err()
    );

    // The rules really are unchanged.
    let reloaded =
        db.get_promotion(&created.id).await.expect("load").expect("exists");
    assert_eq!(reloaded.value, 50);
}

#[tokio::test]
async fn a_live_budget_can_be_raised_but_never_lowered() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");

    // Topping up a running campaign is the one safe live change.
    let raised = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                budget_cap: Some(20_000),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect("raising the cap must be allowed");
    assert_eq!(raised.budget_cap, Some(20_000));

    // Lowering it would strand reservations already counted against it.
    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                budget_cap: Some(5_000),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("lowering a live cap must be refused");
    assert!(format!("{err}").contains("raised"), "unclear error: {err}");
}

#[tokio::test]
async fn a_budget_cap_cannot_drop_below_committed_spend() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");

    let rider = seed_rider(&db).await;
    db.reserve_promotion(ReservationRequest {
        promotion_id: created.id.clone(),
        rider_id: rider,
        ride_id: utils::gen_strings::ulid_string(),
        ride: RideContext {
            ride_type: "Swift".to_string(),
            estimated_fare: 400,
            channel: PromotionChannel::SitwegoApp,
            geo_ok: true,
        },
        pickup: PICKUP,
        phone_hash: None,
        device_id: None,
    })
    .await
    .expect("reserve");

    // 50 is now committed; a cap of 10 would put the campaign instantly over
    // budget and orphan a live reservation.
    let err = db
        .update_promotion(
            &created.id,
            UpdatePromotion {
                budget_cap: Some(10),
                ..Default::default()
            },
            ACTOR,
        )
        .await
        .expect_err("cap below committed spend must be refused");
    assert!(
        format!("{err}").contains("committed"),
        "unclear error: {err}"
    );
}

#[tokio::test]
async fn system_owned_statuses_cannot_be_set_by_hand() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");

    // `exhausted` and `expired` are consequences of the counters and the
    // clock; setting them by hand would make status and counters disagree.
    for status in [PromotionStatus::Exhausted, PromotionStatus::Expired] {
        assert!(
            db.set_promotion_status(&created.id, status, ACTOR).await.is_err(),
            "{status:?} must not be settable by an operator"
        );
    }
}

#[tokio::test]
async fn a_campaign_whose_window_has_closed_cannot_be_activated() {
    let db = connect().await;
    let now = chrono::Utc::now().fixed_offset();
    let mut input = new_campaign();
    input.valid_from = now - chrono::Duration::days(10);
    input.valid_until = now - chrono::Duration::days(1);
    let created = db.create_promotion(input, ACTOR).await.expect("create");

    // Activating it would produce something that can never be redeemed.
    assert!(
        db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn pausing_takes_effect_for_the_next_booking() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");
    db.set_promotion_status(&created.id, PromotionStatus::Paused, ACTOR)
        .await
        .expect("pause");

    let rider = seed_rider(&db).await;
    let outcome = db
        .reserve_promotion(ReservationRequest {
            promotion_id: created.id.clone(),
            rider_id: rider,
            ride_id: utils::gen_strings::ulid_string(),
            ride: RideContext {
                ride_type: "Swift".to_string(),
                estimated_fare: 400,
                channel: PromotionChannel::SitwegoApp,
                geo_ok: true,
            },
            pickup: PICKUP,
            phone_hash: None,
            device_id: None,
        })
        .await
        .expect("reserve");

    assert!(
        matches!(
            outcome,
            api::queries::promotions::ReservationOutcome::Rejected(_)
        ),
        "a paused campaign must stop redeeming immediately, got {outcome:?}"
    );
}

#[tokio::test]
async fn every_mutation_is_audited_with_its_actor() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.update_promotion(
        &created.id,
        UpdatePromotion {
            name: Some("Edited".to_string()),
            ..Default::default()
        },
        ACTOR_EDITOR,
    )
    .await
    .expect("update");
    db.set_promotion_status(
        &created.id,
        PromotionStatus::Active,
        ACTOR_ACTIVATOR,
    )
    .await
    .expect("activate");

    let audit = promotions_audit::Entity::find()
        .filter(promotions_audit::Column::PromotionId.eq(created.id.clone()))
        .all(db.conn())
        .await
        .expect("load audit");

    let actions: Vec<_> = audit.iter().map(|a| a.action.as_str()).collect();
    assert!(actions.contains(&"promotion.create"));
    assert!(actions.contains(&"promotion.update"));
    assert!(actions.contains(&"promotion.activate"));

    // "Who activated this campaign" must be answerable from our own data —
    // the BFF's log lives in a different database.
    let activation = audit
        .iter()
        .find(|a| a.action == "promotion.activate")
        .expect("activation audited");
    assert_eq!(activation.actor, ACTOR_ACTIVATOR);
    assert!(activation.before_state.is_some(), "before-state recorded");
    assert!(activation.after_state.is_some(), "after-state recorded");

    // A create has no prior state.
    let creation = audit
        .iter()
        .find(|a| a.action == "promotion.create")
        .expect("creation audited");
    assert!(creation.before_state.is_none());
    assert_eq!(creation.actor, ACTOR);
}

#[tokio::test]
async fn metrics_report_burn_rate_and_redemption_states() {
    let db = connect().await;
    let created =
        db.create_promotion(new_campaign(), ACTOR).await.expect("create");
    db.set_promotion_status(&created.id, PromotionStatus::Active, ACTOR)
        .await
        .expect("activate");

    // Three reservations; one of them released.
    let mut ride_ids = Vec::new();
    for _ in 0..3 {
        let rider = seed_rider(&db).await;
        let ride_id = utils::gen_strings::ulid_string();
        ride_ids.push(ride_id.clone());
        db.reserve_promotion(ReservationRequest {
            promotion_id: created.id.clone(),
            rider_id: rider,
            ride_id,
            ride: RideContext {
                ride_type: "Swift".to_string(),
                estimated_fare: 400,
                channel: PromotionChannel::SitwegoApp,
                geo_ok: true,
            },
            pickup: PICKUP,
            phone_hash: None,
            device_id: None,
        })
        .await
        .expect("reserve");
    }
    db.release_redemption(&ride_ids[0], ReleaseReason::RideCancelledRider)
        .await
        .expect("release");

    let metrics = db
        .promotion_metrics(&created.id)
        .await
        .expect("metrics")
        .expect("campaign exists");

    assert_eq!(metrics.reserved, 2);
    assert_eq!(metrics.released, 1);
    assert_eq!(metrics.applied, 0);
    assert_eq!(metrics.budget_spent, 100, "released budget came back");
    assert_eq!(metrics.budget_cap, Some(10_000));
    assert!(
        metrics.daily_burn_rate > 0.0,
        "a campaign with spend must report a burn rate"
    );
    assert!(
        metrics.projected_exhaustion.is_some(),
        "a capped campaign with spend should project an exhaustion date"
    );
    assert!(!metrics.daily_redemptions.is_empty());
}

#[tokio::test]
async fn an_uncapped_campaign_projects_no_exhaustion() {
    let db = connect().await;
    let mut input = new_campaign();
    input.budget_cap = None;
    let created = db.create_promotion(input, ACTOR).await.expect("create");

    let metrics = db
        .promotion_metrics(&created.id)
        .await
        .expect("metrics")
        .expect("exists");
    // Nothing to run out of.
    assert!(metrics.projected_exhaustion.is_none());
    assert_eq!(metrics.budget_cap, None);
}
