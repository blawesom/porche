//! Plane persistence (doc 16 §§3.3–3.4). The memory implementations make the
//! full plane contract testable offline; the Postgres implementations are the
//! durable CP-VM backends. All mutations are serialized in memory, and use a
//! database transaction in Postgres.

use crate::v1::{AuditEntry, Event, Host, Image, Workload, WorkloadOrder};
use async_trait::async_trait;
use std::collections::BTreeMap;
use std::sync::Mutex;

#[derive(Debug, Clone, PartialEq)]
pub enum StoreError {
    DuplicateId(String),
    OverQuota(String),
    NotFound(String),
    Backend(String),
}

impl std::fmt::Display for StoreError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DuplicateId(s) => write!(f, "duplicate id: {s}"),
            Self::OverQuota(s) => f.write_str(s),
            Self::NotFound(s) => f.write_str(s),
            Self::Backend(s) => f.write_str(s),
        }
    }
}

fn backend(e: impl std::fmt::Display) -> StoreError {
    StoreError::Backend(e.to_string())
}

/// Execute one DDL statement at a time (Postgres extended-query mode does
/// not admit a multi-statement prepared query). Existing schemas are left
/// intact (`IF NOT EXISTS` on every object).
async fn migrate(pool: &sqlx::PgPool, schema: &str) -> Result<(), sqlx::Error> {
    for statement in schema.split(';').map(str::trim).filter(|s| !s.is_empty()) {
        sqlx::query(statement).execute(pool).await?;
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quota {
    pub workloads: u32,
    pub vcpu: u32,
    pub ram_mib: u32,
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            workloads: 10,
            vcpu: 16,
            ram_mib: 16_384,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TenantRecord {
    pub workload: Workload,
    pub host_id: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TenantSnapshot {
    pub workloads: BTreeMap<(String, String), TenantRecord>,
    pub consoles: BTreeMap<(String, String), String>,
    pub events: BTreeMap<(String, String), Vec<Event>>,
    pub images: Vec<Image>,
    pub quotas: BTreeMap<String, Quota>,
    pub hosts: Vec<String>,
}

#[async_trait]
pub trait TenantStore: Send + Sync {
    async fn snapshot(&self) -> Result<TenantSnapshot, StoreError>;
    async fn next_revision(&self) -> Result<i64, StoreError>;
    /// Atomically enforce the flat-id and tenant quotas and place the row.
    async fn insert(&self, row: TenantRecord) -> Result<(), StoreError>;
    async fn update(&self, row: TenantRecord) -> Result<(), StoreError>;
    async fn remove(&self, tenant: &str, id: &str) -> Result<(), StoreError>;
    async fn append_event(&self, tenant: &str, id: &str, event: Event) -> Result<(), StoreError>;
    async fn save_console(&self, tenant: &str, id: &str, text: &str) -> Result<(), StoreError>;
    async fn register_host(&self, id: &str) -> Result<(), StoreError>;
    async fn put_image(&self, image: Image) -> Result<(), StoreError>;
    async fn put_quota(&self, tenant: &str, quota: Quota) -> Result<(), StoreError>;
}

#[derive(Default)]
struct MemTenant {
    snap: TenantSnapshot,
    revision: i64,
}

/// Atomic in-memory implementation used by unit tests and by the default
/// development plane (Postgres is selected explicitly with --database-url).
#[derive(Default)]
pub struct MemTenantStore(Mutex<MemTenant>);

#[derive(Clone, Debug)]
pub struct PgTenantStore {
    pool: sqlx::PgPool,
}

impl PgTenantStore {
    pub async fn connect(url: &str) -> Result<Self, String> {
        let pool = sqlx::PgPool::connect(url)
            .await
            .map_err(|e| e.to_string())?;
        migrate(&pool, SCHEMA).await.map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }
    pub fn pool(&self) -> &sqlx::PgPool {
        &self.pool
    }
}

const SCHEMA: &str = r#"
CREATE SEQUENCE IF NOT EXISTS porche_revision;
CREATE TABLE IF NOT EXISTS tenant_workloads (
 tenant_id TEXT NOT NULL, id TEXT NOT NULL, host_id TEXT, image_digest TEXT NOT NULL,
 command TEXT NOT NULL, vcpu BIGINT NOT NULL, ram_mib BIGINT NOT NULL,
 volume_size BIGINT, volume_tier TEXT, ip6 TEXT NOT NULL, gw6 TEXT NOT NULL,
 state BIGINT NOT NULL, state_reason TEXT NOT NULL DEFAULT '', exit_code BIGINT NOT NULL DEFAULT 0,
 created_at TEXT NOT NULL, revision BIGINT NOT NULL,
 PRIMARY KEY (tenant_id, id)
);
CREATE UNIQUE INDEX IF NOT EXISTS porche_flat_workload_id ON tenant_workloads(id);
CREATE TABLE IF NOT EXISTS tenant_consoles (tenant_id TEXT, id TEXT, text TEXT NOT NULL DEFAULT '', PRIMARY KEY (tenant_id,id));
CREATE TABLE IF NOT EXISTS tenant_events (tenant_id TEXT NOT NULL, id TEXT NOT NULL, at TEXT NOT NULL, kind TEXT NOT NULL, detail TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS tenant_images (digest TEXT PRIMARY KEY, manifest TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS tenant_quotas (tenant_id TEXT PRIMARY KEY, workloads BIGINT NOT NULL, vcpu BIGINT NOT NULL, ram_mib BIGINT NOT NULL);
CREATE TABLE IF NOT EXISTS tenant_hosts (id TEXT PRIMARY KEY);
"#;

#[async_trait]
impl TenantStore for MemTenantStore {
    async fn snapshot(&self) -> Result<TenantSnapshot, StoreError> {
        Ok(self.0.lock().unwrap().snap.clone())
    }
    async fn next_revision(&self) -> Result<i64, StoreError> {
        let mut g = self.0.lock().unwrap();
        g.revision += 1;
        Ok(g.revision)
    }
    async fn insert(&self, row: TenantRecord) -> Result<(), StoreError> {
        let mut g = self.0.lock().unwrap();
        if g.snap
            .workloads
            .keys()
            .any(|(_, id)| *id == row.workload.id)
        {
            return Err(StoreError::DuplicateId(row.workload.id));
        }
        let w = &row.workload;
        let current: Vec<_> = g
            .snap
            .workloads
            .values()
            .filter(|r| r.workload.tenant_id == w.tenant_id)
            .collect();
        let q = g.snap.quotas.get(&w.tenant_id).cloned().unwrap_or_default();
        let cpu: u32 = current.iter().map(|r| r.workload.vcpu).sum();
        let ram: u32 = current.iter().map(|r| r.workload.ram_mib).sum();
        if current.len() >= q.workloads as usize {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} workload count {} would exceed {}",
                w.tenant_id,
                current.len() + 1,
                q.workloads
            )));
        }
        if cpu.saturating_add(w.vcpu) > q.vcpu {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} vcpu {}+{} would exceed {}",
                w.tenant_id, cpu, w.vcpu, q.vcpu
            )));
        }
        if ram.saturating_add(w.ram_mib) > q.ram_mib {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} ram {}+{} MiB would exceed {} MiB",
                w.tenant_id, ram, w.ram_mib, q.ram_mib
            )));
        }
        g.snap
            .workloads
            .insert((w.tenant_id.clone(), w.id.clone()), row);
        Ok(())
    }
    async fn update(&self, row: TenantRecord) -> Result<(), StoreError> {
        self.0.lock().unwrap().snap.workloads.insert(
            (row.workload.tenant_id.clone(), row.workload.id.clone()),
            row,
        );
        Ok(())
    }
    async fn remove(&self, tenant: &str, id: &str) -> Result<(), StoreError> {
        let mut g = self.0.lock().unwrap();
        g.snap.workloads.remove(&(tenant.into(), id.into()));
        g.snap.consoles.remove(&(tenant.into(), id.into()));
        Ok(())
    }
    async fn append_event(&self, tenant: &str, id: &str, event: Event) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap()
            .snap
            .events
            .entry((tenant.into(), id.into()))
            .or_default()
            .push(event);
        Ok(())
    }
    async fn save_console(&self, tenant: &str, id: &str, text: &str) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap()
            .snap
            .consoles
            .insert((tenant.into(), id.into()), text.into());
        Ok(())
    }
    async fn register_host(&self, id: &str) -> Result<(), StoreError> {
        let mut g = self.0.lock().unwrap();
        if !g.snap.hosts.iter().any(|h| h == id) {
            g.snap.hosts.push(id.into());
        }
        Ok(())
    }
    async fn put_image(&self, image: Image) -> Result<(), StoreError> {
        let mut g = self.0.lock().unwrap();
        g.snap.images.retain(|i| i.digest != image.digest);
        g.snap.images.push(image);
        Ok(())
    }
    async fn put_quota(&self, tenant: &str, quota: Quota) -> Result<(), StoreError> {
        self.0
            .lock()
            .unwrap()
            .snap
            .quotas
            .insert(tenant.into(), quota);
        Ok(())
    }
}

