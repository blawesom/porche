//! `porche tenant-plane` — the tenant API + host channel B (doc 16 §3.3).
//!
//! Slice 3.1: the scaffold. The service is served (the mTLS channels and the
//! host dial-out have a real endpoint); every method answers `Unimplemented`
//! until the PG-backed implementation lands in 3.3 (scheduler, quota, the
//! append-only event table, channel B resync/deltas).

use crate::PlaneArgs;
use porche_ctl::v1::tenant_plane_server::{TenantPlane, TenantPlaneServer};
use porche_ctl::v1::{
    ConsoleText, CreateWorkloadRequest, DeleteVolumeRequest, DeleteWorkloadRequest,
    Events, GetConsoleRequest, GetEventsRequest, GetWorkloadRequest,
    ListImagesRequest, ListImagesResponse, ListVolumesRequest, ListVolumesResponse,
    ListWorkloadsRequest, ListWorkloadsResponse, StopWorkloadRequest, Workload,
    WipeReport,
};
use futures::StreamExt;
use std::process::ExitCode;
use tonic::codec::Streaming;
use tonic::{Request, Response, Status};

pub use porche_ctl::v1::{HostToPlane, PlaneToHost};

type PendingPlaneStream =
    futures::stream::BoxStream<'static, Result<PlaneToHost, Status>>;

/// The 3.1 service: the full doc-09 surface, all methods unimplemented.
pub struct TenantPlaneScaffold;

#[tonic::async_trait]
impl TenantPlane for TenantPlaneScaffold {
    type HostChannelStream = PendingPlaneStream;

    async fn create_workload(
        &self,
        _request: Request<CreateWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        Err(unimpl())
    }
    async fn stop_workload(
        &self,
        _request: Request<StopWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        Err(unimpl())
    }
    async fn delete_workload(
        &self,
        _request: Request<DeleteWorkloadRequest>,
    ) -> Result<Response<WipeReport>, Status> {
        Err(unimpl())
    }
    async fn get_workload(
        &self,
        _request: Request<GetWorkloadRequest>,
    ) -> Result<Response<Workload>, Status> {
        Err(unimpl())
    }
    async fn list_workloads(
        &self,
        _request: Request<ListWorkloadsRequest>,
    ) -> Result<Response<ListWorkloadsResponse>, Status> {
        Err(unimpl())
    }
    async fn get_console(
        &self,
        _request: Request<GetConsoleRequest>,
    ) -> Result<Response<ConsoleText>, Status> {
        Err(unimpl())
    }
    async fn get_events(
        &self,
        _request: Request<GetEventsRequest>,
    ) -> Result<Response<Events>, Status> {
        Err(unimpl())
    }
    async fn list_volumes(
        &self,
        _request: Request<ListVolumesRequest>,
    ) -> Result<Response<ListVolumesResponse>, Status> {
        Err(unimpl())
    }
    async fn delete_volume(
        &self,
        _request: Request<DeleteVolumeRequest>,
    ) -> Result<Response<WipeReport>, Status> {
        Err(unimpl())
    }
    async fn list_images(
        &self,
        _request: Request<ListImagesRequest>,
    ) -> Result<Response<ListImagesResponse>, Status> {
        Err(unimpl())
    }

    // The host channel: the stream exists on the wire; 3.5's host-agent
    // dials it, 3.3's implementation drives the resync/deltas.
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
        "tenant-plane: doc 16 slice 3.1 scaffold — the PG-backed service lands in 3.3",
    )
}

pub fn serve(args: PlaneArgs) -> ExitCode {
    crate::run("tenant-plane", "127.0.0.1:9101", args, |addr, identity| async move {
        let mut builder = crate::tls_or_dev("tenant-plane", identity.as_ref())?;
        crate::bind_and_await(
            "tenant-plane",
            addr,
            builder
                .add_service(TenantPlaneServer::new(TenantPlaneScaffold))
                .serve(addr),
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use porche_ctl::v1::tenant_plane_client::TenantPlaneClient;
    use tonic::transport::{Endpoint, Server};

    // The scaffold must actually serve on the wire: a real client call
    // reaches the generated service and gets the honest Unimplemented —
    // this pins proto + transport + codegen end to end (doc 16 §3.1).
    #[tokio::test]
    async fn scaffold_serves_and_answers_unimplemented() {
        use tokio_stream::wrappers::TcpListenerStream;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(TenantPlaneServer::new(TenantPlaneScaffold))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );

        let endpoint = || {
            Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy()
        };
        // A few retries over the server's startup window; the Unimplemented
        // answer (a transport-level SUCCESS of the RPC) is the stop condition.
        let mut last = None;
        for _ in 0..40 {
            let mut client = TenantPlaneClient::new(endpoint());
            match client
                .get_workload(GetWorkloadRequest {
                    tenant_id: "t0".into(),
                    id: "w1".into(),
                })
                .await
            {
                Err(s) if s.code() == tonic::Code::Unimplemented => return,
                other => {
                    last = other.err();
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }
        }
        panic!("tenant-plane scaffold never answered: {last:?}");
    }
}
