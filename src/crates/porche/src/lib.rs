//! porche — the P0 plane roles (doc 16 §3.1 scaffold).
//!
//! The three plane roles serve their doc-09 gRPC surface over tonic. In this
//! slice every method answers `Unimplemented` (the honest scaffold: the
//! channels, the mTLS and the wire are real; the logic lands in 3.2-3.4).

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
    let addr = args
        .listen
        .unwrap_or_else(|| {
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
    println!("porche: {role}: serving on {addr} (doc 16 slice 3.1 scaffold)");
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
