//! Selectable plane clients (doc 16 §3.4w). The tenant adapter implements the
//! exact existing ConsoleApi seam; the admin adapter feeds /a's own seam.
//! A small worker runtime makes these blocking clients compatible with the
//! PoC trait without running a nested Tokio runtime on an Axum worker thread.

use crate::console_api::{ApiError, CallCtx, ConsoleApi, ImageInfo};
use crate::state::EventLine;
use porche_core::store::RowOrigin;
use porche_core::{Record, WipeReport, WorkloadSpec, WorkloadState as CoreWorkloadState};
use porche_ctl::v1::*;
use std::future::Future;
use std::sync::mpsc;

type Job = Box<dyn for<'a> FnOnce(&'a tokio::runtime::Runtime) + Send + 'static>;
pub struct Runtime {
    tx: mpsc::Sender<Job>,
}
impl Runtime {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Job>();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            while let Ok(job) = rx.recv() {
                job(&rt);
            }
        });
        Self { tx }
    }
    pub fn call<F, Fut, T>(&self, f: F) -> Result<T, ApiError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, ApiError>> + Send + 'static,
        T: Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        // Enter the OWNED runtime (not Handle::block_on): its IO driver must be
        // running while tonic's lazy channel connects. A worker Handle alone
        // would park the request and deadlock the console's first RPC.
        self.tx
            .send(Box::new(move |rt| {
                let out = rt.block_on(f());
                let _ = tx.send(out);
            }))
            .map_err(|e| ApiError::Failed(format!("runtime stopped: {e}")))?;
        rx.recv()
            .map_err(|e| ApiError::Failed(format!("plane call stopped: {e}")))?
    }
}

pub fn err(s: tonic::Status) -> ApiError {
    match s.code() {
        tonic::Code::NotFound => ApiError::NotFound(s.message().into()),
        tonic::Code::AlreadyExists
        | tonic::Code::ResourceExhausted
        | tonic::Code::InvalidArgument => ApiError::Rejected(s.message().into()),
        _ => ApiError::Failed(s.message().into()),
    }
}

