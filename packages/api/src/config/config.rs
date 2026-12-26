use crate::standby::alerts::AlertMode;
use std::path::PathBuf;

use aws::AwsCredentials;
use serde::Deserialize;
#[derive(Debug, Deserialize, Clone)]
pub struct Config {
    pub database_url: String,
    pub migrations_path: Option<PathBuf>,
    pub seed_path: Option<PathBuf>,
    pub database_max_connections: u32,
    pub origin: String,
    /// When set to "dev"/"development"/"local", forces Redis into standalone
    /// mode against localhost:6379 regardless of the REDIS_CLUSTER_* vars.
    #[serde(default)]
    pub app_env: String,
    //Redis
    pub redis_host: String,
    pub redis_port: u16,
    pub redis_pool_size: usize,
    pub redis_partition: usize,
    pub reconnect_max_attempts: u32,
    pub reconnect_delay: u32,
    pub exp_ttl: i64,
    pub default_ttl: i64,
    pub default_hash_ttl: i64,
    pub stream_read_count: i64,
    #[serde(default)]
    pub redis_cluster_enabled: bool,
    #[serde(default)]
    pub redis_cluster_urls: String,
    pub port: u16,
    pub kms_key_id: String,
    pub bucket: String,
    pub jwt_secrete_key: String,
    pub aws_region: String,
    pub aws_access_key_id: String,
    pub aws_secret_access_key: String,
    pub gorush_url: String,
    pub twilio_account_sid: String,
    pub twilio_auth_token: String,
    pub twilio_verify_service_sid: String,
    /// Shared secret that clients must send in `X-Api-Key` to use the 2FA endpoints.
    pub otp_api_key: String,
    /// Comma-separated list of trusted reverse-proxy IPs (e.g. HAProxy, LB).
    /// The rate-limit middleware walks `X-Forwarded-For` right-to-left,
    /// skipping these addresses to find the real client IP. Leave empty in
    /// dev; in prod always set to the known ingress IPs or untrusted XFF
    /// entries can spoof per-IP buckets.
    #[serde(default)]
    pub trusted_proxies: String,
    /// Private admin plane (Option B). The admin router is served on a SECOND
    /// listener bound to `admin_bind_addr:admin_port` — keep that on a private
    /// interface (loopback or a private subnet) so it is unreachable from the
    /// public internet. The plane is opt-in: it only starts when
    /// `admin_internal_token` is non-empty, and every admin request must carry
    /// that token in the `X-Internal-Token` header (set by the admin BFF).
    ///
    /// Left unset, the bind address is app_env-gated — see
    /// [`Config::effective_admin_bind_addr`]. An explicit `ADMIN_BIND_ADDR`
    /// always wins.
    #[serde(default)]
    pub admin_bind_addr: Option<String>,
    /// Defaults to 8091 — see [`default_admin_port`] for why it is not 8081.
    #[serde(default = "default_admin_port")]
    pub admin_port: u16,
    #[serde(default)]
    pub admin_internal_token: String,
    /// Shared secret for the Beckn BPP adapter's internal plane (served on the
    /// same private listener as the admin plane). The adapter sends it in
    /// `X-Internal-Token` when handing a confirmed network booking to
    /// dispatch. Empty (the default) disables the Beckn internal routes.
    #[serde(default)]
    pub beckn_internal_token: String,
    /// Base URL of the beckn-bpp-adapter's own listener (e.g.
    /// `http://127.0.0.1:8092`). When set, dispatch outcomes for network
    /// bookings (driver assigned / no driver found) are pushed back to the
    /// adapter's `/internal/dispatch/*` webhooks, authenticated with
    /// `beckn_internal_token`. Empty disables the push (the booking still
    /// dispatches; the BAP just never learns the driver).
    #[serde(default)]
    pub beckn_adapter_url: String,
    /// Referral reward issued to the referrer when their referred driver is
    /// activated. `referral_reward_type` is one of `cash_credit` (default),
    /// `subscription_days`, or `badge`; `referral_reward_value` is the
    /// magnitude in the unit the type implies (KES for cash, days for
    /// subscription_days, unused for badge).
    #[serde(default = "default_referral_reward_type")]
    pub referral_reward_type: String,
    #[serde(default = "default_referral_reward_value")]
    pub referral_reward_value: f64,
    /// Resend API key (starts with `re_`). Left empty, outbound email is
    /// disabled — send attempts return an error rather than hitting the network.
    #[serde(default)]
    pub resend_api_key: String,
    /// Default sender for transactional email, e.g. `"Sit We Go <no-reply@sitwego.com>"`.
    /// Individual templates may override it.
    #[serde(default = "default_email_from")]
    pub email_from: String,
    /// Master switch for the ride-discount subsystem. Off by default so the
    /// code can ship dark: with this false the rider endpoints are not routed,
    /// booking ignores any `promotion_code`, and the reservation reaper does
    /// not run. Turn it on only after a real end-to-end ride has been verified
    /// to credit the driver the FULL fare (see docs/promotions.md).
    #[serde(default)]
    pub promotions_enabled: bool,
    /// How long a reservation may sit unresolved before the reaper releases it
    /// and returns its budget to the campaign.
    #[serde(default = "default_reservation_ttl_minutes")]
    pub promotion_reservation_ttl_minutes: i64,
    /// Ceiling on how far the settled discount may exceed the reserved
    /// estimate, as a percentage of that estimate. A fare that moves after
    /// booking (detour, waiting time) legitimately moves the discount, but an
    /// anomalous fare must not be able to drain a campaign budget in one ride;
    /// beyond this the discount is clamped back to the estimate and a warning
    /// is emitted.
    #[serde(default = "default_discount_variance_percent")]
    pub promotion_variance_tolerance_percent: i64,
    /// Master switch for driver wallet withdrawals (M-Pesa B2C). Deliberately
    /// separate from `promotions_enabled`: promotion credits can accrue in
    /// wallets long before the payout rail is live, and once it is, a Safaricom
    /// problem should be a withdrawal outage rather than a ride outage.
    #[serde(default)]
    pub payouts_enabled: bool,
    /// Master switch for safety incidents: the rider's "Alert Sitwego Safety"
    /// reaching a person on call. Off, the rider endpoints 404 and the
    /// escalator does not run. Whether the APP promises riders that an alert
    /// reached someone is a separate, later switch: `safety_config.enabled`,
    /// flipped from the dashboard once the on-call rota is live.
    #[serde(default)]
    pub safety_incidents_enabled: bool,
    /// Base URL of the admin dashboard, for the link in on-call pages.
    #[serde(default = "default_safety_admin_url")]
    pub safety_admin_url: String,
    /// How on-call is paged, comma-separated: `call` (a Twilio voice call
    /// reading the alert out) and/or `sms`. Default both; each person gets
    /// every channel and the page counts if any got through.
    #[serde(default = "default_safety_page_channels")]
    pub safety_page_channels: String,
    /// Deletes safety positions and cases past their retention. Off until the
    /// periods in `safety_config` have been signed off: it cannot be undone.
    #[serde(default)]
    pub safety_retention_enabled: bool,
    /// Where page calls are sent, instead of Twilio. For drills and QA
    /// against a simulator, so a test never rings a real phone.
    #[serde(default)]
    pub safety_twilio_api_base: Option<String>,
    /// Which SMS provider pages on-call: `twilio` (default, reusing the
    /// account that already sends OTPs) or `africastalking`.
    #[serde(default)]
    pub safety_sms_provider: SafetySmsProvider,
    /// The Twilio number (E.164) or messaging service SID pages are sent
    /// from. Required when the provider is Twilio.
    #[serde(default)]
    pub twilio_from_number: Option<String>,
    /// Africa's Talking credentials (`AT_USERNAME`, `AT_API_KEY`), used to
    /// page on-call when `SAFETY_SMS_PROVIDER=africastalking`.
    #[serde(default)]
    pub at_username: Option<String>,
    #[serde(default)]
    pub at_api_key: Option<String>,
    /// Overrides the sender for safety pages: an alphanumeric sender id or
    /// short code. Omitted, Twilio sends from `TWILIO_FROM_NUMBER` and Africa's
    /// Talking from its shared short code.
    #[serde(default)]
    pub safety_sms_sender_id: Option<String>,
    /// Smallest withdrawal in whole KES. Exists because every B2C call carries
    /// a Safaricom fee, so a floor keeps a KES 20 withdrawal from costing a
    /// meaningful fraction of itself.
    #[serde(default = "default_payout_min_kes")]
    pub payout_min_kes: i64,
    /// Rolling 24-hour withdrawal ceiling per driver, in whole KES. A blast
    /// radius limit: if an account is ever compromised, this caps what can
    /// leave before anyone notices.
    #[serde(default = "default_payout_daily_cap_kes")]
    pub payout_daily_cap_kes: i64,
    /// Unguessable path segment on the B2C result/timeout callbacks.
    ///
    /// M-Pesa callbacks carry no signature, so the URL is the only secret. This
    /// matters far more for money OUT than for the existing STK collection
    /// callback: a forged "failed" would reverse a wallet debit and let the
    /// payout be re-sent, and a forged "success" would mark an unpaid
    /// withdrawal as delivered. Empty disables the callback routes entirely.
    #[serde(default)]
    pub mpesa_b2c_callback_token: String,
    /// Unguessable path segment on the STK collection callback
    /// (`/mpesa/callback/{token}`). Same reasoning as the B2C token: a forged
    /// success callback would clear a driver's subscription debt for nothing.
    /// Empty refuses to send prompts at all rather than send them unprotected.
    #[serde(default)]
    pub mpesa_stk_callback_token: String,
    /// The rider app's Firebase project (`project_id` in its
    /// google-services.json). Rider ID tokens must be issued for it.
    #[serde(default)]
    pub firebase_project_id: String,
    /// Whether `/login-customer` demands a Firebase ID token proving the
    /// phone number: `off`, `shadow` (verify and log, never refuse — the
    /// default, for while app builds without the token are still in use) or
    /// `enforce`. Unrecognised values fall back to `shadow`.
    #[serde(default)]
    pub rider_login_proof_mode: String,
    /// Ceiling, in whole KES, on each driver-entered surcharge other than the
    /// waiting charge (`toll`, `extra_dx`, `fuel_surcharge` — the driver app
    /// currently always sends 0 for these), and on the waiting charge when
    /// the server has no record of the driver's arrival to time it from.
    #[serde(default = "default_max_surcharge_kes")]
    pub max_surcharge_kes: i32,
    /// How long a payout may sit unresolved before the reconciliation job
    /// queries M-Pesa for its real outcome.
    #[serde(default = "default_payout_stale_minutes")]
    pub payout_stale_after_minutes: i64,
    /// Whether an inactive or suspended driver is actually stopped from
    /// working, as opposed to merely logged.
    ///
    /// Off by default, and that default is load-bearing. `is_plan_active` was
    /// added as `BOOLEAN DEFAULT FALSE`, which backfilled every subscription
    /// that already existed — so drivers who predate that migration read as
    /// suspended while working perfectly well today. Turning this on without
    /// first checking how many of those there are would stop them earning all
    /// at once. See `docs/driver-eligibility.md`.
    #[serde(default)]
    pub driver_eligibility_enforced: bool,
    /// How long an AVAILABLE driver's pings may be missing before the
    /// online-session reaper ends their session and takes them out of
    /// dispatch. Comfortably longer than a tunnel or a dead zone, and short
    /// enough that a phone that died does not keep earning "available" time.
    /// A driver on a ride is never ended this way; their gap is flagged.
    #[serde(default = "default_online_session_grace_secs")]
    pub online_session_grace_secs: i64,
    /// Chat content is personal data (Kenya Data Protection Act): a ride's
    /// conversation is deleted this many days after it closed. See
    /// docs/ride-chat/RUNBOOK.md.
    #[serde(default = "default_chat_retention_days")]
    pub chat_retention_days: i64,
    /// Server-side kill switch for in-ride chat. Off by default: the backend
    /// ships dark. When off, chat sockets are closed with 1013 and the ride
    /// payloads report `chat_available: false`.
    #[serde(default)]
    pub ride_chat_enabled: bool,
    /// How long after a ride ends its participants may still read the chat.
    #[serde(default = "default_chat_readonly_window_hours")]
    pub chat_readonly_window_hours: i64,
    /// Share of rides (0-100, by ride id) that offer chat while it rolls out.
    #[serde(default = "default_chat_rollout_percent")]
    pub chat_rollout_percent: u8,
    /// Oldest captain-app version that can chat. Empty: any build that
    /// reports a version (builds from before chat never do).
    #[serde(default)]
    pub chat_min_version_captain: String,
    /// Oldest customer-app version that can chat; empty as above.
    #[serde(default)]
    pub chat_min_version_customer: String,
    /// Oldest driver-app version that understands `RIDE_REQUEST_CANCELLED`.
    /// Empty (the default) sends it to nobody: older builds show any
    /// notification as an offer, so the notice must be switched on only once
    /// the build that handles it is live.
    #[serde(default)]
    pub ride_cancel_notice_min_version_captain: String,
    /// Server-side kill switch for rider ride display snapshots (Android
    /// Live Updates). Off by default: the backend ships dark. When off no
    /// snapshot is generated or pushed, and `GET /api/rides/display` tells
    /// the app to clear what it shows. See docs/live-updates/README.md.
    #[serde(default)]
    pub live_updates_enabled: bool,
    /// Kill switch for the mobile side alone: snapshots are still generated,
    /// but the app is told not to render them.
    #[serde(default = "default_true")]
    pub live_update_render_enabled: bool,
    /// Oldest customer-app version that renders snapshots. Empty (the
    /// default) pushes them to nobody: older builds must never receive them.
    #[serde(default)]
    pub live_update_min_version_customer: String,
    /// A routine ETA change smaller than this many seconds is not pushed.
    #[serde(default = "default_live_update_eta_delta_secs")]
    pub live_update_eta_delta_secs: i64,
    /// At most one routine push per ride in this many seconds.
    #[serde(default = "default_live_update_min_interval_secs")]
    pub live_update_min_interval_secs: i64,
    /// A push at least this often while the driver's fixes keep arriving,
    /// so the display does not expire on a ride that is standing still.
    #[serde(default = "default_live_update_heartbeat_secs")]
    pub live_update_heartbeat_secs: i64,
    /// A routine update is sent at high priority when the ETA has moved this
    /// many seconds since the last high-priority push...
    #[serde(default = "default_live_update_urgent_delta_secs")]
    pub live_update_urgent_delta_secs: i64,
    /// ...and that push was at least this many seconds ago.
    #[serde(default = "default_live_update_urgent_min_interval_secs")]
    pub live_update_urgent_min_interval_secs: i64,
    /// Share my trip (`safety::share`): drivers may send a link to their live
    /// trip. Off by default; off, the routes answer 404 and links stop working.
    #[serde(default)]
    pub trip_share_enabled: bool,
    /// A link lasts at most this long, whatever the trip does.
    #[serde(default = "default_trip_share_max_secs")]
    pub trip_share_max_secs: i64,
    /// Live links per trip.
    #[serde(default = "default_trip_share_max_active")]
    pub trip_share_max_active: i64,
    /// Where the share page is served, e.g. `https://backend-api.sitwego.com`.
    /// Unset: `ORIGIN`.
    #[serde(default)]
    pub trip_share_base_url: Option<String>,
    /// Driver Standby (`crate::standby`): drivers may ask to be told when
    /// riders need one. Off by default; off, its routes answer 404 and every
    /// shift ends plainly offline. Saved choices are kept.
    #[serde(default)]
    pub driver_standby_enabled: bool,
    /// What happens when a confirmed request finds no driver: `off`,
    /// `dry_run` to record which Standby drivers would be alerted, or `live`
    /// to alert them. Admins can pause `live` without a restart. Needs `driver_standby_enabled`, and
    /// `dispatch_supply_wait_enabled`, without which no search outlives a
    /// shortage.
    #[serde(default)]
    pub driver_standby_alerts: AlertMode,
    /// Lets a rider book a vehicle nobody online can drive, when drivers on
    /// Standby around the pickup could be alerted for it. Only while alerts
    /// are going out and `dispatch_supply_wait_enabled` keeps the request open.
    #[serde(default)]
    pub driver_standby_booking_enabled: bool,
    /// Drivers alerted at a time.
    #[serde(default = "default_driver_standby_alert_batch")]
    pub driver_standby_alert_batch: u16,
    /// When to alert a second and last batch, if there is still no driver.
    #[serde(default = "default_driver_standby_second_batch_secs")]
    pub driver_standby_second_batch_secs: u32,
    /// No alert with less of the rider's search left than this.
    #[serde(default = "default_driver_standby_min_secs_left")]
    pub driver_standby_min_secs_left: u32,
    /// Between two alerts to one driver.
    #[serde(default = "default_driver_standby_cooldown_mins")]
    pub driver_standby_cooldown_mins: u32,
    /// Alerts to one driver in a Nairobi day.
    #[serde(default = "default_driver_standby_daily_cap")]
    pub driver_standby_daily_cap: u16,
    /// Keeps a confirmed request searching when no driver is available, so a
    /// driver who comes online meanwhile gets it. Off by default: the search
    /// ends as soon as nobody is found.
    #[serde(default)]
    pub dispatch_supply_wait_enabled: bool,
    /// How long such a search lasts, at most
    /// [`MAX_DISPATCH_SUPPLY_WAIT_SECS`].
    #[serde(default = "default_dispatch_supply_wait_secs")]
    pub dispatch_supply_wait_secs: u64,
    /// Records drivers well off the planned route during a trip and tells the
    /// rider (`tracking::route_deviation`). Off by default: turn it on once
    /// the dashboard shows deviations.
    #[serde(default)]
    pub route_deviation_enabled: bool,
    /// Further than this many metres from the trip line is off the route.
    #[serde(default = "default_route_deviation_off_m")]
    pub route_deviation_off_m: f64,
    /// Within this many metres is back on it.
    #[serde(default = "default_route_deviation_back_m")]
    pub route_deviation_back_m: f64,
    /// Off the route this long, over at least `..._confirm_fixes` fixes,
    /// before it counts.
    #[serde(default = "default_route_deviation_confirm_secs")]
    pub route_deviation_confirm_secs: i64,
    #[serde(default = "default_route_deviation_confirm_fixes")]
    pub route_deviation_confirm_fixes: u32,
    /// Back on the route this long ends a deviation.
    #[serde(default = "default_route_deviation_clear_secs")]
    pub route_deviation_clear_secs: i64,
    /// Fixes less accurate than this many metres are ignored.
    #[serde(default = "default_route_deviation_max_accuracy_m")]
    pub route_deviation_max_accuracy_m: f64,
    /// Rider pushes per trip, across all its deviations.
    #[serde(default = "default_route_deviation_max_rider_notices")]
    pub route_deviation_max_rider_notices: i64,
    /// How often a lifecycle snapshot is retried before it is given up on.
    #[serde(default = "default_live_update_max_dispatch_attempts")]
    pub live_update_max_dispatch_attempts: i32,
    /// What happens when a driver is activated from a handset another
    /// activated driver already uses: `off`, `shadow` (default) or `enforce`.
    ///
    /// Defaults to `shadow` — detect and record, activate anyway — because that
    /// is exactly what Stage 1 already did. Deploying the enforcement code must
    /// not start refusing drivers on its own; `enforce` requires a deliberate
    /// flip against a Stage 2 finding. `off` stops detection altogether and
    /// with it the dataset Stage 2 reads, so it is a kill switch rather than a
    /// resting state. See `docs/device-identity.md`.
    #[serde(default)]
    pub device_enforcement_mode: String,
    /// Server-side key for device-identifier hashing, as 64 hex characters
    /// (32 bytes). Empty disables device hashing entirely.
    ///
    /// This value must never reach a device. It is what makes the stored hash
    /// useless to anyone holding the database but not the server secret — an
    /// unkeyed hash of an Android SSAID is brute-forceable in its entirety.
    ///
    /// NEVER ROTATE IT. Rotation does not re-key the stored hashes, it silently
    /// invalidates all of them and resets the dataset while appearing to
    /// succeed. See `utils::hashing_algo::device_hash`.
    #[serde(default)]
    pub device_hash_pepper: String,
}