#[async_trait]
impl TenantStore for PgTenantStore {
    async fn snapshot(&self) -> Result<TenantSnapshot, StoreError> {
        let mut snap = TenantSnapshot::default();
        let rows = sqlx::query_as::<_, (String,String,Option<String>,String,String,i64,i64,Option<i64>,Option<String>,String,String,i64,String,i64,String,i64)>(
            "SELECT tenant_id,id,host_id,image_digest,command,vcpu,ram_mib,volume_size,volume_tier,ip6,gw6,state,state_reason,exit_code,created_at,revision FROM tenant_workloads ORDER BY tenant_id,id"
        ).fetch_all(&self.pool).await.map_err(backend)?;
        for (
            tenant,
            id,
            host,
            image,
            command,
            cpu,
            ram,
            vol,
            tier,
            ip6,
            gw6,
            state,
            reason,
            exit,
            created,
            rev,
        ) in rows
        {
            let wl = Workload {
                tenant_id: tenant.clone(),
                id: id.clone(),
                image_digest: image,
                command,
                vcpu: cpu.max(0) as u32,
                ram_mib: ram.max(0) as u32,
                volume: vol.map(|size_mib| crate::v1::Volume {
                    size_mib: size_mib.max(0) as u32,
                    tier: tier.unwrap_or_else(|| "E".into()),
                }),
                ip6,
                gw6,
                state: state as i32,
                state_reason: reason,
                exit_code: exit.max(0) as u32,
                created_at: created,
                revision: rev.max(0) as u64,
            };
            snap.workloads.insert(
                (tenant, id),
                TenantRecord {
                    workload: wl,
                    host_id: host,
                },
            );
        }
        for (tenant, id, text) in sqlx::query_as::<_, (String, String, String)>(
            "SELECT tenant_id,id,text FROM tenant_consoles",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?
        {
            snap.consoles.insert((tenant, id), text);
        }
        for (tenant, id, at, kind, detail) in
            sqlx::query_as::<_, (String, String, String, String, String)>(
                "SELECT tenant_id,id,at,kind,detail FROM tenant_events ORDER BY at,id",
            )
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?
        {
            snap.events.entry((tenant, id)).or_default().push(Event {
                id: String::new(),
                at,
                kind,
                detail,
            });
        }
        snap.images = sqlx::query_as::<_, (String, String)>(
            "SELECT digest,manifest FROM tenant_images ORDER BY digest",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?
        .into_iter()
        .map(|(digest, manifest)| Image { digest, manifest })
        .collect();
        snap.quotas = sqlx::query_as::<_, (String, i64, i64, i64)>(
            "SELECT tenant_id,workloads,vcpu,ram_mib FROM tenant_quotas",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?
        .into_iter()
        .map(|(t, w, c, r)| {
            (
                t,
                Quota {
                    workloads: w.max(0) as u32,
                    vcpu: c.max(0) as u32,
                    ram_mib: r.max(0) as u32,
                },
            )
        })
        .collect();
        snap.hosts = sqlx::query_as::<_, (String,)>("SELECT id FROM tenant_hosts ORDER BY id")
            .fetch_all(&self.pool)
            .await
            .map_err(backend)?
            .into_iter()
            .map(|x| x.0)
            .collect();
        Ok(snap)
    }
    async fn next_revision(&self) -> Result<i64, StoreError> {
        Ok(
            sqlx::query_as::<_, (i64,)>("SELECT nextval('porche_revision')")
                .fetch_one(&self.pool)
                .await
                .map_err(backend)?
                .0,
        )
    }
    async fn insert(&self, row: TenantRecord) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(backend)?;
        let w = &row.workload;
        // Lock the flat id first, then the tenant (same order for every caller).
        // These two advisory locks close both duplicate-id and count/quota
        // check-then-act races; the DB unique index is the last backstop.
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&w.id)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
            .bind(&w.tenant_id)
            .execute(&mut *tx)
            .await
            .map_err(backend)?;
        if let Some((found,)) =
            sqlx::query_as::<_, (String,)>("SELECT id FROM tenant_workloads WHERE id=$1 LIMIT 1")
                .bind(&w.id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(backend)?
        {
            return Err(StoreError::DuplicateId(found));
        }
        let quota: (i64, i64, i64) =
            sqlx::query_as("SELECT workloads,vcpu,ram_mib FROM tenant_quotas WHERE tenant_id=$1")
                .bind(&w.tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(backend)?
                .unwrap_or((10, 16, 16384));
        let used: (i64,i64,i64) = sqlx::query_as("SELECT COUNT(*)::bigint,COALESCE(SUM(vcpu),0)::bigint,COALESCE(SUM(ram_mib),0)::bigint FROM tenant_workloads WHERE tenant_id=$1").bind(&w.tenant_id).fetch_one(&mut *tx).await.map_err(backend)?;
        if used.0 + 1 > quota.0 {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} workload count {} would exceed {}",
                w.tenant_id,
                used.0 + 1,
                quota.0
            )));
        }
        if used.1 + w.vcpu as i64 > quota.1 {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} vcpu {}+{} would exceed {}",
                w.tenant_id, used.1, w.vcpu, quota.1
            )));
        }
        if used.2 + w.ram_mib as i64 > quota.2 {
            return Err(StoreError::OverQuota(format!(
                "quota: tenant {} ram {}+{} MiB would exceed {} MiB",
                w.tenant_id, used.2, w.ram_mib, quota.2
            )));
        }
        save_workload(&mut tx, &row).await?;
        tx.commit().await.map_err(backend)
    }
    async fn update(&self, row: TenantRecord) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(backend)?;
        save_workload(&mut tx, &row).await?;
        tx.commit().await.map_err(backend)
    }
    async fn remove(&self, tenant: &str, id: &str) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(backend)?;
        for q in [
            "DELETE FROM tenant_workloads WHERE tenant_id=$1 AND id=$2",
            "DELETE FROM tenant_consoles WHERE tenant_id=$1 AND id=$2",
        ] {
            sqlx::query(q)
                .bind(tenant)
                .bind(id)
                .execute(&mut *tx)
                .await
                .map_err(backend)?;
        }
        tx.commit().await.map_err(backend)
    }
    async fn append_event(&self, tenant: &str, id: &str, event: Event) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO tenant_events(tenant_id,id,at,kind,detail) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(tenant)
        .bind(id)
        .bind(event.at)
        .bind(event.kind)
        .bind(event.detail)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(())
    }
    async fn save_console(&self, tenant: &str, id: &str, text: &str) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO tenant_consoles(tenant_id,id,text) VALUES($1,$2,$3) ON CONFLICT(tenant_id,id) DO UPDATE SET text=EXCLUDED.text").bind(tenant).bind(id).bind(text).execute(&self.pool).await.map_err(backend)?;
        Ok(())
    }
    async fn register_host(&self, id: &str) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO tenant_hosts(id) VALUES($1) ON CONFLICT(id) DO NOTHING")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(backend)?;
        Ok(())
    }
    async fn put_image(&self, image: Image) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO tenant_images(digest,manifest) VALUES($1,$2) ON CONFLICT(digest) DO UPDATE SET manifest=EXCLUDED.manifest").bind(image.digest).bind(image.manifest).execute(&self.pool).await.map_err(backend)?;
        Ok(())
    }
    async fn put_quota(&self, tenant: &str, q: Quota) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO tenant_quotas(tenant_id,workloads,vcpu,ram_mib) VALUES($1,$2,$3,$4) ON CONFLICT(tenant_id) DO UPDATE SET workloads=EXCLUDED.workloads,vcpu=EXCLUDED.vcpu,ram_mib=EXCLUDED.ram_mib").bind(tenant).bind(q.workloads as i64).bind(q.vcpu as i64).bind(q.ram_mib as i64).execute(&self.pool).await.map_err(backend)?;
        Ok(())
    }
}

