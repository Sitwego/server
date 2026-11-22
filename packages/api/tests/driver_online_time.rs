//! Driver online sessions and activity intervals, against the real database.
//!
//! Each test works at its own randomised instant decades ahead, so its
//! sessions and the days it reports on cannot meet another test's. The reaper
//! sweeps every open session in the shared database, though, so the tests in
//! this binary take turns (`SERIAL`) and only assert about their own drivers.

mod common;

use std::sync::Arc;

use api::cache::keys::{driver_location_info_key, on_driver_location_key};
use api::cache::read_writer::set_driver_location_info;
use api::dispatch::dispatch::DriverPoolManager;
use api::helper::create_bucket_key;
use api::jobs::online_session_reaper;
use api::online_time::report::time_reports;
use api::online_time::{
    Activity, Progress, Quality, RideOutcome, SessionEnd, local_date,
    local_midnight,
};
use api::queries::online_tracking::{
    At, IntervalRow, OfflineOutcome, OnlineTrackingQueries,
};
use api::types::{DriverId, DriverLocation, TimeStamp, VehicleCategory};
use chrono::{DateTime, Duration, NaiveDate, SubsecRound, Utc};
use common::{
    connect, connect_redis, seed_driver, seed_ride_request, seed_rider,
};
use db_store::Database;
use fred::prelude::{GeoInterface, KeysInterface, SortedSetsInterface};
use fred::types::geo::{GeoPosition, GeoValue};
use redis_store::RedisConnectionPool;
use redis_store::r_types::{GeoPoint, Latitude, Longitude};
use sea_orm::{ConnectionTrait, DbBackend, FromQueryResult, Statement};
use tokio::sync::Mutex;
use utils::gen_strings::ulid_string;

static SERIAL: Mutex<()> = Mutex::const_new(());

const GRACE: Duration = Duration::minutes(5);

struct Harness {
    db: Arc<Database>,
    redis: Arc<RedisConnectionPool>,
    pool: DriverPoolManager,
    /// A local midnight far in the future, unique to this test.
    t0: DateTime<Utc>,
}

impl Harness {
    async fn new() -> Self {
        let redis = connect_redis().await;
        let tag = ulid_string();
        let pool = DriverPoolManager::new(
            redis.clone(),
            format!("{{test-{tag}}}:pool").as_str(),
            format!("{{test-{tag}}}:inflight").as_str(),
            format!("{{test-{tag}}}:request").as_str(),
        )
        .await
        .expect("pool manager");
        let far = Utc::now()
            + Duration::days(365 * 50)
            + Duration::days(i64::from(rand::random::<u16>()));
        Self {
            db: connect().await,
            redis,
            pool,
            t0: local_midnight(local_date(far)),
        }
    }

    fn at(&self, secs: i64) -> At {
        At::observed(self.t0 + Duration::seconds(secs))
    }

    fn day(&self) -> NaiveDate {
        local_date(self.t0)
    }

    async fn driver(&self) -> String {
        seed_driver(&self.db).await
    }

    async fn ride(&self, driver: &str, status: &str) -> String {
        let rider = seed_rider(&self.db).await;
        seed_ride_request(&self.db, &rider, driver, 100, status).await
    }

    async fn set_status(&self, ride: &str, status: &str) {
        self.db
            .conn()
            .execute(Statement::from_sql_and_values(
                DbBackend::Postgres,
                "UPDATE ride_requests SET request_status = $2::ride_request_status \
                 WHERE id = $1",
                vec![ride.into(), status.into()],
            ))
            .await
            .expect("set ride status");
    }

