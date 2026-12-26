use api::api::driver::payment;
use api::api::{auth_handlers, docs, handlers, share_handlers};
use api::auth_middleware::auth_middleware;
use api::cache::drainner::RideLocationInfoDrainner;
use api::cache::process_on_going_ride_coordinates::{
    OnGoingRideCoordinatesData, ProcessOnGoingRideCoordinates,
};
use api::cache::process_stats::{ProcessStataData, ProcessStats};
use api::migrations::run_db_migrations;
use api::queries::bussines::SubscriptionsPlans;
use api::{APIContext, config, types::*};
use axum::routing::post;
use axum::{
    Extension, Router,
    http::{
        HeaderValue, Method,
        header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE},
    },
    routing::get,
};
use axum::{Json, middleware};
pub use db_store::{ConnectOptions, Database};
use dotenv::dotenv;
use mimalloc::MiMalloc;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::{env, path::Path};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio_cron_scheduler::JobSchedulerError;
use tower::ServiceBuilder;
use tower_http::cors::CorsLayer;
use tracing::{info, info_span};
use utils::{Result, executor::Executor};

#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

/// A connection string with the password taken out, for logging.
///
/// Keeps host, port and database name — the parts that answer "am I on the
/// database I think I am" — and drops everything between `//` and the `@` that
/// ends the credentials, which is the only part that must never be logged.
/// Anything that does not parse as `scheme://credentials@rest` is reported as
/// `<unparseable>` rather than printed, because a string this function did not
/// understand is exactly the one that might still hold a password.
fn redact_credentials(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return "<unparseable>".to_string();
    };
    match rest.split_once('@') {
        Some((credentials, host)) => {
            let user =
                credentials.split_once(':').map_or(credentials, |(u, _)| u);
            format!("{scheme}://{user}:***@{host}")
        }
        // No credentials in the URL at all; nothing to hide.
        None => format!("{scheme}://{rest}"),
    }
}

