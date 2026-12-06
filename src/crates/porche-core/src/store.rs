//! The local desired-state table (I-12): the verbs are writers on this table; the P0
//! control plane replaces the CLI writer, not this store (doc 07 §2 host-agent row;
//! store decision = SQLite, doc 12 §8 / E-27).
//!
//! Schema v1 (2026-12-06, doc 15 build order 2 — the doc-09 shape, before plane
//! code): rows are **origin-tagged** (doc 12 Fig 12.3: one table, admin orders
//! gate tenant rows — drain wins, E-8 rule 1), states carry the **doc 09
//! names**, and writes may be **order-bearing** (`order_id` + `revision` —
//! idempotent, versioned, client retry-safe: doc 12 §6 / doc 09 conventions).
//! v0 databases (the PoC's `spec_json`/`state_json`-only shape) migrate in one
//! transaction on open, remapping the retired state names
//! (`creating` → `starting`, `stopping` → `stopped`).

use crate::spec::{WorkloadSpec, WorkloadState};
use rusqlite::{params, Connection, OptionalExtension};
use std::path::Path;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("sqlite: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("spec json: {0}")]
    Json(#[from] serde_json::Error),
    #[error("workload not found: {0}")]
    NotFound(String),
    #[error("unsupported store schema version {0} (this binary knows 0..={1})")]
    UnsupportedSchema(i32, i32),
}

/// Which plane wrote a row (doc 12 Fig 12.3 — one table, origin-tagged
/// rows, keyed `(id, origin)`). The tenant's row carries the tenant's
/// desired state; an admin row (drain, reimage) coexists beside it while
/// the admin order is in effect. Precedence — **admin row wins, drain
/// wins** (E-8 rule 1) — is the reconciler's rule in the planes (doc 12
/// §6), not the store's: the store holds both rows, the planes decide
/// which one to act on. The PoC has only the tenant-side in-process
/// writer, so every PoC row is `tenant`-origin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowOrigin {
    Tenant,
    Admin,
}

impl RowOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            RowOrigin::Tenant => "tenant",
            RowOrigin::Admin => "admin",
        }
    }

    pub fn parse(s: &str) -> Option<RowOrigin> {
        match s {
            "tenant" => Some(RowOrigin::Tenant),
            "admin" => Some(RowOrigin::Admin),
            _ => None,
        }
    }
}

/// One row: the spec, its current state, and the identity of the write that
/// last touched it (order / revision). The row's origin is its table key —
/// see [`RowOrigin`].
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub spec: WorkloadSpec,
    pub state: WorkloadState,
    /// This row's origin (the `(id, origin)` key half).
    pub origin: RowOrigin,
    /// The order that last wrote the row. `None` = a PoC/CLI writer (no
    /// order mechanism — the in-process verbs).
    pub order_id: Option<String>,
    /// Monotonic per `order_id` — redelivery of the same order at the same
    /// or a lower revision is a no-op (I-12: redelivery is harmless).
    pub revision: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// Admission quota for one tenant (FR-5 skeleton, MS-2.M3): vCPU/RAM/count
/// ceilings. Enforced **atomically with the row insert** — the create path's
/// check-then-act window is closed here, not in the caller (doc 15, 2026-10-23
/// code finding: duplicate + quota checks outside the store lock raced).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QuotaLimits {
    pub workloads: u32,
    pub vcpu: u32,
    pub ram_mib: u32,
}

/// The outcome of a [`DesiredStateStore::admit_create`] attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitOutcome {
    /// Row inserted with the given state.
    Admitted,
    /// A row with this id exists (tenant-global: ids are host-global device
    /// names — two tenants cannot both claim netns w-foo). The existing row
    /// is untouched — admission never replaces.
    DuplicateId,
    /// The tenant's quota would be exceeded; the reason names the ceiling
    /// (same wording as the MS-2.M3 web gate).
    OverQuota(String),
}

/// The outcome of an order-bearing write (doc 12 §6: orders are idempotent
/// and versioned — client retry-safe; the desired-state table makes
/// redelivery harmless, I-12).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderOutcome {
    /// The (id, origin) row was (re)written by this order/revision.
    Applied,
    /// Nothing changed: a redelivery of the same `order_id` at the same or a
    /// lower `revision` for this row.
    Stale,
}

/// The desired-state table. Everything the verbs do is a transition on this table
/// plus convergence through the [`crate::Executor`] — the shape P0 keeps.
///
/// The convenience methods (`upsert`/`get`/`list`/`set_state`/`delete`/
/// `admit_create`) speak the **tenant row** of each workload — the PoC
/// writer is the tenant plane's in-process stand-in. `get_row` reads a row
/// by its full `(id, origin)` key; the P0 reconciler reads both rows and
/// applies its precedence rule (admin row wins — E-8 rule 1).
pub trait DesiredStateStore: Send {
    fn upsert(&self, spec: &WorkloadSpec, state: &WorkloadState) -> Result<(), StoreError>;
    fn get(&self, id: &str) -> Result<Option<Record>, StoreError>;
    fn list(&self) -> Result<Vec<Record>, StoreError>;
    fn set_state(&self, id: &str, state: &WorkloadState) -> Result<(), StoreError>;
    fn delete(&self, id: &str) -> Result<(), StoreError>;