fn default_true() -> bool {
    true
}

fn default_live_update_eta_delta_secs() -> i64 {
    30
}

fn default_live_update_min_interval_secs() -> i64 {
    20
}

fn default_trip_share_max_secs() -> i64 {
    4 * 60 * 60
}

fn default_trip_share_max_active() -> i64 {
    5
}

fn default_route_deviation_off_m() -> f64 {
    200.0
}

fn default_route_deviation_back_m() -> f64 {
    100.0
}

fn default_route_deviation_confirm_secs() -> i64 {
    60
}

fn default_route_deviation_confirm_fixes() -> u32 {
    3
}

fn default_route_deviation_clear_secs() -> i64 {
    30
}

fn default_route_deviation_max_accuracy_m() -> f64 {
    50.0
}

fn default_route_deviation_max_rider_notices() -> i64 {
    2
}

fn default_live_update_heartbeat_secs() -> i64 {
    120
}

fn default_live_update_urgent_delta_secs() -> i64 {
    120
}

fn default_live_update_urgent_min_interval_secs() -> i64 {
    60
}

fn default_live_update_max_dispatch_attempts() -> i32 {
    5
}

fn default_email_from() -> String {
    "Sit We Go <no-reply@sitwego.com>".to_string()
}

/// 8091, deliberately NOT 8081: React Native's Metro bundler claims 8081 by
/// default, so a developer running the rider or driver app alongside the core
/// would have the two silently fight over the port.
fn default_admin_port() -> u16 {
    8091
}

