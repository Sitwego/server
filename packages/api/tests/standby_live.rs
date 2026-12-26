//! Live Standby alerts from a confirmed request to an accepted ride, through
//! the real dispatch worker (`common/dispatch.rs`) and a fake push provider.

mod common;
#[path = "common/dispatch.rs"]
mod dispatch;

use std::sync::Arc;
use std::time::Duration;

use api::APIContext;
use api::api::driver_standby;
use api::dispatch::state_machine::{AcceptOutcome, DispatchEvent};
use api::standby::alerts::AlertMode;
use axum::extract::{Extension, Path};
use common::{run, seed_standby_area, seed_standby_driver, test_context};
use dispatch::{
    accept, goes_online, offered, offers_sent, request_boda, search_ends,
    somewhere, text,
};
use redis_store::r_types::{AppError, GeoPoint};
use serde_json::{Value, json};
use tokio::sync::OnceCell;
use tokio::time::{Instant, sleep};
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const WAIT: Duration = Duration::from_secs(120);
const SECOND_BATCH: Duration = Duration::from_secs(4);

/// One API with alerts live, and the provider they go to.
async fn live() -> &'static (Arc<APIContext>, MockServer) {
    static SHARED: OnceCell<(Arc<APIContext>, MockServer)> =
        OnceCell::const_new();
    SHARED
        .get_or_init(async || {
            let provider = MockServer::start().await;
            // Tried last: tests put their own answers in front of it.
            Mock::given(method("POST"))
                .and(path("/api/push"))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({ "counts": 1, "success": "ok", "logs": [] }),
                ))
                .with_priority(10)
                .mount(&provider)
                .await;
            let url = provider.uri();
            let ctx = test_context(|c| {
                c.gorush_url = url;
                c.driver_standby_enabled = true;
                c.driver_standby_alerts = AlertMode::Live;
                c.driver_standby_second_batch_secs =
                    SECOND_BATCH.as_secs() as u32;
            })
            .await;
            (ctx, provider)
        })
        .await
}

async fn on_standby(
    ctx: &APIContext,
    pickup: GeoPoint,
    drivers: usize,
) -> Vec<String> {
    let area = seed_standby_area(&ctx.db, pickup.lat.0, pickup.lon.0).await;
    let mut ids = Vec::new();
    for _ in 0..drivers {
        ids.push(seed_standby_driver(&ctx.db, &area, "Bike").await);
    }
    ids
}

/// The notifications sent to a driver's phone.
async fn pushes(provider: &MockServer, driver: &str) -> Vec<Value> {
    let token = format!("token-{driver}");
    provider
        .received_requests()
        .await
        .expect("recording is on")
        .iter()
        .flat_map(|r| {
            let body: Value = r.body_json().expect("json");
            body["notifications"].as_array().expect("a list").clone()
        })
        .filter(|n| n["tokens"][0] == token)
        .collect()
}

async fn pushed(provider: &MockServer, driver: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if let Some(push) = pushes(provider, driver).await.pop() {
            return push;
        }
        sleep(Duration::from_millis(100)).await;
    }
    panic!("no alert for {driver}");
}

/// What the app is told about an alert.
async fn look(ctx: &Arc<APIContext>, driver: &str, push: &Value) -> Value {
    let id = push["data"]["alert_id"].as_str().expect("alert id").to_owned();
    let view = driver_standby::open_alert(
        Extension(ctx.clone()),
        Extension(driver.to_owned()),
        Path(id),
    )
    .await
    .expect("their own alert");
    serde_json::to_value(view.0).unwrap()
}

async fn results(ctx: &APIContext, ride_id: &str) -> Option<String> {
    text(
        ctx,
        "SELECT string_agg(COALESCE(result, '-') || \
             COALESCE(':' || detail, ''), ' ' ORDER BY result, detail) AS v \
         FROM standby_alerts WHERE request_id = $1",
        ride_id,
    )
    .await
}