    /// One row by its full `(id, origin)` key — the P0 reconciler's
    /// accessor (it reads the tenant row and the admin row and applies
    /// its precedence rule).
    fn get_row(
        &self,
        id: &str,
        origin: RowOrigin,
    ) -> Result<Option<Record>, StoreError>;

    /// An order-bearing write — the P0 plane→agent dispatch path (doc 12
    /// §6): **idempotent** per `(id, origin, order_id)` — a redelivery at
    /// the same or a lower `revision` is a no-op (client retry-safe; the
    /// desired-state table makes redelivery harmless, I-12). The stored
    /// order read and the write share one critical section, so concurrent
    /// orders cannot both observe-and-apply past each other. Origin
    /// precedence (drain wins, E-8 rule 1) is the reconciler's rule: both
    /// planes write through this one idempotent path, and each
    /// re-asserts its active order on its reconciliation tick.
    fn apply_order(
        &self,
        spec: &WorkloadSpec,
        state: &WorkloadState,
        origin: RowOrigin,
        order_id: &str,
        revision: i64,
    ) -> Result<OrderOutcome, StoreError>;

    /// Atomic create admission: insert the tenant row for `spec`/`state` only
    /// if the id's tenant row is absent and the tenant is within `quota`
    /// (None = unquota'd tenant — the operator/CLI path). Duplicate check,
    /// quota accounting and the insert share **one critical section**, so
    /// two concurrent creates can never both pass. A cross-process writer
    /// racing us fails the INSERT's primary-key constraint — an honest
    /// rejection, never a silent replace.
    fn admit_create(
        &self,
        spec: &WorkloadSpec,
        state: &WorkloadState,
        quota: Option<&QuotaLimits>,
    ) -> Result<AdmitOutcome, StoreError>;

    // --- MS-2 tenancy scoping (E-31.2) -----------------------------------
    /// Tenant-filtered list — the user surface's only view (view isolation:
    /// a tenant sees exactly its own rows).
    fn list_for_tenant(&self, tenant_id: &str) -> Result<Vec<Record>, StoreError> {
        Ok(self
            .list()?
            .into_iter()
            .filter(|r| r.spec.tenant_id == tenant_id)
            .collect())
    }

    /// Tenant-scoped get — cross-tenant ids must look absent (404, not a
    /// 403 leak that the object exists).
    fn get_for_tenant(
        &self,
        tenant_id: &str,
        id: &str,
    ) -> Result<Option<Record>, StoreError> {
        Ok(self.get(id)?.filter(|r| r.spec.tenant_id == tenant_id))
    }
}

pub struct SqliteStore {
    conn: Mutex<Connection>,
}

