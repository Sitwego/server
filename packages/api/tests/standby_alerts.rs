//! Choosing Standby drivers for a shortage, against a real Postgres
//! (`TEST_DATABASE_URL`). Time is passed in, so every limit is tested on a
//! fixed clock. The path from dispatch is in `dispatch_supply_wait.rs`.

mod common;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use api::queries::online_tracking::{At, OnlineTrackingQueries};
use api::queries::ride_funnel::RideFunnelQueries;
use api::queries::standby::{self, AreaInput};
use api::queries::standby_alerts as store;
use api::standby::OffReason;
use api::standby::alerts::{
    AlertMode, Check, Limits, SendResult, Shortage, Unmet,
};
use api::types::VehicleCategory;
use chrono::{DateTime, TimeDelta, Utc};
use common::{
    connect, exec, seed_ride_request, seed_rider, seed_standby_area,
    seed_standby_driver,
};
use db_store::Database;
use utils::gen_strings::{cal_hash, ulid_string};

fn limits() -> Limits {
    Limits {
        mode: AlertMode::DryRun,
        batch_size: 2,
        second_batch_after: Duration::from_secs(15),
        min_time_left: Duration::from_secs(20),
        cooldown: TimeDelta::hours(4),
        daily_cap: 2,
        repeat_window: TimeDelta::minutes(10),
    }
}

/// A Nairobi wall-clock time.
fn at(text: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(&format!("{text}:00+03:00")).unwrap().to_utc()
}

/// A random spot, so that tests sharing a database don't share areas.
fn somewhere() -> (f64, f64) {
    let h = cal_hash(&ulid_string()) as u64;
    (
        (h % 12_000) as f64 / 100.0 - 60.0,
        (h / 12_000 % 34_000) as f64 / 100.0 - 170.0,
    )
}

/// A new rider's Boda request at `spot` that nobody can take.
async fn shortage(
    db: &Database,
    spot: (f64, f64),
    now: DateTime<Utc>,
) -> Shortage {
    let rider_id = seed_rider(db).await;
    shortage_by(db, &rider_id, spot, now).await
}

async fn shortage_by(
    db: &Database,
    rider_id: &str,
    (lat, lon): (f64, f64),
    now: DateTime<Utc>,
) -> Shortage {
    let request_id = ulid_string();
    db.record_booking_attempt(&request_id, rider_id, None, Some("Bike"))
        .await
        .unwrap();
    Shortage {
        request_id,
        rider_id: rider_id.into(),
        lat,
        lon,
        categories: vec![VehicleCategory::Bike],
        declined: vec![],
        batch: 1,
        began_at: now,
        time_left: Duration::from_secs(110),
        unmet: Unmet::default(),
    }
}

async fn check(db: &Database, s: &Shortage, now: DateTime<Utc>) -> Check {
    store::check(db, s, &limits(), now).await.unwrap()
}

fn drivers(check: &Check) -> HashSet<String> {
    check.chosen.iter().map(|c| c.driver_id.clone()).collect()
}

async fn drivers_at(
    db: &Database,
    spot: (f64, f64),
    n: usize,
) -> (String, Vec<String>) {
    let area = seed_standby_area(db, spot.0, spot.1).await;
    let mut ids = Vec::new();
    for _ in 0..n {
        ids.push(seed_standby_driver(db, &area, "Bike").await);
    }
    (area, ids)
}

#[tokio::test]
async fn the_second_batch_is_two_different_drivers() {
    let db = connect().await;
    let spot = somewhere();
    let (area, all) = drivers_at(&db, spot, 5).await;
    let now = at("2026-12-21T09:00");
    let mut s = shortage(&db, spot, now).await;

    let first = check(&db, &s, now).await;
    assert_eq!(first.outcome, "alerted");
    assert_eq!(first.area_id, Some(area));
    assert_eq!((first.on_standby, first.eligible), (5, 5));

    s.batch = 2;
    let second = check(&db, &s, now + TimeDelta::seconds(15)).await;
    assert_eq!(second.outcome, "alerted");
    assert_eq!(second.held_back, BTreeMap::from([("already_alerted", 2)]));
    let (first, second) = (drivers(&first), drivers(&second));
    assert_eq!((first.len(), second.len()), (2, 2));
    assert!(first.is_disjoint(&second));
    assert!(first.union(&second).all(|d| all.contains(d)));
}

