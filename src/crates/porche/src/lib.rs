//! porche — the P0 plane roles (doc 16).
//!
//! TenantPlane (3.3) and AdminPlane (3.4) serve their real TenantStore /
//! AdminStore-backed services over tonic. The KMS role remains a scaffold
//! until the deferred slice 3.2. `--database-url` selects Postgres; dev mode
//! uses the corresponding in-memory store.

pub mod planes;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;

/// Shared flags of a plane role.
#[derive(clap::Args, Clone, Debug)]
pub struct PlaneArgs {
    /// Listen address (hosts dial out only, I-11; the listener serves the
    /// host channels + the console adapter, bound per operator).
    #[arg(long)]
    pub listen: Option<SocketAddr>,
    /// mTLS identity dir (ca.pem / cert.pem / key.pem — porche-ctl::mtls).
    /// Plaintext without it (dev only — the channels are unauthenticated).
    #[arg(long)]
    pub identity: Option<PathBuf>,
    /// Postgres DSN for the plane's own database. Without it use the dev
    /// in-memory store (no external DB; process-lifetime persistence).
    #[arg(long, env = "PORCHE_DATABASE_URL")]
    pub database_url: Option<String>,
    /// Operator-placed image directory (digest dirs + manifest.txt) to
    /// register into the tenant plane. No host images are copied over gRPC.
    #[arg(long)]
    pub image_dir: Option<PathBuf>,
}

pub(crate) fn die(e: impl std::fmt::Display) -> ! {
    eprintln!("porche: {e}");
    std::process::exit(1)
}

/// Parse a role's flags into (addr, loaded identity).
pub(crate) fn resolve(
    role: &str,
    default: &str,
    args: &PlaneArgs,
) -> (SocketAddr, Option<porche_ctl::mtls::MtlsIdentity>) {
    let addr = args.listen.unwrap_or_else(|| {
        default
            .parse()
            .unwrap_or_else(|e| die(format!("{role}: bad default listen {default:?}: {e}")))
    });
    let identity = args.identity.as_ref().map(|dir| {
        porche_ctl::mtls::MtlsIdentity::load(dir)
            .unwrap_or_else(|e| die(format!("identity dir {}: {e}", dir.display())))
    });
    (addr, identity)
}

/// Run a role's serve loop on a fresh multi-thread runtime.
pub(crate) fn run<F, T>(role: &str, default: &str, args: PlaneArgs, serve: F) -> ExitCode
where
    F: FnOnce(SocketAddr, Option<porche_ctl::mtls::MtlsIdentity>) -> T,
    T: std::future::Future<Output = Result<(), String>>,
{
    let (addr, identity) = resolve(role, default, &args);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap_or_else(|e| die(format!("runtime: {e}")));
    match rt.block_on(serve(addr, identity)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("porche: {role}: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The serve loop shared by the plane roles: bind + (Ctrl-C | error).
/// Each role builds its own `tonic::transport::Server` — the concrete
/// service type carries the `add_service` bounds (tower's Service), which
/// the generic plumbing can't name.
pub(crate) async fn bind_and_await(
    role: &str,
    addr: SocketAddr,
    fut: impl std::future::Future<Output = Result<(), tonic::transport::Error>>,
) -> Result<(), String> {
    println!("porche: {role}: serving on {addr}");
    tokio::select! {
        r = fut => r.map_err(|e| e.to_string()),
        _ = tokio::signal::ctrl_c() => {
            println!("porche: {role}: shutting down");
            Ok(())
        }
    }
}

/// Configure a fresh tonic `Server` builder with the role's mTLS (or dev
/// plaintext).
pub(crate) fn tls_or_dev(
    role: &str,
    identity: Option<&porche_ctl::mtls::MtlsIdentity>,
) -> Result<tonic::transport::Server, String> {
    use tonic::transport::Server;
    let mut builder = Server::builder();
    match identity {
        Some(id) => {
            builder = builder
                .tls_config(id.server_tls())
                .map_err(|e| format!("tls config: {e}"))?
        }
        None => println!("porche: {role}: serving WITHOUT mTLS (dev only)"),
    }
    Ok(builder)
}