#[tokio::main(flavor = "multi_thread", worker_threads = 10)]
#[allow(clippy::result_large_err)]
async fn main() -> Result<()> {
    dotenv().ok();
    tracing_subscriber::fmt::init();
    let tracing_layer = tower_http::trace::TraceLayer::new_for_http()
        .make_span_with(|req: &axum::extract::Request| {
            // The route template, never the path itself: paths and query
            // strings carry ids, coordinates and secret tokens.
            let route = req
                .extensions()
                .get::<axum::extract::MatchedPath>()
                .map_or("unmatched", |m| m.as_str());
            info_span!("http_reuest", method = ?req.method(), route)
        });
    let config = envy::from_env::<config::config::Config>()
        .expect("Error loading config");
    let origin = config.origin.clone();

    // Which database this process is actually on, said out loud at startup.
    //
    // `dotenv()` does NOT override a variable already in the environment, and
    // `envy` reads the environment — so a `DATABASE_URL` exported in the shell
    // silently beats the one in `.env`, and nothing anywhere said so. A server
    // answering correctly out of the wrong database looks exactly like a bug
    // in the code: a campaign created through the admin dashboard is simply
    // "not found" for the rider, with a clean query returning zero rows.
    tracing::info!(
        tag = "startup",
        database = %redact_credentials(&config.database_url),
        app_env = %config.app_env,
        "Connecting to database"
    );

    setup_database(&config).await?;
    // Configure TCP listener and bind
    let address = SocketAddr::from((Ipv4Addr::UNSPECIFIED, config.port));

    let (tx, rx): (Sender<DriverLocationEvent>, Receiver<DriverLocationEvent>) =
        mpsc::channel(100000);
    let (r_tx, r_rx): (
        Sender<OnGoingRideCoordinatesData>,
        Receiver<OnGoingRideCoordinatesData>,
    ) = mpsc::channel(100000);
    let (stats_tx, stats_rx): (
        Sender<ProcessStataData>,
        Receiver<ProcessStataData>,
    ) = mpsc::channel(1000);

    let api_ctx = APIContext::new(config, tx, r_tx, stats_tx).await?;

    let cors = CorsLayer::new()
        .allow_origin(origin.parse::<HeaderValue>().unwrap())
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PATCH,
            Method::DELETE,
        ])
        .allow_credentials(true)
        .allow_headers([AUTHORIZATION, ACCEPT, CONTENT_TYPE]);

    let mut public_router: Router<()> = Router::new()
        .route("/", get(handler))
        .route(
            "/get-profile-image/{ulid}/{path_id}",
            get(docs::get_profile_photo),
        )
        // Legacy STK callback: honours only prompts sent before the
        // tokenised route existed, and goes inert once they expire.
        .route("/mpesa/callback", post(payment::mpesa_callback_url))
        .route("/mpesa/callback/{token}", post(payment::mpesa_stk_callback))
        // B2C outcome callbacks. Public because Safaricom calls them, but the
        // `{token}` segment is checked in constant time inside the handlers —
        // M-Pesa signs nothing, so the unguessable URL plus a network allowlist
        // is the entire defence. This matters more here than on the collection
        // callback above: a forged failure would reverse a wallet debit and
        // free the payout to be sent again.
        .route(
            "/mpesa/b2c/result/{token}",
            post(api::api::payouts::b2c_result),
        )
        .route(
            "/mpesa/b2c/timeout/{token}",
            post(api::api::payouts::b2c_timeout),
        )
        .with_state(api_ctx.clone());
    public_router = public_router.merge(auth_handlers(api_ctx.clone()));
    public_router = public_router.merge(share_handlers(api_ctx.clone()));

    // Ride chat. Started before serving so the hub reader is anchored before
    // the first socket can join.
    let chat = api::chat::ws::ChatServer::start(api_ctx.clone()).await;
    public_router = public_router.merge(api::chat::ws::router(chat.clone()));

    let auth_router: Router<()> = Router::new()
        .merge(handlers(api_ctx.clone()))
        .layer(ServiceBuilder::new().layer(middleware::from_fn_with_state(
            api_ctx.clone(),
            auth_middleware,
        )));

    let app = public_router
        .merge(auth_router)
        .layer(tracing_layer)
        .layer(cors)
        .layer(Extension(api_ctx.clone()));

    let drainner = RideLocationInfoDrainner {
        executor: Executor,
        delay: 5,
        capacity: 4,
        nearby_driver_threshold: 4,
        map_size: 30,
    };

    let process_on_going_ride_coordinates = ProcessOnGoingRideCoordinates {
        executor: Executor,
        batch_size: 20,
    };

    drainner.run(rx, api_ctx.redis.clone()).await;

    // Start the process_on_going_ride_coordinates
    // in a separate task
    process_on_going_ride_coordinates.run(r_rx, api_ctx.db.clone()).await?;
    // Start the process_stats in a separate task
    let process_stats = ProcessStats {
        executor: Executor,
        db: api_ctx.db.clone(),
        sts_rx: stats_rx,
    };
    process_stats.run().await;

    // Start the job to update subscriptions
    let mut scheduler = update_subscriptions(api_ctx.clone())
        .await
        .expect("failed to start job scheduler");

    // Private internal plane (Option B). Opt-in per plane: the admin routes
    // start only with ADMIN_INTERNAL_TOKEN set, the Beckn adapter routes only
    // with BECKN_INTERNAL_TOKEN set (each plane checks its own token). Bound
    // to a private interface (loopback by default) so it is unreachable from
    // the public internet — only co-located callers carrying the right
    // `X-Internal-Token` (admin BFF / beckn-bpp-adapter) can reach it.
    let admin_enabled = !api_ctx.config.admin_internal_token.is_empty();
    let beckn_enabled = !api_ctx.config.beckn_internal_token.is_empty();
    if admin_enabled || beckn_enabled {
        let plane_ctx = api_ctx.clone();
        let plane_bind = format!(
            "{}:{}",
            plane_ctx.config.effective_admin_bind_addr(),
            plane_ctx.config.admin_port
        );
        let mut plane_app = axum::Router::new();
        if admin_enabled {
            plane_app = plane_app
                .merge(api::api::admin::admin_handlers(plane_ctx.clone()));
        } else {
            info!("Admin plane disabled (ADMIN_INTERNAL_TOKEN not set)");
        }
        if beckn_enabled {
            plane_app = plane_app.merge(
                api::api::beckn_internal::beckn_internal_handlers(
                    plane_ctx.clone(),
                ),
            );
        } else {
            info!(
                "Beckn internal plane disabled (BECKN_INTERNAL_TOKEN not set)"
            );
        }
        let plane_app = plane_app.into_make_service();
        tokio::spawn(async move {
            match TcpListener::bind(&plane_bind).await {
                Ok(l) => {
                    info!("🔒 Private internal plane on http://{plane_bind}");
                    if let Err(e) = axum::serve(l, plane_app).await {
                        tracing::error!("internal plane server error: {e}");
                    }
                }
                Err(e) => tracing::error!(
                    "failed to bind internal plane listener on {plane_bind}: {e}"
                ),
            }
        });
    } else {
        info!(
            "Private internal plane disabled (no ADMIN_INTERNAL_TOKEN / \
             BECKN_INTERNAL_TOKEN)"
        );
    }

    let listener = TcpListener::bind(&address).await.unwrap();
    info!("🚀 Server running at http://localhost:{}", address.port());
    axum::serve(listener, app.into_make_service())
        .with_graceful_shutdown(shutdown(chat.drain.clone()))
        .await
        .unwrap();

    scheduler.shutdown().await.ok();
    Ok(())
}

