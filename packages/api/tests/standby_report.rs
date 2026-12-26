//! The Standby report, the invitation audience and the switch that stops
//! alerts, against a real Postgres (`TEST_DATABASE_URL`). The switch is one
//! row for the whole database, so no other binary may send alerts while this
//! one runs.

mod common;

use std::time::Duration;

use api::queries::standby_alerts as alerts;
use api::queries::standby_report::{self as report, Count, Scope};
use api::standby::alerts::{AlertMode, Limits, Shortage, Unmet};
use api::types::VehicleCategory;
use chrono::{DateTime, TimeDelta, Utc};
use common::seed_standby_driver;
use common::{connect, exec, seed_driver, seed_rider, seed_standby_area};
use db_store::Database;
use utils::gen_strings::ulid_string;

struct Request<'a> {
    mode: &'a str,
    at: DateTime<Utc>,
    /// Each alerted driver, and what became of the alert.
    alerts: &'a [(&'a str, &'a str)],
    accepted_by: Option<&'a str>,
    end_state: Option<&'a str>,
}

/// A request looked at twice, as when a second batch was due.
async fn seed(db: &Database, area: &str, r: Request<'_>) -> String {
    let id = ulid_string();
    let rider = seed_rider(db).await;
    exec(
        db,
        "INSERT INTO ride_booking_attempts (ride_id, rider_id, \
             vehicle_category, requested_at, accepted_at, accepted_driver_id, \
             ended_at, end_state, cancelled_by) \
         VALUES ($1, $2, 'Bike', $3, \
             CASE WHEN $4::text IS NOT NULL \
                  THEN $3 + INTERVAL '40 seconds' END, $4, \
             CASE WHEN $5::text IS NOT NULL THEN $3 + INTERVAL '1 hour' END, \
             $5, CASE WHEN $5 LIKE 'cancelled%' THEN 'customer' END)",
        vec![
            id.as_str().into(),
            rider.into(),
            r.at.into(),
            r.accepted_by.map(str::to_owned).into(),
            r.end_state.map(str::to_owned).into(),
        ],
    )
    .await;
    for batch in [1i16, 2] {
        exec(
            db,
            "INSERT INTO standby_checks (request_id, batch, mode, checked_at, \
                 seconds_left, vehicle_categories, area_id, outcome, \
                 on_standby, eligible, held_back) \
             VALUES ($1, $2, $3, $4 + $2 * INTERVAL '2 seconds', 100, 'Bike', \
                 $5, $6, 3, 2, '{\"cooldown\": 1}')",
            vec![
                id.as_str().into(),
                batch.into(),
                r.mode.into(),
                r.at.into(),
                area.into(),
                if r.alerts.is_empty() {
                    "nobody_eligible"
                } else {
                    "alerted"
                }
                .into(),
            ],
        )
        .await;
    }
    for (driver, result) in r.alerts {
        exec(
            db,
            "INSERT INTO standby_alerts (id, check_id, request_id, driver_id, \
                 area_id, mode, created_at, sent_at, expires_at, result, \
                 opened_at) \
             SELECT $1, id, request_id, $2, area_id, mode, checked_at, \
                 checked_at, checked_at + INTERVAL '100 seconds', $3, \
                 checked_at + INTERVAL '10 seconds' \
             FROM standby_checks WHERE request_id = $4 AND batch = 1",
            vec![
                ulid_string().into(),
                (*driver).into(),
                (*result).into(),
                id.as_str().into(),
            ],
        )
        .await;
    }
    id
}

#[tokio::test]
async fn each_request_counts_once_and_by_what_the_alert_led_to() {
    let db = connect().await;
    let area = seed_standby_area(&db, 10.0, 10.0).await;
    let (a, b) = (
        seed_standby_driver(&db, &area, "Bike").await,
        seed_standby_driver(&db, &area, "Bike").await,
    );
    let other = seed_driver(&db).await;
    let at = Utc::now() - TimeDelta::hours(3);
    let request = |alerts, accepted_by, end_state| Request {
        mode: "live",
        at,
        alerts,
        accepted_by,
        end_state,
    };
    // Won by an alerted driver, by someone else, by nobody, and one whose
    // alert never went out.
    let both = [(a.as_str(), "accepted"), (b.as_str(), "unknown")];
    seed(&db, &area, request(&both, Some(&a), Some("completed"))).await;
    seed(&db, &area, request(&both, Some(&other), Some("completed"))).await;
    seed(
        &db,
        &area,
        request(&both[..1], None, Some("cancelled_before_acceptance")),
    )
    .await;
    let failed = [(a.as_str(), "failed")];
    seed(&db, &area, request(&failed, Some(&a), Some("completed"))).await;
    let dry = Request {
        mode: "dry_run",
        ..request(&[], None, Some("no_acceptance"))
    };
    seed(&db, &area, dry).await;
    // `a` went online within five minutes, waited 10 minutes, then had a ride.
    let session = ulid_string();
    exec(
        &db,
        "INSERT INTO driver_online_sessions (id, driver_id, started_at, \
             started_reason, last_seen_at) \
         VALUES ($1, $2, $3 + INTERVAL '60 seconds', 'go_online', $3)",
        vec![session.as_str().into(), a.as_str().into(), at.into()],
    )
    .await;
    exec(
        &db,
        "INSERT INTO driver_activity_intervals (session_id, driver_id, state, \
             started_at, ended_at, end_reason) \
         VALUES ($1, $2, 'AVAILABLE', $3, $3 + INTERVAL '10 minutes', \
             'accepted')",
        vec![session.into(), a.as_str().into(), at.into()],
    )
    .await;

    let scope = |vehicle: &str, start| Scope {
        start,
        end: Utc::now(),
        area_id: Some(area.clone()),
        vehicle_category: Some(vehicle.into()),
    };
    let start = at - TimeDelta::hours(1);
    let r = report::report(&db, &scope("Bike", start)).await.unwrap();
    let [dry, live] = &r.requests[..] else {
        panic!("{:?}", r.requests)
    };
    assert_eq!((dry.mode.as_str(), dry.requests), ("dry_run", 1));
    assert_eq!((dry.accepted, dry.alerted), (0, 0));
    assert_eq!(live.requests, 4);
    assert_eq!(live.no_supply_at_first, 4);
    assert_eq!(live.alerted, 3);
    assert_eq!((live.accepted, live.completed), (3, 3));
    assert_eq!(live.cancelled_by_rider, 1);
    assert_eq!(live.median_secs_to_accept, Some(40.0));
    // Not the one whose alert failed.
    assert_eq!(
        (live.accepted_by_alerted, live.completed_by_alerted),
        (1, 1)
    );
    assert_eq!(live.first_rides, 1);
    assert_eq!(
        r.held_back,
        [("dry_run", 1), ("live", 4)].map(|(mode, count)| Count {
            mode: mode.into(),
            reason: "cooldown".into(),
            count,
        })
    );
    assert_eq!(r.sends.iter().map(|c| c.count).sum::<i64>(), 6);
    assert_eq!((r.recipients.alerts, r.recipients.drivers), (5, 2));
    assert_eq!((r.recipients.opened, r.recipients.went_online), (5, 1));
    assert_eq!(r.recipients.idle_minutes, 10.0);
    assert_eq!(r.drivers.on_standby_now, 2);

    for empty in [scope("Auto", start), scope("Bike", Utc::now())] {
        let r = report::report(&db, &empty).await.unwrap();
        assert!(r.requests.is_empty() && r.sends.is_empty());
        assert_eq!(r.recipients.alerts, 0);
    }
}

