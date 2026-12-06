//! porche-kms — KMS v0 (doc 16 §3.2).
//!
//! Envelope encryption (AES-256-GCM wrap of workload/volume DEKs — the KEK is
//! a 0600 file on the CP VM and never enters PostgreSQL, E-15),
//! trust-on-first-use enrollment (the dev CA — the KMS doubles as the
//! certificate authority in dev mode), and host-identity-bound unwrap (the
//! mTLS peer certificate IS the identity, SEC-24 shape).
//!
//! Slice 3.1 (this commit): the crate exists and re-exports the proto
//! contract the `porche kms` role serves. The envelope + enrollment internals
//! land in slice 3.2; the offline verification set (round-trip, wrong-host
//! unwrap refused, TOFU second-enroll refused) comes with them.

pub use porche_ctl::v1;