pub(crate) async fn update_subscriptions(
    ctx: Arc<APIContext>,
) -> utils::Result<tokio_cron_scheduler::JobScheduler, JobSchedulerError> {
    let scheduler = tokio_cron_scheduler::JobScheduler::new().await?;

    let ctx_clone = ctx.clone();
    let job = tokio_cron_scheduler::JobBuilder::new()
        .with_timezone(chrono_tz::Africa::Nairobi)
        .with_cron_job_type()
        .with_schedule("0 0 0 * * *")
        .unwrap()
        .with_run_async(Box::new(move |uuid, mut l| {
            let ctx = ctx_clone.clone();
            Box::pin(async move {
                info!("Running job to update subscriptions for JHB every day at midnight {:?}", uuid);

                let _ = ctx.db.update_due_amount().await.map_err(|_| {
                    JobSchedulerError::NotifyOnStateError
                });
                let next_tick = l.next_tick_for_job(uuid).await;
                match next_tick {
                    Ok(Some(ts)) => info!("Next time for JHB is {:?}", ts),
                    _ => tracing::warn!("Could not get next tick for job"),
                }
            })
        }))
        .build()
        .unwrap();

    scheduler.add(job).await?;

    // Promotion reservation reaper — shares this scheduler rather than
    // spawning a second one. No-op unless promotions are enabled.
    api::jobs::promotion_reaper::schedule(&scheduler, ctx.clone()).await?;

    // Payouts whose result callback never arrived. No-op unless payouts are
    // enabled. This one is not optional once they are: a payout stuck in flight
    // is a driver whose money is in neither their wallet nor their phone.
    api::jobs::payout_reconciler::schedule(&scheduler, ctx.clone()).await?;

    // Pages and escalates open safety incidents. No-op unless safety
    // incidents are enabled.
    api::jobs::safety_escalator::schedule(&scheduler, ctx.clone()).await?;
    // Deletes safety positions and cases past their retention.
    api::jobs::safety_retention::schedule(&scheduler, ctx.clone()).await?;

    // Closes route deviations on trips that are over. Always on, so turning
    // detection off leaves nothing open.
    api::jobs::route_deviation_sweep::schedule(&scheduler, ctx.clone()).await?;
    // Revokes share links on ended trips and deletes old ones. Always on.
    api::jobs::trip_share_sweep::schedule(&scheduler, ctx.clone()).await?;

    // Deletes old Standby checks. Always on.
    api::jobs::standby_retention::schedule(&scheduler, ctx.clone()).await?;

    // Ends sessions whose pings have stopped and repairs missed transitions.
    // Always on: without it a driver whose phone died would accrue
    // "available" time, and stay in the dispatch pool, indefinitely.
    api::jobs::online_session_reaper::schedule(&scheduler, ctx.clone()).await?;

    // Delivers activation and document rejection notices, and retries the ones
    // that failed. Always on.
    api::jobs::driver_notifications::schedule(&scheduler, ctx.clone()).await?;

    // Deletes ride chats past retention and closes conversations a missed
    // ride transition left open. Always on: retention is a legal duty.
    api::jobs::chat_retention::schedule(&scheduler, ctx.clone()).await?;

    // Republishes ride display snapshots a hook or a push missed. No-op
    // unless Live Updates are enabled.
    api::jobs::ride_display_reaper::schedule(&scheduler, ctx).await?;

    scheduler.start().await?;

    Ok(scheduler)
}

