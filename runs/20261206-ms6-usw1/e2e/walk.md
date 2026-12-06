# MS-6 operator walk — user-oriented e2e (2026-12-06 17:53 UTC)

## A — t0 (ms6user) runs a short job from the create form
A0 — /w:  [expect: none — the list is empty]
A1 — /w/new: form renders, image prefilled (sha256:04c8bfde1b2f2d916cd501c1985d57b404c0fef1c4e506cd89f1f0190cba9a08)
A2 — create POST: HTTP 303 [expect 303 = accepted]
A3 — t=2s: page shows 'done (rc=0)'
A3 — transitions observed: done (rc=0)
A4 — e2elong is 'running' (the user's second job, left running)
A5 — console tab: porche.ready NOT visible in 2401 bytes
A5b — detail page: events timeline section present
A6 — delete e2elong: wipe report page renders ()
A7 — /w: one workload left (e2ejob, done) — running
A8 — delete e2ejob: wipe report renders
A9 — /w back to empty: yes

## B — t0 stops a running job (ordered stop stays stopped)
B1 — e2esrv: running [expect running]
B2 — after stop: page shows 'stopped' (NOT done — the MS-1 display rule holds)
B3 — delete: wipe report renders

## C — t1 (ms6t1) on the same console: sees only its own
C0 — t0's e2eshare is running (the tenant's other workload)
C1 — t1's /w: only its own workloads (t0's e2eshare absent) ✓
C2 — t1 opens t0's workload detail: HTTP 404 (looks absent — never 403) ✓
C3 — t1 creates its own job: HTTP 303 [expect 303]
C4 — t1's job: 'done (rc=0)' [expect done (rc=0)]

## D — operator (ms6admin) on the admin console
D1 — fleet page: sees the running workloads (e2eshare present) ✓
D2 — host detail: no audit section in 8848 bytes
D3 — tenant token on the admin console: 401 (two authN domains) ✓

## E — t1 hits its quota (vcpu ceiling 2): the form says WHY
E1 — over-quota create: form re-renders with the reason — quota: tenant t1 vcpu 1+4 would exceed 2

## cleanup — final /w list: empty ✓

evidence: /tmp/e2e-ms6/ (every page the user viewed, as rendered)
