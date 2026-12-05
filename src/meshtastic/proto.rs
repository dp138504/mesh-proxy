//! The subset of meshtastic.MeshPacket that mesh-proxy needs, as a
//! hand-written prost message. Field numbers are from upstream
//! meshtastic/protobufs `mesh.proto`; unknown fields are ignored on decode.

/// `MeshPacket.TransportMechanism.TRANSPORT_MULTICAST_UDP`
pub const TRANSPORT_MULTICAST_UDP: i32 = 6;

#[derive(Clone, PartialEq, prost::Message)]
pub struct MeshPacket {
    #[prost(fixed32, tag = "1")]
    pub from: u32,
    #[prost(fixed32, tag = "2")]
    pub to: u32,
    /// Channel hash for encrypted packets (0 for PKI).
    #[prost(uint32, tag = "3")]
    pub channel: u32,
    #[prost(oneof = "PayloadVariant", tags = "4, 5")]
    pub payload_variant: Option<PayloadVariant>,
    #[prost(fixed32, tag = "6")]
    pub id: u32,
    #[prost(fixed32, optional, tag = "7")]
    pub rx_time: Option<u32>,
    #[prost(float, tag = "8")]
    pub rx_snr: f32,
    #[prost(uint32, tag = "9")]
    pub hop_limit: u32,
    #[prost(bool, tag = "10")]
    pub want_ack: bool,
    #[prost(int32, optional, tag = "12")]
    pub rx_rssi: Option<i32>,
    #[prost(bool, tag = "14")]
    pub via_mqtt: bool,
    #[prost(uint32, tag = "15")]
    pub hop_start: u32,
    #[prost(uint32, tag = "18")]
    pub next_hop: u32,
    #[prost(uint32, tag = "19")]
    pub relay_node: u32,
    #[prost(int32, tag = "21")]
    pub transport_mechanism: i32,
}

#[derive(Clone, PartialEq, prost::Oneof)]
pub enum PayloadVariant {
    /// A `Data` message; kept opaque (wire-compatible as bytes).
    #[prost(bytes = "vec", tag = "4")]
    Decoded(Vec<u8>),
    #[prost(bytes = "vec", tag = "5")]
    Encrypted(Vec<u8>),
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    // Vectors generated with the official python bindings (meshtastic.protobuf.mesh_pb2).
    const FULL: &str = "0d4d3c2b1a15ffffffff18082a0a0001020304050607080935b26bde0c450000c8404802500160d6ffffffffffffffff01780398014da80106";
    const DECODED: &str = "0d01000000150200000022060801120268693503000000";

    fn full() -> MeshPacket {
        MeshPacket {
            from: 0x1a2b_3c4d,
            to: 0xffff_ffff,
            channel: 0x08,
            payload_variant: Some(PayloadVariant::Encrypted((0..10).collect())),
            id: 0x0cde_6bb2,
            rx_time: None,
            rx_snr: 6.25,
            hop_limit: 2,
            want_ack: true,
            rx_rssi: Some(-42),
            via_mqtt: false,
            hop_start: 3,
            next_hop: 0,
            relay_node: 0x4d,
            transport_mechanism: TRANSPORT_MULTICAST_UDP,
        }
    }

    #[test]
    fn decodes_python_vector() {
        assert_eq!(MeshPacket::decode(unhex(FULL).as_slice()).unwrap(), full());
    }

    #[test]
    fn encodes_identically_to_python() {
        assert_eq!(full().encode_to_vec(), unhex(FULL));
    }

    #[test]
    fn decoded_variant_is_recognised() {
        let p = MeshPacket::decode(unhex(DECODED).as_slice()).unwrap();
        assert!(matches!(
            p.payload_variant,
            Some(PayloadVariant::Decoded(_))
        ));
        assert_eq!((p.from, p.to, p.id), (1, 2, 3));
    }
}
