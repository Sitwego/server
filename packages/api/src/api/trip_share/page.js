// The token is after "#": browsers never send that part to a server.
(function () {
  "use strict";
  var token = (location.hash || "").slice(1);
  var STAGE = {
    heading_to_pickup: "On the way to pick up",
    at_pickup: "At the pickup point",
    on_trip: "On the trip"
  };
  var el = function (id) { return document.getElementById(id); };
  var updatedAt = null; // when the server last heard the car, by this clock
  var timer = null;

  function ended() {
    clearInterval(timer);
    el("stage").textContent = "This link has ended";
    el("live").hidden = true;
    el("note").textContent = "The trip is over, or the driver stopped sharing it.";
  }

  function freshness() {
    if (updatedAt === null) { el("fresh").textContent = "No recent position from the car."; return; }
    var s = Math.max(0, Math.round((Date.now() - updatedAt) / 1000));
    var text = s < 60 ? s + " s" : Math.round(s / 60) + " min";
    el("fresh").textContent = "Updated " + text + " ago" + (s > 120 ? " · the car's signal may be weak" : "");
  }

  function show(v) {
    el("stage").textContent = STAGE[v.stage] || "On the trip";
    el("live").hidden = false;
    var pct = v.progress === null ? null : Math.round(v.progress * 100);
    el("bar").hidden = pct === null;
    if (pct !== null) {
      el("fill").style.width = pct + "%";
      el("bar").setAttribute("aria-valuenow", String(pct));
    }
    var leg = v.stage === "heading_to_pickup" ? "to pickup" : "to arrival";
    el("eta").textContent = v.eta_minutes === null ? ""
      : "About " + v.eta_minutes + " min " + leg;
    updatedAt = v.updated_seconds_ago === null ? null : Date.now() - v.updated_seconds_ago * 1000;
    freshness();
  }

  function poll() {
    fetch("/api/share/view", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ token: token }),
      cache: "no-store",
      credentials: "omit",
      referrerPolicy: "no-referrer"
    }).then(function (r) {
      if (r.status === 404) { ended(); return null; }
      if (!r.ok) { return null; } // try again next time
      return r.json();
    }).then(function (v) { if (v) show(v); })
      .catch(function () { /* offline: keep the last view */ });
  }

  if (!/^[0-9a-fA-F]{64}$/.test(token)) { ended(); return; }
  poll();
  timer = setInterval(poll, 15000);
  setInterval(freshness, 5000);
})();
