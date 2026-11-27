//! Route deviation storage against a real Postgres (`TEST_DATABASE_URL`).

mod common;

use api::jobs::safety_retention;
use api::queries::route_deviations::{self as store, EndReason, NewDeviation};
use api::tracking::route_deviation::Run;
use chrono::{DateTime, Duration, Utc};
use common::{connect, seed_driver, seed_ride_request, seed_rider};
use db_store::Database;
use sea_orm::{ConnectionTrait, DbBackend, Statement};

struct Trip {
    ride: String,
    driver: String,
    rider: String,
}

async fn trip(db: &Database, status: &str) -> Trip {
    let rider = seed_rider(db).await;
    let driver = seed_driver(db).await;
    let ride = seed_ride_request(db, &rider, &driver, 300, status).await;
    Trip {
        ride,
        driver,
        rider,
    }
}

fn run_at(start: DateTime<Utc>, max_m: f64) -> Run {
    Run {
        started_at: start,
        start: (36.812_345, -1.291_234),
        fixes: 3,
        last_off_at: start + Duration::seconds(60),
        max_m,
        max_pos: (36.823_456, -1.287_654),
        confirmed: true,
        written_max_m: max_m,
        written_at: start + Duration::seconds(60),
    }
}

async fn open(db: &Database, t: &Trip, run: &Run) -> Option<String> {
    store::open(
        db,
        &NewDeviation {
            ride_id: &t.ride,
            driver_id: &t.driver,
            customer_id: &t.rider,
            run,
        },
    )
    .await
    .unwrap()
}

async fn exec(db: &Database, sql: &str, values: Vec<sea_orm::Value>) {
    db.conn()
        .execute(Statement::from_sql_and_values(
            DbBackend::Postgres,
            sql,
            values,
        ))
        .await
        .unwrap();
}

#[tokio::test]
async fn one_open_deviation_per_trip_and_a_new_one_after_it_ends() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let now = Utc::now();
    let first = open(&db, &t, &run_at(now, 300.0)).await;
    assert!(first.is_some());
    // A second location update racing the first writes nothing.
    assert_eq!(open(&db, &t, &run_at(now, 350.0)).await, None);

    let n = store::end(
        &db,
        &t.ride,
        now + Duration::seconds(90),
        EndReason::BackOnRoute,
    )
    .await
    .unwrap();
    assert_eq!(n, 1);
    // Ending again finds nothing open.
    let n =
        store::end(&db, &t.ride, now, EndReason::BackOnRoute).await.unwrap();
    assert_eq!(n, 0);

    let second =
        open(&db, &t, &run_at(now + Duration::seconds(300), 400.0)).await;
    assert!(second.is_some() && second != first);
    let rows = store::for_ride(&db, &t.ride).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].end_reason.as_deref(), Some("back_on_route"));
    assert_eq!(rows[0].duration_s, 90);
    assert_eq!(rows[1].ended_at, None);
}

#[tokio::test]
async fn growth_only_moves_forward() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let now = Utc::now();
    open(&db, &t, &run_at(now, 300.0)).await.unwrap();

    let mut further = run_at(now, 900.0);
    further.last_off_at = now + Duration::seconds(200);
    further.max_pos = (36.9, -1.2);
    assert_eq!(store::grow(&db, &t.ride, &further).await.unwrap(), 1);

    // A stale update (closer, earlier) changes nothing.
    let mut stale = run_at(now, 500.0);
    stale.max_pos = (36.0, -1.0);
    store::grow(&db, &t.ride, &stale).await.unwrap();

    let row = &store::for_ride(&db, &t.ride).await.unwrap()[0];
    assert_eq!(row.max_distance_m, 900.0);
    assert_eq!(row.duration_s, 200);
    assert_eq!(
        (row.max_area_lat, row.max_area_lng),
        (Some(-1.2), Some(36.9))
    );
}

#[tokio::test]
async fn the_rider_is_told_at_most_twice_a_trip() {
    let db = connect().await;
    let t = trip(&db, "Inprogress").await;
    let now = Utc::now();
    let mut claims = Vec::new();
    for i in 0..3 {
        let id = open(&db, &t, &run_at(now + Duration::minutes(i * 10), 300.0))
            .await
            .unwrap();
        claims.push(
            store::claim_rider_notice(&db, &id, &t.ride, 2).await.unwrap(),
        );
        // The same deviation is never claimed twice.
        assert!(
            !store::claim_rider_notice(&db, &id, &t.ride, 2).await.unwrap()
        );
        store::end(
            &db,
            &t.ride,
            now + Duration::minutes(i * 10 + 5),
            EndReason::BackOnRoute,
        )
        .await
        .unwrap();
    }
    assert_eq!(claims, [true, true, false]);
}

