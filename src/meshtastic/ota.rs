//! Meshtastic over-the-air frame <-> MeshPacket.
//!
//! On air a frame is a 16-byte header followed by the encrypted payload
//! (firmware `RadioInterface.h` `PacketHeader`):
//! `to u32le, from u32le, id u32le, flags u8, channel u8, next_hop u8, relay_node u8`.

use anyhow::{bail, ensure, Result};

use super::proto::{MeshPacket, PayloadVariant};

pub const HEADER_LEN: usize = 16;
pub const MAX_FRAME: usize = 255;

const HOP_LIMIT_MASK: u8 = 0x07;
const WANT_ACK_MASK: u8 = 0x08;
const VIA_MQTT_MASK: u8 = 0x10;
const HOP_START_SHIFT: u8 = 5;

/// Header fields, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub to: u32,
    pub from: u32,
    pub id: u32,
    pub hop_limit: u8,
    pub want_ack: bool,
    pub via_mqtt: bool,
    pub hop_start: u8,
    pub channel: u8,
    pub next_hop: u8,
    pub relay_node: u8,
}

pub fn parse_header(frame: &[u8]) -> Result<Header> {
    ensure!(
        frame.len() >= HEADER_LEN,
        "frame of {} bytes is shorter than the header",
        frame.len()
    );
    let u32le = |i: usize| u32::from_le_bytes([frame[i], frame[i + 1], frame[i + 2], frame[i + 3]]);
    let flags = frame[12];
    Ok(Header {
        to: u32le(0),
        from: u32le(4),
        id: u32le(8),
        hop_limit: flags & HOP_LIMIT_MASK,
        want_ack: flags & WANT_ACK_MASK != 0,
        via_mqtt: flags & VIA_MQTT_MASK != 0,
        hop_start: flags >> HOP_START_SHIFT,
        channel: frame[13],
        next_hop: frame[14],
        relay_node: frame[15],
    })
}

/// Turn a received frame into the MeshPacket meshtasticd expects over UDP.
pub fn frame_to_packet(frame: &[u8], rx_snr: f32, rx_rssi: f32) -> Result<MeshPacket> {
    let h = parse_header(frame)?;
    ensure!(h.from != 0, "frame has sender 0");
    Ok(MeshPacket {
        from: h.from,
        to: h.to,
        channel: h.channel.into(),
        payload_variant: Some(PayloadVariant::Encrypted(frame[HEADER_LEN..].to_vec())),
        id: h.id,
        rx_time: None,
        rx_snr,
        hop_limit: h.hop_limit.into(),
        want_ack: h.want_ack,
        rx_rssi: Some(rx_rssi.round() as i32),
        via_mqtt: h.via_mqtt,
        hop_start: h.hop_start.into(),
        next_hop: h.next_hop.into(),
        relay_node: h.relay_node.into(),
        transport_mechanism: 0,
    })
}

/// Build the over-the-air frame for a packet meshtasticd wants sent.
pub fn packet_to_frame(p: &MeshPacket) -> Result<Vec<u8>> {
    let Some(PayloadVariant::Encrypted(payload)) = &p.payload_variant else {
        bail!("packet {:#010x} is not encrypted", p.id);
    };
    ensure!(p.from != 0, "packet has sender 0");
    ensure!(
        HEADER_LEN + payload.len() <= MAX_FRAME,
        "payload of {} bytes too long for one frame",
        payload.len()
    );
    let byte = |v: u32, what: &str| -> Result<u8> {
        u8::try_from(v).map_err(|_| anyhow::anyhow!("{what} {v} does not fit in a byte"))
    };
    ensure!(
        p.hop_limit <= 7 && p.hop_start <= 7,
        "hop_limit/hop_start must be <= 7"
    );
    let flags = p.hop_limit as u8
        | if p.want_ack { WANT_ACK_MASK } else { 0 }
        | if p.via_mqtt { VIA_MQTT_MASK } else { 0 }
        | ((p.hop_start as u8) << HOP_START_SHIFT);
    let mut f = Vec::with_capacity(HEADER_LEN + payload.len());
    f.extend_from_slice(&p.to.to_le_bytes());
    f.extend_from_slice(&p.from.to_le_bytes());
    f.extend_from_slice(&p.id.to_le_bytes());
    f.push(flags);
    f.push(byte(p.channel, "channel")?);
    f.push(byte(p.next_hop, "next_hop")?);
    f.push(byte(p.relay_node, "relay_node")?);
    f.extend_from_slice(payload);
    Ok(f)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame in the on-air format (made-up sender and payload).
    const CAPTURED: &str = "ffffffff4d3c2b1ab26bde0c6308004d0011223344556677";

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2 * 2)
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    #[test]
    fn parses_captured_header() {
        let h = parse_header(&unhex(CAPTURED)).unwrap();
        assert_eq!(h.to, 0xffff_ffff);
        assert_eq!(h.from, 0x1a2b_3c4d);
        assert_eq!(h.id, 0x0cde_6bb2);
        assert_eq!(
            (h.hop_limit, h.hop_start, h.want_ack, h.via_mqtt),
            (3, 3, false, false)
        );
        assert_eq!((h.channel, h.next_hop, h.relay_node), (0x08, 0x00, 0x4d));
    }

    #[test]
    fn round_trips_frame_through_packet() {
        let frame = unhex(CAPTURED);
        let p = frame_to_packet(&frame, 6.5, -26.0).unwrap();
        assert_eq!(p.rx_rssi, Some(-26));
        assert_eq!(packet_to_frame(&p).unwrap(), frame);
    }

    #[test]
    fn flag_bits_pack_correctly() {
        let mut p = frame_to_packet(&unhex(CAPTURED), 0.0, 0.0).unwrap();
        p.hop_limit = 5;
        p.hop_start = 7;
        p.want_ack = true;
        p.via_mqtt = true;
        // hop_start=7 | via_mqtt | want_ack | hop_limit=5
        assert_eq!(packet_to_frame(&p).unwrap()[12], 0b1111_1101);
    }

    #[test]
    fn rejects_bad_packets() {
        let mut p = frame_to_packet(&unhex(CAPTURED), 0.0, 0.0).unwrap();
        p.hop_limit = 8;
        assert!(packet_to_frame(&p).is_err());
        let mut p = frame_to_packet(&unhex(CAPTURED), 0.0, 0.0).unwrap();
        p.payload_variant = Some(PayloadVariant::Decoded(vec![1]));
        assert!(packet_to_frame(&p).is_err());
        let mut p = frame_to_packet(&unhex(CAPTURED), 0.0, 0.0).unwrap();
        p.payload_variant = Some(PayloadVariant::Encrypted(vec![0; 240]));
        assert!(packet_to_frame(&p).is_err());
        assert!(parse_header(&[0; 15]).is_err());
    }
}