#[tokio::test]
async fn only_drivers_who_left_and_never_answered_would_be_invited() {
    let db = connect().await;
    let now = Utc::now();
    let audience =
        async || report::invitation_audience(&db, now).await.unwrap();
    let worked = async |id: &str, days_ago: i64| {
        exec(
            &db,
            "UPDATE driver SET activated = TRUE WHERE id = $1",
            vec![id.into()],
        )
        .await;
        exec(
            &db,
            "INSERT INTO driver_online_sessions (id, driver_id, started_at, \
                 started_reason, ended_at, end_reason, last_seen_at) \
             VALUES ($1, $2, $3 - INTERVAL '1 hour', 'go_online', $3, \
                 'driver_offline', $3)",
            vec![
                ulid_string().into(),
                id.into(),
                (now - TimeDelta::days(days_ago)).into(),
            ],
        )
        .await;
    };
    let before = audience().await;
    let gone = seed_driver(&db).await;
    worked(&gone, 8).await;
    let recent = seed_driver(&db).await;
    worked(&recent, 6).await;
    let area = seed_standby_area(&db, 11.0, 11.0).await;
    let answered = seed_standby_driver(&db, &area, "Bike").await;
    worked(&answered, 8).await;
    exec(
        &db,
        "UPDATE driver_standby SET first_enabled_at = NOW() \
         WHERE driver_id = $1",
        vec![answered.into()],
    )
    .await;
    let never_worked = seed_driver(&db).await;
    exec(
        &db,
        "UPDATE driver SET activated = TRUE WHERE id = $1",
        vec![never_worked.into()],
    )
    .await;
    assert_eq!(audience().await.drivers, before.drivers + 1);
}

#[tokio::test]
async fn pausing_stops_alerts_already_chosen_and_the_next_ones() {
    let db = connect().await;
    // Its own spot: an earlier run's drivers would be alerted too.
    let ms = Utc::now().timestamp_millis();
    let (lat, lon) =
        ((ms % 60_000) as f64 / 1_000.0, (ms / 60_000 % 170) as f64);
    let area = seed_standby_area(&db, lat, lon).await;
    let driver = seed_standby_driver(&db, &area, "Bike").await;
    let shortage = Shortage {
        request_id: ulid_string(),
        rider_id: ulid_string(),
        lat,
        lon,
        categories: vec![VehicleCategory::Bike],
        declined: vec![],
        batch: 1,
        began_at: Utc::now(),
        time_left: Duration::from_secs(110),
        unmet: Unmet::default(),
    };
    let limits = Limits {
        mode: AlertMode::Live,
        batch_size: 2,
        second_batch_after: Duration::from_secs(15),
        min_time_left: Duration::from_secs(20),
        cooldown: TimeDelta::hours(4),
        daily_cap: 2,
        repeat_window: TimeDelta::minutes(10),
    };
    let now = Utc::now();
    let recheck = async || {
        alerts::recheck(&db, &shortage, &driver, now).await.unwrap().map(|_| ())
    };
    let offered = async || {
        alerts::alertable_categories(&db, lat, lon, &limits, now)
            .await
            .unwrap()
            .len()
    };
    assert_eq!((recheck().await, offered().await), (Ok(()), 1));

    alerts::pause_alerts(&db, true).await.unwrap();
    let paused = (recheck().await, offered().await);
    let check = alerts::check(&db, &shortage, &limits, now).await.unwrap();
    alerts::pause_alerts(&db, false).await.unwrap();

    assert_eq!(paused, (Err("paused"), 0));
    assert_eq!((check.mode, check.chosen.len()), (AlertMode::DryRun, 1));
    assert_eq!((recheck().await, offered().await), (Ok(()), 1));
}
