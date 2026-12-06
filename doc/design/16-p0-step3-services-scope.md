# 16 — P0 Step 3 Scope: the two planes, KMS v0, the host dual channel

Status (2026-12-06): scoping note for doc 15 build-order item 3. This doc is a
**selection and sequencing** note — the shape itself is already decided in doc 12
(§2 order flow, §3 decomposition, §5 store, §6 protocol, Fig 12.3). Where a choice
is genuinely open it is marked **OPEN** and gets an owner-line, not a design.

## 1. What step 3 is (and is not)

**In**: three service roles in the one binary (I-13) — `porche tenant-plane`,
`porche admin-plane`, `porche kms`; the host-agent's gRPC/mTLS **dual channel**
(doc 12 §6); the **reconciler** that enforces the drain-wins precedence step 2
deliberately left out of the store (doc 12 Fig 12.3, E-8 rule 1); the
**control-plane VM** in the integration environment (doc 13 §5 — never
provisioned as of doc 13 §6).

**Out** (doc 12 §7, P1+): message bus, per-plane databases, multi-region,
live/checkpoint migration, the workload-networking data path (doc 14), KMS HA +
attestation-gated enrollment (dev mode is trust-on-first-use), metering
aggregation (events are recorded; cadence is an open point, doc 12 §8),
certificate rotation.

## 2. The shape (no new design — what survives from the PoC)

- **Orders are rows** (E-9/I-12): a mutating plane call writes the object + the
  pending call to PostgreSQL in one transaction; publication = commit. The host
  **pulls** deltas over its channel. The host's SQLite table + `apply_order`
  (build-order step 2) survives unchanged — the plane **replaces the CLI writer,
  not the agent** (doc 12 §8, E-27).
- **One host identity, two channels** (Fig 12.3): channel A → admin-plane
  (drain · reimage · attest), channel B → tenant-plane (workload desired state).
  mTLS; the host **dials out only** (I-11 — zero inbound ports on hosts).
- **Reconnect = backoff + full resync** of the desired-state table — the table
  is the protocol state, so redelivery is harmless (the store dedupes per
  `(id, origin, order_id, revision)`).
- **Events are rows**: an append-only event table in the tenant DB; the console
  adapter tails it (replacing PoC serial-log scraping for events).

## 3. Component slices (each leaves the build green and the CLI path working)

### 3.1 — proto + channel scaffolding
- New crates: **`porche-ctl`** (the proto contracts + plane service impls + PG
  access, shared by the two plane roles) and **`porche-kms`** (KMS v0). New
  root bin crate **`porche`** owns the CLI/role dispatch (I-13 end state:
  `porche tenant-plane | admin-plane | kms | host-agent`); `porche-host`
  shrinks to its executor lib. Adds `tonic`/`prost`/`sqlx` to the workspace —
  none present today.
- gRPC surface, method names = the doc-09 frozen map (the `ConsoleApi` trait
  is the mirror): `CreateWorkload / StopWorkload / DeleteWorkload /
  GetWorkload / ListWorkloads / GetConsole / GetEvents / ListVolumes /
  DeleteVolume / ListImages` on the tenant plane; `ListHosts / DrainWorkload /
  LiftDrain / ReadAudit` on the admin plane (reimage = P1 stub); `EnrollHost / WrapDek /
  UnwrapDek` on the KMS. Each plane also serves the host channel: one
  bidirectional stream per plane per host (deltas down, reports/events up).
- **mTLS dev CA**: `porche kms` doubles as the dev certificate authority
  (issues the host identity cert at enrollment). Rotation = P1.

### 3.2 — KMS v0 (dev-mode KEK, E-15)
- Envelope: AES-256-GCM wrap of workload/volume DEKs; the **KEK is a 0600 file
  on the CP VM and never enters PostgreSQL** (E-15 rule); wrapped DEK + nonce +
  tag in the `kms` DB.
- `EnrollHost` = **trust-on-first-use** (first cert request per host id creates
  the identity; later ones must match the stored public key). Attestation-gated
  enrollment is the P1 form of the same interface.
- `UnwrapDek` is **host-identity-bound** — the mTLS peer certificate is the
  identity (SEC-24 shape, dev-grade).
- Verify: envelope round-trip, wrong-host unwrap refused, TOFU second-enroll
  with a new key refused — all offline.

### 3.3 — tenant-plane (service role, in-process scheduler)
- PG `tenant` DB (sqlx): workload objects, pending calls, the append-only
  event table, quota (doc-09 Quota object), image rows.
- **Scheduler in-process** (doc 12 §3 — one transactional placement, PERF-7):
  P0 placement = the one registered host; the `placement reason` projection
  (doc 09 explainability rule) lands here.
- Quota enforcement at `CreateWorkload` — port the PoC store's admit semantics
  (`admit_create` already does duplicate+quota in one critical section).