/// Upsert a proto workload inside Pg's caller transaction.
async fn save_workload(tx: &mut sqlx::PgConnection, row: &TenantRecord) -> Result<(), StoreError> {
    let w = &row.workload;
    let (vol, tier) = w
        .volume
        .as_ref()
        .map(|v| (Some(v.size_mib as i64), Some(v.tier.clone())))
        .unwrap_or((None, None));
    sqlx::query("INSERT INTO tenant_workloads(tenant_id,id,host_id,image_digest,command,vcpu,ram_mib,volume_size,volume_tier,ip6,gw6,state,state_reason,exit_code,created_at,revision) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16) ON CONFLICT(tenant_id,id) DO UPDATE SET host_id=EXCLUDED.host_id,image_digest=EXCLUDED.image_digest,command=EXCLUDED.command,vcpu=EXCLUDED.vcpu,ram_mib=EXCLUDED.ram_mib,volume_size=EXCLUDED.volume_size,volume_tier=EXCLUDED.volume_tier,ip6=EXCLUDED.ip6,gw6=EXCLUDED.gw6,state=EXCLUDED.state,state_reason=EXCLUDED.state_reason,exit_code=EXCLUDED.exit_code,revision=EXCLUDED.revision")
    .bind(&w.tenant_id).bind(&w.id).bind(&row.host_id).bind(&w.image_digest).bind(&w.command).bind(w.vcpu as i64).bind(w.ram_mib as i64).bind(vol).bind(tier).bind(&w.ip6).bind(&w.gw6).bind(w.state).bind(&w.state_reason).bind(w.exit_code as i64).bind(&w.created_at).bind(w.revision as i64).execute(tx).await.map_err(backend)?;
    Ok(())
}