impl SqliteStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    /// In-memory table — unit tests.
    pub fn in_memory() -> Result<Self, StoreError> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    /// The highest schema version this binary can open. Higher = a newer
    /// binary's store; opening it here would be a downgrade — refused.
    const SCHEMA_VERSION: i32 = 1;

    /// The v1 table (doc 15 build order 2): **origin-tagged rows** — one
    /// table, keyed `(id, origin)`: the tenant's row holds the tenant's
    /// desired state, an admin row (present while an admin order — drain —
    /// is in effect) coexists beside it; the reconciler's precedence rule
    /// (admin row wins — doc 12 Fig 12.3, E-8 rule 1) is the planes' job,
    /// not the store's. Plus the doc-09 state names and the order identity
    /// (`order_id` + `revision`) for retry-safe dispatch.
    const V1_SCHEMA: &'static str = r#"CREATE TABLE IF NOT EXISTS workloads (
                  id         TEXT NOT NULL,
                  origin     TEXT NOT NULL DEFAULT 'tenant',
                  order_id   TEXT,
                  revision   INTEGER NOT NULL DEFAULT 0,
                  spec_json  TEXT NOT NULL,
                  state_json TEXT NOT NULL,
                  created_at INTEGER NOT NULL,
                  updated_at INTEGER NOT NULL,
                  PRIMARY KEY (id, origin)
              );"#;

    /// v0 → v1 (2026-12-06): add `origin`/`order_id`/`revision` and remap the
    /// retired state names inside `state_json`. One transaction — the table
    /// is either fully v0 or fully v1, never a half-move. PoC rows are all
    /// tenant-origin, order-less (revision 0).
    fn migrate_v0_to_v1(conn: &mut Connection) -> Result<(), StoreError> {
        let tx = conn.transaction()?;
        // the migration table is the V1 shape under a temp name — derived,
        // never re-spelled, so the two can't drift (2026-12-06: a hand-copied
        // DDL dropped `revision DEFAULT 0` and every post-migration `upsert`
        // hit a NOT NULL failure on real v0 stores — unit tests only saw
        // fresh V1_SCHEMA tables, which carry the default)
        let ddl = Self::V1_SCHEMA.replace("workloads", "workloads_mig");
        tx.execute_batch(&ddl)?;
        let rows: Vec<(String, String)> = {
            let mut stmt = tx.prepare("SELECT id, state_json FROM workloads;")?;
            let mut out = Vec::new();
            for row in stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))? {
                out.push(row?);
            }
            out
        };
        for (id, state_json) in rows {
            let mut v: serde_json::Value =
                serde_json::from_str(&state_json).map_err(StoreError::Json)?;
            if let Some(kind) = v.get_mut("kind").and_then(|k| k.as_str()) {
                // retired PoC names → doc 09 (v0 had no pending/scheduled/
                // reaped — nothing else to map)
                let remapped = match kind {
                    "creating" => "starting",
                    "stopping" => "stopped",
                    _ => kind, // running / stopped / failed — unchanged
                };
                if remapped != kind {
                    v["kind"] = serde_json::Value::String(remapped.into());
                }
            }
            let remapped = serde_json::to_string(&v).map_err(StoreError::Json)?;
            tx.execute(
                "INSERT INTO workloads_mig
                     (id, origin, order_id, revision, spec_json, state_json, created_at, updated_at)
                 SELECT ?1, 'tenant', NULL, 0, spec_json, ?2, created_at, updated_at
                 FROM workloads WHERE id = ?1;",
                params![id, remapped],
            )?;
        }
        tx.execute_batch("DROP TABLE workloads;")?;
        tx.execute_batch("ALTER TABLE workloads_mig RENAME TO workloads;")?;
        tx.commit()?;
        Ok(())
    }

    fn init(mut conn: Connection) -> Result<Self, StoreError> {
        // timeout FIRST: two console surfaces (or CLI + console) may init the
        // same store simultaneously — the WAL pragma below is a write and
        // would otherwise race with "database is locked" (observed on dev)
        conn.busy_timeout(std::time::Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        let version: i32 = conn.query_row("PRAGMA user_version;", [], |r| r.get(0))?;
        if version > Self::SCHEMA_VERSION {
            return Err(StoreError::UnsupportedSchema(
                version,
                Self::SCHEMA_VERSION,
            ));
        }
        let has_table: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master
                          WHERE type = 'table' AND name = 'workloads');",
            [],
            |r| r.get(0),
        )?;
        if version == 0 {
            if has_table {
                // v0 shape (pre-doc-09 PoC): the old table lacks the
                // origin/order columns — one-transaction migration. The
                // state remap (creating to starting, stopping to stopped)
                // runs in Rust, not SQL: a `failed` reason could contain
                // either word, and only the `kind` tag may change.
                let has_origin: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('workloads')
                                  WHERE name = 'origin');",
                    [],
                    |r| r.get(0),
                )?;
                if !has_origin {
                    Self::migrate_v0_to_v1(&mut conn)?;
                }
            } else {
                conn.execute_batch(Self::V1_SCHEMA)?;
            }
            conn.pragma_update(None, "user_version", Self::SCHEMA_VERSION)?;
        } else if !has_table {
            // version 1 but no table (defensive) — recreate the shape
            conn.execute_batch(Self::V1_SCHEMA)?;
        }
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// SELECT column order for every row query — `row_to_record` indexes it.
    const ROW_COLS: &'static str =
        "spec_json, state_json, origin, order_id, revision, created_at, updated_at";

    fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<Record> {
        let spec_json: String = row.get(0)?;
        let state_json: String = row.get(1)?;
        let origin: String = row.get(2)?;
        let order_id: Option<String> = row.get(3)?;
        let json_err = |e: serde_json::Error| {
            rusqlite::Error::FromSqlConversionFailure(
                0,
                rusqlite::types::Type::Null,
                Box::new(e),
            )
        };
        Ok(Record {
            spec: serde_json::from_str(&spec_json).map_err(json_err)?,
            state: serde_json::from_str(&state_json).map_err(json_err)?,
            origin: RowOrigin::parse(&origin).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        format!("unknown row origin {origin:?}"),
                    )),
                )
            })?,
            order_id,
            revision: row.get(4)?,
            created_at: row.get(5)?,
            updated_at: row.get(6)?,
        })
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0) as i64
}