fn default_referral_reward_type() -> String {
    "cash_credit".to_string()
}

fn default_referral_reward_value() -> f64 {
    100.0
}

fn default_reservation_ttl_minutes() -> i64 {
    30
}

fn default_online_session_grace_secs() -> i64 {
    300
}

fn default_chat_retention_days() -> i64 {
    90
}

fn default_chat_readonly_window_hours() -> i64 {
    24
}

fn default_chat_rollout_percent() -> u8 {
    100
}

/// The SMS provider used to page the safety on-call rota.
#[derive(Debug, Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SafetySmsProvider {
    #[default]
    Twilio,
    #[serde(alias = "africas_talking", alias = "at")]
    AfricasTalking,
}

fn default_safety_page_channels() -> String {
    "call,sms".to_string()
}

fn default_driver_standby_alert_batch() -> u16 {
    2
}

fn default_driver_standby_second_batch_secs() -> u32 {
    15
}

fn default_driver_standby_min_secs_left() -> u32 {
    20
}

fn default_driver_standby_cooldown_mins() -> u32 {
    240
}

fn default_driver_standby_daily_cap() -> u16 {
    2
}

fn default_dispatch_supply_wait_secs() -> u64 {
    120
}

/// Leaves room for one last offer (20s plus 15s grace) before dispatch's own
/// 300s limit.
pub const MAX_DISPATCH_SUPPLY_WAIT_SECS: u64 = 240;