#[derive(Debug, Clone)]
pub struct AdminOrder {
    pub host_id: String,
    pub order: WorkloadOrder,
}

#[derive(Debug, Clone, Default)]
pub struct AdminSnapshot {
    pub hosts: Vec<Host>,
    pub orders: Vec<AdminOrder>,
    pub audit: Vec<AuditEntry>,
}

#[async_trait]
pub trait AdminStore: Send + Sync {
    async fn snapshot(&self) -> Result<AdminSnapshot, StoreError>;
    async fn next_revision(&self) -> Result<i64, StoreError>;
    async fn put_host(&self, host: Host) -> Result<(), StoreError>;
    async fn set_order(&self, host: &str, order: Option<WorkloadOrder>) -> Result<(), StoreError>;
    async fn clear_order(&self, host: &str, workload_id: &str) -> Result<(), StoreError>;
    async fn append_audit(&self, entry: AuditEntry) -> Result<(), StoreError>;
}

#[derive(Default)]
pub struct MemAdminStore {
    snap: Mutex<AdminSnapshot>,
    revision: Mutex<i64>,
}

#[derive(Clone, Debug)]
pub struct PgAdminStore {
    pool: sqlx::PgPool,
}
impl PgAdminStore {
    pub async fn connect(url: &str) -> Result<Self, String> {
        let pool = sqlx::PgPool::connect(url)
            .await
            .map_err(|e| e.to_string())?;
        migrate(&pool, ADMIN_SCHEMA).await.map_err(|e| e.to_string())?;
        Ok(Self { pool })
    }
}
const ADMIN_SCHEMA: &str = r#"
CREATE SEQUENCE IF NOT EXISTS porche_admin_revision;
CREATE TABLE IF NOT EXISTS admin_hosts(id TEXT PRIMARY KEY,fabric_ip6 TEXT NOT NULL DEFAULT '',state TEXT NOT NULL,cert_fingerprint TEXT NOT NULL DEFAULT '',active_workload_ids TEXT NOT NULL DEFAULT '');
CREATE TABLE IF NOT EXISTS admin_orders(host_id TEXT NOT NULL,workload_id TEXT NOT NULL,tenant_id TEXT NOT NULL DEFAULT '',desired BIGINT NOT NULL,revision BIGINT NOT NULL,order_id TEXT NOT NULL,PRIMARY KEY(host_id,workload_id));
CREATE TABLE IF NOT EXISTS admin_audit(actor TEXT NOT NULL,object TEXT NOT NULL,action TEXT NOT NULL,at TEXT NOT NULL,detail TEXT NOT NULL);
"#;