    /// A ride from accept to completion, `secs` apart per stage.
    async fn full_ride(&self, driver: &str, start: i64, stage: i64) -> String {
        let ride = self.ride(driver, "Accepted").await;
        let db = &self.db;
        db.tracking_ride_progress(
            driver,
            &ride,
            Activity::ToPickup,
            self.at(start),
        )
        .await
        .unwrap();
        db.tracking_ride_progress(
            driver,
            &ride,
            Activity::WaitingAtPickup,
            self.at(start + stage),
        )
        .await
        .unwrap();
        db.tracking_ride_progress(
            driver,
            &ride,
            Activity::OnTrip,
            self.at(start + 2 * stage),
        )
        .await
        .unwrap();
        let end = db
            .tracking_ride_ended(
                driver,
                &ride,
                RideOutcome::Completed,
                self.at(start + 3 * stage),
            )
            .await
            .unwrap();
        assert!(end.stay_online);
        ride
    }

    /// A location ping received by the server at `at`.
    async fn ping(&self, driver: &str, at: DateTime<Utc>) {
        let position = DriverLocation {
            timestamp: TimeStamp(at),
            location: GeoPoint {
                lat: Latitude(-1.286389),
                lon: Longitude(36.817223),
            },
            distance: None,
            driver_id: DriverId(driver.to_string()),
            vehicle_category: VehicleCategory::Swift,
            received_at: Some(at),
            accuracy_m: Some(8.0),
            heading: None,
        };
        set_driver_location_info(
            &self.redis,
            driver_location_info_key(DriverId(driver.to_string())),
            &position,
            &None,
            &None,
            &None,
            &600,
        )
        .await
        .expect("set location info");
    }

    /// An idle ping into the geo bucket for `at`, the way the drainer writes
    /// it: what presence reads to call a pool member online.
    async fn ping_idle(&self, driver: &str, at: DateTime<Utc>) {
        let key = on_driver_location_key(
            &create_bucket_key(30, TimeStamp(at)),
            &VehicleCategory::Swift,
        );
        let _: () = self
            .redis
            .pool
            .geoadd(
                &key,
                None,
                false,
                GeoValue {
                    coordinates: GeoPosition {
                        longitude: 36.817223,
                        latitude: -1.286389,
                    },
                    member: driver.into(),
                },
            )
            .await
            .expect("geoadd");
        let _: () =
            self.redis.pool.expire(&key, 600, None).await.expect("expire");
        self.ping(driver, at).await;
    }

    async fn sweep(&self, secs: i64) -> online_session_reaper::Sweep {
        online_session_reaper::run_once(
            &self.db,
            &self.redis,
            &self.pool,
            GRACE,
            self.t0 + Duration::seconds(secs),
        )
        .await
        .expect("sweep")
    }

    async fn in_pool(&self, driver: &str) -> bool {
        let score: Option<f64> = self
            .redis
            .pool
            .zscore(&self.pool.pool_key, driver)
            .await
            .expect("zscore");
        score.is_some()
    }

    async fn intervals(&self, driver: &str) -> Vec<IntervalRow> {
        IntervalRow::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT id, session_id, driver_id, state, ride_request_id, \
                    started_at, ended_at, end_reason, end_inferred, \
                    gap_detected_at, had_gap \
             FROM driver_activity_intervals WHERE driver_id = $1 \
             ORDER BY started_at, id",
            vec![driver.into()],
        ))
        .all(self.db.conn())
        .await
        .expect("intervals")
    }

    async fn open_count(&self, driver: &str) -> (i64, i64) {
        #[derive(FromQueryResult)]
        struct Counts {
            sessions: i64,
            intervals: i64,
        }
        let counts = Counts::find_by_statement(Statement::from_sql_and_values(
            DbBackend::Postgres,
            "SELECT \
               (SELECT COUNT(*) FROM driver_online_sessions \
                 WHERE driver_id = $1 AND ended_at IS NULL) AS sessions, \
               (SELECT COUNT(*) FROM driver_activity_intervals \
                 WHERE driver_id = $1 AND ended_at IS NULL) AS intervals",
            vec![driver.into()],
        ))
        .one(self.db.conn())
        .await
        .expect("counts")
        .expect("one row");
        (counts.sessions, counts.intervals)
    }

    /// Today's summary for `driver`, as of `secs` after `t0`.
    async fn today(
        &self,
        driver: &str,
        secs: i64,
    ) -> api::online_time::Summary {
        self.report(driver, self.day(), self.day(), secs).await.totals
    }

    async fn report(
        &self,
        driver: &str,
        from: NaiveDate,
        to: NaiveDate,
        secs: i64,
    ) -> api::online_time::report::TimeReport {
        time_reports(
            &self.db,
            &[driver.to_owned()],
            from,
            to,
            (self.t0 + Duration::seconds(secs)).trunc_subsecs(0),
        )
        .await
        .expect("report")
        .pop()
        .expect("one report")
    }
}

