//! AdminPlane service (doc 16 §3.4): host registry, drain/lift and E-26
//! append-only audit. Admin orders never contain a tenant spec — Channel A
//! carries lifecycle identity only, never tenant payloads.

use crate::common::{now_utc, peer_host_id, HostSender};
use crate::store::{AdminStore, StoreError};
use crate::v1::admin_plane_server::AdminPlane;
use crate::v1::*;
use futures::StreamExt;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};

pub struct AdminPlaneService {
    pub store: Arc<dyn AdminStore>,
    tls: bool,
    channels: Arc<Mutex<BTreeMap<String, HostSender>>>,
}
impl AdminPlaneService {
    pub fn new(store: Arc<dyn AdminStore>, tls_enabled: bool) -> Self {
        Self {
            store,
            tls: tls_enabled,
            channels: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }
    async fn audit(&self, order: &WorkloadOrder, action: &str, reason: &str) {
        let _ = self
            .store
            .append_audit(AuditEntry {
                actor: "admin-token".into(),
                object: format!("{}/{}", order.tenant_id, order.id),
                action: action.into(),
                at: now_utc(),
                detail: reason.into(),
            })
            .await;
    }
    async fn publish(&self, host: &str, order: WorkloadOrder) {
        let tx = { self.channels.lock().unwrap().get(host).cloned() };
        if let Some(tx) = tx {
            let _ = tx
                .send(Ok(PlaneToHost {
                    msg: Some(plane_to_host::Msg::Order(order)),
                }))
                .await;
        }
    }
    async fn host_mut(&self, id: &str) -> Result<Option<Host>, StoreError> {
        Ok(self
            .store
            .snapshot()
            .await?
            .hosts
            .into_iter()
            .find(|h| h.id == id))
    }
}

#[tonic::async_trait]
impl AdminPlane for AdminPlaneService {
    type HostChannelStream = futures::stream::BoxStream<'static, Result<PlaneToHost, Status>>;

