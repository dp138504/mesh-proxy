# Hardware measurements: MeshAdv-Pi E22-900M30S on Raspberry Pi 5

Date: 2026-12-04 · mesh-proxy `phase-1-driver` · SPI 8 MHz, software CS on GPIO21

## Bring-up

- `probe`: status `0xa2`, STDBY_RC, sync register `1424`, no device errors.
- Meshtastic LongFast (906.875 MHz, 250 kHz, SF11, sync 0x2B): frames decoded with `crc=ok`
  at −34 to −39 dBm, SNR +6 dB.
- MeshCore US (910.525 MHz, 62.5 kHz, SF7, CR5, sync 0x12, preamble 32): group text and adverts
  decoded with `crc=ok` at −21 to −25 dBm, SNR +12 dB, both in continuous RX and via CAD.
- TX: 4-byte frame on the MeshCore profile gave `TX_DONE` after 113 ms (predicted ≈111 ms).

## CAD timing (2 symbols, from CAD start to CAD_DONE)

| Profile | Symbol | TCXO delay 5 ms | TCXO delay 1 ms |
|---|---|---|---|
| Meshtastic SF11/250k | 8.19 ms | 27.9 ms | 23.9 ms |
| MeshCore SF7/62.5k | 2.05 ms | 10.5 ms | 6.5 ms |

After CAD the chip returns to STDBY_RC (TCXO off), so every CAD pays the TCXO delay. At 1 ms no
CAD failed. One pass over both profiles is about **30 ms**:

| Preamble | Duration | Detection chances per preamble |
|---|---|---|
| MeshCore, 32 symbols | 65 ms | about 2 |
| Meshtastic, 16 symbols | 131 ms | about 4 |

## False positives (idle, 2-symbol CAD, AN1200.48 det_peak, det_min 10)

| Profile | det_peak | Hits / 10 s | Cost of each | Airtime |
|---|---|---|---|---|
| Meshtastic | 25 | 8–14 | ~70 ms (8-symbol RX window) | ~7% |
| MeshCore | 22 | 1–5 | ~18 ms | <1% |

The RX window after a hit is enough: every real-packet hit went straight to
PREAMBLE → HEADER_VALID → RX_DONE.

## Gotchas found

- Only route operation-ending IRQs to DIO1. Preamble and header-valid IRQs on DIO1 cut
  single-shot RX short.
- Retune from STDBY_XOSC. From STDBY_RC, RX only starts after the TCXO delay.
- Instantaneous RSSI needs ~10 ms after an RX start to settle.
- A MeshCore companion (RAK4631) only applied changed radio settings after a power cycle.

## Phase 2: CAD scheduler on both profiles

`mesh-proxy run` (MeshCore + Meshtastic, det_peak 26 for SF11), 2026-12-04:

- 33–35 ms per pass, zero CAD errors and zero stuck RX in more than 5 minutes.
- Live traffic over 2.5 min:
  - MeshCore: 5 of 6 frames received (3 group text, 2 adverts). The missed one left no
    CRC or header error, consistent with overlapping a LongFast frame.
  - Meshtastic: 4 messages received, plus 1 implicit-ACK retransmission by the sender.
- Meshtastic false positives at det_peak 26: about 5 per 10 s (~3.5% airtime), but the rate
  varies a lot between runs. det_peak 25 gave up to 20 per 10 s.
- Preamble time including sync symbols is longer than the bare preamble: LongFast 166 ms,
  MeshCore 74 ms. Both comfortably exceed the pass time.

## Phase 3: meshtasticd bridge

`mesh-proxy serve` with meshtasticd on the same Pi (`Lora: Module: sim`, UDP enabled), 2026-12-05:

- Air to meshtasticd: meshtasticd decrypted on-air packets and relayed them back out through
  the proxy (hop 0/3 relay after a 449 ms contention delay).
- meshtasticd to air: a CLI text (764 ms airtime) reached a separate handheld node.
- Neighbours rebroadcast frames we transmitted (hop 2→1 and 5→4), so transmit reaches the mesh.
- 11 transmissions in 4 minutes, all after a 28–197 ms contention delay, none failed.
- meshtasticd also emits MQTT-downlink packets with transport 0, so the local node number is
  learned only from fresh originals (hop_limit == hop_start, relay_node == from's low byte).
- Without an implicit ACK, meshtasticd retransmits its own broadcast up to 3 times. That
  matches firmware behaviour.

## Phase 4: MeshCore KISS modem

`mesh-proxy serve` with openhop_repeater 1.1.3 (`radio_type: kiss`, port = the pty link) on the
same Pi, both bridges active, 2026-12-05:

- Handshake: connect, SetRadio (matched the profile), version, device name and every getter
  answered in 1.25 s. GetIdentity returns UnknownCmd, which the wrapper tolerates.
- With `--no-tx`: 5 of 5 frames from a companion reached the repeater (3 group texts,
  a zero-hop advert and a flood advert). It repeated the floods and not the zero-hop advert.
- With TX on: 2 group texts and 2 flood adverts were received and repeated over the air
  0.2–1.4 s later (214–459 ms airtime). The companion showed "heard 1 repeat".
- One earlier flood advert was not heard at all, consistent with overlapping a LongFast frame.
- Noise floor reads about −81 dBm (MeshCore) and −76 dBm (LongFast). `rssi` agrees, so the
  reading reflects the local RF and front-end gain, not the sampling.
- The pty is created by root (serve runs under sudo), so the host must run as root or be
  given access. Packaging needs to handle this.

## Phase 5: packaging and boot

Installed from the .deb on the Pi 5, 2026-12-05:

- Cold boot: mesh-proxy reaches READY (`Type=notify`) 66 ms after starting, then
  meshtasticd starts after it. There were no restarts, and the pty came up `root:dialout 0660`.
- Kernel 6.12.115 numbers the RP1 GPIO controller `gpiochip15` (with no `gpiochip0`).
  rppal 0.22.1, which is archived, stops at the first missing `/dev/gpiochipN`, so GPIO now goes
  through gpiocdev, which finds the chip by label. Pass time is unchanged (34.3 ms), with 0 CAD
  errors in the first 5 minutes after boot.
- openhop_repeater running as an ordinary user in `dialout` reconnects to the new pty after
  `systemctl restart mesh-proxy` (about 2 s), after a SIGKILL plus systemd restart (about 9 s),
  and after a package upgrade. With `BindsTo=` it was left stopped after a crash, so the
  drop-in uses `Wants=` + `After=`.