impl DesiredStateStore for SqliteStore {
    fn upsert(&self, spec: &WorkloadSpec, state: &WorkloadState) -> Result<(), StoreError> {
        let spec_json = serde_json::to_string(spec)?;
        let state_json = serde_json::to_string(state)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workloads (id, origin, spec_json, state_json, created_at, updated_at)
             VALUES (?1, 'tenant', ?2, ?3, ?4, ?4)
             ON CONFLICT(id, origin) DO UPDATE SET
                 spec_json  = excluded.spec_json,
                 state_json = excluded.state_json,
                 updated_at = excluded.updated_at;",
            params![spec.id, spec_json, state_json, now()],
        )?;
        Ok(())
    }

    fn get(&self, id: &str) -> Result<Option<Record>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT spec_json, state_json, origin, order_id, revision,
                         created_at, updated_at
                 FROM workloads WHERE id = ?1 AND origin = 'tenant';",
                params![id],
                Self::row_to_record,
            )
            .optional()?;
        Ok(row)
    }

    fn list(&self) -> Result<Vec<Record>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT spec_json, state_json, origin, order_id, revision,
                     created_at, updated_at
             FROM workloads WHERE origin = 'tenant' ORDER BY id;",
        )?;
        let rows = stmt.query_map([], Self::row_to_record)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    fn set_state(&self, id: &str, state: &WorkloadState) -> Result<(), StoreError> {
        let state_json = serde_json::to_string(state)?;
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE workloads SET state_json = ?2, updated_at = ?3
             WHERE id = ?1 AND origin = 'tenant';",
            params![id, state_json, now()],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.into()));
        }
        Ok(())
    }

    fn delete(&self, id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "DELETE FROM workloads WHERE id = ?1 AND origin = 'tenant';",
            params![id],
        )?;
        if changed == 0 {
            return Err(StoreError::NotFound(id.into()));
        }
        Ok(())
    }

    fn get_row(
        &self,
        id: &str,
        origin: RowOrigin,
    ) -> Result<Option<Record>, StoreError> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT spec_json, state_json, origin, order_id, revision,
                         created_at, updated_at
                 FROM workloads WHERE id = ?1 AND origin = ?2;",
                params![id, origin.as_str()],
                Self::row_to_record,
            )
            .optional()?;
        Ok(row)
    }

    fn admit_create(
        &self,
        spec: &WorkloadSpec,
        state: &WorkloadState,
        quota: Option<&QuotaLimits>,
    ) -> Result<AdmitOutcome, StoreError> {
        let spec_json = serde_json::to_string(spec)?;
        let state_json = serde_json::to_string(state)?;
        // one critical section: duplicate check → quota accounting → insert
        let conn = self.conn.lock().unwrap();

        // duplicate first (tenant-global: ids are host-global device names;
        // the tenant row is the one a create claims — an admin row for the
        // same id is a separate row the reconciler sees, not a block)
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM workloads WHERE id = ?1 AND origin = 'tenant');",
                params![spec.id],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if exists {
            return Ok(AdmitOutcome::DuplicateId);
        }

        if let Some(q) = quota {
            // tenant usage inside the same critical section — same accounting
            // as the MS-2.M3 web gate: every row of the tenant, any state
            let mut stmt = conn.prepare(&format!(
                "SELECT {c} FROM workloads WHERE origin = 'tenant';",
                c = Self::ROW_COLS
            ))?;
            let rows = stmt.query_map([], Self::row_to_record)?;
            let mut count: u32 = 0;
            let mut cpu: u32 = 0;
            let mut ram: u32 = 0;
            for row in rows {
                let r = row?;
                if r.spec.tenant_id == spec.tenant_id {
                    count += 1;
                    cpu += r.spec.vcpu;
                    ram += r.spec.ram_mib;
                }
            }
            if count + 1 > q.workloads {
                return Ok(AdmitOutcome::OverQuota(format!(
                    "quota: tenant {} workload count {} would exceed {}",
                    spec.tenant_id,
                    count + 1,
                    q.workloads
                )));
            }
            if cpu + spec.vcpu > q.vcpu {
                return Ok(AdmitOutcome::OverQuota(format!(
                    "quota: tenant {} vcpu {}+{} would exceed {}",
                    spec.tenant_id, cpu, spec.vcpu, q.vcpu
                )));
            }
            if ram + spec.ram_mib > q.ram_mib {
                return Ok(AdmitOutcome::OverQuota(format!(
                    "quota: tenant {} ram {}+{} MiB would exceed {} MiB",
                    spec.tenant_id, ram, spec.ram_mib, q.ram_mib
                )));
            }
        }

        conn.execute(
            "INSERT INTO workloads (id, spec_json, state_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?4);",
            params![spec.id, spec_json, state_json, now()],
        )?;
        Ok(AdmitOutcome::Admitted)
    }

    fn apply_order(
        &self,
        spec: &WorkloadSpec,
        state: &WorkloadState,
        origin: RowOrigin,
        order_id: &str,
        revision: i64,
    ) -> Result<OrderOutcome, StoreError> {
        let spec_json = serde_json::to_string(spec)?;
        let state_json = serde_json::to_string(state)?;
        // one critical section: read the stored order for this (id, origin)
        // row, then decide and write — two concurrent orders cannot both
        // observe-and-apply past each other.
        let conn = self.conn.lock().unwrap();
        let stored: Option<(Option<String>, i64)> = conn
            .query_row(
                "SELECT order_id, revision FROM workloads
                 WHERE id = ?1 AND origin = ?2;",
                params![spec.id, origin.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        // redelivery of the same order at the same or a lower revision is a
        // no-op (client retry-safe); a new order or a higher revision applies
        let stale = stored.is_some_and(|(s_order, s_rev)| {
            s_order.as_deref() == Some(order_id) && s_rev >= revision
        });
        if stale {
            return Ok(OrderOutcome::Stale);
        }
        conn.execute(
            "INSERT INTO workloads
                 (id, origin, order_id, revision, spec_json, state_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
             ON CONFLICT(id, origin) DO UPDATE SET
                 order_id   = excluded.order_id,
                 revision   = excluded.revision,
                 spec_json  = excluded.spec_json,
                 state_json = excluded.state_json,
                 updated_at = excluded.updated_at;",
            params![
                spec.id,
                origin.as_str(),
                order_id,
                revision,
                spec_json,
                state_json,
                now()
            ],
        )?;
        Ok(OrderOutcome::Applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::VolumeSpec;

    fn spec(id: &str) -> WorkloadSpec {
        WorkloadSpec {
            tenant_id: crate::spec::default_tenant(),
            id: id.into(),
            image_digest: format!("sha256:{}", "b".repeat(64)),
            command: "true".into(),
            vcpu: 1,
            ram_mib: 64,
            volume: Some(VolumeSpec { size_mib: 8 }),
            ip6: "fd00::1".into(),
            gw6: "fd00::ff".into(),
        }
    }

    fn spec_tenant(tenant: &str, id: &str) -> WorkloadSpec {
        WorkloadSpec {
            tenant_id: tenant.into(),
            ..spec(id)
        }
    }

    #[test]
    fn upsert_get_roundtrip() {
        let store = SqliteStore::in_memory().unwrap();
        let s = spec("w1");
        store.upsert(&s, &WorkloadState::Starting).unwrap();
        let rec = store.get("w1").unwrap().unwrap();
        assert_eq!(rec.spec, s);
        assert_eq!(rec.state, WorkloadState::Starting);
    }

    #[test]
    fn upsert_is_idempotent_on_id() {
        let store = SqliteStore::in_memory().unwrap();
        store.upsert(&spec("w1"), &WorkloadState::Starting).unwrap();
        store
            .upsert(&spec("w1"), &WorkloadState::Running)
            .unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].state, WorkloadState::Running);
    }

    #[test]
    fn set_state_persists() {
        let store = SqliteStore::in_memory().unwrap();
        store.upsert(&spec("w1"), &WorkloadState::Starting).unwrap();
        store.set_state("w1", &WorkloadState::Running).unwrap();
        assert_eq!(store.get("w1").unwrap().unwrap().state, WorkloadState::Running);
    }

    #[test]
    fn set_state_missing_is_not_found() {
        let store = SqliteStore::in_memory().unwrap();
        assert!(matches!(
            store.set_state("nope", &WorkloadState::Running),
            Err(StoreError::NotFound(_))
        ));
    }

    // MS-2: view isolation — a tenant lists only its rows; a cross-tenant
    // get looks absent (never a leak that the object exists).
    #[test]
    fn tenant_scoping_isolates_views() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .upsert(&spec_tenant("t0", "w1"), &WorkloadState::Running)
            .unwrap();
        store
            .upsert(&spec_tenant("t1", "w2"), &WorkloadState::Running)
            .unwrap();

        let t0 = store.list_for_tenant("t0").unwrap();
        assert_eq!(t0.len(), 1);
        assert_eq!(t0[0].spec.id, "w1");

        // t0 asking for t1's workload → None (404, not 403)
        assert!(store.get_for_tenant("t0", "w2").unwrap().is_none());
        // own row still resolves
        assert!(store.get_for_tenant("t0", "w1").unwrap().is_some());
    }

    // pre-MS-2 rows (no tenant_id in spec_json) default to t0 on read
    #[test]
    fn legacy_rows_default_to_t0() {
        let store = SqliteStore::in_memory().unwrap();
        let _ = spec("w1");
        let legacy_json = serde_json::to_string(&serde_json::json!({
            "id": "legacy1",
            "image_digest": format!("sha256:{}", "b".repeat(64)),
            "command": "true",
            "vcpu": 1,
            "ram_mib": 64,
            "volume": { "size_mib": 8 },
            "ip6": "fd00::1",
            "gw6": "fd00::ff"
        }))
        .unwrap();
        let state_json = serde_json::to_string(&WorkloadState::Running).unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO workloads (id, spec_json, state_json, created_at, updated_at)
             VALUES (?1, ?2, ?3, 1, 1)",
            params!["legacy1", legacy_json, state_json],
        )
        .unwrap();
        drop(conn);
        let rec = store.get("legacy1").unwrap().unwrap();
        assert_eq!(rec.spec.tenant_id, "t0");
    }

    #[test]
    fn delete_removes() {
        let store = SqliteStore::in_memory().unwrap();
        store.upsert(&spec("w1"), &WorkloadState::Running).unwrap();
        store.delete("w1").unwrap();
        assert!(store.get("w1").unwrap().is_none());
    }

    // --- admit_create: atomic admission (doc 15 create-path race, closed) ---

    #[test]
    fn admit_create_inserts_when_absent() {
        let store = SqliteStore::in_memory().unwrap();
        let out = store
            .admit_create(&spec("w1"), &WorkloadState::Starting, None)
            .unwrap();
        assert_eq!(out, AdmitOutcome::Admitted);
        let rec = store.get("w1").unwrap().unwrap();
        assert_eq!(rec.state, WorkloadState::Starting);
    }

    #[test]
    fn admit_create_duplicate_preserves_the_existing_row() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .admit_create(&spec("w1"), &WorkloadState::Starting, None)
            .unwrap();
        // a second, DIFFERENT spec with the same id must not replace the row
        // (the old pre-admission upsert did — the bug the check raced around)
        let mut challenger = spec("w1");
        challenger.image_digest = format!("sha256:{}", "a".repeat(64));
        let out = store
            .admit_create(&challenger, &WorkloadState::Starting, None)
            .unwrap();
        assert_eq!(out, AdmitOutcome::DuplicateId);
        let rec = store.get("w1").unwrap().unwrap();
        assert_eq!(
            rec.spec.image_digest,
            format!("sha256:{}", "b".repeat(64)),
            "the existing row is untouched"
        );
    }

    #[test]
    fn admit_create_enforces_count_vcpu_and_ram_ceilings() {
        let store = SqliteStore::in_memory().unwrap();
        let q = QuotaLimits {
            workloads: 1,
            vcpu: 2,
            ram_mib: 128,
        };
        assert_eq!(
            store
                .admit_create(&spec("w1"), &WorkloadState::Starting, Some(&q))
                .unwrap(),
            AdmitOutcome::Admitted
        );
        // count ceiling (different id, same tenant)
        match store
            .admit_create(&spec("w2"), &WorkloadState::Starting, Some(&q))
            .unwrap()
        {
            AdmitOutcome::OverQuota(r) => assert!(r.contains("workload count"), "{r}"),
            other => panic!("expected over-quota, got {other:?}"),
        }
        // vcpu ceiling (fresh store: one 1-vcpu row, quota 1)
        let store = SqliteStore::in_memory().unwrap();
        let q = QuotaLimits {
            workloads: 10,
            vcpu: 1,
            ram_mib: 4096,
        };
        store
            .admit_create(&spec("w1"), &WorkloadState::Starting, Some(&q))
            .unwrap();
        match store
            .admit_create(&spec("w2"), &WorkloadState::Starting, Some(&q))
            .unwrap()
        {
            AdmitOutcome::OverQuota(r) => assert!(r.contains("vcpu"), "{r}"),
            other => panic!("expected over-quota, got {other:?}"),
        }
        // ram ceiling (fresh store: one 64-MiB row, quota 64)
        let store = SqliteStore::in_memory().unwrap();
        let q = QuotaLimits {
            workloads: 10,
            vcpu: 16,
            ram_mib: 64,
        };
        store
            .admit_create(&spec("w1"), &WorkloadState::Starting, Some(&q))
            .unwrap();
        match store
            .admit_create(&spec("w2"), &WorkloadState::Starting, Some(&q))
            .unwrap()
        {
            AdmitOutcome::OverQuota(r) => assert!(r.contains("ram"), "{r}"),
            other => panic!("expected over-quota, got {other:?}"),
        }
    }

    #[test]
    fn admit_create_without_quota_admits_any_tenant() {
        // None = unquota'd (operator/CLI path) — admission is id-only
        let store = SqliteStore::in_memory().unwrap();
        for i in 0..5 {
            assert_eq!(
                store
                    .admit_create(&spec_tenant("t0", &format!("w{i}")), &WorkloadState::Starting, None)
                    .unwrap(),
                AdmitOutcome::Admitted
            );
        }
    }

    // THE race regression (doc 15, 2026-10-23): concurrent creates with the
    // same id — exactly one admission wins, the rest see DuplicateId, and
    // the store holds exactly one row.
    #[test]
    fn admit_create_same_id_concurrent_exactly_one_wins() {
        let store = std::sync::Arc::new(SqliteStore::in_memory().unwrap());
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let s = std::sync::Arc::clone(&store);
                std::thread::spawn(move || {
                    let mut sp = spec(&format!("w{i}"));
                    sp.id = "race".into();
                    s.admit_create(&sp, &WorkloadState::Starting, None).unwrap()
                })
            })
            .collect();
        let mut admitted = 0;
        let mut duplicates = 0;
        for h in handles {
            match h.join().unwrap() {
                AdmitOutcome::Admitted => admitted += 1,
                AdmitOutcome::DuplicateId => duplicates += 1,
                AdmitOutcome::OverQuota(_) => panic!("no quota set — impossible"),
            }
        }
        assert_eq!(admitted, 1, "exactly one create may win the id");
        assert_eq!(duplicates, 7);
        assert_eq!(store.list().unwrap().len(), 1);
    }

    // quota accounting is scoped per tenant — t1's usage never counts
    // against t0's ceiling
    #[test]
    fn admit_create_quota_is_tenant_scoped() {
        let store = SqliteStore::in_memory().unwrap();
        let q = QuotaLimits {
            workloads: 1,
            vcpu: 1,
            ram_mib: 64,
        };
        store
            .admit_create(&spec_tenant("t0", "w1"), &WorkloadState::Starting, Some(&q))
            .unwrap();
        assert_eq!(
            store
                .admit_create(&spec_tenant("t1", "w2"), &WorkloadState::Starting, Some(&q))
                .unwrap(),
            AdmitOutcome::Admitted
        );
    }

    #[test]
    fn file_backed_store_survives_reopen() {
        let path = std::env::temp_dir().join(format!(
            "porche-store-test-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        {
            let store = SqliteStore::open(&path).unwrap();
            store.upsert(&spec("w1"), &WorkloadState::Running).unwrap();
        }
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(
            store.get("w1").unwrap().unwrap().state,
            WorkloadState::Running
        );
        let _ = std::fs::remove_file(&path);
    }

    // --- v0 → v1 migration (2026-12-06, doc 15 build order 2) --------------

    /// Build a v0-shape store file (the pre-doc-09 PoC schema) with rows in
    /// every retired state shape, including a `failed` reason that CONTAINS
    /// the retired words — the remap must touch only the `kind` tag.
    fn seed_v0_store(path: &Path) {
        let conn = rusqlite::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE workloads (
                 id         TEXT PRIMARY KEY,
                 spec_json  TEXT NOT NULL,
                 state_json TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 updated_at INTEGER NOT NULL
             );",
        )
        .unwrap();
        let s = |id: &str| {
            format!(
                r#"{{"id":"{id}","image_digest":"sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","command":"true","vcpu":1,"ram_mib":64,"ip6":"fd00::1","gw6":"fd00::ff"}}"#,
            )
        };
        let rows: [(&str, &str); 4] = [
            ("mig1", r#"{"kind":"creating"}"#),
            ("mig2", r#"{"kind":"stopping"}"#),
            (
                "mig3",
                r#"{"kind":"failed","reason":"stop ordering stalled: stopping timed out mid-creating"}"#,
            ),
            ("mig4", r#"{"kind":"running"}"#),
        ];
        for (id, state_json) in rows {
            conn.execute(
                "INSERT INTO workloads (id, spec_json, state_json, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 1, 1);",
                params![id, s(id), state_json],
            )
            .unwrap();
        }
    }

    #[test]
    fn v0_store_migrates_to_v1_on_open() {
        let path = std::env::temp_dir().join(format!(
            "porche-store-mig-{}.sqlite3",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        seed_v0_store(&path);

        let store = SqliteStore::open(&path).unwrap();
        let all = store.list().unwrap();
        assert_eq!(all.len(), 4);
        for r in &all {
            assert_eq!(r.origin, RowOrigin::Tenant, "v0 rows are tenant-origin");
            assert_eq!(r.order_id, None, "v0 rows are order-less");
            assert_eq!(r.revision, 0);
        }
        // retired names remapped — to the doc 09 states
        assert_eq!(
            store.get("mig1").unwrap().unwrap().state,
            WorkloadState::Starting
        );
        assert_eq!(
            store.get("mig2").unwrap().unwrap().state,
            WorkloadState::Stopped
        );
        assert_eq!(
            store.get("mig4").unwrap().unwrap().state,
            WorkloadState::Running
        );
        // the failed reason kept its embedded retired words intact
        match store.get("mig3").unwrap().unwrap().state {
            WorkloadState::Failed { reason } => {
                assert!(reason.contains("stopping"), "{reason}");
                assert!(reason.contains("creating"), "{reason}");
            }
            other => panic!("expected failed, got {other:?}"),
        }
        // the version is bumped — a reopen is a no-op, not a re-migration
        drop(store);
        let store = SqliteStore::open(&path).unwrap();
        assert_eq!(store.list().unwrap().len(), 4);
        // regression (2026-12-06, node i-520a2bce): the migrated table must be
        // the V1 shape EXACTLY — `upsert` omits `order_id`/`revision`, so the
        // columns need their defaults. A hand-copied migration DDL dropped
        // `revision DEFAULT 0` and every create on a real v0 store failed
        // NOT NULL while fresh in-memory stores (V1_SCHEMA) stayed green.
        store
            .upsert(&spec("mig-new"), &WorkloadState::Starting)
            .expect("upsert on a migrated store must not hit NOT NULL");
        assert_eq!(
            store.get("mig-new").unwrap().unwrap().revision,
            0,
            "omitted revision must default to 0"
        );
        let _ = std::fs::remove_file(&path);
    }

    // --- apply_order: idempotent, versioned, origin-gated (doc 12 §6) ------

    #[test]
    fn apply_order_first_write_applies() {
        let store = SqliteStore::in_memory().unwrap();
        let out = store
            .apply_order(
                &spec("w1"),
                &WorkloadState::Scheduled,
                RowOrigin::Tenant,
                "order-a",
                1,
            )
            .unwrap();
        assert_eq!(out, OrderOutcome::Applied);
        let r = store.get("w1").unwrap().unwrap();
        assert_eq!(r.origin, RowOrigin::Tenant);
        assert_eq!(r.order_id.as_deref(), Some("order-a"));
        assert_eq!(r.revision, 1);
        assert_eq!(r.state, WorkloadState::Scheduled);
    }

    #[test]
    fn apply_order_redelivery_is_stale() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .apply_order(
                &spec("w1"),
                &WorkloadState::Starting,
                RowOrigin::Tenant,
                "order-a",
                3,
            )
            .unwrap();
        // same order, same revision → no-op
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Running,
                    RowOrigin::Tenant,
                    "order-a",
                    3,
                )
                .unwrap(),
            OrderOutcome::Stale
        );
        // same order, LOWER revision (out-of-order redelivery) → no-op
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Running,
                    RowOrigin::Tenant,
                    "order-a",
                    2,
                )
                .unwrap(),
            OrderOutcome::Stale
        );
        assert_eq!(store.get("w1").unwrap().unwrap().state, WorkloadState::Starting);
        // a HIGHER revision of the same order applies
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Running,
                    RowOrigin::Tenant,
                    "order-a",
                    4,
                )
                .unwrap(),
            OrderOutcome::Applied
        );
        assert_eq!(
            store.get("w1").unwrap().unwrap().state,
            WorkloadState::Running
        );
    }

    // THE drain shape (doc 12 Fig 12.3, E-8 rule 1): the admin plane's order
    // lands as its OWN row beside the tenant row — both coexist in one
    // table. Each row keeps its own order idempotency, the convenience
    // (tenant) reads are untouched by the admin row, and the reconciler's
    // precedence rule (admin row wins) is a plane decision over these two
    // rows — the store holds them, it does not arbitrate.
    #[test]
    fn apply_order_admin_drain_row_coexists_with_tenant_row() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .apply_order(
                &spec("w1"),
                &WorkloadState::Running,
                RowOrigin::Tenant,
                "order-tenant",
                5,
            )
            .unwrap();
        // operator drains: the admin order is a row of its own
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Stopped,
                    RowOrigin::Admin,
                    "order-drain",
                    1,
                )
                .unwrap(),
            OrderOutcome::Applied
        );
        // both rows are there — the reconciler reads both and applies its
        // rule (admin row wins)
        let tenant = store.get_row("w1", RowOrigin::Tenant).unwrap().unwrap();
        let admin = store.get_row("w1", RowOrigin::Admin).unwrap().unwrap();
        assert_eq!(tenant.state, WorkloadState::Running);
        assert_eq!(admin.state, WorkloadState::Stopped);
        assert_eq!(admin.order_id.as_deref(), Some("order-drain"));
        // the tenant row is untouched — its own order still flows on it
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Running,
                    RowOrigin::Tenant,
                    "order-tenant",
                    6,
                )
                .unwrap(),
            OrderOutcome::Applied
        );
        // and each row redelivers idempotently
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Stopped,
                    RowOrigin::Admin,
                    "order-drain",
                    1,
                )
                .unwrap(),
            OrderOutcome::Stale
        );
        // the convenience (tenant) view never sees the admin row
        assert_eq!(store.get("w1").unwrap().unwrap().origin, RowOrigin::Tenant);
        assert!(store.list().unwrap().iter().all(|r| r.origin == RowOrigin::Tenant));
    }

    #[test]
    fn get_row_missing_origin_is_none() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .apply_order(
                &spec("w1"),
                &WorkloadState::Running,
                RowOrigin::Tenant,
                "order-tenant",
                1,
            )
            .unwrap();
        assert!(store.get_row("w1", RowOrigin::Admin).unwrap().is_none());
        assert!(store.get_row("nope", RowOrigin::Tenant).unwrap().is_none());
    }

    #[test]
    fn apply_order_admin_redelivery_is_stale() {
        let store = SqliteStore::in_memory().unwrap();
        store
            .apply_order(
                &spec("w1"),
                &WorkloadState::Stopped,
                RowOrigin::Admin,
                "order-drain",
                2,
            )
            .unwrap();
        assert_eq!(
            store
                .apply_order(
                    &spec("w1"),
                    &WorkloadState::Stopped,
                    RowOrigin::Admin,
                    "order-drain",
                    2,
                )
                .unwrap(),
            OrderOutcome::Stale
        );
    }
}