fn default_safety_admin_url() -> String {
    "http://localhost:3000".to_string()
}

fn default_discount_variance_percent() -> i64 {
    50
}

/// KES 100. Roughly two discounted rides' worth of credit, so a driver is not
/// making trips to withdraw amounts smaller than the transaction costs.
fn default_payout_min_kes() -> i64 {
    100
}

fn default_payout_daily_cap_kes() -> i64 {
    20_000
}

/// Safaricom's own queue timeout is minutes, not seconds; ten leaves room for a
/// slow result callback before we go asking.
fn default_payout_stale_minutes() -> i64 {
    10
}

fn default_max_surcharge_kes() -> i32 {
    500
}

impl Config {
    pub fn is_dev(&self) -> bool {
        matches!(self.app_env.as_str(), "dev" | "development" | "local")
    }

    /// Whether outbound calls may be pointed at a stand-in. Named
    /// environments only, so an unset or mistyped one counts as real.
    pub fn allows_simulators(&self) -> bool {
        self.is_dev() || self.app_env == "test"
    }

    /// How long an unserved request waits for a driver to come online; zero
    /// when that is switched off.
    pub fn dispatch_supply_wait(&self) -> std::time::Duration {
        let secs = if self.dispatch_supply_wait_enabled {
            self.dispatch_supply_wait_secs.min(MAX_DISPATCH_SUPPLY_WAIT_SECS)
        } else {
            0
        };
        std::time::Duration::from_secs(secs)
    }