#[async_trait]
impl AdminStore for MemAdminStore {
    async fn snapshot(&self) -> Result<AdminSnapshot, StoreError> {
        Ok(self.snap.lock().unwrap().clone())
    }
    async fn next_revision(&self) -> Result<i64, StoreError> {
        let mut r = self.revision.lock().unwrap();
        *r += 1;
        Ok(*r)
    }
    async fn put_host(&self, host: Host) -> Result<(), StoreError> {
        let mut s = self.snap.lock().unwrap();
        if let Some(old) = s.hosts.iter_mut().find(|h| h.id == host.id) {
            *old = host
        } else {
            s.hosts.push(host)
        }
        Ok(())
    }
    async fn set_order(&self, host: &str, order: Option<WorkloadOrder>) -> Result<(), StoreError> {
        let mut s = self.snap.lock().unwrap();
        match order {
            Some(o) => {
                s.orders
                    .retain(|r| !(r.host_id == host && r.order.id == o.id));
                s.orders.push(AdminOrder {
                    host_id: host.into(),
                    order: o,
                });
            }
            None => s.orders.retain(|r| r.host_id != host),
        }
        Ok(())
    }
    async fn clear_order(&self, host: &str, workload_id: &str) -> Result<(), StoreError> {
        self.snap
            .lock()
            .unwrap()
            .orders
            .retain(|r| !(r.host_id == host && r.order.id == workload_id));
        Ok(())
    }
    async fn append_audit(&self, e: AuditEntry) -> Result<(), StoreError> {
        self.snap.lock().unwrap().audit.push(e);
        Ok(())
    }
}