fn assert_tiles(s: &api::online_time::Summary) {
    assert_eq!(
        s.online_secs,
        s.available_secs
            + s.to_pickup_secs
            + s.waiting_at_pickup_secs
            + s.on_trip_secs
            + s.unknown_secs,
        "{s:?}"
    );
}

#[tokio::test]
async fn a_session_with_no_rides_is_all_available() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;

    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let out =
        h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(3600))
            .await
            .unwrap();
    assert_eq!(out, OfflineOutcome::Ended);

    let s = h.today(&d, 7200).await;
    assert_eq!(s.online_secs, 3600);
    assert_eq!(s.available_secs, 3600);
    assert_eq!(s.engaged_secs, 0);
    assert_eq!(s.engaged_pct, Some(0.0));
    assert_eq!(s.quality, Quality::Complete);
    assert_eq!(h.open_count(&d).await, (0, 0));
}

#[tokio::test]
async fn several_completed_rides_split_into_their_stages() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;

    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    h.full_ride(&d, 600, 300).await;
    h.full_ride(&d, 2400, 600).await;
    h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(7200))
        .await
        .unwrap();

    let s = h.today(&d, 7200).await;
    assert_eq!(s.online_secs, 7200);
    assert_eq!(s.to_pickup_secs, 900);
    assert_eq!(s.waiting_at_pickup_secs, 900);
    assert_eq!(s.on_trip_secs, 900);
    assert_eq!(s.engaged_secs, 2700);
    assert_eq!(s.available_secs, 4500);
    assert_eq!(s.completed_rides, 2);
    assert_eq!(s.engaged_pct, Some(37.5));
    assert_tiles(&s);
}

#[tokio::test]
async fn cancelled_rides_keep_their_time_and_count_separately() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();

    // Cancelled on the way to pickup.
    let first = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &first, Activity::ToPickup, h.at(100))
        .await
        .unwrap();
    let end =
        h.db.tracking_ride_ended(&d, &first, RideOutcome::Canceled, h.at(400))
            .await
            .unwrap();
    assert!(end.stay_online, "back to available after a cancel");

    // Cancelled while waiting at pickup.
    let second = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &second, Activity::ToPickup, h.at(1000))
        .await
        .unwrap();
    h.db.tracking_ride_progress(
        &d,
        &second,
        Activity::WaitingAtPickup,
        h.at(1300),
    )
    .await
    .unwrap();
    h.db.tracking_ride_ended(&d, &second, RideOutcome::Canceled, h.at(1500))
        .await
        .unwrap();

    let s = h.today(&d, 2000).await;
    assert_eq!(s.to_pickup_secs, 300 + 300);
    assert_eq!(s.waiting_at_pickup_secs, 200);
    assert_eq!(s.cancelled_rides, 2);
    assert_eq!(s.completed_rides, 0);
    assert_eq!(s.online_secs, 2000);
    assert_tiles(&s);
    let open = h.intervals(&d).await.pop().unwrap();
    assert_eq!(open.state, "AVAILABLE");
    assert!(open.ended_at.is_none());
}