    /// Whether outbound email is configured (a Resend key is present).
    pub fn email_enabled(&self) -> bool {
        !self.resend_api_key.trim().is_empty()
    }

    /// The device-hash pepper as raw bytes, or `None` when device hashing is
    /// switched off or misconfigured.
    ///
    /// A malformed pepper returns `None` rather than panicking at boot: this
    /// feature only collects data for a later decision, and refusing to start
    /// the whole API over it would trade an outage for a gap in a log.
    pub fn device_hash_pepper_bytes(&self) -> Option<Vec<u8>> {
        decode_pepper(&self.device_hash_pepper)
    }

    /// Resolve the interface the admin plane should bind to.
    ///
    /// An explicit `ADMIN_BIND_ADDR` is always honoured. Otherwise the default
    /// is app_env-gated: dev binds `0.0.0.0` so a Windows-side BFF can reach the
    /// WSL listener via localhost forwarding, while every other environment
    /// binds loopback — keeping the admin plane off public interfaces unless
    /// someone opts in deliberately.
    pub fn effective_admin_bind_addr(&self) -> &str {
        match self.admin_bind_addr.as_deref() {
            Some(addr) if !addr.trim().is_empty() => addr,
            _ if self.is_dev() => "0.0.0.0",
            _ => "127.0.0.1",
        }
    }

