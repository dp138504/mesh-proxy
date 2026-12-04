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
