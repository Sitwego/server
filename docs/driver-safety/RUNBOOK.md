# Driver safety runbook

For the safety desk (agents and the safety lead), the people on call, and the engineer on duty. Rollout and rollback are in ROLLOUT.md; the API is in API.md.

## What the desk handles

| Queue (Safety in the dashboard) | What it is | Pages on-call? |
|---|---|---|
| **Riders** | a rider pressed "Alert Sitwego Safety" | yes |
| **Drivers** | a driver's SOS, or a report (harassment, threat, crash, unsafe pickup or drop-off, wrong person or vehicle, other) | SOS, threat, crash and anything marked urgent: yes. The rest: no, they wait with a deadline |
| **Off route** | a trip whose driver stayed more than 200 m off the planned route for over a minute | never. The rider was told and can press SOS |

A red row, and the alarm, means a critical case **nobody has acknowledged**.

## How paging works

- A critical case pages **tier 1 at once**, then tier 2 after 90 s and tier 3 after 180 s, until someone acknowledges. Each due tier is paged again every 5 minutes.
- An acknowledged critical case with nothing recorded for 10 minutes is paged again as **STALLED**.
- Out of staffed hours, a critical case still pages (unless the lead turned that off). Non-urgent reports wait for staffed hours.
- An SOS that sat on the phone for **over 2 hours** before reaching us (no signal) does not ring anyone. It goes to the top of the queue, marked "arrived late". If the driver presses again live, that press pages normally.
- Not acknowledged in time: **harassment** after 1 hour, **other reports** after 24 hours. These are escalated automatically and tier 1 is told, during staffed hours only.
- A page is a voice call that reads the case out, plus an SMS where SMS is set up. Both carry the reference (`SW-…`) and a link to the case.

## Working a driver SOS

1. **Acknowledge at once**, with your first name. The driver's app shows "Amina has your case", the driver gets a push, and paging stops. Acknowledge before you read, not after.
2. **Read the case.** Was it on a trip? Who is the rider? Where were they going? Read the timeline:
   - "arrived late": it waited on the phone. Treat it as live until you know otherwise.
   - "driver says safe — unconfirmed": the driver pressed "I'm safe". They may have been made to. It does not close anything and is never proof.
   - "Left the planned route": the trip also went off route. Treat it as more serious.
   - The rough area is about 1 km wide.
3. **Call the driver.** Use Reveal phone (each reveal is recorded). If they cannot talk freely, ask yes-or-no questions.
   - **Never tell the rider** that the driver reported anything. The rider may be who this is about.
4. **If they are in danger now:**
   - Tell them to call **999 or 112** if they can.
   - Call the police yourself if needed, then record the action "Called police", with their reference if you have one.
   - **Never say police are on the way** unless the police told you so.
5. **Exact position:** reveal it only when you need to send help. Each reveal is recorded.
6. **End the trip** from the case if the driver needs to get out of it (needs the `rides.cancel` permission).
7. **Write notes as you go.** Set the case to Investigating while you work it. Notes are encrypted and kept with the case.
8. **Resolve** with an outcome and a short summary. Add the police reference if there is one.

Outcomes: driver safe, police involved, medical, action taken, no action, false alarm, other.

**No answer from the driver:** keep trying and write down each attempt. The case stays yours and stays open; positions keep arriving while the SOS is open. If you cannot reach them and there are signs of danger, escalate to the lead, and from there to the police.

**After hours, or you cannot take it:** escalate with a reason. The next tier is told.

## Working a driver report

- Acknowledge, read it, and call the driver if you need more.
- "**Text pending**" or no text: encryption was down. The driver's app sends the text again on its own, and it appears in the timeline.
- "**New details**" on a closed case: the driver added something after it was resolved. Read it. Re-open the case if needed (lead only).
- Report categories are taken seriously as sent: a driver who marked it urgent is believed.
- Do not contact the rider in a way that reveals the report.

## Off route

- **Information, not an alarm.** Most are traffic, roadworks, or the rider asking for another way.
- Act when it adds to something else: an open rider or driver case on the same trip shows it on the case page.
- A driver who shows up often is a matter for driver review by the lead, not a live response.

## What not to say

- No "24/7" and no promise of a callback.
- No claim that police or anyone else was sent, unless they confirmed it.
- No phone numbers, positions or report text outside the case: not in chat, email or tickets.
- The driver's push and the rider's route push are worded so that someone else reading the phone learns nothing. Keep it that way in anything you send.

## The person on call

- A page gives you a reference and a link. Open it and acknowledge. If you are not at a computer, acknowledge as soon as you are and call the driver from the case.
- A "STALLED" page means a case someone acknowledged has had nothing recorded for 10 minutes. Update it, or take it over.
- **Answer test pages.** Going live needs an answered test page per tier in the last 7 days.