    /// Parse `trusted_proxies` from its CSV form into a list of `IpAddr`.
    /// Malformed entries are skipped with a warning rather than panicking —
    /// a typo in env config shouldn't take down the API.
    pub fn parsed_trusted_proxies(&self) -> Vec<std::net::IpAddr> {
        self.trusted_proxies
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| match s.parse() {
                Ok(ip) => Some(ip),
                Err(e) => {
                    tracing::warn!(
                        raw = s,
                        error = %e,
                        "trusted_proxies: skipping malformed entry"
                    );
                    None
                }
            })
            .collect()
    }

    pub fn aws_credentials(&self) -> AwsCredentials {
        AwsCredentials::new(
            None,
            Some(false),
            self.aws_region.clone(),
            self.aws_access_key_id.clone(),
            self.aws_secret_access_key.clone(),
            None,
        )
    }
}

/// Decodes the device-hash pepper from its hex configuration form.
///
/// Returns `None` for "switched off" (empty) and for "misconfigured"
/// (unparseable, or too short to be a real key) alike. Both mean the same thing
/// operationally — no hashing happens — and neither is worth refusing to boot
/// over: this feature collects data for a decision that has not been made yet,
/// so trading an outage for a gap in a dataset would be the wrong way round.
///
/// A short-but-valid hex string is rejected rather than accepted quietly. HMAC
/// takes a key of any length, so a two-character pepper would work perfectly
/// and protect nothing, and the failure would be invisible in every test.
fn decode_pepper(configured: &str) -> Option<Vec<u8>> {
    /// 32 bytes, matching `openssl rand -hex 32` in `.env.example`.
    const MIN_PEPPER_BYTES: usize = 32;

    let configured = configured.trim();
    if configured.is_empty() {
        return None;
    }
    match hex::decode(configured) {
        Ok(bytes) if bytes.len() >= MIN_PEPPER_BYTES => Some(bytes),
        Ok(bytes) => {
            tracing::warn!(
                "DEVICE_HASH_PEPPER decodes to {} bytes, which is below the \
                 {MIN_PEPPER_BYTES}-byte minimum; device hashing is disabled",
                bytes.len(),
            );
            None
        }
        Err(e) => {
            tracing::warn!(
                "DEVICE_HASH_PEPPER is not valid hex ({e}); device hashing \
                 is disabled"
            );
            None
        }
    }
}