#[tokio::test]
async fn each_driver_who_cannot_take_it_is_left_out_and_counted() {
    let db = connect().await;
    let spot = somewhere();
    let (area, ids) = drivers_at(&db, spot, 9).await;
    let now = at("2026-12-21T09:00");
    for (id, sql) in ids.iter().zip([
        "UPDATE driver SET activated = FALSE WHERE id = $1",
        "UPDATE vehicle_category_mappings SET is_active = FALSE \
         WHERE driver_id = $1",
        "UPDATE profile SET push_permission = FALSE WHERE id = $1",
        "UPDATE profile SET push_permission = NULL WHERE id = $1",
        "UPDATE profile SET device_token = NULL WHERE id = $1",
        // 2026-12-21 is a Monday: Tuesdays only.
        "UPDATE driver_standby_slots SET days = 2 WHERE driver_id = $1",
    ]) {
        exec(&db, sql, vec![id.as_str().into()]).await;
    }
    // Online, with Standby somehow still on.
    db.tracking_go_online(&ids[6], At::observed(Utc::now())).await.unwrap();
    let rider = seed_rider(&db).await;
    seed_ride_request(&db, &rider, &ids[7], 200, "Inprogress").await;
    // Opted out: not on Standby at all, so not counted.
    standby::turn_off_for_shift(&db, &ids[8], OffReason::WentOffline)
        .await
        .unwrap();
    // On Standby for another kind of vehicle.
    seed_standby_driver(&db, &area, "Auto").await;

    let result = check(&db, &shortage(&db, spot, now).await, now).await;
    assert_eq!(result.outcome, "nobody_eligible");
    assert_eq!(result.on_standby, 9);
    assert_eq!(
        result.held_back,
        BTreeMap::from([
            ("may_not_work", 1),
            ("on_trip", 1),
            ("online", 1),
            ("other_vehicle", 2),
            ("out_of_hours", 1),
            ("unreachable", 3),
        ])
    );
}

#[tokio::test]
async fn only_the_areas_around_the_pickup_count() {
    let db = connect().await;
    let spot = somewhere();
    let (area, _) = drivers_at(&db, spot, 1).await;
    let now = at("2026-12-21T09:00");

    // The area reaches 3 km; a hundredth of a degree north is 1.1 km.
    let outside = (spot.0 + 0.04, spot.1);
    let s = shortage(&db, outside, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "outside_areas");
    let inside = (spot.0 + 0.02, spot.1);
    let s = shortage(&db, inside, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "alerted");

    let retired = AreaInput {
        name: format!("Retired {}", ulid_string()),
        lat: spot.0,
        lon: spot.1,
        radius_m: 3_000,
        active: false,
    };
    standby::save_area(&db, Some(&area), &retired).await.unwrap();
    let s = shortage(&db, spot, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "outside_areas");
}