fn epoch(text: &str) -> i64 {
    let (date, time) = text.split_once('T').unwrap_or((text, "00:00:00Z"));
    let d: Vec<i64> = date.split('-').filter_map(|s| s.parse().ok()).collect();
    let t: Vec<i64> = time
        .trim_end_matches('Z')
        .split(':')
        .filter_map(|s| s.parse().ok())
        .collect();
    if d.len() != 3 || t.len() != 3 {
        return 0;
    }
    let (mut y, m, day) = (d[0], d[1], d[2]);
    if m <= 2 {
        y -= 1
    }
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = m + if m > 2 { -3 } else { 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    days * 86400 + t[0] * 3600 + t[1] * 60 + t[2]
}
fn record(w: Workload) -> Record {
    let state = match WorkloadState::try_from(w.state) {
        Ok(s) => match s {
            WorkloadState::Pending => CoreWorkloadState::Pending,
            WorkloadState::Scheduled => CoreWorkloadState::Scheduled,
            WorkloadState::Starting => CoreWorkloadState::Starting,
            WorkloadState::Running => CoreWorkloadState::Running,
            WorkloadState::Stopped => CoreWorkloadState::Stopped,
            WorkloadState::Reaped => CoreWorkloadState::Reaped,
            WorkloadState::Done => CoreWorkloadState::Running,
            WorkloadState::Failed => CoreWorkloadState::Failed {
                reason: w.state_reason.clone(),
            },
            WorkloadState::Unspecified => CoreWorkloadState::Pending,
        },
        Err(_) => CoreWorkloadState::Pending,
    };
    let created_at = epoch(&w.created_at);
    Record {
        spec: WorkloadSpec {
            tenant_id: w.tenant_id,
            id: w.id,
            image_digest: w.image_digest,
            command: w.command,
            vcpu: w.vcpu,
            ram_mib: w.ram_mib,
            volume: w.volume.map(|v| porche_core::VolumeSpec {
                size_mib: v.size_mib,
            }),
            ip6: w.ip6,
            gw6: w.gw6,
        },
        state,
        origin: RowOrigin::Tenant,
        order_id: None,
        revision: w.revision as i64,
        created_at,
        updated_at: created_at,
    }
}
fn wipe(p: porche_ctl::v1::WipeReport) -> WipeReport {
    // Until 3.5 the plane returns a pending wipe report. Never turn an
    // accepted deletion order into a fabricated host-probe pass.
    let all = p.all_pass;
    WipeReport {
        mapper_absent: all,
        keyfile_entry_removed: all,
        keyslots_erased: all,
        region_trimmed: all,
        region_clean: all,
    }
}

pub struct GrpcConsole {
    rt: Runtime,
    url: String,
}
impl GrpcConsole {
    pub fn new(url: String) -> Self {
        Self {
            rt: Runtime::new(),
            url,
        }
    }
}
impl ConsoleApi for GrpcConsole {
    fn create_workload(&self, ctx: &CallCtx, mut spec: WorkloadSpec) -> Result<(), ApiError> {
        // The service later replaces PoC tokens with authenticated plane
        // principals; the adapter always takes its scope from CallCtx.
        spec.tenant_id = ctx.tenant_id.clone();
        let url = self.url.clone();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            c.create_workload(CreateWorkloadRequest {
                tenant_id: spec.tenant_id,
                id: spec.id,
                image_digest: spec.image_digest,
                command: spec.command,
                vcpu: spec.vcpu,
                ram_mib: spec.ram_mib,
                volume: spec.volume.map(|v| Volume {
                    size_mib: v.size_mib,
                    tier: "E".into(),
                }),
                ip6: spec.ip6,
                gw6: spec.gw6,
            })
            .await
            .map_err(err)?;
            Ok(())
        })
    }
    fn stop_workload(&self, ctx: &CallCtx, id: &str) -> Result<(), ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            c.stop_workload(StopWorkloadRequest { tenant_id, id })
                .await
                .map_err(err)?;
            Ok(())
        })
    }
    fn delete_workload(&self, ctx: &CallCtx, id: &str) -> Result<WipeReport, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .delete_workload(DeleteWorkloadRequest { tenant_id, id })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(wipe(r))
        })
    }
    fn list_workloads(&self, ctx: &CallCtx) -> Result<Vec<Record>, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .list_workloads(ListWorkloadsRequest { tenant_id })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(r.workloads.into_iter().map(record).collect())
        })
    }
    fn get_workload(&self, ctx: &CallCtx, id: &str) -> Result<Option<Record>, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            match c.get_workload(GetWorkloadRequest { tenant_id, id }).await {
                Ok(r) => Ok(Some(record(r.into_inner()))),
                Err(s) if s.code() == tonic::Code::NotFound => Ok(None),
                Err(s) => Err(err(s)),
            }
        })
    }
    fn get_console(&self, ctx: &CallCtx, id: &str) -> Result<String, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            match c.get_console(GetConsoleRequest { tenant_id, id }).await {
                Ok(s) => Ok(s.into_inner().text),
                Err(s) if s.code() == tonic::Code::NotFound => Ok(String::new()),
                Err(s) => Err(err(s)),
            }
        })
    }
    fn get_events(&self, ctx: &CallCtx, id: &str) -> Result<Vec<EventLine>, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .get_events(GetEventsRequest { tenant_id, id })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(r.events
                .into_iter()
                .map(|e| EventLine {
                    time: e.at,
                    label: if e.detail.is_empty() {
                        e.kind
                    } else {
                        format!("{} ({})", e.kind, e.detail)
                    },
                    source: "plane",
                    tone: "",
                })
                .collect())
        })
    }
    fn list_volumes(&self, ctx: &CallCtx) -> Result<Vec<Record>, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .list_volumes(ListVolumesRequest { tenant_id })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(r.workloads.into_iter().map(record).collect())
        })
    }
    fn delete_volume(&self, ctx: &CallCtx, id: &str) -> Result<WipeReport, ApiError> {
        let url = self.url.clone();
        let tenant_id = ctx.tenant_id.clone();
        let id = id.to_string();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .delete_volume(DeleteVolumeRequest { tenant_id, id })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(wipe(r))
        })
    }
    fn list_images(&self, _ctx: &CallCtx) -> Result<Vec<ImageInfo>, ApiError> {
        let url = self.url.clone();
        self.rt.call(move || async move {
            let mut c = tenant_plane_client::TenantPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = c
                .list_images(ListImagesRequest {
                    tenant_id: String::new(),
                })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?;
            Ok(r.images
                .into_iter()
                .map(|i| ImageInfo {
                    digest: i.digest,
                    manifest: i.manifest,
                })
                .collect())
        })
    }
}

pub struct GrpcAdmin {
    rt: Runtime,
    url: String,
}
impl GrpcAdmin {
    pub fn new(url: String) -> Self {
        Self {
            rt: Runtime::new(),
            url,
        }
    }
    pub fn list_hosts(&self) -> Result<Vec<Host>, ApiError> {
        let url = self.url.clone();
        self.rt.call(move || async move {
            let mut c = admin_plane_client::AdminPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            Ok(c.list_hosts(ListHostsRequest {})
                .await
                .map_err(err)
                .map(|r| r.into_inner())?
                .hosts)
        })
    }
    pub fn drain(
        &self,
        host_id: String,
        workload_id: String,
        reason: String,
        lift: bool,
    ) -> Result<DrainAck, ApiError> {
        let url = self.url.clone();
        self.rt.call(move || async move {
            let mut c = admin_plane_client::AdminPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            let r = DrainWorkloadRequest {
                host_id,
                workload_id,
                reason,
            };
            if lift {
                Ok(c.lift_drain(r).await.map_err(err).map(|r| r.into_inner())?)
            } else {
                Ok(c.drain_workload(r)
                    .await
                    .map_err(err)
                    .map(|r| r.into_inner())?)
            }
        })
    }
    pub fn audit(&self, limit: u32) -> Result<Vec<AuditEntry>, ApiError> {
        let url = self.url.clone();
        self.rt.call(move || async move {
            let mut c = admin_plane_client::AdminPlaneClient::new(
                tonic::transport::Endpoint::from_shared(url)
                    .map_err(|e| ApiError::Failed(e.to_string()))?
                    .connect_lazy(),
            );
            Ok(c.read_audit(ReadAuditRequest { limit })
                .await
                .map_err(err)
                .map(|r| r.into_inner())?
                .entries)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc3339_to_epoch_is_utc() {
        assert_eq!(epoch("1970-01-01T00:00:01Z"), 1);
        assert_eq!(epoch("2026-12-06T18:00:00Z"), 1796580000);
    }
}
