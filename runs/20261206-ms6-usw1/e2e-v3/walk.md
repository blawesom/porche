# MS-6 operator walk rev 3 — user-oriented e2e (2026-12-06 18:26 UTC)

## A — t0 (ms6user) runs a short job from the create form
A0 — /w:  [expect: none — the list is empty]
A1 — /w/new: form renders, image prefilled
A2 — create POST: HTTP 303 [expect 303 = accepted]
A2b — immediately after create: 'pending' — no phantom done ✓
A3 — t=2s: page shows 'pending'
A3 — t=4s: page shows 'running'
A3 — t=16s: page shows 'done (rc=0)'
A3 — transitions observed: pending running done (rc=0)
A4 — e2elong: running (the user's second job)
A5 — console tab: live serial with porche.ready (2370 bytes) ✓
A5b — e2elong: done (rc=0) [expect done (rc=0)]
A5c — detail page: events timeline section present
A6 — delete e2elong: wipe report page renders
A7 — /w: e2ejob still there (done), e2elong gone — done (rc=0)
A8 — delete e2ejob: wipe report renders
A9 — /w back to empty: yes

## B — t0 stops a running job (ordered stop stays stopped)
B1 — e2esrv: running [expect running]
B2 — after stop: page shows 'stopped' (NOT done — the MS-1 display rule holds)
B3 — delete: wipe report renders

## C — t1 (ms6t1) on the same console: sees only its own
C0 — t0's e2eshare: running (the tenant's other workload)
C1 — t1's /w: only its own workloads (t0's e2eshare absent) ✓
C2 — t1 opens t0's workload detail: HTTP 404 (looks absent — never 403) ✓
C3 — t1 creates its own job: HTTP 303 [expect 303]
C4 — t1's job: 'done (rc=0)' [expect done (rc=0)]

## D — operator (ms6admin) on the admin console
D1 — fleet page: sees the running workloads (e2eshare present) ✓
D2 — host detail: per-workload event timelines render (2 workloads)
D3 — tenant token on the admin console: 401 (two authN domains) ✓

## E — t1 hits its quota (vcpu ceiling 2): the form says WHY
E1 — over-quota create: form re-renders with the reason — quota: tenant t1 vcpu 1+4 would exceed 2

## cleanup — final /w list (t0+t1): empty ✓

evidence: /tmp/e2e-ms6-v3/ (every page the user viewed, as rendered)
