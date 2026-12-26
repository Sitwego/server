//! Driver Standby: who turns it on and off, and where a push token belongs.
//! Goes through the handlers. Needs a migrated Postgres (`TEST_DATABASE_URL`)
//! and a Redis (`TEST_REDIS_PORT`).

mod common;

use std::sync::Arc;
use std::time::Duration;

use api::APIContext;
use api::api::driver::{go_offline, go_online};
use api::api::profile::update_device_info;
use api::api::{captain, driver_standby};
use api::online_time::SessionEnd;
use api::queries::drivers::DriverQueries;
use api::queries::online_tracking::{At, OnlineTrackingQueries};
use api::queries::standby::{self as store, AreaInput, PushState, SaveArea};
use axum::extract::Query;
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::{Extension, Json};
use chrono::Utc;
use common::{run, seed_driver, test_context};
use sea_orm::{ConnectionTrait, DbBackend, Statement, Value as DbValue};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use utils::gen_strings::ulid_string;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

/// Standby on, and a push provider that answers every push by failing it with
/// the push's own message as the error.
async fn context() -> Arc<APIContext> {
    static SHARED: OnceCell<(Arc<APIContext>, MockServer)> =
        OnceCell::const_new();
    let (ctx, _) = SHARED
        .get_or_init(async || {
            let gorush = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/api/push"))
                .respond_with(|push: &Request| {
                    let body: Value = push.body_json().unwrap();
                    ResponseTemplate::new(200).set_body_json(json!({
                        "success": "ok",
                        "counts": 1,
                        "logs": [{
                            "type": "failed-push",
                            "platform": "android",
                            "token": "*****",
                            "error": body["notifications"][0]["message"],
                        }],
                    }))
                })
                .mount(&gorush)
                .await;
            let ctx = test_context(|c| {
                c.driver_standby_enabled = true;
                c.gorush_url = gorush.uri();
            })
            .await;
            (ctx, gorush)
        })
        .await;
    ctx.clone()
}

/// The same API with Standby switched off.
fn switched_off(ctx: &APIContext) -> Arc<APIContext> {
    let mut config = ctx.config.clone();
    config.driver_standby_enabled = false;
    Arc::new(APIContext {
        config,
        db: ctx.db.clone(),
        redis: ctx.redis.clone(),
        tx: ctx.tx.clone(),
        r_tx: ctx.r_tx.clone(),
        stats_tx: ctx.stats_tx.clone(),
        notif: ctx.notif.clone(),
        verify: ctx.verify.clone(),
        email: ctx.email.clone(),
        driver_pool_manager: ctx.driver_pool_manager.clone(),
        dispatch_api_manager: ctx.dispatch_api_manager.clone(),
        dispatcher_queue: ctx.dispatcher_queue.clone(),
    })
}

async fn exec(ctx: &APIContext, sql: &str, values: Vec<DbValue>) {
    ctx.db
        .conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .expect(sql);
}

async fn active_driver(ctx: &APIContext) -> String {
    let id = seed_driver(&ctx.db).await;
    exec(
        ctx,
        "UPDATE driver SET activated = TRUE WHERE id = $1",
        vec![id.clone().into()],
    )
    .await;
    id
}

fn area(name: String, active: bool) -> AreaInput {
    AreaInput {
        name,
        lat: -1.28,
        lon: 36.6,
        radius_m: 3_000,
        active,
    }
}

async fn new_area(ctx: &APIContext) -> String {
    let name = format!("Area {}", ulid_string());
    match store::save_area(&ctx.db, None, &area(name, true)).await.unwrap() {
        SaveArea::Saved(id) => id,
        other => panic!("{other:?}"),
    }
}

/// A request body, parsed as the API would parse it.
fn parsed<T: DeserializeOwned>(body: Value) -> T {
    serde_json::from_value(body).expect("request body")
}

fn choice(version: i64, enabled: bool, areas: &[&str]) -> Value {
    json!({
        "version": version,
        "enabled": enabled,
        "area_ids": areas,
        "hours": [{ "days": [5, 6], "start": "20:00", "end": "02:00" }],
    })
}

