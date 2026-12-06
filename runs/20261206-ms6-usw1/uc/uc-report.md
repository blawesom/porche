# MS-6 uc-suite evidence (2026-12-06 16:34 UTC)
- [x] U1 create (agent job, rc=0) — pass
- [x] U1 FR-2: done (rc=0) derived (marker+gone socket) — pass
- [x] U1 GetEvents timeline present — pass
- [x] U1 delete → wipe report all-pass — pass
- [x] U2 create (CI job + 64M tier-E volume) — pass
- [x] U2 delete → wipe report — pass
- [x] U2 stop-then-wipe: stopped stays stopped — pass
- [x] U2 stop-then-wipe: stopped stays stopped — pass
- [x] FR-2 Failed{reason} on create failure (rollback) — pass
- [x] sibling isolation: peer /128 unreachable between two live workloads — pass
(note: vr-uc8610707 isolated flag not shown by this iproute2 — behavior gate above is authoritative)
(note: vr-uc0857440 isolated flag not shown by this iproute2 — behavior gate above is authoritative)
## Negative-path evidence
- [x] neg: duplicate id rejected — pass
- [x] neg: invalid spec re-renders the form (no row) — pass
- [x] neg: invalid spec re-renders the form (no row) — pass
- [x] neg: wrong-domain token = 401 (user token on /a) — pass
- [x] pos: admin token opens /a (FR-40 two domains) — pass
- [x] neg: unauthenticated = 401 — pass
- [x] neg: cross-tenant detail = 404 (never 403) — pass
- [x] neg: over-quota create rejected (t1 ceiling) — pass
- [x] neg: stop on non-running rejected (OpsError::WrongState) — pass
- [x] neg: wipe during Stopping = WrongState (race attempt, recorded) — pass
- [x] follow-up-console re-walk (operator) — pass