/// The pilot: nobody online, two drivers alerted, one goes online and gets the
/// same request through ordinary dispatch.
#[test]
fn an_alerted_driver_goes_online_and_wins_the_same_request() {
    run(async {
        let (ctx, provider) = live().await;
        let pickup = somewhere();
        let drivers = on_standby(ctx, pickup, 2).await;
        let ride_id = request_boda(ctx, pickup, WAIT).await;

        let push = pushed(provider, &drivers[0]).await;
        pushed(provider, &drivers[1]).await;
        assert!(
            push["title"].as_str().unwrap().starts_with("Boda requested in ")
        );
        let sent = push.to_string();
        for private in [
            ride_id.clone(),
            pickup.lat.0.to_string(),
            pickup.lon.0.to_string(),
            "150".into(), // the fare
        ] {
            assert!(!sent.contains(&private), "{private} in {sent}");
        }

        let view = look(ctx, &drivers[0], &push).await;
        assert_eq!(view["state"], "open");
        assert_eq!(view["vehicle_name"], "Boda");
        assert_eq!(
            (&view["online"], &view["standby"]),
            (&json!(false), &json!(true))
        );
        // Opening it changes nothing for the driver.
        assert_eq!(offers_sent(ctx, &drivers[0]).await, 0);
        // Somebody else's alert doesn't exist.
        let id = push["data"]["alert_id"].as_str().unwrap().to_owned();
        assert!(matches!(
            driver_standby::alert(
                Extension(ctx.clone()),
                Extension(drivers[1].clone()),
                Path(id),
            )
            .await,
            Err(AppError::NotFound(_))
        ));

        goes_online(ctx, &drivers[0], pickup).await;
        assert!(offered(ctx, &drivers[0], Duration::from_secs(10)).await);
        assert_eq!(
            accept(ctx, &ride_id, &drivers[0]).await,
            AcceptOutcome::Won
        );
        assert!(search_ends(ctx, &ride_id, Duration::from_secs(5)).await);

        assert_eq!(look(ctx, &drivers[0], &push).await["state"], "taken");
        assert_eq!(
            results(ctx, &ride_id).await.as_deref(),
            Some("accepted accepted")
        );
        assert_eq!(
            text(
                ctx,
                "SELECT string_agg(driver_id, ' ') AS v FROM standby_alerts \
                 WHERE request_id = $1 AND offered_at IS NOT NULL \
                   AND opened_at IS NOT NULL",
                &ride_id
            )
            .await,
            Some(drivers[0].clone())
        );
        // One push each, however often dispatch looked again.
        for driver in &drivers {
            assert_eq!(pushes(provider, driver).await.len(), 1);
        }
    })
}

#[test]
fn a_cancelled_request_alerts_nobody_more_and_reads_as_closed() {
    run(async {
        let (ctx, provider) = live().await;
        let pickup = somewhere();
        let drivers = on_standby(ctx, pickup, 4).await;
        let ride_id = request_boda(ctx, pickup, WAIT).await;
        let sent = async || {
            let mut all = Vec::new();
            for d in &drivers {
                let n = pushes(provider, d).await;
                all.extend(n.into_iter().map(|p| (d.clone(), p)));
            }
            all
        };
        let until = Instant::now() + Duration::from_secs(10);
        while sent().await.len() < 2 && Instant::now() < until {
            sleep(Duration::from_millis(50)).await;
        }
        ctx.dispatch_api_manager
            .send_driver_response(&ride_id, DispatchEvent::CancelRequest)
            .expect("still searching");
        assert!(search_ends(ctx, &ride_id, Duration::from_secs(5)).await);
        sleep(SECOND_BATCH + Duration::from_secs(4)).await;

        let sent = sent().await;
        assert_eq!(sent.len(), 2);
        let (driver, push) = &sent[0];
        let view = look(ctx, driver, push).await;
        assert_eq!(view["state"], "closed");
        assert_eq!(view["standby"], true);
    })
}

/// An alert that may have gone out isn't sent twice, and one to a phone that is
/// gone drops its token.
#[test]
fn a_silent_provider_and_a_dead_token() {
    run(async {
        let (ctx, provider) = live().await;
        let pickup = somewhere();
        let drivers = on_standby(ctx, pickup, 2).await;
        for (driver, answer) in [
            (
                &drivers[0],
                ResponseTemplate::new(200).set_delay(Duration::from_secs(20)),
            ),
            (
                &drivers[1],
                ResponseTemplate::new(200).set_body_json(json!({
                    "counts": 1, "success": "ok", "logs": [{
                        "type": "failed-push",
                        "error": "Requested entity was not found.",
                    }],
                })),
            ),
        ] {
            Mock::given(body_string_contains(format!("token-{driver}")))
                .respond_with(answer)
                .with_priority(1)
                .mount(provider)
                .await;
        }
        let ride_id = request_boda(ctx, pickup, WAIT).await;
        pushed(provider, &drivers[0]).await;
        pushed(provider, &drivers[1]).await;
        sleep(Duration::from_secs(8)).await;
        assert_eq!(
            results(ctx, &ride_id).await.as_deref(),
            Some("failed:token_gone unknown")
        );
        assert_eq!(pushes(provider, &drivers[0]).await.len(), 1);
        assert_eq!(
            text(
                ctx,
                "SELECT device_token AS v FROM profile WHERE id = $1",
                &drivers[1]
            )
            .await,
            None
        );
    })
}
