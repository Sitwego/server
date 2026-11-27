#!/usr/bin/env python3
"""Driver safety, end to end, against the real `api` binary.

    cargo build -p api
    SMOKE_PG=postgres://postgres@127.0.0.1:55432 SMOKE_REDIS_PORT=56379 \
        packages/api/tests/driver_safety_smoke.py target/debug/api

Creates and drops the database `sitwego_safety_smoke`. Twilio and KMS are
stand-ins inside this script and every credential is made up: no phone rings,
nothing leaves the machine. Point it at a throwaway Postgres and Redis, never
at the ones a running dev API uses. Takes about three minutes, most of it
waiting for real timers.
"""
import base64, hashlib, hmac, http.server, json, os, re, subprocess, sys
import tempfile, threading, time, urllib.error, urllib.parse, urllib.request
import uuid
from datetime import datetime, timedelta, timezone

API = os.path.abspath(sys.argv[1])
PG = os.environ["SMOKE_PG"].rstrip("/")
REDIS_PORT = os.environ["SMOKE_REDIS_PORT"]
if REDIS_PORT == "6379" or ":5432" in PG:
    sys.exit("refusing to run against the default Postgres or Redis ports")
DB = f"{PG}/sitwego_safety_smoke"
PORT, ADMIN_PORT, FAKE_PORT = 18091, 18092, 18093
JWT_KEY, TOKEN = "smoke-jwt-key", "smoke-internal-token"
MIGRATIONS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "migrations")
SECRET_TEXT = "He followed me from Kasarani"
EXACT_LAT = "-1.2345678"


def psql(url, sql):
    done = subprocess.run(
        ["psql", url, "-v", "ON_ERROR_STOP=1", "-Atq", "-c", sql],
        capture_output=True, text=True)
    if done.returncode:
        sys.exit(f"psql: {done.stderr}")
    return done.stdout.strip()


# ── Stand-ins ───────────────────────────────────────────────────────────────

calls = []            # {"sid", "to", "status", "twiml"}
pushes = []           # notification payloads
answers = {}          # phone -> Twilio status; default "completed"
kms_up = True


class Fake(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_): pass

    def reply(self, body, code=200):
        data = json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("content-length", 0)))
        target = self.headers.get("x-amz-target", "")
        if target:
            if not kms_up:
                return self.reply({"__type": "KMSInternalException"}, 400)
            if target.endswith("GenerateDataKey"):
                key = os.urandom(32)
                return self.reply({
                    "Plaintext": base64.b64encode(key).decode(),
                    "CiphertextBlob": base64.b64encode(b"w" + key).decode(),
                    "KeyId": "smoke"})
            blob = base64.b64decode(json.loads(body)["CiphertextBlob"])
            return self.reply({"Plaintext": base64.b64encode(blob[1:]).decode(),
                               "KeyId": "smoke"})
        if self.path.endswith("/Calls.json"):
            form = dict(urllib.parse.parse_qsl(body.decode()))
            sid = f"CA{len(calls):032d}"
            calls.append({"sid": sid, "to": form["To"], "twiml": form["Twiml"],
                          "at": time.time()})
            return self.reply({"sid": sid}, 201)
        if "push" in self.path:
            pushes.extend(json.loads(body).get("notifications", []))
        self.reply({"success": "ok"})

    def do_GET(self):
        sid = self.path.rsplit("/", 1)[-1].split(".")[0]
        call = next((c for c in calls if c["sid"] == sid), None)
        if not call:
            return self.reply({}, 404)
        status = answers.get(call["to"], "completed")
        self.reply({"status": status, "answered_by": "human"
                    if status == "completed" else None})


# ── HTTP ────────────────────────────────────────────────────────────────────

def jwt(sub):
    enc = lambda b: base64.urlsafe_b64encode(b).rstrip(b"=")
    now = int(time.time())
    head = enc(json.dumps({"alg": "HS256", "typ": "JWT"}).encode())
    body = enc(json.dumps({"sub": sub, "iat": now, "exp": now + 3600}).encode())
    sig = enc(hmac.new(JWT_KEY.encode(), head + b"." + body, hashlib.sha256).digest())
    return (head + b"." + body + b"." + sig).decode()