- Channel B: on connect → full resync (all rows with order identity); on
  mutation → PG commit + delta push. The host's `apply_order` dedupes.

### 3.4 — admin-plane (service role)
- PG `admin` DB: host registry (id, fabric ip6, state, enrolled-cert
  fingerprint), lifecycle orders, append-only audit (the E-26
  one-entry-per-mutation convention continues; the SEC-23 Merkle chain is P1).
- Channel A: `DrainWorkload` → admin-origin row on the host's table
  (`apply_order(origin=admin)`); the lift deletes the admin row. Reimage =
  stub (returns unsupported).

### 3.4w — both console surfaces over gRPC
- `porche-web --backend grpc` swaps **both** UIs to the new planes; the default
  `--backend poc` preserves the MS-6 behavior byte-for-byte.
- `/w`: the existing synchronous `ConsoleApi` trait stays exact — a dedicated
  Tokio worker owns the gRPC runtime, and all projection reads stay on the
  seam (including console text, never CP-local file reads).
- `/a`: its own `AdminApi` projection displays `ListHosts`, one form pairing
  `DrainWorkload`/`LiftDrain` with an E-26 reason, and `ReadAudit`. Hosts carry
  observed workload **ids only**, never tenant specs or console payloads.
- Dev channels use `x-porche-host-id` metadata; once `--identity` enables mTLS,
  that metadata is ignored and only the peer certificate subject CN is the
  host identity (SEC-24).

### 3.5 — host-agent dual channel + the reconciler
- New behavior on the existing host-agent role: outbound mTLS to both planes
  (endpoints + identity cert/key from enrollment in the host config).
- **The reconciler is where drain-wins is implemented** (step 2 deliberately
  made the store origin-neutral): every tick read the tenant row and the admin
  row (`get_row`), the admin row wins (E-8 rule 1), drive the verbs (ops.rs)
  to the winning row's desired state, report state/events upstream.
- **CLI mode survives untouched** — the channel is additive; a host with no
  plane config runs exactly as the PoC does.
- Verify (offline, loopback fake planes): create→running→drain→tenant-write-
  ignored→lift→converged; **plane-restart mid-cycle** (host keeps running the
  workload — the host owns reality, doc 12 §1 — and resyncs on reconnect);
  **host-restart mid-cycle** (full resync converges, no re-create).

### 3.6 — control-plane VM + integration evidence
- Provision per doc 13 §5: `tinav7.c4r8` normal tenancy, PostgreSQL
  (databases `tenant`/`admin`/`kms`), the static musl binaries, an EIP.
  **Decided (operator, 2026-12-06)**: placement = `usw1` (same cell as node
  `i-520a2bce`; lower-friction default, node dials out).
- The node's SG allows egress to the CP; nothing opens on the node (I-11).
- The node gets the step-2 binary + the 3.5 channel via the merged
  `harness/node-setup.sh` bundle (2026-12-06).
- Evidence set (the v1 demo tier minus `ImportImage`, which is step 4): a full
  `CreateWorkload → running → drain → lift → wipe` driven **by the planes, not
  the CLI**; plane-restart and host-reconnect legs; audit + event-table
  checks; both console surfaces run the **gRPC adapters delivered in 3.4w**
  — the frozen UI survives the swap (doc 12 §9).

## 4. Sequencing and open points

3.1 → 3.2 → (3.3 ∥ 3.4) → 3.4w → 3.5 → 3.6. Nothing here blocks the MS-6 v0
mechanism-proof window (that runs the PoC/CLI path, which stays green).

**Implemented 2026-12-06**: 3.1, 3.3, 3.4 and 3.4w (KMS 3.2 deferred by the
operator). All 10 TenantPlane calls + Channel B, the host registry + AdminPlane
drain/lift + Channel A + audit, and both gRPC console backends are live and
unit/integration-tested offline. Each plane selects `Mem*Store` for dev or
`Pg*Store` via `--database-url` (same service semantics; PostgreSQL admission
uses advisory locks + transactions). The loopback browser test cultivates no
host-side dependency: `/w` create/list + `/a` host registration/drain/audit.

- **Decided (operator, 2026-12-06)**: CP VM placement = `usw1` (3.6).
- **OPEN (sequencing)**: the v1 tier promises a *tenant REST/gRPC* API. gRPC is
  primary (it is the host channel and the console-adapter contract); the REST
  front is an axum mapping over the same service impls — land it with the
  console-adapter swap (3.6) or in step 6, not earlier.
- **OPEN (P0 dev-grade, documented as such)**: workload-token minting (I-4) —
  the PoC's static keyfile stands; the KMS mint endpoint is a stub until the
  metadata proxy exists (P1, doc 14).
- Dependencies: no new infra beyond the CP VM; no doc-09 map changes; the
  console `ConsoleApi` trait is untouched (the P1 adapter implements it over
  tonic).