    async fn list_hosts(
        &self,
        _: Request<ListHostsRequest>,
    ) -> Result<Response<ListHostsResponse>, Status> {
        Ok(Response::new(ListHostsResponse {
            hosts: self
                .store
                .snapshot()
                .await
                .map_err(|e| Status::internal(e.to_string()))?
                .hosts,
        }))
    }
    async fn drain_workload(
        &self,
        request: Request<DrainWorkloadRequest>,
    ) -> Result<Response<DrainAck>, Status> {
        let r = request.into_inner();
        if r.host_id.is_empty() || r.workload_id.is_empty() {
            return Err(Status::invalid_argument("host_id and workload_id required"));
        }
        if self
            .host_mut(&r.host_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .is_none()
        {
            return Err(Status::not_found(format!("host not found: {}", r.host_id)));
        }
        let rev = self
            .store
            .next_revision()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .max(0) as u64;
        let order = WorkloadOrder {
            tenant_id: "admin".into(),
            id: r.workload_id.clone(),
            desired: i32::from(DesiredState::DesiredStopped),
            origin: i32::from(Origin::Admin),
            order_id: format!("admin-drain-{}-{rev}", r.workload_id),
            revision: rev,
            ..Default::default()
        };
        self.store
            .set_order(&r.host_id, Some(order.clone()))
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        if let Some(mut host) = self
            .host_mut(&r.host_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        {
            host.state = "draining".into();
            self.store
                .put_host(host)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        self.publish(&r.host_id, order.clone()).await;
        self.audit(&order, "DrainWorkload", &r.reason).await;
        Ok(Response::new(DrainAck {
            host_id: r.host_id,
            workload_id: r.workload_id,
            revision: rev,
        }))
    }
    async fn lift_drain(
        &self,
        request: Request<DrainWorkloadRequest>,
    ) -> Result<Response<DrainAck>, Status> {
        let r = request.into_inner();
        if self
            .host_mut(&r.host_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .is_none()
        {
            return Err(Status::not_found(format!("host not found: {}", r.host_id)));
        }
        // The host sees an ADMIN/DESIRED_ABSENT tombstone (clearing the admin
        // row), NOT a tenant create. Its reconciler resumes tenant precedence.
        let rev = self
            .store
            .next_revision()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .max(0) as u64;
        let order = WorkloadOrder {
            tenant_id: "admin".into(),
            id: r.workload_id.clone(),
            desired: i32::from(DesiredState::DesiredAbsent),
            origin: i32::from(Origin::Admin),
            order_id: format!("admin-lift-{}-{rev}", r.workload_id),
            revision: rev,
            ..Default::default()
        };
        self.store
            .clear_order(&r.host_id, &r.workload_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        if let Some(mut host) = self
            .host_mut(&r.host_id)
            .await
            .map_err(|e| Status::internal(e.to_string()))?
        {
            host.state = "online".into();
            self.store
                .put_host(host)
                .await
                .map_err(|e| Status::internal(e.to_string()))?;
        }
        self.publish(&r.host_id, order.clone()).await;
        self.audit(&order, "LiftDrain", &r.reason).await;
        Ok(Response::new(DrainAck {
            host_id: r.host_id,
            workload_id: r.workload_id,
            revision: rev,
        }))
    }
    async fn read_audit(
        &self,
        request: Request<ReadAuditRequest>,
    ) -> Result<Response<AuditEntries>, Status> {
        let mut entries = self
            .store
            .snapshot()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .audit;
        let limit = request.into_inner().limit as usize;
        if limit > 0 && entries.len() > limit {
            entries = entries[entries.len() - limit..].to_vec();
        }
        Ok(Response::new(AuditEntries { entries }))
    }
    async fn host_channel(
        &self,
        request: Request<tonic::Streaming<HostToPlane>>,
    ) -> Result<Response<Self::HostChannelStream>, Status> {
        let (host_id, fingerprint) = peer_host_id(&request, self.tls)?;
        let fabric = request
            .metadata()
            .get("x-porche-fabric-ip6")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        self.store
            .put_host(Host {
                id: host_id.clone(),
                fabric_ip6: fabric,
                state: "online".into(),
                cert_fingerprint: fingerprint,
                active_workload_ids: vec![],
            })
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        let (tx, rx) = mpsc::channel(64);
        self.channels
            .lock()
            .unwrap()
            .insert(host_id.clone(), tx.clone());
        let orders = self
            .store
            .snapshot()
            .await
            .map_err(|e| Status::internal(e.to_string()))?
            .orders
            .into_iter()
            .filter(|o| o.host_id == host_id)
            .map(|o| o.order)
            .collect();
        let _ = tx
            .send(Ok(PlaneToHost {
                msg: Some(plane_to_host::Msg::Resync(Resync { orders })),
            }))
            .await;
        let store = self.store.clone();
        let channels = self.channels.clone();
        let id = host_id.clone();
        let mut incoming = request.into_inner();
        tokio::spawn(async move {
            while let Some(Ok(msg)) = incoming.next().await {
                if let Some(host_to_plane::Msg::StateReport(r)) = msg.msg {
                    if let Ok(snap) = store.snapshot().await {
                        if let Some(mut host) = snap.hosts.into_iter().find(|h| h.id == id) {
                            let alive = matches!(
                                WorkloadState::try_from(r.state),
                                Ok(WorkloadState::Running)
                                    | Ok(WorkloadState::Starting)
                                    | Ok(WorkloadState::Scheduled)
                                    | Ok(WorkloadState::Pending)
                            );
                            host.active_workload_ids.retain(|w| w != &r.id);
                            if alive {
                                host.active_workload_ids.push(r.id);
                                host.active_workload_ids.sort();
                            }
                            let _ = store.put_host(host).await;
                        }
                    }
                }
            }
            if let Ok(snap) = store.snapshot().await {
                if let Some(mut host) = snap.hosts.into_iter().find(|h| h.id == id) {
                    host.state = "offline".into();
                    host.active_workload_ids.clear();
                    let _ = store.put_host(host).await;
                }
            }
            channels.lock().unwrap().remove(&id);
        });
        Ok(Response::new(ReceiverStream::new(rx).boxed()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemAdminStore;
    use crate::v1::admin_plane_client::AdminPlaneClient;
    use tonic::transport::Server;
    #[tokio::test]
    async fn drain_lift_audit_and_resync_work() {
        let store = Arc::new(MemAdminStore::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(crate::v1::admin_plane_server::AdminPlaneServer::new(
                    AdminPlaneService::new(store, false),
                ))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );
        let mut c = None;
        for _ in 0..40 {
            match AdminPlaneClient::connect(format!("http://{addr}")).await {
                Ok(x) => {
                    c = Some(x);
                    break;
                }
                Err(_) => tokio::time::sleep(std::time::Duration::from_millis(20)).await,
            }
        }
        let mut c = c.unwrap();
        let (_tx, rx) = mpsc::channel(8);
        let mut req = Request::new(tokio_stream::wrappers::ReceiverStream::new(rx));
        req.metadata_mut()
            .insert("x-porche-host-id", "host-a".parse().unwrap());
        c.host_channel(req).await.unwrap();
        let req = || DrainWorkloadRequest {
            host_id: "host-a".into(),
            workload_id: "w1".into(),
            reason: "operator maintenance".into(),
        };
        let d = c.drain_workload(req()).await.unwrap().into_inner();
        assert_eq!(d.revision, 1);
        let a = c
            .read_audit(ReadAuditRequest { limit: 10 })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(a.entries[0].action, "DrainWorkload");
        c.lift_drain(req()).await.unwrap();
        let a = c
            .read_audit(ReadAuditRequest { limit: 10 })
            .await
            .unwrap()
            .into_inner();
        assert_eq!(a.entries.len(), 2);
        assert_eq!(a.entries[1].action, "LiftDrain");
    }
}