async fn answer(response: impl IntoResponse) -> (StatusCode, Value) {
    let response = response.into_response();
    let status = response.status();
    let body =
        axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

async fn put(
    ctx: &Arc<APIContext>,
    driver: &str,
    body: Value,
) -> (StatusCode, Value) {
    answer(
        driver_standby::save(
            Extension(ctx.clone()),
            Extension(driver.to_owned()),
            HeaderMap::new(),
            Json(parsed(body)),
        )
        .await,
    )
    .await
}

async fn get(ctx: &Arc<APIContext>, driver: &str) -> Value {
    let (status, body) = answer(
        driver_standby::get(
            Extension(ctx.clone()),
            Extension(driver.to_owned()),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

async fn start_shift(ctx: &Arc<APIContext>, driver: &str) {
    let mut headers = HeaderMap::new();
    headers.insert("vc", "Bike".parse().unwrap());
    let stats = json!({
        "score": 5.0, "latitude": 0.0, "longitude": 0.0, "timestamp": "",
    });
    let result = go_online(
        headers,
        Extension(ctx.clone()),
        Extension(driver.to_owned()),
        Json(parsed(stats)),
    )
    .await;
    assert!(result.is_ok());
}

async fn end_shift(ctx: &Arc<APIContext>, driver: &str, query: &str) {
    let uri = format!("http://test/go-offline{query}").parse().unwrap();
    let result = go_offline(
        Extension(ctx.clone()),
        Extension(driver.to_owned()),
        Query::try_from_uri(&uri).unwrap(),
        HeaderMap::new(),
    )
    .await;
    assert!(result.is_ok());
}

/// A driver with Standby on, and the area they chose.
async fn on_standby(ctx: &Arc<APIContext>) -> (String, String) {
    let driver = active_driver(ctx).await;
    let area = new_area(ctx).await;
    let (status, body) = put(ctx, &driver, choice(0, true, &[&area])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["enabled"], true);
    (driver, area)
}

fn selected(view: &Value) -> Vec<&str> {
    view["areas"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|a| a["selected"] == true)
        .map(|a| a["id"].as_str().unwrap())
        .collect()
}

#[test]
fn nobody_is_opted_in_and_the_switch_hides_it() {
    run(async {
        let ctx = context().await;
        let driver = active_driver(&ctx).await;
        let view = get(&ctx, &driver).await;
        assert_eq!(view["enabled"], false);
        assert_eq!(view["show_intro"], true);
        assert_eq!(view["next_window"], Value::Null);

        let off = switched_off(&ctx);
        let (status, _) = answer(
            driver_standby::get(
                Extension(off.clone()),
                Extension(driver.clone()),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            put(&off, &driver, choice(0, false, &[])).await.0,
            StatusCode::NOT_FOUND
        );
    })
}

#[test]
fn a_choice_is_kept_and_an_edit_from_an_old_copy_is_refused() {
    run(async {
        let ctx = context().await;
        let (driver, area) = on_standby(&ctx).await;

        let view = get(&ctx, &driver).await;
        assert_eq!(selected(&view), [area.as_str()]);
        assert_eq!(
            view["hours"],
            json!([{ "days": [5, 6], "start": "20:00", "end": "02:00" }])
        );
        assert!(view["next_window"]["starts_at"].is_string());
        assert_eq!(view["show_intro"], false);
        let version = view["version"].as_i64().unwrap();

        // The first answer was lost, so the app sends the same thing again.
        let (status, again) =
            put(&ctx, &driver, choice(0, true, &[&area])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(again["version"].as_i64(), Some(version));

        // Another phone, still showing the settings from before.
        let other = new_area(&ctx).await;
        let (status, _) = put(&ctx, &driver, choice(0, true, &[&other])).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(selected(&get(&ctx, &driver).await), [area.as_str()]);

        let (status, view) =
            put(&ctx, &driver, choice(version, false, &[&other])).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(view["enabled"], false);
        assert_eq!(selected(&view), [other.as_str()]);
    })
}

#[test]
fn only_a_driver_who_may_work_can_turn_it_on() {
    run(async {
        let ctx = context().await;
        let area = new_area(&ctx).await;
        let driver = seed_driver(&ctx.db).await;

        // DRIVER_ELIGIBILITY_ENFORCED is off here, which must make no difference.
        assert!(!ctx.config.driver_eligibility_enforced);
        let (status, _) = put(&ctx, &driver, choice(0, true, &[&area])).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let view = get(&ctx, &driver).await;
        assert_eq!(view["show_intro"], false);
        assert!(view["blocked_reason"].is_string());

        // Deactivated after turning it on: they can still turn it off, and ending
        // a shift can't turn it back on.
        let (driver, area) = on_standby(&ctx).await;
        exec(
            &ctx,
            "UPDATE driver SET activated = FALSE WHERE id = $1",
            vec![driver.clone().into()],
        )
        .await;
        let version = get(&ctx, &driver).await["version"].as_i64().unwrap();
        let (status, _) =
            put(&ctx, &driver, choice(version, false, &[&area])).await;
        assert_eq!(status, StatusCode::OK);
        end_shift(&ctx, &driver, "?standby=true").await;
        assert_eq!(get(&ctx, &driver).await["enabled"], false);
    })
}

#[test]
fn a_shift_ends_in_standby_only_when_the_driver_says_so() {
    run(async {
        let ctx = context().await;
        let (driver, area) = on_standby(&ctx).await;

        start_shift(&ctx, &driver).await;
        let view = get(&ctx, &driver).await;
        assert_eq!(view["enabled"], false);
        assert_eq!(selected(&view), [area.as_str()]);

        // Not while the shift is running.
        let version = view["version"].as_i64().unwrap();
        let (status, _) =
            put(&ctx, &driver, choice(version, true, &[&area])).await;
        assert_eq!(status, StatusCode::CONFLICT);

        // The phone died, and the reaper closed the session.
        ctx.db
            .tracking_go_offline(
                &driver,
                SessionEnd::StaleHeartbeat,
                At::observed(Utc::now()),
            )
            .await
            .unwrap();
        assert_eq!(get(&ctx, &driver).await["enabled"], false);

        start_shift(&ctx, &driver).await;
        end_shift(&ctx, &driver, "?standby=true").await;
        assert_eq!(get(&ctx, &driver).await["enabled"], true);

        // Go Offline, or any build that has never heard of Standby.
        end_shift(&ctx, &driver, "").await;
        let view = get(&ctx, &driver).await;
        assert_eq!(view["enabled"], false);
        assert_eq!(selected(&view), [area.as_str()]);

        // Nothing set up to be alerted for.
        let newcomer = active_driver(&ctx).await;
        end_shift(&ctx, &newcomer, "?standby=true").await;
        assert_eq!(get(&ctx, &newcomer).await["enabled"], false);
    })
}

#[test]
fn with_the_feature_off_every_shift_ends_offline() {
    run(async {
        let ctx = context().await;
        let off = switched_off(&ctx);
        let (driver, _) = on_standby(&ctx).await;
        end_shift(&off, &driver, "?standby=true").await;
        assert_eq!(get(&ctx, &driver).await["enabled"], false);
    })
}

#[test]
fn going_online_and_turning_it_on_at_once_never_leaves_both() {
    run(async {
        let ctx = context().await;
        let area = new_area(&ctx).await;
        for _ in 0..15 {
            let driver = active_driver(&ctx).await;
            tokio::join!(
                start_shift(&ctx, &driver),
                put(&ctx, &driver, choice(0, true, &[&area]))
            );
            let view = get(&ctx, &driver).await;
            assert_eq!(view["enabled"], false, "on a first choice");

            // Again for a driver whose choice is already saved.
            end_shift(&ctx, &driver, "").await;
            let version = get(&ctx, &driver).await["version"].as_i64().unwrap();
            tokio::join!(
                start_shift(&ctx, &driver),
                put(&ctx, &driver, choice(version, true, &[&area]))
            );
            let view = get(&ctx, &driver).await;
            assert_eq!(view["enabled"], false, "on a saved choice");
        }
    })
}

#[test]
fn dismissing_the_introduction_hides_it_for_good() {
    run(async {
        let ctx = context().await;
        let driver = active_driver(&ctx).await;
        for _ in 0..2 {
            let status = driver_standby::dismiss_intro(
                Extension(ctx.clone()),
                Extension(driver.clone()),
            )
            .await
            .unwrap();
            assert_eq!(status, StatusCode::NO_CONTENT);
        }
        let view = get(&ctx, &driver).await;
        assert_eq!(view["show_intro"], false);
        assert_eq!(view["enabled"], false);
    })
}

#[test]
fn a_retired_area_stays_with_those_who_chose_it() {
    run(async {
        let ctx = context().await;
        let (driver, retired) = on_standby(&ctx).await;
        let name = format!("Retired {}", ulid_string());
        let saved = store::save_area(
            &ctx.db,
            Some(&retired),
            &area(name.clone(), false),
        )
        .await
        .unwrap();
        assert_eq!(saved, SaveArea::Saved(retired.clone()));

        let view = get(&ctx, &driver).await;
        assert_eq!(selected(&view), [retired.as_str()]);
        let added = new_area(&ctx).await;
        let version = view["version"].as_i64().unwrap();
        let both = choice(version, true, &[&retired, &added]);
        assert_eq!(put(&ctx, &driver, both).await.0, StatusCode::OK);

        let newcomer = active_driver(&ctx).await;
        for unusable in [retired.as_str(), "no-such-area"] {
            let (status, _) =
                put(&ctx, &newcomer, choice(0, false, &[unusable])).await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
        }

        let clash = area(name.to_uppercase(), true);
        assert_eq!(
            store::save_area(&ctx.db, None, &clash).await.unwrap(),
            SaveArea::NameTaken
        );
        assert_eq!(
            store::save_area(&ctx.db, Some("nope"), &area(ulid_string(), true))
                .await
                .unwrap(),
            SaveArea::NotFound
        );
    })
}

async fn register_phone(
    ctx: &Arc<APIContext>,
    account: &str,
    token: &str,
    allowed: Option<bool>,
) {
    let body = json!({
        "device_type": "android",
        "device_token": token,
        "notifications_enabled": allowed,
    });
    update_device_info(
        Extension(ctx.clone()),
        Extension(account.to_owned()),
        Json(parsed(body)),
    )
    .await
    .unwrap();
}

async fn push_state(ctx: &APIContext, account: &str) -> (bool, Option<bool>) {
    let PushState {
        registered,
        permission,
    } = store::push_state(&ctx.db, account).await.unwrap();
    (registered, permission)
}

async fn created_at(ctx: &APIContext, table: &str, id: &str) -> String {
    ctx.db
        .conn()
        .query_one(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!("SELECT created_at::text AS at FROM {table} WHERE id = $1"),
            vec![id.into()],
        ))
        .await
        .unwrap()
        .unwrap()
        .try_get("", "at")
        .unwrap()
}

#[test]
fn registering_a_phone_leaves_the_rest_of_the_profile_alone() {
    run(async {
        let ctx = context().await;
        let driver = active_driver(&ctx).await;
        let before = created_at(&ctx, "profile", &driver).await;
        register_phone(&ctx, &driver, &ulid_string(), None).await;
        assert_eq!(created_at(&ctx, "profile", &driver).await, before);
    })
}

#[test]
fn onboarding_and_activation_keep_the_join_date() {
    run(async {
        let ctx = context().await;
        let driver = active_driver(&ctx).await;
        let joined = created_at(&ctx, "driver", &driver).await;
        ctx.db.set_has_onboarded(&driver, true).await.unwrap();
        ctx.db.set_is_activated(&driver, true).await.unwrap();
        assert_eq!(created_at(&ctx, "driver", &driver).await, joined);
    })
}

#[test]
fn a_phones_token_follows_whoever_signed_in_last() {
    run(async {
        let ctx = context().await;
        let (first, second) =
            (active_driver(&ctx).await, active_driver(&ctx).await);
        let token = format!("token-{}", ulid_string());

        register_phone(&ctx, &first, &token, Some(true)).await;
        assert_eq!(push_state(&ctx, &first).await, (true, Some(true)));

        register_phone(&ctx, &second, &token, Some(false)).await;
        assert_eq!(push_state(&ctx, &first).await, (false, None));
        assert_eq!(push_state(&ctx, &second).await, (true, Some(false)));

        // An older build doesn't say, so the last phone's answer no longer holds.
        register_phone(&ctx, &second, &format!("{token}-new"), None).await;
        assert_eq!(push_state(&ctx, &second).await, (true, None));
    })
}

#[test]
fn signing_out_drops_the_token_and_keeps_the_choice() {
    run(async {
        let ctx = context().await;
        let (driver, area) = on_standby(&ctx).await;
        let token = format!("token-{}", ulid_string());
        register_phone(&ctx, &driver, &token, Some(true)).await;

        let joined = created_at(&ctx, "driver", &driver).await;
        let status = captain::logout_driver(
            Extension(ctx.clone()),
            Extension(driver.clone()),
        )
        .await
        .unwrap();
        assert_eq!(status, StatusCode::OK);

        assert_eq!(created_at(&ctx, "driver", &driver).await, joined);
        assert_eq!(push_state(&ctx, &driver).await, (false, None));
        let view = get(&ctx, &driver).await;
        assert_eq!(view["enabled"], true);
        assert_eq!(selected(&view), [area.as_str()]);
    })
}

#[test]
fn a_dead_token_is_forgotten_and_a_passing_failure_is_not() {
    run(async {
        let ctx = context().await;
        for (error, still_registered) in [
            ("Requested entity was not found.", false),
            ("Quota exceeded", true),
        ] {
            let driver = active_driver(&ctx).await;
            let token = format!("token-{}", ulid_string());
            register_phone(&ctx, &driver, &token, None).await;

            api::notif::spawn_notify(
                ctx.db.clone(),
                ctx.notif.clone(),
                driver.clone(),
                move |n| n.title("Hi").message(error),
            );
            tokio::time::sleep(Duration::from_millis(700)).await;
            assert_eq!(push_state(&ctx, &driver).await.0, still_registered);
        }
    })
}