#[tokio::test]
async fn duplicates_and_retries_record_nothing_twice() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;

    let first = h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let again = h.db.tracking_go_online(&d, h.at(10)).await.unwrap();
    assert_eq!(first.id, again.id);

    let ride = h.ride(&d, "Accepted").await;
    for secs in [100, 101, 102] {
        h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(secs))
            .await
            .unwrap();
    }
    for secs in [200, 205] {
        h.db.tracking_ride_progress(
            &d,
            &ride,
            Activity::WaitingAtPickup,
            h.at(secs),
        )
        .await
        .unwrap();
    }
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(300))
        .await
        .unwrap();
    // A retried accept after the trip started is stale.
    let late =
        h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(310))
            .await
            .unwrap();
    assert_eq!(late, Progress::Ignore);
    h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(900))
        .await
        .unwrap();
    let repeat =
        h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(905))
            .await
            .unwrap();
    assert!(repeat.stay_online);

    let states: Vec<String> =
        h.intervals(&d).await.into_iter().map(|i| i.state).collect();
    assert_eq!(
        states,
        [
            "AVAILABLE",
            "TO_PICKUP",
            "WAITING_AT_PICKUP",
            "ON_TRIP",
            "AVAILABLE"
        ]
    );
    let s = h.today(&d, 1000).await;
    assert_eq!(s.completed_rides, 1);
    assert_eq!(s.to_pickup_secs, 100);
    assert_eq!(s.online_secs, 1000);
    assert_tiles(&s);
}

#[tokio::test]
async fn concurrent_transitions_leave_one_open_session_and_interval() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;

    let onlines = futures::future::join_all(
        (0..8).map(|_| h.db.tracking_go_online(&d, h.at(0))),
    )
    .await;
    let ids: std::collections::HashSet<String> =
        onlines.into_iter().map(|s| s.unwrap().id).collect();
    assert_eq!(ids.len(), 1, "every racing go-online lands on one session");

    let ride = h.ride(&d, "Accepted").await;
    let accepts = futures::future::join_all((0..8).map(|_| {
        h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(60))
    }))
    .await;
    assert!(accepts.iter().all(Result::is_ok));
    assert_eq!(h.open_count(&d).await, (1, 1));
    assert_eq!(h.intervals(&d).await.len(), 2);
}

#[tokio::test]
async fn out_of_order_events_never_move_backwards() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(60))
        .await
        .unwrap();
    // The start lands before the arrival.
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(300))
        .await
        .unwrap();
    let arrival = h
        .db
        .tracking_ride_progress(&d, &ride, Activity::WaitingAtPickup, h.at(280))
        .await
        .unwrap();
    assert_eq!(arrival, Progress::Ignore);

    // A delayed event carrying an earlier instant cannot reach back before
    // the interval it closes.
    h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(200))
        .await
        .unwrap();
    let rows = h.intervals(&d).await;
    let trip = rows.iter().find(|i| i.state == "ON_TRIP").unwrap();
    assert_eq!(trip.ended_at, trip.started_at.into());
    let s = h.today(&d, 600).await;
    assert_eq!(s.waiting_at_pickup_secs, 0);
    assert_tiles(&s);
}

#[tokio::test]
async fn going_offline_mid_trip_ends_the_session_with_the_ride() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(60))
        .await
        .unwrap();
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(300))
        .await
        .unwrap();

    let out =
        h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(400))
            .await
            .unwrap();
    assert_eq!(out, OfflineOutcome::Deferred);
    let end =
        h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(900))
            .await
            .unwrap();
    assert!(
        !end.stay_online,
        "no new requests after asking to go offline"
    );
    assert_eq!(h.open_count(&d).await, (0, 0));

    let s = h.today(&d, 1200).await;
    assert_eq!(s.online_secs, 900);
    assert_eq!(s.on_trip_secs, 600);
    assert_eq!(s.completed_rides, 1);
    assert_tiles(&s);
}

