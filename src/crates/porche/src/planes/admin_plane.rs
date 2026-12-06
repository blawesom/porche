//! `porche admin-plane` — host registry + Channel A (doc 16 §3.4).

use crate::PlaneArgs;
use porche_ctl::admin_service::AdminPlaneService;
use porche_ctl::store::{AdminStore, MemAdminStore, PgAdminStore};
use porche_ctl::v1::admin_plane_server::AdminPlaneServer;
use std::process::ExitCode;
use std::sync::Arc;

pub fn serve(args: PlaneArgs) -> ExitCode {
    let database_url = args.database_url.clone();
    crate::run(
        "admin-plane",
        "127.0.0.1:9102",
        args,
        |addr, identity| async move {
            let tls = identity.is_some();
            let mut builder = crate::tls_or_dev("admin-plane", identity.as_ref())?;
            let store: Arc<dyn AdminStore> = match database_url {
                Some(url) => Arc::new(PgAdminStore::connect(&url).await?),
                None => {
                    println!("porche: admin-plane: in-memory store (set --database-url for durable Postgres)");
                    Arc::new(MemAdminStore::default())
                }
            };
            crate::bind_and_await(
                "admin-plane",
                addr,
                builder
                    .add_service(AdminPlaneServer::new(AdminPlaneService::new(store, tls)))
                    .serve(addr),
            )
            .await
        },
    )
}
