#!/usr/bin/env python3
"""Spike: verify meshtasticd's UDP mesh-over-LAN path for mesh-proxy.

  listen            print every MeshPacket seen on 224.0.0.69:4403
  inject [--from N] send an encrypted LongFast text from a fake node, then
                    watch for meshtasticd relaying it (hop_limit-1)
"""
import argparse
import os
import socket
import struct
import time

from cryptography.hazmat.primitives.ciphers import Cipher, algorithms, modes
from meshtastic.protobuf import mesh_pb2, portnums_pb2

GROUP, PORT = "224.0.0.69", 4403
DEFAULT_KEY = bytes.fromhex("d4f1bb3a20290759f0bcffabcf4e6901")  # PSK "AQ=="


def xor_hash(b: bytes) -> int:
    h = 0
    for x in b:
        h ^= x
    return h


def channel_hash(name: str, key: bytes) -> int:
    return xor_hash(name.encode()) ^ xor_hash(key)


def crypt(key: bytes, sender: int, pkt_id: int, data: bytes) -> bytes:
    nonce = struct.pack("<QI", pkt_id, sender) + b"\x00" * 4
    c = Cipher(algorithms.AES(key), modes.CTR(nonce)).encryptor()
    return c.update(data) + c.finalize()


def open_socket() -> socket.socket:
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM, socket.IPPROTO_UDP)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEPORT, 1)
    s.bind(("", PORT))
    mreq = struct.pack("4s4s", socket.inet_aton(GROUP), socket.inet_aton("0.0.0.0"))
    s.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, mreq)
    s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_LOOP, 1)
    s.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 1)
    return s


def describe(mp: mesh_pb2.MeshPacket) -> str:
    kind = mp.WhichOneof("payload_variant")
    text = ""
    if kind == "encrypted" and mp.channel == channel_hash("LongFast", DEFAULT_KEY):
        try:
            d = mesh_pb2.Data()
            d.ParseFromString(crypt(DEFAULT_KEY, getattr(mp, "from"), mp.id, mp.encrypted))
            text = f" port={portnums_pb2.PortNum.Name(d.portnum)}"
            if d.portnum == portnums_pb2.TEXT_MESSAGE_APP:
                text += f" text={d.payload!r}"
        except Exception as e:  # noqa: BLE001
            text = f" (decrypt failed: {e})"
    return (
        f"from=!{getattr(mp, 'from'):08x} to=!{mp.to:08x} id={mp.id:#010x} "
        f"hop_limit={mp.hop_limit} hop_start={mp.hop_start} want_ack={mp.want_ack} "
        f"ch={mp.channel:#04x} next_hop={mp.next_hop:#04x} relay={mp.relay_node:#04x} "
        f"transport={mp.transport_mechanism} variant={kind} len={len(mp.encrypted)}{text}"
    )


def recv_loop(s: socket.socket, seconds: float | None, match=None):
    end = None if seconds is None else time.time() + seconds
    hits = []
    while end is None or time.time() < end:
        s.settimeout(None if end is None else max(0.05, end - time.time()))
        try:
            data, addr = s.recvfrom(2048)
        except socket.timeout:
            break
        mp = mesh_pb2.MeshPacket()
        try:
            mp.ParseFromString(data)
        except Exception:  # noqa: BLE001
            print(f"{addr[0]}: undecodable {len(data)} bytes")
            continue
        print(f"{time.strftime('%H:%M:%S')} {addr[0]}: {describe(mp)}")
        if match and match(mp, data):
            hits.append(mp)
    return hits


def cmd_inject(args):
    s = open_socket()
    sender = args.sender
    pkt_id = int.from_bytes(os.urandom(4), "little") or 1
    d = mesh_pb2.Data(portnum=portnums_pb2.TEXT_MESSAGE_APP, payload=args.text.encode())
    mp = mesh_pb2.MeshPacket()
    setattr(mp, "from", sender)
    mp.to = 0xFFFFFFFF
    mp.id = pkt_id
    mp.hop_limit = 3
    mp.hop_start = 3
    mp.channel = channel_hash("LongFast", DEFAULT_KEY)
    mp.relay_node = sender & 0xFF
    mp.encrypted = crypt(DEFAULT_KEY, sender, pkt_id, d.SerializeToString())
    raw = mp.SerializeToString()
    print(f"injecting: {describe(mp)}")
    s.sendto(raw, (GROUP, PORT))

    def is_relay(p, data):
        return getattr(p, "from") == sender and p.id == pkt_id and data != raw

    hits = recv_loop(s, args.wait, is_relay)
    if hits:
        print(f"\nRESULT: relay seen ({len(hits)}x): {describe(hits[0])}")
    else:
        print("\nRESULT: no relay seen")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("listen")
    inj = sub.add_parser("inject")
    inj.add_argument("--from", dest="sender", type=lambda v: int(v, 0), default=0x1234ABCD)
    inj.add_argument("--text", default="mesh-proxy spike")
    inj.add_argument("--wait", type=float, default=15.0)
    args = ap.parse_args()
    if args.cmd == "listen":
        recv_loop(open_socket(), None)
    else:
        cmd_inject(args)


if __name__ == "__main__":
    main()