#[tokio::test]
async fn going_online_mid_trip_cancels_a_pending_offline() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(60))
        .await
        .unwrap();
    h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(100))
        .await
        .unwrap();
    let session = h.db.tracking_go_online(&d, h.at(120)).await.unwrap();
    assert!(session.offline_requested_at.is_none());
    let end =
        h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(600))
            .await
            .unwrap();
    assert!(end.stay_online);
}

#[tokio::test]
async fn offline_then_online_is_two_sessions_and_the_gap_is_not_counted() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    let first = h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(600))
        .await
        .unwrap();
    // A repeated go-offline is harmless.
    let again =
        h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(610))
            .await
            .unwrap();
    assert_eq!(again, OfflineOutcome::NoSession);
    let second = h.db.tracking_go_online(&d, h.at(1800)).await.unwrap();
    assert_ne!(first.id, second.id);

    let s = h.today(&d, 2400).await;
    assert_eq!(s.online_secs, 600 + 600);
    assert_eq!(s.available_secs, 1200);
    assert_tiles(&s);
}

#[tokio::test]
async fn a_silent_available_driver_is_ended_at_their_last_ping() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.pool.add_driver(&d, 1.0).await.unwrap();
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();

    // Pinging until minute 4, then silence. A short gap is tolerated.
    h.ping(&d, h.t0 + Duration::minutes(4)).await;
    h.sweep(6 * 60).await;
    assert_eq!(h.open_count(&d).await, (1, 1), "within the grace period");
    assert!(h.in_pool(&d).await);

    h.sweep(10 * 60).await;
    assert_eq!(h.open_count(&d).await, (0, 0));
    assert!(!h.in_pool(&d).await, "a stale driver leaves dispatch");

    let s = h.today(&d, 3600).await;
    assert_eq!(
        s.online_secs, 240,
        "time after the last ping is not counted"
    );
    assert_eq!(s.available_secs, 240);
    assert_eq!(s.quality, Quality::Partial, "the end was inferred");
}

#[tokio::test]
async fn a_silent_trip_is_flagged_never_ended() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Inprogress").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(0))
        .await
        .unwrap();
    h.ping(&d, h.t0 + Duration::minutes(1)).await;

    // Long past the grace period: still on the trip, but unresolved.
    let sweep = h.sweep(20 * 60).await;
    assert!(sweep.gaps_flagged >= 1);
    assert_eq!(h.open_count(&d).await, (1, 1));
    let s = h.today(&d, 20 * 60).await;
    assert_eq!(s.quality, Quality::Unresolved);
    assert_eq!(s.on_trip_secs, 60 + 120, "counted to last ping + window");
    assert_eq!(s.unknown_secs, 20 * 60 - 180);
    assert_tiles(&s);

    // Pings return; the gap clears and the trip's time counts again.
    h.ping(&d, h.t0 + Duration::minutes(25)).await;
    h.sweep(25 * 60).await;
    h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(30 * 60))
        .await
        .unwrap();
    let s = h.today(&d, 30 * 60).await;
    assert_eq!(s.on_trip_secs, 30 * 60);
    assert_eq!(s.unknown_secs, 0);
    assert_eq!(s.quality, Quality::Partial, "the interval had a gap");
}

#[tokio::test]
async fn missed_ride_hooks_are_reconciled_from_ride_status() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    h.ping(&d, h.t0 + Duration::minutes(2)).await;

    // Accepted, but the accept hook never ran.
    let ride = h.ride(&d, "Accepted").await;
    h.sweep(120).await;
    let open = h.intervals(&d).await.pop().unwrap();
    assert_eq!(open.state, "TO_PICKUP");
    assert_eq!(open.ride_request_id.as_deref(), Some(ride.as_str()));

    // Completed, but the end hook never ran.
    h.set_status(&ride, "Completed").await;
    h.ping(&d, h.t0 + Duration::minutes(3)).await;
    h.sweep(180).await;
    let rows = h.intervals(&d).await;
    let pickup = rows.iter().find(|i| i.state == "TO_PICKUP").unwrap();
    assert_eq!(pickup.end_reason.as_deref(), Some("ride_completed"));
    assert!(pickup.end_inferred);
    assert_eq!(rows.last().unwrap().state, "AVAILABLE");
    assert_eq!(h.open_count(&d).await, (1, 1));
}

