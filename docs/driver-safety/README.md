# Driver safety

Drivers in Kenya (cab, tuk tuk, boda) can call emergency numbers without mobile data, send an SOS or a report that survives a restart and arrives when the phone reconnects, and see what happened to it. A safety desk works each case from intake to resolution. Trips whose driver leaves the planned route are recorded and the rider is told. A driver can share a live trip with someone they trust.

| Document | For |
|---|---|
| [ROLLOUT.md](ROLLOUT.md) | engineering: the order to ship, switches, checks, rollback, dependencies |
| [RUNBOOK.md](RUNBOOK.md) | the desk, on-call and the engineer on duty: working cases, paging, the drill, the weekly routine |
| [API.md](API.md) | the driver API, the admin API and the rider push |

## Where it lives

| Part | Code |
|---|---|
| Rules (severity, paging, staffed hours) | `packages/api/src/safety/cases.rs`, `schedule.rs`, `paging.rs` |
| Driver API | `packages/api/src/api/driver_safety.rs` |
| Admin API | `packages/api/src/api/admin/safety_cases.rs`, `route_deviations.rs` (rider incidents: `safety.rs`) |
| Storage | `packages/api/src/db/queries/safety_cases.rs`, `safety_metrics.rs`, `route_deviations.rs` |
| Jobs | `jobs/safety_escalator.rs` (pages, every 15 s), `safety_retention.rs` (daily, off by default), `route_deviation_sweep.rs` (every minute) |
| Route deviation | `packages/api/src/tracking/route_deviation.rs` |
| Share my trip | `packages/api/src/safety/share.rs`, `api/trip_share.rs` (+ `trip_share/page.*`), `queries/trip_shares.rs`, `jobs/trip_share_sweep.rs` |
| Migrations | `202611241200000_safety_paging_hardening`, `202611241300000_safety_cases`, `202611261200000_ride_route_deviations`, `202611261300000_trip_shares` (rollbacks in `packages/api/rollback/`) |
| Tests | `tests/driver_safety.rs`, `tests/safety_incidents.rs`, `tests/route_deviations.rs`, `tests/trip_shares.rs`, and `tests/driver_safety_smoke.py` (the real binary with fake Twilio, KMS and push) |
| Dashboard | `sitwego-admin`: Safety → Riders, Drivers, Off route; Rota & settings; Response metrics |
| Apps | `mobility-captain` (Safety Centre, calling bar, outbox), `mobility-customer` (alert fixes) |

## Decisions

- Driver cases are separate from rider incidents (`safety_cases`, not `safety_incidents`), so an older rider build keeps working on a rollback.
- An SOS out of staffed hours still pages. An SOS that waited over 2 hours on the phone joins the queue without paging.
- Route deviations tell the rider and page nobody.
- Share my trip shows only stage, progress, a rounded ETA and how old the position is: no map, names or plate. Links last until the trip ends, the driver stops them, or 4 hours.
- Retention: 90 days for positions, 24 months for cases and deviations, legal hold excepted. Pending the DPO's sign-off.
- Still open: the response owner and the staffed hours. Send SOS cannot be switched on until both are set.