#[cfg(test)]
mod device_pepper_tests {
    use super::decode_pepper;

    /// The default. Absent configuration must switch the feature off, not
    /// hash everything under an empty key.
    #[test]
    fn empty_is_off() {
        assert_eq!(decode_pepper(""), None);
        assert_eq!(decode_pepper("   "), None);
    }

    #[test]
    fn a_full_length_hex_pepper_decodes() {
        let hex = "a".repeat(64);
        assert_eq!(decode_pepper(&hex), Some(vec![0xaa; 32]));
    }

    /// Whitespace from a copy-pasted .env line must not silently disable the
    /// feature.
    #[test]
    fn surrounding_whitespace_is_tolerated() {
        let hex = format!("  {}\n", "b".repeat(64));
        assert!(decode_pepper(&hex).is_some());
    }

    /// The dangerous case: valid hex that is far too short. HMAC would accept
    /// it and the hashes would look completely normal.
    #[test]
    fn a_short_pepper_is_refused() {
        assert_eq!(decode_pepper("abcd"), None);
        assert_eq!(decode_pepper(&"a".repeat(62)), None);
    }

    #[test]
    fn non_hex_is_refused() {
        assert_eq!(decode_pepper("not-hex-at-all"), None);
        assert_eq!(decode_pepper(&"z".repeat(64)), None);
    }
}