#[tokio::test]
async fn state_survives_a_backend_restart() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    let session = h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::ToPickup, h.at(60))
        .await
        .unwrap();

    // A fresh process: new pool, nothing in memory.
    let restarted = connect().await;
    let (current, interval) =
        restarted.tracking_current(&d).await.unwrap().unwrap();
    assert_eq!(current.id, session.id);
    let interval = interval.unwrap();
    assert_eq!(interval.state, "TO_PICKUP");
    // And an app restart calling go-online again resumes it.
    let resumed = restarted.tracking_go_online(&d, h.at(90)).await.unwrap();
    assert_eq!(resumed.id, session.id);
    assert_eq!(h.open_count(&d).await, (1, 1));
}

#[tokio::test]
async fn a_session_across_midnight_counts_on_both_days() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    // 23:00 to 01:30 local, a ride from 23:30 to 00:30.
    let eleven = -3600;
    h.db.tracking_go_online(&d, h.at(eleven)).await.unwrap();
    let ride = h.ride(&d, "Accepted").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(-1800))
        .await
        .unwrap();
    h.db.tracking_ride_ended(&d, &ride, RideOutcome::Completed, h.at(1800))
        .await
        .unwrap();
    h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(5400))
        .await
        .unwrap();

    let yesterday = h.day().pred_opt().unwrap();
    let report = h.report(&d, yesterday, h.day(), 7200).await;
    let (first, second) = (&report.days[0].summary, &report.days[1].summary);
    assert_eq!(first.online_secs, 3600);
    assert_eq!(first.on_trip_secs, 1800);
    assert_eq!(first.completed_rides, 0, "counted where it completed");
    assert_eq!(second.online_secs, 5400);
    assert_eq!(second.on_trip_secs, 1800);
    assert_eq!(second.completed_rides, 1);
    assert_eq!(report.totals.online_secs, 9000);
    assert_eq!(report.timezone, "Africa/Nairobi");
    assert_tiles(&report.totals);
}

#[tokio::test]
async fn a_report_only_contains_the_requested_driver() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let mine = h.driver().await;
    let theirs = h.driver().await;
    h.db.tracking_go_online(&mine, h.at(0)).await.unwrap();
    h.db.tracking_go_online(&theirs, h.at(0)).await.unwrap();
    h.full_ride(&theirs, 60, 60).await;

    let s = h.today(&mine, 600).await;
    assert_eq!(s.completed_rides, 0);
    assert_eq!(s.available_secs, 600);
    let open = h.today(&mine, 600).await;
    assert_eq!(open.online_secs, 600, "open spans measured to as_of");
}

#[tokio::test]
async fn a_driver_already_online_is_adopted_from_now_not_backfilled() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let online = h.driver().await;
    let silent = h.driver().await;
    // Both in the pool before tracking knew them; only one is pinging.
    h.pool.add_driver(&online, 1.0).await.unwrap();
    h.pool.add_driver(&silent, 1.0).await.unwrap();
    h.ping_idle(&online, h.t0 + Duration::minutes(10)).await;

    let sweep = h.sweep(10 * 60).await;
    assert!(sweep.adopted >= 1);
    assert_eq!(h.open_count(&online).await, (1, 1));
    assert_eq!(h.open_count(&silent).await, (0, 0), "no ping, not online");

    let s = h.today(&online, 15 * 60).await;
    assert_eq!(s.online_secs, 5 * 60, "counted from adoption only");
    // Adopting again changes nothing.
    h.ping_idle(&online, h.t0 + Duration::minutes(11)).await;
    h.sweep(11 * 60).await;
    assert_eq!(h.intervals(&online).await.len(), 1);
}