def request(method, url, body=None, headers=None):
    req = urllib.request.Request(
        url, method=method, data=None if body is None else json.dumps(body).encode(),
        headers={"content-type": "application/json", **(headers or {})})
    try:
        with urllib.request.urlopen(req, timeout=30) as r:
            raw = r.read().decode()
            # `"" in "{["` is true: an empty body (204) is not JSON.
            return r.status, (json.loads(raw) if raw and raw[0] in "{[" else raw)
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def app(method, path, body=None, who=None):
    headers = {"authorization": f"Bearer {jwt(who)}"} if who else {}
    return request(method, f"http://127.0.0.1:{PORT}{path}", body, headers)


def admin(method, path, body=None, acting="agent-1"):
    return request(method, f"http://127.0.0.1:{ADMIN_PORT}{path}", body,
                   {"x-internal-token": TOKEN, "x-acting-admin": acting})


passed = 0


def check(what, ok, got=None):
    global passed
    if not ok:
        raise SystemExit(f"FAIL  {what}\n      got: {str(got)[:600]}")
    passed += 1
    print(f"ok    {what}")


def wait_for(what, probe, seconds):
    end = time.time() + seconds
    while time.time() < end:
        got = probe()
        if got:
            return got
        time.sleep(1)
    raise SystemExit(f"FAIL  timed out: {what}")


def iso(dt): return dt.isoformat()


def parse(text):
    """Python 3.8's `fromisoformat` takes neither `Z` nor nanoseconds."""
    text = re.sub(r"\.\d+", "", text.replace("Z", "+00:00"))
    return datetime.fromisoformat(text)


def envelope(waited_s=0, **extra):
    now = datetime.now(timezone.utc)
    return {"submission_id": str(uuid.uuid4()), "sent_at": iso(now),
            "triggered_at": iso(now - timedelta(seconds=waited_s)),
            "attempts": 1, **extra}


def kinds(case_id):
    _, d = admin("GET", f"/admin/safety/cases/{case_id}")
    return [e["kind"] for e in d["events"]]


# ── Set up ──────────────────────────────────────────────────────────────────

psql(f"{PG}/postgres", "DROP DATABASE IF EXISTS sitwego_safety_smoke WITH (FORCE)")
psql(f"{PG}/postgres", "CREATE DATABASE sitwego_safety_smoke")
fake = http.server.ThreadingHTTPServer(("127.0.0.1", FAKE_PORT), Fake)
threading.Thread(target=fake.serve_forever, daemon=True).start()

FAKE = f"http://127.0.0.1:{FAKE_PORT}"
workdir = tempfile.mkdtemp(prefix="safety_smoke")   # no .env here to pick up
log_path = os.path.join(workdir, "api.log")
env = {k: os.environ[k] for k in ("PATH", "HOME") if k in os.environ}
env.update({
    "APP_ENV": "test", "RUST_LOG": "info", "DATABASE_URL": DB,
    "DATABASE_MAX_CONNECTIONS": "20", "MIGRATIONS_PATH": MIGRATIONS,
    "ORIGIN": "http://127.0.0.1", "PORT": str(PORT),
    "REDIS_HOST": "127.0.0.1", "REDIS_PORT": REDIS_PORT,
    "REDIS_CLUSTER_ENABLED": "false", "REDIS_CLUSTER_URLS": "",
    "REDIS_POOL_SIZE": "10", "REDIS_PARTITION": "0",
    "RECONNECT_MAX_ATTEMPTS": "3", "RECONNECT_DELAY": "100",
    "DEFAULT_TTL": "3600", "DEFAULT_HASH_TTL": "3600", "EXP_TTL": "3600",
    "STREAM_READ_COUNT": "10", "GORUSH_URL": FAKE, "BUCKET": "x",
    "KMS_KEY_ID": "smoke", "AWS_REGION": "eu-west-1",
    "AWS_ACCESS_KEY_ID": "x", "AWS_SECRET_ACCESS_KEY": "x",
    "AWS_ENDPOINT_URL": FAKE, "AWS_MAX_ATTEMPTS": "1",
    "JWT_SECRETE_KEY": JWT_KEY, "RESEND_API_KEY": "", "OTP_API_KEY": "x",
    "TWILIO_ACCOUNT_SID": "ACsmoke", "TWILIO_AUTH_TOKEN": "x",
    "TWILIO_VERIFY_SERVICE_SID": "x", "TWILIO_FROM_NUMBER": "+15005550006",
    "MPESA_CALLBACK_BASE_URL": FAKE, "MPESA_CONSUMER_KEY": "x",
    "MPESA_CONSUMER_SECRET": "x", "MPESA_SHORT_CODE": "1",
    "MPESA_PASSKEY": "x", "MPESA_BASE_URL": FAKE, "ROUTES_API_URL": FAKE,
    "ADMIN_BIND_ADDR": "127.0.0.1", "ADMIN_PORT": str(ADMIN_PORT),
    "ADMIN_INTERNAL_TOKEN": TOKEN, "PROMOTIONS_ENABLED": "false",
    "PAYOUTS_ENABLED": "false", "SAFETY_INCIDENTS_ENABLED": "true",
    "SAFETY_PAGE_CHANNELS": "call", "SAFETY_TWILIO_API_BASE": FAKE,
    "SAFETY_ADMIN_URL": "https://admin.example.test",
    "ROUTE_DEVIATION_ENABLED": "true",
    "TRIP_SHARE_ENABLED": "true", "TRIP_SHARE_BASE_URL": "https://share.example.test",
})
with open(log_path, "w") as log:
    proc = subprocess.Popen([API], cwd=workdir, env=env, stdout=log, stderr=log)

