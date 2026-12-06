//! `porche kms` — KMS v0 (doc 16 §3.2): enrollment, envelope, unwrap.
//!
//! Slice 3.1: the scaffold, as in [`crate::tenant_plane`]. The internals
//! (AES-256-GCM envelope over a 0600 KEK file, trust-on-first-use enrollment
//! as the dev certificate authority, host-identity-bound unwrap) land in
//! 3.2 with their offline verification set.

use crate::PlaneArgs;
use porche_ctl::v1::kms_server::{Kms, KmsServer};
use porche_ctl::v1::{
    DekOut, EnrollHostRequest, EnrollHostResponse, UnwrapDekRequest, WrapDekRequest,
    WrappedDek,
};
use std::process::ExitCode;
use tonic::{Request, Response, Status};

pub struct KmsScaffold;

#[tonic::async_trait]
impl Kms for KmsScaffold {
    async fn enroll_host(
        &self,
        _request: Request<EnrollHostRequest>,
    ) -> Result<Response<EnrollHostResponse>, Status> {
        Err(unimpl())
    }
    async fn wrap_dek(
        &self,
        _request: Request<WrapDekRequest>,
    ) -> Result<Response<WrappedDek>, Status> {
        Err(unimpl())
    }
    async fn unwrap_dek(
        &self,
        _request: Request<UnwrapDekRequest>,
    ) -> Result<Response<DekOut>, Status> {
        Err(unimpl())
    }
}

fn unimpl() -> Status {
    Status::unimplemented(
        "kms: doc 16 slice 3.1 scaffold — the envelope + dev CA land in 3.2",
    )
}

pub fn serve(args: PlaneArgs) -> ExitCode {
    crate::run("kms", "127.0.0.1:9103", args, |addr, identity| async move {
        let mut builder = crate::tls_or_dev("kms", identity.as_ref())?;
        crate::bind_and_await(
            "kms",
            addr,
            builder.add_service(KmsServer::new(KmsScaffold)).serve(addr),
        )
        .await
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use porche_ctl::v1::kms_client::KmsClient;
    use tonic::transport::{Endpoint, Server};

    #[tokio::test]
    async fn scaffold_serves_and_answers_unimplemented() {
        use tokio_stream::wrappers::TcpListenerStream;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(
            Server::builder()
                .add_service(KmsServer::new(KmsScaffold))
                .serve_with_incoming(TcpListenerStream::new(listener)),
        );

        let endpoint = || {
            Endpoint::from_shared(format!("http://{addr}"))
                .unwrap()
                .connect_lazy()
        };
        let mut last = None;
        for _ in 0..40 {
            let mut client = KmsClient::new(endpoint());
            match client
                .wrap_dek(WrapDekRequest {
                    dek_id: "d1".into(),
                    dek: vec![0u8; 32],
                    tenant_id: "t0".into(),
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
        panic!("kms scaffold never answered: {last:?}");
    }
}
