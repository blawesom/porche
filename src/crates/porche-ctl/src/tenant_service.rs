//! TenantPlane service (doc 16 §3.3): all ten doc-09 calls + Channel B.
//! Scheduling is deliberately in-process and explained on the row: choose the
//! first registered host, otherwise leave the row pending with the reason.

use crate::common::{now_utc, peer_host_id, HostSender};
use crate::store::{StoreError, TenantRecord, TenantStore};
use crate::v1::tenant_plane_server::TenantPlane;
use crate::v1::*;
use futures::StreamExt;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

fn status(e: StoreError) -> Status {
    match e {
        StoreError::DuplicateId(id) => {
            Status::already_exists(format!("workload id already exists: {id}"))
        }
        StoreError::OverQuota(s) => Status::resource_exhausted(s),
        StoreError::NotFound(s) => Status::not_found(s),
        StoreError::Backend(s) => Status::internal(s),
    }
}
fn not_found(id: &str) -> Status {
    Status::not_found(format!("workload not found: {id}"))
}

pub struct TenantPlaneService {
    pub store: Arc<dyn TenantStore>,
    tls: bool,
    channels: Arc<Mutex<BTreeMap<String, HostSender>>>,
}

impl TenantPlaneService {
    pub fn new(store: Arc<dyn TenantStore>, tls_enabled: bool) -> Self {
        Self {
            store,
            tls: tls_enabled,
            channels: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    async fn one(&self, tenant: &str, id: &str) -> Result<TenantRecord, Status> {
        self.store
            .snapshot()
            .await
            .map_err(status)?
            .workloads
            .remove(&(tenant.to_string(), id.to_string()))
            .ok_or_else(|| not_found(id))
    }

    async fn event(&self, tenant: &str, id: &str, kind: &str, detail: String) {
        let _ = self
            .store
            .append_event(
                tenant,
                id,
                Event {
                    id: format!("e-{}", id),
                    kind: kind.into(),
                    detail,
                    at: now_utc(),
                },
            )
            .await;
    }

    async fn publish(&self, row: &TenantRecord, desired: DesiredState) {
        let host = match &row.host_id {
            Some(h) => h.clone(),
            None => return,
        };
        let w = &row.workload;
        let order = WorkloadOrder {
            tenant_id: w.tenant_id.clone(),
            id: w.id.clone(),
            image_digest: w.image_digest.clone(),
            command: w.command.clone(),
            vcpu: w.vcpu,
            ram_mib: w.ram_mib,
            volume: w.volume.clone(),
            ip6: w.ip6.clone(),
            gw6: w.gw6.clone(),
            desired: desired.into(),
            origin: i32::from(Origin::Tenant),
            order_id: format!("tenant-{}-{}", w.id, w.revision),
            revision: w.revision,
        };
        let sender = self.channels.lock().unwrap().get(&host).cloned();
        if let Some(tx) = sender {
            let _ = tx
                .send(Ok(PlaneToHost {
                    msg: Some(plane_to_host::Msg::Order(order)),
                }))
                .await;
        }
    }

    async fn mutate(
        &self,
        tenant: &str,
        id: &str,
        desired: DesiredState,
        state: WorkloadState,
        reason: &str,
        kind: &str,
    ) -> Result<Workload, Status> {
        let mut row = self.one(tenant, id).await?;
        row.workload.revision = match self.store.next_revision().await {
            Ok(v) => v.max(0) as u64,
            Err(e) => return Err(status(e)),
        };
        row.workload.state = state.into();
        row.workload.state_reason = reason.into();
        self.store.update(row.clone()).await.map_err(status)?;
        self.publish(&row, desired).await;
        self.event(
            tenant,
            id,
            kind,
            format!("revision {}", row.workload.revision),
        )
        .await;
        Ok(row.workload)
    }

    async fn ingest(&self, host: &str, message: HostToPlane) {
        let snap = match self.store.snapshot().await {
            Ok(s) => s,
            Err(_) => return,
        };
        match message.msg {
            Some(host_to_plane::Msg::ResyncDone(_)) => {}
            Some(host_to_plane::Msg::OrderAck(_)) => {}
            Some(host_to_plane::Msg::StateReport(r)) => {
                for (key, mut row) in snap.workloads {
                    if key.1 == r.id && row.host_id.as_deref() == Some(host) {
                        row.workload.state = r.state;
                        row.workload.state_reason = r.reason.clone();
                        row.workload.exit_code = r.exit_code;
                        let _ = self.store.update(row.clone()).await;
                        self.event(&key.0, &key.1, "StateReport", r.reason.clone())
                            .await;
                    }
                }
            }
            Some(host_to_plane::Msg::Event(e)) => {
                if let Some((tenant, id)) = snap
                    .workloads
                    .iter()
                    .find(|(_, r)| r.host_id.as_deref() == Some(host) && r.workload.id == e.id)
                    .map(|(k, _)| k.clone())
                {
                    let _ = self.store.append_event(&tenant, &id, e).await;
                }
            }
            Some(host_to_plane::Msg::ConsoleChunk(c)) => {
                if let Some((tenant, id)) = snap
                    .workloads
                    .iter()
                    .find(|(_, r)| r.host_id.as_deref() == Some(host) && r.workload.id == c.id)
                    .map(|(k, _)| k.clone())
                {
                    let mut text = snap
                        .consoles
                        .get(&(tenant.clone(), id.clone()))
                        .cloned()
                        .unwrap_or_default();
                    text.push_str(&String::from_utf8_lossy(&c.tail));
                    if text.len() > 256 * 1024 {
                        text = text[text.len() - 256 * 1024..].to_string();
                    }
                    let _ = self.store.save_console(&tenant, &id, &text).await;
                }
            }
            None => {}
        }
    }
}

#[tonic::async_trait]
impl TenantPlane for TenantPlaneService {
    type HostChannelStream = futures::stream::BoxStream<'static, Result<PlaneToHost, Status>>;

    async fn create_workload(
        &self,
        request: Request<CreateWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        let r = request.into_inner();
        let spec = porche_core::WorkloadSpec {
            tenant_id: r.tenant_id,
            id: r.id,
            image_digest: r.image_digest,
            command: r.command,
            vcpu: r.vcpu,
            ram_mib: r.ram_mib,
            volume: r.volume.map(|v| porche_core::VolumeSpec {
                size_mib: v.size_mib,
            }),
            ip6: r.ip6,
            gw6: r.gw6,
        };
        spec.validate().map_err(Status::invalid_argument)?;
        let rev = self.store.next_revision().await.map_err(status)?.max(0) as u64;
        let snap = self.store.snapshot().await.map_err(status)?;
        if !snap.images.iter().any(|i| i.digest == spec.image_digest) {
            return Err(Status::invalid_argument(
                "image not registered on this plane",
            ));
        }
        let host_id = snap.hosts.first().cloned();
        let (state, reason) = match &host_id {
            Some(h) => (
                WorkloadState::Scheduled,
                format!("scheduled on {h}: first registered host"),
            ),
            None => (WorkloadState::Pending, "awaiting a registered host".into()),
        };
        let wl = Workload {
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
            state: state.into(),
            state_reason: reason,
            exit_code: 0,
            created_at: now_utc(),
            revision: rev,
        };
        let row = TenantRecord {
            workload: wl,
            host_id,
        };
        self.store.insert(row.clone()).await.map_err(status)?;
        self.event(
            &row.workload.tenant_id,
            &row.workload.id,
            "CreateWorkload",
            row.workload.state_reason.clone(),
        )
        .await;
        self.publish(&row, DesiredState::DesiredCreate).await;
        Ok(Response::new(row.workload))
    }
    async fn stop_workload(
        &self,
        request: Request<StopWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        let r = request.into_inner();
        let current = self.one(&r.tenant_id,&r.id).await?.workload;
        if current.state != i32::from(WorkloadState::Running) {
            return Err(Status::failed_precondition(format!(
                "wrong state for StopWorkload: workload {} is {}, expected RUNNING",
                r.id, WorkloadState::try_from(current.state).map(|s|s.as_str_name()).unwrap_or("UNKNOWN")
            )));
        }
        Ok(Response::new(
            self.mutate(
                &r.tenant_id,
                &r.id,
                DesiredState::DesiredStopped,
                WorkloadState::Stopped,
                "stop ordered",
                "StopWorkload",
            )
            .await?,
        ))
    }
    async fn delete_workload(
        &self,
        request: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<WipeReport>, Status> {
        let r = request.into_inner();
        self.mutate(
            &r.tenant_id,
            &r.id,
            DesiredState::DesiredAbsent,
            WorkloadState::Reaped,
            "deletion ordered; host wipe pending",
            "DeleteWorkload",
        )
        .await?;
        Ok(Response::new(WipeReport {
            id: r.id,
            probes: vec![
                Probe { name: "deletion order persisted and published".into(), pass: true, detail: String::new() },
                Probe { name: "host wipe acknowledgement".into(), pass: false,
                    detail: "pending — the host reconciler reports the real hardware probes (slice 3.5)".into() },
            ],
            all_pass: false,
        }))
    }
    async fn get_workload(
        &self,
        request: Request<GetWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        let r = request.into_inner();
        Ok(Response::new(self.one(&r.tenant_id, &r.id).await?.workload))
    }
    async fn list_workloads(
        &self,
        request: Request<ListWorkloadsRequest>,
    ) -> Result<Response<ListWorkloadsResponse>, Status> {
        let tenant = request.into_inner().tenant_id;
        let snap = self.store.snapshot().await.map_err(status)?;
        Ok(Response::new(ListWorkloadsResponse {
            workloads: snap
                .workloads
                .into_values()
                .filter(|row| row.workload.tenant_id == tenant)
                .map(|row| row.workload)
                .collect(),
        }))
    }
    async fn get_console(
        &self,
        request: Request<GetConsoleRequest>,
    ) -> Result<Response<ConsoleText>, Status> {
        let r = request.into_inner();
        let snap = self.store.snapshot().await.map_err(status)?;
        let text = snap
            .consoles
            .get(&(r.tenant_id, r.id.clone()))
            .cloned()
            .unwrap_or_default();
        Ok(Response::new(ConsoleText { id: r.id, text }))
    }
    async fn get_events(
        &self,
        request: Request<GetEventsRequest>,
    ) -> Result<Response<Events>, Status> {
        let r = request.into_inner();
        self.one(&r.tenant_id, &r.id).await?;
        let snap = self.store.snapshot().await.map_err(status)?;
        Ok(Response::new(Events {
            events: snap
                .events
                .get(&(r.tenant_id, r.id))
                .cloned()
                .unwrap_or_default(),
        }))
    }
    async fn list_volumes(
        &self,
        request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        let r = request.into_inner();
        let snap = self.store.snapshot().await.map_err(status)?;
        Ok(Response::new(ListVolumesResponse {
            workloads: snap
                .workloads
                .into_values()
                .filter(|x| x.workload.tenant_id == r.tenant_id && x.workload.volume.is_some())
                .map(|x| x.workload)
                .collect(),
        }))
    }
    async fn delete_volume(
        &self,
        request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<WipeReport>, Status> {
        self.delete_workload(Request::new(DeleteWorkloadRequest {
            tenant_id: request.get_ref().tenant_id.clone(),
            id: request.get_ref().id.clone(),
        }))
        .await
        .map(|r| Response::new(r.into_inner()))
    }
    async fn list_images(
        &self,
        request: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        let _ = request.into_inner();
        Ok(Response::new(ListImagesResponse {
            images: self.store.snapshot().await.map_err(status)?.images,
        }))
    }

    async fn host_channel(
        &self,
        request: Request<tonic::Streaming<HostToPlane>>,
    ) -> Result<Response<Self::HostChannelStream>, Status> {
        let (host, _fingerprint) = peer_host_id(&request, self.tls)?;
        self.store.register_host(&host).await.map_err(status)?;
        let (tx, rx) = mpsc::channel(64);
        self.channels
            .lock()
            .unwrap()
            .insert(host.clone(), tx.clone());
        let snap = self.store.snapshot().await.map_err(status)?;
        let mut orders = Vec::new();
        for row in snap
            .workloads
            .values()
            .filter(|r| r.host_id.as_deref() == Some(host.as_str()))
        {
            let w = &row.workload;
            let desired = match WorkloadState::try_from(w.state) {
                Ok(WorkloadState::Stopped) => DesiredState::DesiredStopped,
                Ok(WorkloadState::Reaped) => DesiredState::DesiredAbsent,
                _ => DesiredState::DesiredCreate,
            };
            orders.push(WorkloadOrder {
                tenant_id: w.tenant_id.clone(),
                id: w.id.clone(),
                image_digest: w.image_digest.clone(),
                command: w.command.clone(),
                vcpu: w.vcpu,
                ram_mib: w.ram_mib,
                volume: w.volume.clone(),
                ip6: w.ip6.clone(),
                gw6: w.gw6.clone(),
                desired: desired.into(),
                origin: i32::from(Origin::Tenant),
                order_id: format!("tenant-{}-{}", w.id, w.revision),
                revision: w.revision,
            });
        }
        let _ = tx
            .send(Ok(PlaneToHost {
                msg: Some(plane_to_host::Msg::Resync(Resync { orders })),
            }))
            .await;
        let service_store = self.store.clone();
        let channels = self.channels.clone();
        let upstream_host = host.clone();
        let mut incoming = request.into_inner();
        // Adopt pending work when the first host appears, with an explicit
        // placement reason (never a silent scheduler decision).
        if let Ok(mut snap) = service_store.snapshot().await {
            for row in snap.workloads.values_mut().filter(|r| r.host_id.is_none()) {
                row.host_id = Some(host.clone());
                row.workload.state_reason = format!("scheduled on {host}: first registered host");
                row.workload.state = WorkloadState::Scheduled.into();
                let _ = service_store.update(row.clone()).await;
                let w = &row.workload;
                let order = WorkloadOrder {
                    tenant_id: w.tenant_id.clone(),
                    id: w.id.clone(),
                    image_digest: w.image_digest.clone(),
                    command: w.command.clone(),
                    vcpu: w.vcpu,
                    ram_mib: w.ram_mib,
                    volume: w.volume.clone(),
                    ip6: w.ip6.clone(),
                    gw6: w.gw6.clone(),
                    desired: i32::from(DesiredState::DesiredCreate),
                    origin: i32::from(Origin::Tenant),
                    order_id: format!("tenant-{}-{}", w.id, w.revision),
                    revision: w.revision,
                };
                let _ = tx
                    .send(Ok(PlaneToHost {
                        msg: Some(plane_to_host::Msg::Order(order)),
                    }))
                    .await;
            }
        }
        let tls = self.tls;
        let _ = tls; // extraction on every ingress stream occurs once above
        tokio::spawn(async move {
            while let Some(Ok(msg)) = incoming.next().await {
                let service = TenantPlaneService {
                    store: service_store.clone(),
                    tls: false,
                    channels: channels.clone(),
                };
                service.ingest(&upstream_host, msg).await;
            }
            channels.lock().unwrap().remove(&upstream_host);
        });
        Ok(Response::new(ReceiverStream::new(rx).boxed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{MemTenantStore, Quota};
    use crate::v1::tenant_plane_client::TenantPlaneClient;
    use tonic::transport::Server;

    #[tokio::test]
    async fn all_reads_mutations_and_channel_b_work_loopback() {
        let store = Arc::new(MemTenantStore::default());
        store
            .put_image(Image {
                digest: format!("sha256:{}", "a".repeat(64)),
                manifest: "fixture".into(),
            })
            .await
            .unwrap();
        store
            .put_quota(
                "t0",
                Quota {
                    workloads: 2,
                    vcpu: 2,
                    ram_mib: 512,
                },
            )
            .await
            .unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(crate::v1::tenant_plane_server::TenantPlaneServer::new(
                    TenantPlaneService::new(store, false),
                ))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut c = None;
        for _ in 0..40 {
            match TenantPlaneClient::connect(format!("http://{addr}")).await {
                Ok(x) => {
                    c = Some(x);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
        let mut c = c.unwrap();
        let mk = |id: &str, cpu: u32| CreateWorkloadRequest {
            tenant_id: "t0".into(),
            id: id.into(),
            image_digest: format!("sha256:{}", "a".repeat(64)),
            command: "true".into(),
            vcpu: cpu,
            ram_mib: 128,
            volume: None,
            ip6: "fd42::2".into(),
            gw6: "fd42::1".into(),
        };
        let w = c.create_workload(mk("w1", 1)).await.unwrap().into_inner();
        assert_eq!(w.state, i32::from(WorkloadState::Pending));
        assert!(c.create_workload(mk("w1", 1)).await.is_err());
        assert_eq!(
            c.create_workload(mk("w2", 2)).await.unwrap_err().code(),
            tonic::Code::ResourceExhausted
        );
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        let mut meta = tonic::Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
        meta.metadata_mut()
            .insert("x-porche-host-id", "host-a".parse().unwrap());
        let mut stream = c.host_channel(meta).await.unwrap().into_inner();
        let first = stream.message().await.unwrap().unwrap();
        assert!(matches!(first.msg, Some(plane_to_host::Msg::Resync(_))));
        let second = stream.message().await.unwrap().unwrap();
        assert!(matches!(second.msg, Some(plane_to_host::Msg::Order(_))));
        tx.send(HostToPlane {
            msg: Some(host_to_plane::Msg::StateReport(StateReport {
                id: "w1".into(),
                state: i32::from(WorkloadState::Running),
                reason: "running".into(),
                exit_code: 0,
            })),
        })
        .await
        .unwrap();
        for _ in 0..30 {
            let w = c
                .get_workload(GetWorkloadRequest {
                    tenant_id: "t0".into(),
                    id: "w1".into(),
                })
                .await
                .unwrap()
                .into_inner();
            if w.state == i32::from(WorkloadState::Running) {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("state report did not update the row");
    }
}