try:
    def up():
        if proc.poll() is not None:
            print(open(log_path).read()[-3000:])
            raise SystemExit("FAIL  the API exited during start-up")
        try:
            return request("GET", f"http://127.0.0.1:{PORT}/")[0] < 500
        except OSError:
            return False
    wait_for("the API to start", up, 90)

    def person(pid, driver):
        psql(DB, "INSERT INTO profile (id, nonce, encrypted_key, contact_data, "
                 "first_name, last_name, gender) VALUES "
                 f"('{pid}','\\x00','\\x00','\\x00','Baraka','Otieno','unspecified')")
        if driver:
            psql(DB, "INSERT INTO driver (id, password, email_hash, phone_hash) "
                     f"VALUES ('{pid}','x','e{pid}','p{pid}')")
    D1, D2, RIDER = ("01SMOKEDRIVER0000000000001", "01SMOKEDRIVER0000000000002",
                     "01SMOKERIDER00000000000001")
    person(D1, True); person(D2, True); person(RIDER, False)
    RIDE = "01SMOKERIDE000000000000001"
    psql(DB, "INSERT INTO location (id, lat, lon) VALUES "
             "('01SMOKELOC0000000000000001', -1.28, 36.81);"
             "INSERT INTO ride_requests (id, driver_id, customer_id, fare, "
             "from_location_id, to_location_id, created_at, updated_at, "
             f"request_status) VALUES ('{RIDE}','{D1}','{RIDER}',300,"
             "'01SMOKELOC0000000000000001','01SMOKELOC0000000000000001',"
             "NOW(),NOW(),'Inprogress')")

    # ── Going live ──────────────────────────────────────────────────────────
    s, b = admin("PUT", "/admin/safety/config", {"enabled": True})
    check("riders: going live with an empty rota is refused", s == 409 and "Tier 1 has nobody" in b, (s, b))
    phones = {1: "+254700000001", 2: "+254700000002", 3: "+254700000003"}
    people = {}
    for tier, phone in phones.items():
        s, b = admin("POST", "/admin/safety/oncall", {"name": f"Tier {tier}", "phone": phone, "tier": tier})
        people[tier] = b["id"]
    answers[phones[3]] = "no-answer"
    for tier in phones:
        admin("POST", "/admin/safety/test-page", {"oncall_id": people[tier]})
    s, b = admin("GET", "/admin/safety/readiness")
    check("a test call is not a success until it is answered", len(b["problems"]) == 3, b)
    wait_for("test calls to be read back", lambda: len(admin("GET", "/admin/safety/readiness")[1]["problems"]) == 1, 40)
    s, b = admin("PUT", "/admin/safety/driver-settings", {"driver_sos_enabled": True})
    check("drivers: Send SOS needs an owner, hours and an answered tier 3",
          s == 409 and "owner" in b and "hours" in b.lower() and "Tier 3" in b, (s, b))
    answers[phones[3]] = "completed"
    admin("POST", "/admin/safety/test-page", {"oncall_id": people[3]})
    wait_for("tier 3 to answer", lambda: admin("GET", "/admin/safety/readiness")[1]["ready"], 40)
    allday = {d: [["00:00", "24:00"]] for d in ("mon", "tue", "wed", "thu", "fri", "sat", "sun")}
    s, b = admin("PUT", "/admin/safety/driver-settings", {
        "driver_sos_enabled": True, "driver_reports_enabled": True,
        "response_owner": "Operations lead", "staffed_hours": allday})
    check("drivers: Send SOS can be turned on once ready", s == 200 and b["driver_sos_enabled"], (s, b))
    admin("PUT", "/admin/safety/config", {"escalate_tier2_after_s": 300, "escalate_tier3_after_s": 600, "repage_every_s": 60})
    s, b = app("GET", "/api/driver/safety/config", who=D1)
    check("the app is told the real coverage and numbers",
          b["sos_available"] and b["coverage"]["staffed_now"] and
          [n["number"] for n in b["emergency_numbers"]] == ["999", "112", "911"] and
          b["numbers_verified"] is False, b)

    # ── Who may call ────────────────────────────────────────────────────────
    check("no token is refused", app("POST", "/api/driver/safety/sos", envelope())[0] == 401)
    check("a rider's token is refused", app("POST", "/api/driver/safety/sos", envelope(), RIDER)[0] == 403)
    check("the admin plane needs its token", request(
        "GET", f"http://127.0.0.1:{ADMIN_PORT}/admin/safety/cases")[0] == 401)
    check("a report on someone else's trip is refused", app(
        "POST", "/api/driver/safety/reports",
        envelope(category="other", ride_id=RIDE), D2)[0] == 404)

    # ── SOS ─────────────────────────────────────────────────────────────────
    answers[phones[1]] = "no-answer"
    before = len(calls)
    first = envelope()
    s, r = app("POST", "/api/driver/safety/sos", first, D2)
    check("an SOS with no trip and no GPS gets a receipt",
          s == 200 and r["reference"].startswith("SW-") and r["status"] == "new" and r["ride_id"] is None, (s, r))
    sos = r["case_id"]
    for _ in range(3):
        s, again = app("POST", "/api/driver/safety/sos", first, D2)
        check("a retry gets the same receipt", again["case_id"] == sos and again["received_at"] == r["received_at"], again)
    wait_for("tier 1 to be rung", lambda: [c for c in calls[before:] if c["to"] == phones[1]], 10)
    call = calls[before]
    check("a page names nobody and no place",
          "Baraka" not in call["twiml"] and "Otieno" not in call["twiml"], call["twiml"])
    wait_for("tier 2 early, because tier 1 did not answer", lambda: [c for c in calls[before:] if c["to"] == phones[2]], 45)
    s, d = admin("GET", f"/admin/safety/cases/{sos}")
    check("the escalation is recorded apart from the status",
          d["case"]["status"] == "new" and d["case"]["escalation_level"] == 1, d["case"])
    check("the unanswered page is on the timeline", "page_unanswered" in kinds(sos))
    check("another driver cannot see the case", app("GET", f"/api/driver/safety/cases/{sos}", who=D1)[0] == 404)

    s, r = app("POST", f"/api/driver/safety/cases/{sos}/safe", who=D2)
    check("I'm safe closes nothing", s == 200 and r["status"] == "new", (s, r))
    tier1 = lambda: len([c for c in calls[before:] if c["to"] == phones[1]])
    had = tier1()
    wait_for("tier 1 to be rung again: nobody has acknowledged", lambda: tier1() > had, 100)
    check("a repeat page says the driver's I'm safe is unconfirmed",
          "no one has confirmed it" in [c for c in calls[before:] if c["to"] == phones[1]][-1]["twiml"])

    s, b = admin("POST", f"/admin/safety/cases/{sos}/ack", {"display_name": "Amina"})
    check("an agent acknowledges", s == 200 and b["status"] == "acknowledged", (s, b))
    s, r = app("GET", f"/api/driver/safety/cases/{sos}", who=D2)
    check("the driver sees it acknowledged, and by whom", r["status"] == "acknowledged" and r["assigned_name"] == "Amina", r)
    time.sleep(2); had = len(calls); time.sleep(65)
    check("acknowledging stops the calls", len(calls) == had, len(calls) - had)

    # ── On a trip, late, with a position ────────────────────────────────────
    now = datetime.now(timezone.utc)
    s, r = app("POST", "/api/driver/safety/sos", envelope(location={
        "lat": float(EXACT_LAT), "lng": 36.8, "accuracy_m": 12,
        "sampled_at": iso(now - timedelta(minutes=9))}), D1)
    check("a live SOS joins the trip under way", r["ride_id"] == RIDE, r)
    ontrip = r["case_id"]
    s, d = admin("GET", f"/admin/safety/cases/{ontrip}")
    age = now - parse(d["area"]["sampled_at"])
    check("the fix keeps its own age", 8 < age.total_seconds() / 60 < 10, d["area"])
    check("a case shows an area, not a place or a number",
          d["area"]["lat"] == -1.23 and "phone" not in json.dumps(d), d["area"])
    s, b = admin("POST", f"/admin/safety/cases/{ontrip}/reveal", {"what": "location"})
    check("an exact position is given on request, and recorded",
          b["locations"][0]["lat"] == float(EXACT_LAT) and "revealed" in kinds(ontrip), b)
    admin("POST", f"/admin/safety/cases/{ontrip}/ack", {})

    had = len(calls)
    D3 = "01SMOKEDRIVER0000000000003"; person(D3, True)
    s, r = app("POST", "/api/driver/safety/sos", envelope(waited_s=3 * 3600), D3)
    check("an SOS three hours late is received and marked late", s == 200 and r["delayed"], (s, r))
    time.sleep(20)
    check("but rings nobody", len(calls) == had, len(calls) - had)
    s, b = admin("GET", "/admin/safety/cases?live=true")
    check("and waits in the urgent queue", any(c["id"] == r["case_id"] and c["severity"] == "critical" for c in b), b)

    had, late_case = len(calls), r["case_id"]
    s, r = app("POST", "/api/driver/safety/sos", envelope(), D3)
    check("pressing again now joins it", r["case_id"] == late_case, r)
    wait_for("tier 1 to be rung for the live press", lambda: calls[had:], 10)
    check("as a live one", "reached us late" not in calls[had]["twiml"] and
          calls[had]["to"] == phones[1], calls[had])

    # ── An old "I'm safe" ───────────────────────────────────────────────────
    newer = envelope()
    s, r = app("POST", "/api/driver/safety/sos", newer, D3)
    safe = f"/api/driver/safety/cases/{late_case}/safe"
    s, r = app("POST", safe, {"submission_id": str(uuid.uuid4())}, D3)
    check("a safe naming an unknown press is taken", s == 200 and r["driver_safe_at"], (s, r))
    newest = envelope()
    app("POST", "/api/driver/safety/sos", newest, D3)
    s, r = app("POST", safe, {"submission_id": newer["submission_id"]}, D3)
    check("a safe for an older press changes nothing", s == 200 and r["driver_safe_at"] is None, (s, r))
    s, r = app("POST", safe, {"submission_id": newest["submission_id"]}, D3)
    check("a safe for the newest press is taken", s == 200 and r["driver_safe_at"], (s, r))
    psql(DB, f"UPDATE profile SET device_token = 'x' WHERE id = '{D3}'")
    admin("POST", f"/admin/safety/cases/{late_case}/ack", {"display_name": "Amina"})
    push = wait_for("the driver's push", lambda: pushes[-1:], 10)[0]
    check("the push uses the neutral channel and no click action",
          push["android"]["notification"] == {"channel_id": "sitwego-updates"} and
          push["data"] == {"category": "safety_case", "case_id": late_case}, push)

    # ── Reports, and KMS being down ─────────────────────────────────────────
    kms_up = False
    ordinary = envelope(category="other", text=SECRET_TEXT)
    s, b = app("POST", "/api/driver/safety/reports", ordinary, D1)
    check("with encryption down an ordinary report is retryable, not stored in the clear", s == 500, (s, b))
    s, r = app("POST", "/api/driver/safety/reports", envelope(category="threat", text=SECRET_TEXT), D1)
    check("an urgent one goes in at once, asking for its text again", s == 200 and r["text_pending"], (s, r))
    urgent = r["case_id"]
    kms_up = True
    s, r = app("POST", "/api/driver/safety/reports", ordinary, D1)
    check("the retry succeeds", s == 200 and not r["text_pending"], (s, r))
    report = r["case_id"]
    s, r = app("POST", f"/api/driver/safety/cases/{urgent}/details", envelope(text=SECRET_TEXT), D1)
    check("details can be added", s == 200, (s, r))
    s, d = admin("GET", f"/admin/safety/cases/{report}")
    check("an agent can read what was written", d["statements"][0]["text"] == SECRET_TEXT, d["statements"])
    stored = psql(DB, "SELECT COUNT(*) FROM safety_case_statements "
                      f"WHERE position('{SECRET_TEXT}'::bytea in ciphertext) > 0")
    check("it is encrypted in the database", stored == "0", stored)

    # ── Through to resolution ───────────────────────────────────────────────
    for step, body in [("assign", {"admin_id": "agent-2", "display_name": "Otieno"}),
                       ("ack", {"display_name": "Otieno"}), ("investigate", None),
                       ("note", {"text": "Called the driver"}),
                       ("escalate", {"reason": "needs a manager"}),
                       ("resolve", {"outcome": "action_taken", "summary": "Rider warned"})]:
        s, b = admin("POST", f"/admin/safety/cases/{report}/{step}", body, "agent-2")
        check(f"case: {step}", s == 200, (s, b))
    check("a closed case is a conflict to close again",
          admin("POST", f"/admin/safety/cases/{report}/resolve", {"outcome": "other", "summary": "x"})[0] == 409)
    s, r = app("GET", f"/api/driver/safety/cases/{report}", who=D1)
    check("the driver sees it resolved", r["status"] == "resolved", r)
    check("a change without a named admin is refused", request(
        "POST", f"http://127.0.0.1:{ADMIN_PORT}/admin/safety/cases/{report}/reopen", None,
        {"x-internal-token": TOKEN})[0] == 400)
    check("re-opening starts over", admin("POST", f"/admin/safety/cases/{report}/reopen")[1]["status"] == "new")
    q = urllib.parse.urlencode({"from": "2020-01-01T00:00:00Z", "to": "2100-01-01T00:00:00Z"})
    s, m = admin("GET", f"/admin/safety/cases/metrics?{q}")
    check("metrics split trip and off-trip cases",
          m["cases"]["trip_linked"] == 1 and m["cases"]["off_trip"] >= 4 and m["cases"]["reopened"] == 2, m)

    # ── Share my trip ───────────────────────────────────────────────────────
    D4 = "01SMOKEDRIVER0000000000004"
    person(D4, True)
    RIDE3 = "01SMOKERIDE000000000000003"
    psql(DB, "INSERT INTO ride_requests (id, driver_id, customer_id, fare, "
             "from_location_id, to_location_id, created_at, updated_at, "
             f"request_status) VALUES ('{RIDE3}','{D4}','{RIDER}',300,"
             "'01SMOKELOC0000000000000001','01SMOKELOC0000000000000001',"
             "NOW(),NOW(),'Inprogress')")
    shares = "/api/driver/safety/shares"

    def view(token):
        # The edge proxy always sets this; the per-IP limiter refuses without it.
        return request("POST", f"http://127.0.0.1:{PORT}/api/share/view", {"token": token},
                       {"x-forwarded-for": "203.0.113.7"})

    def has_ended(answer):
        """404 with exactly `{"ended": true}`; error bodies come back as text."""
        status, body = answer
        return status == 404 and (json.loads(body) if isinstance(body, str) else body) == {"ended": True}

    check("share: the driver config says sharing is on",
          app("GET", "/api/driver/safety/config", None, D4)[1].get("share_available") is True)
    s, made = app("POST", shares, None, D4)
    token = made["url"].split("#", 1)[1] if s == 200 else ""
    check("share: a driver makes a link to their live trip",
          s == 200 and made["url"].startswith("https://share.example.test/share#")
          and re.fullmatch(r"[0-9a-f]{64}", token), (s, made))
    left = (parse(made["expires_at"]) - datetime.now(timezone.utc)).total_seconds()
    check("share: the server caps it at 4 hours", 4 * 3600 - 120 < left <= 4 * 3600, left)
    s, b = app("POST", shares, {"ride_id": RIDE3}, D1)
    check("share: nobody else can share that trip", s == 404, (s, b))

    page_req = urllib.request.Request(f"http://127.0.0.1:{PORT}/share",
                                      headers={"x-forwarded-for": "203.0.113.7"})
    with urllib.request.urlopen(page_req, timeout=10) as r:
        page, h = r.read().decode(), r.headers
    check("share: the page is the same for every link, locked down",
          "SitWeGo" in page and token not in page
          and "default-src 'none'" in h["content-security-policy"]
          and h["cache-control"] == "no-store" and h["referrer-policy"] == "no-referrer"
          and "noindex" in h["x-robots-tag"], dict(h))
    s, v = view(token)
    check("share: the viewer sees the stage and nothing that names anyone",
          s == 200 and v["stage"] == "on_trip"
          and sorted(v) == ["eta_minutes", "expires_at", "progress", "stage", "updated_seconds_ago"]
          and RIDE3 not in json.dumps(v) and D4 not in json.dumps(v), (s, v))
    dead = [view("not-a-token"), view("0" * 64), view(token.upper()[::-1])]
    check("share: every bad link gets the same answer",
          all(has_ended(d) for d in dead), dead)
    s, mine = app("GET", shares, None, D4)
    check("share: the driver's list has the link but never its token",
          s == 200 and len(mine) == 1 and mine[0]["views"] == 1 and token not in json.dumps(mine), mine)
    sid = made["share_id"]
    check("share: another driver cannot stop it", app("DELETE", f"{shares}/{sid}", None, D1)[0] == 404)
    check("share: the driver stops it", app("DELETE", f"{shares}/{sid}", None, D4)[0] == 204)
    check("share: a stopped link has ended", has_ended(view(token)))
    check("share: stopping again is fine", app("DELETE", f"{shares}/{sid}", None, D4)[0] == 204)
    s, again = app("POST", shares, None, D4)
    second = again["url"].split("#", 1)[1]
    check("share: a new link works", view(second)[0] == 200)
    psql(DB, f"UPDATE ride_requests SET request_status = 'Canceled' WHERE id = '{RIDE3}'")
    check("share: cancelling the trip ends the link at once", has_ended(view(second)))
    check("share: and it leaves the driver's list", app("GET", shares, None, D4)[1] == [])
    check("share: no live trip, no new link", app("POST", shares, None, D4)[0] == 404)

    # ── Route deviation ─────────────────────────────────────────────────────
    # D2 on a trip along an east-west road; the fixes carry their own times,
    # so a minute off the route takes no minute here.
    RIDE2 = "01SMOKERIDE000000000000002"
    psql(DB, "INSERT INTO ride_requests (id, driver_id, customer_id, fare, "
             "from_location_id, to_location_id, created_at, updated_at, "
             f"request_status) VALUES ('{RIDE2}','{D2}','{RIDER}',300,"
             "'01SMOKELOC0000000000000001','01SMOKELOC0000000000000001',"
             "NOW(),NOW(),'Inprogress')")
    psql(DB, f"UPDATE profile SET device_token = 'x' WHERE id = '{RIDER}'")
    ride_info = {"ride_id": RIDE2, "ride_status": "Inprogress",
                 "ride_data": {"taxi": {"pickupLocation": {"x": -1.29, "y": 36.75},
                                        "polyline": [[36.75, -1.29], [36.85, -1.29]],
                                        "polyline2": None}},
                 "estimated_pickup_time": None, "estimated_pickup_distance": None,
                 "created_at": iso(datetime.now(timezone.utc)),
                 "vehicle_category": "Standard", "pickup_fare": None}
    # Redis outlives the database between runs: start this trip afresh.
    subprocess.run(["redis-cli", "-p", REDIS_PORT, "DEL", f"ride::route-deviation::{RIDE2}",
                    f"dr::lt::r-{D2}"], check=True, capture_output=True)
    for key, value in [(f"ride::lt::info::{D2}", ride_info),
                       (f"driver::assigned_categories::{D2}", ["Standard"])]:
        subprocess.run(["redis-cli", "-p", REDIS_PORT, "SET", key, json.dumps(value),
                        "EX", "3600"], check=True, capture_output=True)
    t0 = datetime.now(timezone.utc) - timedelta(minutes=30)

    def drive(*fixes):
        """(seconds after t0, metres north of the road) per fix."""
        # Moving east about a metre a second: the API drops repeated positions.
        body = [{"lat_lng": {"lat": -1.29 + north / 111195.0, "lon": 36.80 + sec * 1e-5},
                 "speed": 8.0, "accuracy": 8.0, "distance": None,
                 "timestamp": iso(t0 + timedelta(seconds=sec))} for sec, north in fixes]
        return request("POST", f"http://127.0.0.1:{PORT}/update-location-coordinates",
                       body, {"authorization": f"Bearer {jwt(D2)}", "vc": "Standard"})

    def deviations():
        return admin("GET", f"/admin/safety/route-deviations/ride/{RIDE2}")[1]

    def rider_pushes():
        return [p for p in pushes if p.get("data", {}).get("type") == "safety"
                and p["data"].get("ride_id") == RIDE2]

    s, b = drive((0, 0), (10, 30))
    check("route: on-route fixes are taken", s == 200 and b["is_success"] == 1, (s, b))
    drive((20, 400)); drive((50, 420))
    check("route: 30 s off the route is not a deviation yet", deviations() == [])
    drive((80, 450))
    rows = wait_for("route: the deviation", deviations, 10)
    d = rows[0]
    check("route: a minute and three fixes off the route is a deviation",
          len(rows) == 1 and d["ended_at"] is None and 440 < d["max_distance_m"] < 460
          and d["duration_s"] == 60, rows)
    check("route: admin sees the area, not the position",
          d["start_area_lat"] == -1.29 and d["start_area_lng"] == 36.8, d)
    push = wait_for("route: the rider's push", rider_pushes, 10)[0]
    check("route: the rider is told on the safety channel, nothing more",
          push["android"]["notification"] == {"channel_id": "safety"}
          and push["data"] == {"type": "safety", "ride_id": RIDE2}
          and "planned route" in push["title"] and "SOS" in push["message"], push)
    s, open_list = admin("GET", "/admin/safety/route-deviations?open=true")
    check("route: it is in the open list", any(r["id"] == d["id"] for r in open_list), open_list)
    drive((100, 50)); drive((120, 40))
    check("route: 20 s back is not the end", deviations()[0]["ended_at"] is None)
    drive((135, 20))
    d = deviations()[0]
    check("route: 30 s back ends it, as of the return",
          d["end_reason"] == "back_on_route" and d["duration_s"] == 80, d)
    # Two more deviations: the rider hears about the second, not the third.
    drive((200, 400), (230, 400), (260, 400))
    drive((300, 0), (320, 0), (340, 0))
    drive((400, 400), (430, 400), (460, 400))
    rows = deviations()
    check("route: each return and departure is its own deviation", len(rows) == 3, rows)
    check("route: the rider is told at most twice a trip",
          [r["rider_notified_at"] is not None for r in rows] == [True, True, False]
          and len(rider_pushes()) == 2, rows)
    psql(DB, f"UPDATE ride_requests SET request_status = 'Completed' WHERE id = '{RIDE2}'")
    d = wait_for("route: the sweep", lambda: [r for r in deviations()
                                              if r["end_reason"] == "ride_ended"], 75)[0]
    check("route: a trip that ends off the route closes it", d["ended_at"] == d["last_off_at"], d)

    # Something else to run against the live API, such as the dashboard's tests.
    if os.environ.get("SMOKE_THEN"):
        done = subprocess.run(os.environ["SMOKE_THEN"], shell=True, env={
            **os.environ, "CORE_ADMIN_URL": f"http://127.0.0.1:{ADMIN_PORT}",
            "ADMIN_INTERNAL_TOKEN": TOKEN, "SMOKE_CASE": ontrip,
            "SMOKE_REPORT": report, "SMOKE_RIDE": RIDE,
            "CORE_URL": f"http://127.0.0.1:{PORT}",
            "SMOKE_RIDER_JWT": jwt(RIDER), "SMOKE_DRIVER_JWT": jwt(D1)})
        check("SMOKE_THEN", done.returncode == 0, done.returncode)

    # ── What the log gives away ─────────────────────────────────────────────
    log = re.sub(r"\x1b\[[0-9;]*m", "", open(log_path).read())
    for name, secret in [("a share token", token), ("another share token", second),
                         ("what a driver wrote", SECRET_TEXT), ("an exact position", EXACT_LAT.lstrip("-")),
                         ("a session token", jwt(D1).split(".")[0]), ("an on-call number", phones[1]),
                         ("a driver's name", "Baraka")]:
        check(f"the log does not hold {name}", secret not in log)
    check("requests are logged by route template", 'route="/api/driver/safety/sos"' in log)
    print(f"\n{passed} checks passed")
finally:
    proc.terminate()
    try:
        proc.wait(20)
    except subprocess.TimeoutExpired:
        proc.kill()
    print(f"API exit: {proc.returncode}; log: {log_path}")
    fake.shutdown()
    subprocess.run(["psql", f"{PG}/postgres", "-q", "-c",
                    "DROP DATABASE IF EXISTS sitwego_safety_smoke WITH (FORCE)"])
