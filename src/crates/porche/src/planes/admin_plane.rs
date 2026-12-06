//! `porche admin-plane` — the admin API + host channel A (doc 16 §3.4).
//!
//! Slice 3.1: the scaffold, as in [`crate::tenant_plane`]. The PG-backed
//! implementation (host registry, lifecycle orders, the append-only audit —
//! the E-26 one-entry-per-mutation convention) lands in 3.4; reimage stays a
//! P1 stub (doc 16 §3.4).

use crate::PlaneArgs;
use futures::StreamExt;
use porche_ctl::v1::admin_plane_server::{AdminPlane, AdminPlaneServer};
use porche_ctl::v1::{
    AuditEntries, DrainAck, DrainWorkloadRequest, HostToPlane, ListHostsRequest,
    ListHostsResponse, PlaneToHost, ReadAuditRequest,
};
use std::process::ExitCode;
use tonic::codec::Streaming;
use tonic::{Request, Response, Status};

type PendingPlaneStream =
    futures::stream::BoxStream<'static, Result<PlaneToHost, Status>>;

pub struct AdminPlaneScaffold;

#[tonic::async_trait]
impl AdminPlane for AdminPlaneScaffold {
    type HostChannelStream = PendingPlaneStream;

    async fn list_hosts(
        &self,
        _request: Request<ListHostsRequest>,
    ) -> Result<Response<ListHostsResponse>, Status> {
        Err(unimpl())
    }
    async fn drain_workload(
        &self,
        _request: Request<DrainWorkloadRequest>,
    ) -> Result<Response<DrainAck>, Status> {
        Err(unimpl())
    }
    async fn read_audit(
        &self,
        _request: Request<ReadAuditRequest>,
    ) -> Result<Response<AuditEntries>, Status> {
        Err(unimpl())
    }

    async fn host_channel(
        &self,
        _request: Request<Streaming<HostToPlane>>,
    ) -> Result<Response<Self::HostChannelStream>, Status> {
        Ok(Response::new(
            futures::stream::pending::<Result<PlaneToHost, Status>>().boxed(),
        ))
    }
}

fn unimpl() -> Status {
    Status::unimplemented(
        "admin-plane: doc 16 slice 3.1 scaffold — the PG-backed service lands in 3.4",
    )
}

pub fn serve(args: PlaneArgs) -> ExitCode {
    crate::run("admin-plane", "127.0.0.1:9102", args, |addr, identity| async move {
        let mut builder = crate::tls_or_dev("admin-plane", identity.as_ref())?;
        crate::bind_and_await(
            "admin-plane",
            addr,
            builder
                .add_service(AdminPlaneServer::new(AdminPlaneScaffold))
                .serve(addr),
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use porche_ctl::v1::admin_plane_client::AdminPlaneClient;
    use tonic::transport::{Endpoint, Server};

    #[tokio::test]
    async fn scaffold_serves_and_answers_unimplemented() {
        use tokio_stream::wrappers::TcpListenerStream;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(AdminPlaneServer::new(AdminPlaneScaffold))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );

        let endpoint = || {
            Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy()
        };
        let mut last = None;
        for _ in 0..40 {
            let mut client = AdminPlaneClient::new(endpoint());
            match client.list_hosts(ListHostsRequest {}).await {
                Err(s) if s.code() == tonic::Code::Unimplemented => return,
                other => {
                    last = other.err();
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        panic!("admin-plane scaffold never answered: {last:?}");
    }
}