#[async_trait]
impl AdminStore for PgAdminStore {
    async fn snapshot(&self) -> Result<AdminSnapshot, StoreError> {
        let hosts=sqlx::query_as::<_,(String,String,String,String,String)>("SELECT id,fabric_ip6,state,cert_fingerprint,active_workload_ids FROM admin_hosts ORDER BY id").fetch_all(&self.pool).await.map_err(backend)?.into_iter().map(|(id,fabric_ip6,state,cert_fingerprint,ids)|Host{id,fabric_ip6,state,cert_fingerprint,active_workload_ids:ids.split(',').filter(|x|!x.is_empty()).map(String::from).collect()}).collect();
        let orders=sqlx::query_as::<_,(String,String,String,i64,i64,String)>("SELECT host_id,workload_id,tenant_id,desired,revision,order_id FROM admin_orders ORDER BY host_id,workload_id").fetch_all(&self.pool).await.map_err(backend)?.into_iter().map(|(host_id,id,tenant_id,desired,revision,order_id)|AdminOrder{host_id,order:WorkloadOrder{tenant_id,id,desired:desired as i32,revision:revision as u64,order_id,origin:i32::from(crate::v1::Origin::Admin),..Default::default()}}).collect();
        let audit = sqlx::query_as::<_, (String, String, String, String, String)>(
            "SELECT actor,object,action,at,detail FROM admin_audit ORDER BY at,action",
        )
        .fetch_all(&self.pool)
        .await
        .map_err(backend)?
        .into_iter()
        .map(|(actor, object, action, at, detail)| AuditEntry {
            actor,
            object,
            action,
            at,
            detail,
        })
        .collect();
        Ok(AdminSnapshot {
            hosts,
            orders,
            audit,
        })
    }
    async fn next_revision(&self) -> Result<i64, StoreError> {
        Ok(
            sqlx::query_as::<_, (i64,)>("SELECT nextval('porche_admin_revision')")
                .fetch_one(&self.pool)
                .await
                .map_err(backend)?
                .0,
        )
    }
    async fn put_host(&self, h: Host) -> Result<(), StoreError> {
        sqlx::query("INSERT INTO admin_hosts(id,fabric_ip6,state,cert_fingerprint,active_workload_ids) VALUES($1,$2,$3,$4,$5) ON CONFLICT(id) DO UPDATE SET fabric_ip6=EXCLUDED.fabric_ip6,state=EXCLUDED.state,cert_fingerprint=EXCLUDED.cert_fingerprint,active_workload_ids=EXCLUDED.active_workload_ids").bind(h.id).bind(h.fabric_ip6).bind(h.state).bind(h.cert_fingerprint).bind(h.active_workload_ids.join(",")).execute(&self.pool).await.map_err(backend)?;
        Ok(())
    }
    async fn set_order(&self, host: &str, order: Option<WorkloadOrder>) -> Result<(), StoreError> {
        let mut tx = self.pool.begin().await.map_err(backend)?;
        match order {
            Some(o) => {
                sqlx::query("INSERT INTO admin_orders(host_id,workload_id,tenant_id,desired,revision,order_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(host_id,workload_id) DO UPDATE SET tenant_id=EXCLUDED.tenant_id,desired=EXCLUDED.desired,revision=EXCLUDED.revision,order_id=EXCLUDED.order_id").bind(host).bind(o.id).bind(o.tenant_id).bind(o.desired).bind(o.revision as i64).bind(o.order_id).execute(&mut *tx).await.map_err(backend)?;
            }
            None => {
                sqlx::query("DELETE FROM admin_orders WHERE host_id=$1")
                    .bind(host)
                    .execute(&mut *tx)
                    .await
                    .map_err(backend)?;
            }
        }
        tx.commit().await.map_err(backend)
    }
    async fn clear_order(&self, host: &str, id: &str) -> Result<(), StoreError> {
        sqlx::query("DELETE FROM admin_orders WHERE host_id=$1 AND workload_id=$2")
            .bind(host)
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(backend)?;
        Ok(())
    }
    async fn append_audit(&self, e: AuditEntry) -> Result<(), StoreError> {
        sqlx::query(
            "INSERT INTO admin_audit(actor,object,action,at,detail) VALUES($1,$2,$3,$4,$5)",
        )
        .bind(e.actor)
        .bind(e.object)
        .bind(e.action)
        .bind(e.at)
        .bind(e.detail)
        .execute(&self.pool)
        .await
        .map_err(backend)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn memory_tenant_admission_is_atomic_and_tenant_scoped() {
        let s = MemTenantStore::default();
        s.put_quota(
            "t0",
            Quota {
                workloads: 2,
                vcpu: 1,
                ram_mib: 512,
            },
        )
        .await
        .unwrap();
        let row = TenantRecord {
            workload: Workload {
                tenant_id: "t0".into(),
                id: "w1".into(),
                vcpu: 1,
                ram_mib: 128,
                ..Default::default()
            },
            host_id: None,
        };
        s.insert(row.clone()).await.unwrap();
        assert!(matches!(
            s.insert(row).await,
            Err(StoreError::DuplicateId(_))
        ));
        let row = TenantRecord {
            workload: Workload {
                tenant_id: "t0".into(),
                id: "w2".into(),
                vcpu: 1,
                ram_mib: 128,
                ..Default::default()
            },
            host_id: None,
        };
        assert!(matches!(s.insert(row).await, Err(StoreError::OverQuota(_))));
    }
}
