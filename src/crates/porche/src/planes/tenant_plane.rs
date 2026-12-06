//! `porche tenant-plane` — TenantPlane + Channel B (doc 16 §3.3).

use crate::PlaneArgs;
use porche_ctl::store::{MemTenantStore, PgTenantStore, TenantStore};
use porche_ctl::tenant_service::TenantPlaneService;
use porche_ctl::v1::tenant_plane_server::TenantPlaneServer;
use porche_ctl::v1::Image;
use std::process::ExitCode;
use std::sync::Arc;

pub fn serve(args: PlaneArgs) -> ExitCode {
    let database_url = args.database_url.clone();
    let image_dir = args.image_dir.clone();
    crate::run(
        "tenant-plane",
        "127.0.0.1:9101",
        args,
        |addr, identity| async move {
            let tls = identity.is_some();
            let mut builder = crate::tls_or_dev("tenant-plane", identity.as_ref())?;
            let store: Arc<dyn TenantStore> = match database_url {
                Some(url) => Arc::new(PgTenantStore::connect(&url).await?),
                None => {
                    println!("porche: tenant-plane: in-memory store (set --database-url for durable Postgres)");
                    Arc::new(MemTenantStore::default())
                }
            };
            if let Some(dir) = image_dir {
                if let Ok(entries) = std::fs::read_dir(&dir) {
                    for entry in entries.flatten() {
                        let digest = entry.file_name().to_string_lossy().into_owned();
                        let manifest = std::fs::read_to_string(entry.path().join("manifest.txt"))
                            .unwrap_or_default();
                        store
                            .put_image(Image { digest, manifest })
                            .await
                            .map_err(|e| format!("register image: {e}"))?;
                    }
                } else {
                    eprintln!(
                        "porche: tenant-plane: image dir {} not readable",
                        dir.display()
                    );
                }
            }
            crate::bind_and_await(
                "tenant-plane",
                addr,
                builder
                    .add_service(TenantPlaneServer::new(TenantPlaneService::new(store, tls)))
                    .serve(addr),
            )
            .await
        },
    )
}
