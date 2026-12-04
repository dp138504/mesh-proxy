# Spike: meshtasticd UDP mesh-over-LAN

Date: 2026-12-04 · meshtasticd: `meshtastic/meshtasticd:latest` (docker, `-s` sim radio)
Tools: `tools/udp_spike.py`, `tools/spike_netns.sh`

## Verdict: the UDP path works for mesh-proxy

| Test | Result |
|---|---|
| Locally originated text appears on 224.0.0.69:4403 | ✅ encrypted `MeshPacket`, decrypts with default LongFast key |
| Packet injected from a fake node is relayed back over UDP | ✅ hop_limit 3→2, `relay_node` = meshtasticd's last byte, sent immediately |
| Packet injected with meshtasticd's own `from` | ❌ dropped: `UDP packet with spoofed local from=…` |

## Findings that shape the proxy

1. **Wire format.** Each datagram is a pb `MeshPacket` with the `encrypted` variant. Field values
   match the OTA header (`channel` = hash, e.g. LongFast = `0x08`). Converting to and from the 16-byte
   OTA header loses nothing.
2. **Relays vs. originated.** Relays keep `transport_mechanism = 6` (MULTICAST_UDP). Packets meshtasticd
   originates have `0`. The proxy can use this to decide which TX contention delay to apply.
3. **Relays leave immediately.** meshtasticd applies no LoRa contention delay before sending over UDP,
   so the proxy must add the SNR-weighted delay itself (Phase 3 `relay.rs`).
4. **No implicit ACK for meshtasticd's own broadcasts.** A neighbour's rebroadcast of our own packet has
   `from` = us, and meshtasticd drops it on UDP. Phone-sent broadcasts with `want_ack` will therefore
   always be retransmitted (seen: 3 sends ~7 s apart). Mitigation: the proxy remembers `(from,id)` for
   our own packets. Once it hears a neighbour relay one, it suppresses further retransmissions of that
   `(from,id)` from meshtasticd. That is exactly what the firmware would have done.
5. **The proxy sees its own injections.** The proxy's socket receives a looped-back copy of each packet
   it injects. Drop exact byte matches of recently sent datagrams.
6. **Multicast is fragile on the host.** On the NixOS dev box, the firewall drops looped-back multicast
   to UDP 4403, and `lo` has no MULTICAST flag. In a docker bridge namespace it works perfectly. On the
   Pi, either:
   - run without a firewall on 4403 (Raspberry Pi OS default), or
   - put meshtasticd and mesh-proxy in a shared network namespace (preferred: it also keeps packets off
     the LAN, where any host could inject).
   meshtasticd's portduino `AsyncUDP` swallows socket and send errors (see `framework-portduino`
   `cores/portduino/AsyncUDP.cpp`), so "Broadcasting packet over UDP" in its log does **not** prove
   anything was sent.
7. The UDP listener only starts at boot. Enabling `network.enabled_protocols` needs a restart.