## Weekly routine (safety lead)

1. **Test page** every active person on the rota from Rota & settings. Each one must answer. Remove people who have left.
2. Rota & settings must show no list of problems, for riders or for drivers.
3. Look at the open cases past their deadline, and at the response metrics: time to acknowledge, pages answered, and cases per 1000 trips.
4. Look through the Off route tab for drivers who come up again and again.
5. Every six months, ring the emergency numbers again and mark them verified.

Readiness is only checked when a switch is turned on. If test pages lapse, nothing turns itself off: this routine is the safeguard.

## Drill

Run before launch (ROLLOUT.md stage 5), then quarterly. It uses the real system and pages real people, so tell everyone on the rota first.

**You need:** a test driver account on a phone with the release app and `DRIVER_SAFETY_ENABLED` on for that account; the desk; the rota.

| Step | Do | Expect |
|---|---|---|
| 1 | The driver holds SOS for a second, on a test trip if possible | "Received" on the phone. Tier 1's phone rings within 30 s, and the case is red in the dashboard with the alarm |
| 2 | Tier 1 does **not** answer | tier 2 rings at about 90 s, tier 3 at about 180 s |
| 3 | An agent acknowledges with a first name | the driver's app shows the name within 15 s; the push arrives; paging stops |
| 4 | The agent reveals the driver's phone, calls, and records "Called driver" | the reveal and the call are on the timeline |
| 5 | The driver presses "I'm safe" | the case stays open, marked "driver says safe — unconfirmed" |
| 6 | The agent resolves with "driver safe" and the summary "Drill" | the driver sees it resolved |
| 7 | The driver turns on airplane mode, sends an urgent report, waits 3 minutes, then turns airplane mode off | the report arrives on its own, marked "arrived late", and pages |
| 8 | With airplane mode on, the driver opens the app and taps Call 999 | the dialler opens with the number. **Do not place the call** |

**Afterwards:** there is no drill switch in the product yet. An engineer marks the drill cases so they stay out of the metrics and are never paged about again:
```sql
UPDATE safety_cases SET is_drill = TRUE WHERE reference IN ('SW-…', 'SW-…');
```

**Record:**
- seconds from the press to tier 1 ringing;
- seconds to acknowledge;
- every step that did not do what the table says. Each of those is a fix before launch.

## Engineer on duty

**Logs.** Safety work logs with `tag="safety"`. Share links log `tag="trip_share"`, with the share id and never the token. Route deviations use `tag="route_deviation"` and `tag="route_deviation_sweep"`. Logs carry ids and references, never phone numbers, positions or report text.

| Symptom | Look at | Usually |
|---|---|---|
| Pages not ringing | `page_failed` events on the case timeline (with the reason), Twilio error codes in the log | the caller ID or geographic permissions on the Twilio account, or credentials. Use a test page to retry |
| Readiness says "points at this machine" | `SAFETY_ADMIN_URL` | still set to localhost while `SAFETY_PAGE_CHANNELS` includes `sms` (only SMS pages carry the link; voice-only paging does not check it) |
| Ordinary reports failing with 500 | KMS errors in the log | KMS is down or its key was changed. The apps retry on their own |
| The desk cannot reveal phones | the admin's roles | the Supabase permission migration was not applied, or the person lacks `safety.reveal` |
| Driver app says SOS is not available | `GET /api/driver/safety/config` | a switch is off, or `SAFETY_INCIDENTS_ENABLED` is false |
| A family says a share link shows "ended" | the trip's status, and the `trip_shares` row (`revoked_at`, `revoke_reason`, `expires_at`) | the trip ended, the driver stopped it, or 4 hours passed. Links are never extended: the driver makes a new one |
| Off route stays empty | `ROUTE_DEVIATION_ENABLED`, and the trip's cached route | detection is off, or the trip has no planned route cached |

**Useful queries:**
```sql
-- Critical driver cases nobody has acknowledged
SELECT reference, opened_at, escalation_level FROM safety_cases
WHERE status = 'new' AND severity = 'critical' AND NOT is_drill ORDER BY opened_at;

-- Route deviations going on now
SELECT ride_id, started_at, round(max_distance_m) FROM ride_route_deviations
WHERE ended_at IS NULL ORDER BY started_at;
```

**Kill switches,** fastest first:
- Send SOS, reports, or rider go-live: off in the dashboard.
- `DRIVER_SAFETY_ENABLED` false in Remote Config.
- `ROUTE_DEVIATION_ENABLED=false`, then restart.
- `TRIP_SHARE_ENABLED=false`, then restart: every share link stops at once.
- `SAFETY_INCIDENTS_ENABLED=false`, then restart. This stops the rider alert too, so it is a last resort.
