//! `porche` — one binary, role-selected at startup (I-13, doc 12 §3).
//!
//! P0 roles (doc 16): `host-agent` (the PoC — green since MS-1), and the
//! control-plane roles `tenant-plane` / `admin-plane` / `kms`, which serve
//! the doc-09 gRPC surface (porche-ctl). The tenant and admin roles host
//! their full 3.3/3.4 implementations (stores, host channels and UI over
//! gRPC); KMS stays unimplemented until its deferred slice 3.2.

use clap::{Parser, Subcommand};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "porche",
    version,
    about = "PORCHE — one binary, role-selected at startup (I-13); P0 roles: host-agent, tenant-plane, admin-plane, kms (doc 16)"
)]
struct Cli {
    #[command(subcommand)]
    role: Role,
}

#[derive(Subcommand)]
enum Role {
    /// Host-side agent: create/status/stop/wipe over the desired-state table.
    HostAgent(#[command(flatten)] porche_host::HostAgentArgs),
    /// Tenant plane: the tenant API + host channel B (doc 16 §3.3).
    TenantPlane(porche::PlaneArgs),
    /// Admin plane: host registry + channel A (doc 16 §3.4).
    AdminPlane(porche::PlaneArgs),
    /// KMS v0: enrollment + envelope, the dev CA (doc 16 §3.2).
    Kms(porche::PlaneArgs),
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match cli.role {
        Role::HostAgent(args) => porche_host::host_agent(&args),
        Role::TenantPlane(args) => porche::planes::tenant_plane::serve(args),
        Role::AdminPlane(args) => porche::planes::admin_plane::serve(args),
        Role::Kms(args) => porche::planes::kms_plane::serve(args),
    }
}
