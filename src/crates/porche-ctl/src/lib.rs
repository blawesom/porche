//! porche-ctl — P0 control-plane contracts and shared plumbing (doc 16 §3.1).
//!
//! - [`v1`] — the generated proto contracts: the doc-09 frozen map (E-21) as
//!   gRPC services, the host-channel message types (doc 12 §6), the KMS v0
//!   interface. Method names are frozen; the porche-web `ConsoleApi` trait is
//!   the mirror the P1 adapter swaps under the UIs (doc 12 §9).
//! - [`mtls`] — the mTLS identity loading both sides of the channels use
//!   (the host dials out only, I-11; strong AuthN everywhere, Fig 12.3).
//!   The dev CA that ISSUES the certs is the KMS (slice 3.2).

pub mod admin_service;
pub mod common;
pub mod mtls;
pub mod store;
pub mod tenant_service;

pub mod v1 {
    tonic::include_proto!("porche.v1");
}

#[cfg(test)]
mod tests {
    use super::v1::host_to_plane::Msg as UpMsg;
    use super::v1::plane_to_host::Msg as DownMsg;
    use super::v1::{DesiredState, HostToPlane, Origin, PlaneToHost, WorkloadOrder};
    use prost::Message;

    // The order is the protocol's unit — it must round-trip the wire intact
    // (a dropped field here would be a silent resync divergence, doc 12 §6).
    #[test]
    fn workload_order_round_trips_the_wire() {
        let order = WorkloadOrder {
            tenant_id: "t0".into(),
            id: "w1".into(),
            image_digest: "sha256:ab".into(),
            command: "printf hi;exit 0".into(),
            vcpu: 1,
            ram_mib: 128,
            volume: None,
            ip6: "fd42:1:1::2".into(),
            gw6: "fd42:1:1::ff".into(),
            desired: i32::from(DesiredState::DesiredCreate),
            origin: i32::from(Origin::Tenant),
            order_id: "o-1".into(),
            revision: 7,
        };
        let bytes = order.encode_to_vec();
        let back = WorkloadOrder::decode(&bytes[..]).unwrap();
        assert_eq!(back, order);
    }

    #[test]
    fn channel_oneofs_carry_each_message_kind() {
        let up = HostToPlane {
            msg: Some(UpMsg::OrderAck(crate::v1::OrderAck {
                id: "w1".into(),
                order_id: "o-1".into(),
                revision: 7,
            })),
        };
        let down = PlaneToHost {
            msg: Some(DownMsg::Order(WorkloadOrder {
                id: "w1".into(),
                desired: DesiredState::DesiredAbsent as i32,
                ..Default::default()
            })),
        };
        let up_back = HostToPlane::decode(&up.encode_to_vec()[..]).unwrap();
        assert!(matches!(up_back.msg, Some(UpMsg::OrderAck(_))));
        let down_back = PlaneToHost::decode(&down.encode_to_vec()[..]).unwrap();
        assert!(matches!(down_back.msg, Some(DownMsg::Order(_))));
    }
}