/// How long chat sockets get to say `closed{reconnect}` and finish. Must
/// stay well inside the container's stop grace period (30s, see
/// docs/ride-chat/RUNBOOK.md) so axum can then drain HTTP requests.
const CHAT_DRAIN_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(10);

/// Waits for a stop signal, then drains chat sockets before letting axum
/// finish: axum's graceful shutdown does not wait for upgraded connections.
async fn shutdown(chat_drain: ws_server::Drain) {
    shutdown_signal().await;
    let live = chat_drain.live();
    let left = chat_drain.drain(CHAT_DRAIN_TIMEOUT).await;
    info!(tag = "chat_drain", live, left, "Chat sockets drained");
}

/// Ctrl+C, or SIGTERM from the container runtime. Before SIGTERM was handled
/// here the API, running as PID 1, ignored it, and every deploy waited out the
/// grace period and then SIGKILLed it mid-request.
async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };
    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        )
        .expect("failed to install SIGTERM handler")
        .recv()
        .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => info!("Received Ctrl+C, shutting down..."),
        _ = terminate => info!("Received SIGTERM, shutting down..."),
    }
}

pub(crate) async fn setup_database(
    config: &config::config::Config,
) -> Result<()> {
    let conn_options = ConnectOptions::new(config.database_url.clone());
    let db = Database::new(conn_options, Executor).await?;
    let migrations_path =
        config.migrations_path.as_deref().unwrap_or_else(|| {
            let default_migrations =
                concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
            Path::new(default_migrations)
        });

    let migrations = run_db_migrations(migrations_path, db.options()).await?;
    for (migration, duration) in migrations {
        info!(
            "Migrated {} {} {:?}",
            migration.version, migration.description, duration
        );
    }
    drop(db);

    Ok(())
}

/// Capture crate version from Cargo
static CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");

pub async fn handler() -> Json<RootResponse> {
    Json(RootResponse {
        server: "👋😋",
        version: CRATE_VERSION,
    })
}

/// Successful root response
#[derive(serde::Serialize, Debug)]
pub struct RootResponse {
    server: &'static str,
    version: &'static str,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The password must not survive into a log line, whatever shape the URL
    /// arrives in — this string is printed on every startup.
    #[test]
    fn a_password_never_reaches_the_log() {
        let redacted = redact_credentials(
            "postgres://postgres:hunter2@127.0.0.1:5432/sit_we_go?schema=public",
        );
        assert!(!redacted.contains("hunter2"));
        assert_eq!(
            redacted,
            "postgres://postgres:***@127.0.0.1:5432/sit_we_go?schema=public"
        );
    }

    /// The point of logging it at all: two environments have to be
    /// distinguishable at a glance.
    #[test]
    fn host_and_database_survive_so_the_line_is_worth_reading() {
        let local = redact_credentials(
            "postgres://postgres:p@127.0.0.1:5432/sit_we_go",
        );
        let staging = redact_credentials(
            "postgres://app:p@db.staging.internal:5432/sitwego",
        );
        assert!(local.ends_with("127.0.0.1:5432/sit_we_go"));
        assert!(staging.ends_with("db.staging.internal:5432/sitwego"));
        assert_ne!(local, staging);
    }

    #[test]
    fn a_url_with_nothing_to_hide_is_left_alone() {
        assert_eq!(
            redact_credentials("postgres://127.0.0.1:5432/sit_we_go"),
            "postgres://127.0.0.1:5432/sit_we_go"
        );
    }

    /// A string this function did not understand might still hold a password,
    /// so it is described rather than printed.
    #[test]
    fn anything_unrecognised_is_withheld_rather_than_guessed_at() {
        assert_eq!(
            redact_credentials("postgres:hunter2@host"),
            "<unparseable>"
        );
        assert_eq!(redact_credentials(""), "<unparseable>");
    }
}