/// A ride left in progress after its time was recorded and closed (a stale
/// status, as with old test rides) must not break going online, adoption by
/// the sweep, or the stale-session check. Each used to: the held ride's
/// activity was replayed into the one-interval-per-ride-state index, and the
/// sweep skipped the stale check after a reconcile that did nothing.
#[tokio::test]
async fn a_ride_stuck_in_progress_does_not_block_tracking() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    h.db.tracking_go_online(&d, h.at(0)).await.unwrap();
    let ride = h.ride(&d, "Inprogress").await;
    h.db.tracking_ride_progress(&d, &ride, Activity::OnTrip, h.at(60))
        .await
        .unwrap();
    // The trip's end is tracked, but the ride row stays Inprogress.
    h.db.tracking_ride_ended(&d, &ride, RideOutcome::Canceled, h.at(120))
        .await
        .unwrap();
    h.db.tracking_go_offline(&d, SessionEnd::DriverOffline, h.at(180))
        .await
        .unwrap();
    assert_eq!(h.open_count(&d).await, (0, 0));

    // Going online again opens an AVAILABLE session.
    h.db.tracking_go_online(&d, h.at(600)).await.unwrap();
    let open = h.intervals(&d).await.pop().unwrap();
    assert_eq!(open.state, "AVAILABLE");
    assert!(open.ended_at.is_none());

    // A silent session still ends past the grace period, held ride or not.
    h.pool.add_driver(&d, 1.0).await.unwrap();
    h.ping(&d, h.t0 + Duration::seconds(660)).await;
    let sweep = h.sweep(660 + GRACE.num_seconds() + 60).await;
    assert!(sweep.stale_closed >= 1);
    assert_eq!(h.open_count(&d).await, (0, 0));
    assert!(!h.in_pool(&d).await);

    // Online by presence with no session: the sweep adopts them.
    h.pool.add_driver(&d, 1.0).await.unwrap();
    h.ping_idle(&d, h.t0 + Duration::seconds(2000)).await;
    let sweep = h.sweep(2000).await;
    assert!(sweep.adopted >= 1);
    assert_eq!(h.open_count(&d).await, (1, 1));
    assert_eq!(h.intervals(&d).await.pop().unwrap().state, "AVAILABLE");

    // Only one ON_TRIP interval for the ride, ever.
    let on_trip = h
        .intervals(&d)
        .await
        .into_iter()
        .filter(|i| i.ride_request_id.as_deref() == Some(ride.as_str()))
        .count();
    assert_eq!(on_trip, 1);
}

/// Ending a ride for a driver with no open session (offline, holding a ride
/// that was never tracked, which an admin then cancels) records nothing and
/// keeps them offline. It used to open a session and an AVAILABLE interval
/// and tell the caller to put the driver back in the dispatch pool.
#[tokio::test]
async fn a_ride_ending_with_no_session_keeps_the_driver_offline() {
    let _turn = SERIAL.lock().await;
    let h = Harness::new().await;
    let d = h.driver().await;
    let ride = h.ride(&d, "Accepted").await;

    for outcome in [RideOutcome::Canceled, RideOutcome::Completed] {
        let end =
            h.db.tracking_ride_ended(&d, &ride, outcome, h.at(60))
                .await
                .unwrap();
        assert!(!end.stay_online, "{outcome:?} must not re-pool");
    }
    assert_eq!(h.open_count(&d).await, (0, 0));
    assert!(h.intervals(&d).await.is_empty(), "nothing recorded");
    assert_eq!(h.today(&d, 600).await.online_secs, 0);

    // The same driver going online later starts a normal session.
    h.set_status(&ride, "Canceled").await;
    h.db.tracking_go_online(&d, h.at(900)).await.unwrap();
    assert_eq!(h.open_count(&d).await, (1, 1));
    assert_eq!(h.intervals(&d).await[0].state, "AVAILABLE");
}
