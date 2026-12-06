//! Wire-level helpers shared by both planes.

use tonic::{Request, Status};

/// One subscribed HostChannel sender (kept in the plane's host→stream map).
pub type HostSender = tokio::sync::mpsc::Sender<Result<crate::v1::PlaneToHost, Status>>;

pub fn now_utc() -> String {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60
    )
}

/// Dev plaintext has no peer certificate, so the host-id header is its dev
/// stand-in. On mTLS it is ALWAYS ignored: the verified peer cert subject CN
/// is the only host identity (SEC-24). Header injection cannot change a
/// channel's host identity once --identity is enabled.
// tonic service methods still return Status; thinning this helper's signature
// only moves that required error to its two call sites.
#[allow(clippy::result_large_err)]
pub fn peer_host_id<T>(
    request: &Request<T>,
    tls_enabled: bool,
) -> Result<(String, String), Status> {
    if tls_enabled {
        let certs = request
            .peer_certs()
            .ok_or_else(|| Status::unauthenticated("mTLS peer certificate required"))?;
        let der = certs
            .first()
            .ok_or_else(|| Status::unauthenticated("mTLS peer certificate required"))?;
        let (_, cert) = x509_parser::parse_x509_certificate(der.as_ref())
            .map_err(|e| Status::unauthenticated(format!("peer certificate: {e}")))?;
        let id = cert
            .subject()
            .iter_common_name()
            .next()
            .and_then(|cn| cn.as_str().ok())
            .ok_or_else(|| Status::unauthenticated("host identity: peer certificate needs a CN"))?;
        let fingerprint = format!("sha256:{}", hex_digest(der.as_ref()));
        return Ok((id.to_string(), fingerprint));
    }
    let id = request.metadata().get("x-porche-host-id").ok_or_else(|| {
        Status::unauthenticated(
            "dev channel: x-porche-host-id metadata required (or configure mTLS)",
        )
    })?;
    let id = id
        .to_str()
        .map_err(|_| Status::unauthenticated("invalid x-porche-host-id"))?;
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
    {
        return Err(Status::unauthenticated("invalid host id"));
    }
    Ok((id.to_string(), "dev-plaintext".to_string()))
}

/// Certificate identity fingerprint helper (SHA-256, no C dependency).
fn hex_digest(der: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(der)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
