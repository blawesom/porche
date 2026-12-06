//! mTLS identity loading — the shared plumbing of the two host channels and
//! the plane APIs (doc 16 §3.1; Fig 12.3: strong AuthN everywhere, no
//! "internal network" exception).
//!
//! One directory per side:
//!
//! ```text
//! <dir>/ca.pem    — the CA that verifies the peer
//! <dir>/cert.pem  — this side's identity certificate (PEM)
//! <dir>/key.pem   — this side's private key (PEM)
//! ```
//!
//! The dev CA that ISSUES these (host enrollment, slice 3.2) is the KMS; this
//! module only loads and hands the material to tonic.

use std::path::Path;
use tonic::transport::{
    channel::ClientTlsConfig, server::ServerTlsConfig, Certificate, Identity,
};

/// The loaded identity of one side of an mTLS channel.
#[derive(Debug)]
pub struct MtlsIdentity {
    pub ca_pem: Vec<u8>,
    pub cert_pem: Vec<u8>,
    pub key_pem: Vec<u8>,
}

impl MtlsIdentity {
    /// Load `ca.pem`, `cert.pem`, `key.pem` from `dir`.
    pub fn load(dir: &Path) -> std::io::Result<Self> {
        Ok(Self {
            ca_pem: std::fs::read(dir.join("ca.pem"))?,
            cert_pem: std::fs::read(dir.join("cert.pem"))?,
            key_pem: std::fs::read(dir.join("key.pem"))?,
        })
    }

    /// This side's identity (cert + key) for either role.
    pub fn identity(&self) -> Identity {
        Identity::from_pem(&self.cert_pem, &self.key_pem)
    }

    /// The CA that verifies the peer.
    pub fn ca(&self) -> Certificate {
        Certificate::from_pem(&self.ca_pem)
    }

    /// Client side (the host): present our identity, verify the plane
    /// against the CA.
    pub fn client_tls(&self) -> ClientTlsConfig {
        ClientTlsConfig::new()
            .identity(self.identity())
            .ca_certificate(self.ca())
    }

    /// Server side (a plane): present our identity and require the host's
    /// (mutual TLS — the host cert IS the host identity, Fig 12.3).
    pub fn server_tls(&self) -> ServerTlsConfig {
        ServerTlsConfig::new()
            .identity(self.identity())
            .client_ca_root(self.ca())
    }
}

#[cfg(test)]
mod tests {
    use super::MtlsIdentity;
    use rcgen::{BasicConstraints, CertificateParams, IsCa, KeyPair};

    /// Write a throwaway CA + leaf into a unique dir (the tests are the dev-CA
    /// stand-in until slice 3.2's KMS issues for real).
    fn temp_identity(name: &str) -> (super::tempfile_dir::Dir, rcgen::Certificate) {
        let dir = super::tempfile_dir::new(name);
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(vec!["porche-dev-ca".to_string()]).unwrap();
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = ca_params.self_signed(&ca_key).unwrap();

        let leaf_key = KeyPair::generate().unwrap();
        let leaf_params = CertificateParams::new(vec![name.to_string()]).unwrap();
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();

        std::fs::write(dir.path().join("ca.pem"), ca.pem()).unwrap();
        std::fs::write(dir.path().join("cert.pem"), leaf.pem()).unwrap();
        std::fs::write(dir.path().join("key.pem"), leaf_key.serialize_pem()).unwrap();
        (dir, leaf)
    }

    #[test]
    fn loads_a_ca_signed_identity_and_builds_both_sides() {
        let (dir, _leaf) = temp_identity("host-1");
        let id = MtlsIdentity::load(dir.path()).unwrap();
        // Both tonic configs build without error — the PEM material is
        // structurally valid (rustls parses it at config time).
        let _client = id.client_tls();
        let _server = id.server_tls();
        assert!(!id.ca_pem.is_empty());
    }

    #[test]
    fn missing_file_is_an_io_error() {
        let dir = super::tempfile_dir::new("host-missing");
        assert!(MtlsIdentity::load(dir.path()).is_err());
    }
}

/// Tiny unique temp dir (no dev-dependency on tempfile for this).
#[cfg(test)]
mod tempfile_dir {
    use std::path::{Path, PathBuf};

    pub struct Dir(PathBuf);

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn new(name: &str) -> Dir {
        let p = std::env::temp_dir().join(format!(
            "porche-ctl-{}-{}-{}",
            name,
            std::process::id(),
            &std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&p).unwrap();
        Dir(p)
    }

    impl Dir {
        pub fn path(&self) -> &Path {
            &self.0
        }
    }
}