/// A ward or zone loaded as a shape covers what the shape covers, whatever
/// its summary circle says, and saving it leaves that circle alone.
#[tokio::test]
async fn a_shaped_area_covers_its_shape_not_its_circle() {
    let db = connect().await;
    let spot = somewhere();
    let (area, _) = drivers_at(&db, spot, 1).await;
    let now = at("2026-12-25T09:00");

    // A square from just south-west of the spot to 0.05 degrees (5.5 km)
    // north-east: it leaves out part of the 3 km circle and reaches past it.
    let (s0, w0, n1, e1) =
        (spot.0 - 0.005, spot.1 - 0.005, spot.0 + 0.05, spot.1 + 0.05);
    let square = format!(
        "MULTIPOLYGON((({w0} {s0},{e1} {s0},{e1} {n1},{w0} {n1},{w0} {s0})))"
    );
    exec(
        &db,
        "UPDATE standby_areas SET shape = ST_GeomFromText($2, 4326) \
         WHERE id = $1",
        vec![area.as_str().into(), square.into()],
    )
    .await;

    let in_circle_only = (spot.0 - 0.015, spot.1 - 0.015);
    let s = shortage(&db, in_circle_only, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "outside_areas");
    let in_shape_only = (spot.0 + 0.045, spot.1 + 0.045);
    let s = shortage(&db, in_shape_only, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "alerted");

    let moved = AreaInput {
        name: format!("Renamed {}", ulid_string()),
        lat: spot.0 + 1.0,
        lon: spot.1 + 1.0,
        radius_m: 200,
        active: true,
    };
    standby::save_area(&db, Some(&area), &moved).await.unwrap();
    let row = standby::areas(&db)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.id == area)
        .unwrap();
    assert!(row.shaped);
    assert_eq!(row.name, moved.name);
    assert_eq!((row.lat, row.lon, row.radius_m), (spot.0, spot.1, 3_000));
}

#[tokio::test]
async fn the_cooldown_and_the_daily_limit_follow_nairobi() {
    let db = connect().await;
    let spot = somewhere();
    drivers_at(&db, spot, 1).await;
    let mut outcomes = Vec::new();
    for time in [
        "2026-12-21T06:00",
        "2026-12-21T09:59", // cooldown
        "2026-12-21T10:00",
        "2026-12-21T23:59", // two already today
        "2026-12-22T00:00", // a new day here, still the 21st in UTC
    ] {
        let now = at(time);
        let s = shortage(&db, spot, now).await;
        let result = check(&db, &s, now).await;
        outcomes.push(match result.outcome {
            "alerted" => "alerted",
            _ => result.held_back.keys().next().unwrap(),
        });
    }
    assert_eq!(
        outcomes,
        ["alerted", "cooldown", "alerted", "daily_cap", "alerted"]
    );
}

#[tokio::test]
async fn whoever_waited_longest_is_asked_first() {
    let db = connect().await;
    let spot = somewhere();
    let (_, all) = drivers_at(&db, spot, 6).await;
    let mut asked = Vec::new();
    // Every 4 hours, so nobody is cooling down and only the order decides.
    for time in ["2026-12-21T06:00", "2026-12-21T10:00", "2026-12-21T14:00"] {
        let now = at(time);
        let s = shortage(&db, spot, now).await;
        asked.extend(drivers(&check(&db, &s, now).await));
    }
    assert_eq!(asked.len(), 6);
    assert_eq!(HashSet::<String>::from_iter(asked), HashSet::from_iter(all));
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_at_the_same_moment_never_share_a_driver() {
    let db: Arc<Database> = connect().await;
    let spot = somewhere();
    drivers_at(&db, spot, 5).await;
    let now = at("2026-12-21T09:00");
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let (db, s) = (db.clone(), shortage(&db, spot, now).await);
        tasks.push(tokio::spawn(async move { check(&db, &s, now).await }));
    }
    let mut chosen = Vec::new();
    for task in tasks {
        chosen.extend(drivers(&task.await.unwrap()));
    }
    assert_eq!(chosen.len(), 5);
    assert_eq!(HashSet::<String>::from_iter(chosen).len(), 5);
}

#[tokio::test]
async fn a_request_about_to_end_or_booked_again_alerts_nobody() {
    let db = connect().await;
    let spot = somewhere();
    drivers_at(&db, spot, 6).await;
    let now = at("2026-12-21T09:00");

    let mut s = shortage(&db, spot, now).await;
    s.time_left = Duration::from_secs(19);
    assert_eq!(check(&db, &s, now).await.outcome, "too_late");

    let first = shortage(&db, spot, now).await;
    assert_eq!(check(&db, &first, now).await.outcome, "alerted");
    // Cancelled, and booked again by the same rider.
    let soon = now + TimeDelta::minutes(5);
    let again = shortage_by(&db, &first.rider_id, spot, soon).await;
    assert_eq!(check(&db, &again, soon).await.outcome, "repeat");
    let later = now + TimeDelta::minutes(11);
    let again = shortage_by(&db, &first.rider_id, spot, later).await;
    assert_eq!(check(&db, &again, later).await.outcome, "alerted");
}