#[tokio::test]
async fn the_sweep_closes_deviations_on_finished_trips_only() {
    let db = connect().await;
    let live = trip(&db, "Inprogress").await;
    let done = trip(&db, "Inprogress").await;
    let now = Utc::now();
    open(&db, &live, &run_at(now, 300.0)).await.unwrap();
    open(&db, &done, &run_at(now, 300.0)).await.unwrap();
    exec(
        &db,
        "UPDATE ride_requests SET request_status = 'Completed' WHERE id = $1",
        vec![done.ride.clone().into()],
    )
    .await;

    assert!(store::close_finished_rides(&db).await.unwrap() >= 1);

    let live_row = &store::for_ride(&db, &live.ride).await.unwrap()[0];
    assert_eq!(live_row.ended_at, None);
    let done_row = &store::for_ride(&db, &done.ride).await.unwrap()[0];
    assert_eq!(done_row.end_reason.as_deref(), Some("ride_ended"));
    // Ended as of the last fix known to be off the route.
    assert_eq!(done_row.ended_at, Some(done_row.last_off_at));
    assert_eq!(done_row.ride_status, "Completed");
}

#[tokio::test]
async fn the_list_puts_open_ones_first_and_rounds_positions() {
    let db = connect().await;
    let ended = trip(&db, "Inprogress").await;
    let going = trip(&db, "Inprogress").await;
    let now = Utc::now();
    // The ended one is newer, so only "open first" puts it second.
    open(&db, &going, &run_at(now - Duration::minutes(5), 300.0))
        .await
        .unwrap();
    open(&db, &ended, &run_at(now, 300.0)).await.unwrap();
    store::end(
        &db,
        &ended.ride,
        now + Duration::seconds(90),
        EndReason::BackOnRoute,
    )
    .await
    .unwrap();

    let rows = store::list(&db, false, 500).await.unwrap();
    let pos = |ride: &str| rows.iter().position(|r| r.ride_id == ride).unwrap();
    assert!(pos(&going.ride) < pos(&ended.ride));
    let open_only = store::list(&db, true, 500).await.unwrap();
    assert!(open_only.iter().all(|r| r.ended_at.is_none()));
    assert!(open_only.iter().any(|r| r.ride_id == going.ride));

    let row = &rows[pos(&going.ride)];
    assert_eq!(
        (row.start_area_lat, row.start_area_lng),
        (Some(-1.29), Some(36.81))
    );
    assert_eq!(row.driver_id, going.driver);
    assert!(row.driver_name.is_some());
    assert_eq!(row.ride_status, "Inprogress");
}

#[tokio::test]
async fn retention_drops_positions_then_rows_unless_a_case_holds_them() {
    let db = connect().await;
    let old = trip(&db, "Completed").await;
    let ancient = trip(&db, "Completed").await;
    let held = trip(&db, "Completed").await;
    let now = Utc::now();
    for t in [&old, &ancient, &held] {
        open(&db, t, &run_at(now, 300.0)).await.unwrap();
    }
    let age = |t: &Trip, days: i64| {
        let ride = t.ride.clone();
        let db = db.clone();
        async move {
            exec(
                &db,
                "UPDATE ride_route_deviations SET \
                   started_at = NOW() - make_interval(days => $2::int), \
                   last_off_at = NOW() - make_interval(days => $2::int), \
                   ended_at = NOW() - make_interval(days => $2::int), \
                   end_reason = 'ride_ended' WHERE ride_id = $1",
                vec![ride.into(), (days as i32).into()],
            )
            .await
        }
    };
    age(&old, 100).await;
    age(&ancient, 800).await;
    age(&held, 800).await;
    // An unresolved driver case on the held trip.
    exec(
        &db,
        "INSERT INTO safety_cases (id, reference, kind, category, severity, \
           reporter_id, ride_id, snapshot, triggered_at) \
         VALUES ($1, $2, 'report', 'other', 'standard', $3, $4, '{}', NOW())",
        vec![
            utils::gen_strings::ulid_string().into(),
            format!("SW-T{}", &held.ride[18..]).into(),
            held.driver.clone().into(),
            held.ride.clone().into(),
        ],
    )
    .await;

    let swept = safety_retention::run_once(&db, 90, 730).await.unwrap();
    assert!(swept.deviation_locations >= 1);
    assert!(swept.deviations >= 1);

    let old_row = &store::for_ride(&db, &old.ride).await.unwrap()[0];
    assert_eq!((old_row.start_area_lat, old_row.max_area_lat), (None, None));
    assert!(store::for_ride(&db, &ancient.ride).await.unwrap().is_empty());
    let held_row = &store::for_ride(&db, &held.ride).await.unwrap()[0];
    assert!(held_row.start_area_lat.is_some());
}