fn live() -> Limits {
    Limits {
        mode: AlertMode::Live,
        ..limits()
    }
}

#[tokio::test]
async fn an_alert_that_never_went_out_uses_nothing_up() {
    let db = connect().await;
    let spot = somewhere();
    drivers_at(&db, spot, 1).await;
    let now = at("2026-12-21T09:00");
    let mut outcomes = Vec::new();
    for result in [
        SendResult::Failed("provider_unreachable"),
        SendResult::Withdrawn("search_over"),
        SendResult::Unknown,
        SendResult::Accepted,
    ] {
        let s = shortage(&db, spot, now).await;
        let check = store::check(&db, &s, &live(), now).await.unwrap();
        outcomes.push(check.outcome);
        if let Some(chosen) = check.chosen.first() {
            store::finish_send(&db, &chosen.alert_id, result).await.unwrap();
        }
    }
    // The third may have gone out, so the driver is cooling down after it.
    assert_eq!(
        outcomes,
        ["alerted", "alerted", "alerted", "nobody_eligible"]
    );
    // A dry run looks at its own limits only.
    let s = shortage(&db, spot, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "alerted");
}

#[tokio::test]
async fn dispatch_knows_who_was_alerted_for_a_request() {
    let db = connect().await;
    let spot = somewhere();
    let (_, ids) = drivers_at(&db, spot, 4).await;
    let now = at("2026-12-21T09:00");
    let live_one = shortage(&db, spot, now).await;
    let alerted =
        drivers(&store::check(&db, &live_one, &live(), now).await.unwrap());
    assert_eq!(alerted.len(), 2);
    // A dry run alerts nobody.
    let dry_one = shortage(&db, spot, now).await;
    assert_eq!(drivers(&check(&db, &dry_one, now).await).len(), 2);

    let mut asked = ids.clone();
    asked.push(ulid_string());
    let found = |request: String| {
        let (db, asked) = (&db, &asked);
        async move { store::alerted_for(db, &request, asked).await.unwrap() }
    };
    assert_eq!(found(live_one.request_id.clone()).await, alerted);
    assert!(found(dry_one.request_id.clone()).await.is_empty());
    assert!(found(ulid_string()).await.is_empty());
    // Only the drivers asked about.
    let others: Vec<String> =
        ids.iter().filter(|id| !alerted.contains(*id)).cloned().collect();
    assert!(
        store::alerted_for(&db, &live_one.request_id, &others)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_chosen_driver_is_looked_at_again_before_sending() {
    let db = connect().await;
    let spot = somewhere();
    let (_, ids) = drivers_at(&db, spot, 5).await;
    let now = at("2026-12-21T09:00");
    let s = shortage(&db, spot, now).await;
    let recheck = async |id: &str, now| {
        store::recheck(&db, &s, id, now).await.unwrap().map(|t| t.token)
    };
    assert_eq!(recheck(&ids[0], now).await, Ok(format!("token-{}", ids[0])));

    // A new token is the one used.
    let sql = "UPDATE profile SET device_token = 'new-' || id WHERE id = $1";
    exec(&db, sql, vec![ids[0].as_str().into()]).await;
    assert_eq!(recheck(&ids[0], now).await, Ok(format!("new-{}", ids[0])));

    standby::turn_off_for_shift(&db, &ids[1], OffReason::WentOffline)
        .await
        .unwrap();
    assert_eq!(recheck(&ids[1], now).await, Err("opted_out"));
    db.tracking_go_online(&ids[2], At::observed(Utc::now())).await.unwrap();
    assert_eq!(recheck(&ids[2], now).await, Err("online"));
    standby::forget_push_token(&db, &ids[3]).await.unwrap();
    assert_eq!(recheck(&ids[3], now).await, Err("unreachable"));
    let sql = "UPDATE driver SET activated = FALSE WHERE id = $1";
    exec(&db, sql, vec![ids[4].as_str().into()]).await;
    assert_eq!(recheck(&ids[4], now).await, Err("may_not_work"));
}

#[tokio::test]
async fn riders_are_offered_only_what_someone_can_be_alerted_for() {
    let db = connect().await;
    let spot = somewhere();
    let (area, ids) = drivers_at(&db, spot, 1).await;
    let now = at("2026-12-21T09:00");
    let offered = async |limits: &Limits| {
        store::alertable_categories(&db, spot.0, spot.1, limits, now)
            .await
            .unwrap()
    };
    assert_eq!(offered(&live()).await, [VehicleCategory::Bike]);
    assert_eq!(offered(&limits()).await, [], "nobody hears of a dry run");

    seed_standby_driver(&db, &area, "Auto").await;
    let sql = "UPDATE profile SET push_permission = FALSE WHERE id = $1";
    exec(&db, sql, vec![ids[0].as_str().into()]).await;
    assert_eq!(offered(&live()).await, [VehicleCategory::Auto]);

    // The only one left is now cooling down.
    let mut s = shortage(&db, spot, now).await;
    s.categories = vec![VehicleCategory::Auto];
    let check = store::check(&db, &s, &live(), now).await.unwrap();
    assert_eq!(check.chosen.len(), 1);
    assert_eq!(offered(&live()).await, []);
}

/// Dispatch offers a driver only what their app accepts, so Standby alerts for
/// no more, and riders can book no more on the strength of it.
#[tokio::test]
async fn only_categories_the_app_accepts_are_alerted_for() {
    let db = connect().await;
    let spot = somewhere();
    let area = seed_standby_area(&db, spot.0, spot.1).await;
    let id = seed_standby_driver(&db, &area, "Swift").await;
    exec(
        &db,
        "INSERT INTO vehicle_category_mappings \
             (vehicle_id, category, driver_id, is_active) \
         SELECT id, 'Standard', driver_id, TRUE FROM vehicle \
         WHERE driver_id = $1",
        vec![id.as_str().into()],
    )
    .await;
    let now = at("2026-12-21T09:00");
    let outcome = async |category: VehicleCategory| {
        let mut s = shortage(&db, spot, now).await;
        s.categories = vec![category];
        let check = check(&db, &s, now).await;
        (check.outcome, check.held_back.keys().next().copied())
    };
    let offered = async || {
        store::alertable_categories(&db, spot.0, spot.1, &live(), now)
            .await
            .unwrap()
    };
    // Not reported: every assigned category, as before.
    assert_eq!(
        offered().await,
        [VehicleCategory::Standard, VehicleCategory::Swift]
    );

    let swift = ["Swift".to_owned()];
    standby::set_accepted_categories(&db, &id, Some(&swift)).await.unwrap();
    assert_eq!(
        outcome(VehicleCategory::Standard).await,
        ("nobody_eligible", Some("other_vehicle"))
    );
    assert_eq!(offered().await, [VehicleCategory::Swift]);
    assert_eq!(outcome(VehicleCategory::Swift).await, ("alerted", None));

    standby::set_accepted_categories(&db, &id, None).await.unwrap();
    assert_eq!(standby::accepted_categories(&db, &id).await.unwrap(), None);
}

#[tokio::test]
async fn old_checks_are_deleted_with_their_alerts() {
    let db = connect().await;
    let spot = somewhere();
    let (_, ids) = drivers_at(&db, spot, 1).await;
    let now = at("2020-01-06T09:00");
    let s = shortage(&db, spot, now).await;
    assert_eq!(check(&db, &s, now).await.outcome, "alerted");
    let deleted =
        store::delete_before(&db, at("2020-01-07T00:00")).await.unwrap();
    assert!(deleted >= 1);
    // The driver's alert went too: nothing left for the cooldown to see.
    let s = shortage(&db, spot, now).await;
    assert_eq!(drivers(&check(&db, &s, now).await), HashSet::from_iter(ids));
}
