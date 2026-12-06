# mesh-proxy

Share one SX1262 LoRa radio between **meshtasticd** (Meshtastic) and
**openhop_repeater** (MeshCore) on a Raspberry Pi.

Only one process can drive the radio, so mesh-proxy owns it and hands each
packet to the right daemon:

```
            SPI + GPIO
SX1262 <───────────────> mesh-proxy ── CAD scan: Meshtastic LongFast ⇄ MeshCore
                           │                     │
         UDP multicast     │                     │  KISS modem on a pty
         224.0.0.69:4403   ▼                     ▼  /run/mesh-proxy/meshcore-kiss
                      meshtasticd          openhop_repeater
                   (Lora: Module: sim)    (radio_type: kiss)
```

- **One radio, two channels.** Both meshes keep their stock public settings.
  mesh-proxy alternates channel activity detection (CAD) between the two
  profiles (about 34 ms per pass, much shorter than either preamble). It
  receives on whichever channel lights up. The profile identifies the
  protocol, so packets are never parsed to classify them.
- **meshtasticd** runs with a simulated radio and exchanges encrypted packets
  over its UDP "mesh over LAN" multicast. mesh-proxy never needs channel keys.
  It adds the firmware's SNR-weighted contention delay before relaying and
  cancels a relay if another node gets there first.
- **openhop_repeater** sees a MeshCore KISS serial modem. It is the same
  protocol as MeshCore's `kiss_modem` firmware, served on a pty.

**Expected cost:** while the radio is receiving a packet on one channel, it
can't hear the other. A MeshCore packet that starts during a LongFast
transmission (up to about 1.5 s) is lost, and the other way round. In testing,
about 1 packet in 6 was lost when both meshes were busy at once.

## Hardware

Tested on a Raspberry Pi 5 with the MeshAdv-Pi HAT (Ebyte E22-900M30S).
Pins and TCXO settings in `mesh-proxy.toml.example` match that HAT; change
`[radio]` for other SX1262 boards. SPI must be enabled (`dtparam=spi=on`).

**TX power:** the E22-900M30S has an external PA, so `tx_power_dbm = 22`
gives about 30 dBm (1 W) at the antenna. Make sure that, plus antenna gain, is
legal where you are.

## Build

Development happens in the Nix dev shell on x86_64. The output is a static
aarch64 binary.

```sh
nix develop
just test          # unit tests (no hardware needed)
just deb           # target/debian/mesh-proxy_<ver>_arm64.deb
```

## Install

Each [release](https://github.com/dp138504/mesh-proxy/releases) has `.deb`
packages and static binaries for arm64 and amd64, plus `SHA256SUMS`:

```sh
curl -LO https://github.com/dp138504/mesh-proxy/releases/download/vX.Y.Z/mesh-proxy_X.Y.Z-1_arm64.deb
sudo apt install ./mesh-proxy_X.Y.Z-1_arm64.deb
```

Or build and install from source:

```sh
PI_HOST=pi@raspberrypi just install-pi    # or: scp the .deb and `sudo apt install ./mesh-proxy_*.deb`
```

The package installs:

| Path | What |
|---|---|
| `/usr/bin/mesh-proxy` | the binary |
| `/etc/mesh-proxy/mesh-proxy.toml` | config (a conffile: your edits survive upgrades) |
| `mesh-proxy.service` | enabled and started on install, restarted on upgrade |
| `meshtasticd.service.d/`, `openhop-repeater.service.d/` | drop-ins that order those daemons after the proxy (harmless if a daemon isn't installed) |
| `/usr/share/doc/mesh-proxy/examples/` | the daemon config snippets below |

`mesh-proxy.service` uses `Type=notify`. It reports ready once the radio is
up and the KISS pty exists, so the daemons never start before it.

### meshtasticd

1. Give meshtasticd a simulated radio. Move any hardware LoRa file (for example
   `lora-MeshAdv-900M30S.yaml`) out of `/etc/meshtasticd/config.d/` and
   install the example:
   ```sh
   sudo cp /usr/share/doc/mesh-proxy/examples/meshtasticd-mesh-proxy-sim.yaml \
       /etc/meshtasticd/config.d/mesh-proxy-sim.yaml
   ```
2. Enable UDP once, then restart:
   ```sh
   meshtastic --host localhost --set network.enabled_protocols 1
   sudo systemctl restart meshtasticd
   ```

Set `[meshtastic] allowed_sources = ["127.0.0.1"]` if other hosts on your LAN
also run UDP-enabled Meshtastic nodes. Otherwise their traffic is relayed onto
the air too.

### openhop_repeater

Merge `/usr/share/doc/mesh-proxy/examples/openhop-config-kiss.yaml` into
`/etc/openhop_repeater/config.yaml`. It sets `radio_type: kiss`, sets
`kiss.port` to the pty link, and gives radio values matching
`[profiles.meshcore]`. openhop's installer runs it as user `repeater` in
`dialout`; the pty is created `root:dialout 0660` (`[meshcore] group/mode`).

If mesh-proxy restarts, openhop keeps running. Its KISS wrapper reconnects to
the new pty within seconds.

## NixOS

The flake provides `packages.{x86_64,aarch64}-linux.default`,
`overlays.default` and `nixosModules.default`:

```nix
{
  inputs.mesh-proxy.url = "github:dp138504/mesh-proxy";

  outputs = { nixpkgs, mesh-proxy, ... }: {
    nixosConfigurations.meshpi = nixpkgs.lib.nixosSystem {
      system = "aarch64-linux";
      modules = [
        mesh-proxy.nixosModules.default
        {
          services.mesh-proxy.enable = true;
          # Optional: `settings = { ... }` (mesh-proxy.toml as Nix) or
          # `configFile = ./mesh-proxy.toml`; the default is the shipped
          # MeshAdv-Pi config. `extraArgs = [ "--no-tx" ];` for a dry run.
        }
      ];
    };
  };
}
```

The module installs the same hardened `Type=notify` service as the .deb,
ordered before `meshtasticd.service` and `openhop-repeater.service`, and puts
the `mesh-proxy` CLI on the PATH. Run `mesh-proxy -c <file> check` to validate
a config without touching the radio. The NixOS host itself still needs SPI
enabled and access to the GPIO controller (Pi device tree settings). For
meshtasticd, nixpkgs has a `meshtasticd` package; give it a `Module: sim`
config as described above.

`nix flake check` builds the package with its tests and checks the
module-generated unit for both the default config and Nix `settings`.

## Configuration

See `mesh-proxy.toml.example`. Remove `[meshtastic]` or `[meshcore]` to run
only one bridge. The `[profiles.*]` tables are the radio settings for each
mesh. The defaults are US Meshtastic LongFast (906.875 MHz) and the US MeshCore
recommended settings (910.525 MHz, 62.5 kHz, SF7). Settings the host asks for
over KISS (`SetRadio`, `SetTxPower`) are logged but never override the config,
because the radio is shared.

## Diagnostics

Stop the service first (`sudo systemctl stop mesh-proxy`). Each of these takes
the radio:

| Command | Use |
|---|---|
| `mesh-proxy probe` | check SPI/GPIO wiring and chip status |
| `mesh-proxy listen -p meshcore` | continuous RX on one profile, print frames |
| `mesh-proxy cad -p meshtastic` | CAD hit and false-positive rates |
| `mesh-proxy run` | the scan scheduler over both profiles, printing frames |
| `mesh-proxy rssi --sweep 902,928,0.25` | spectrum sweep for interference |
| `mesh-proxy serve --no-tx` | full proxy, logging what it would transmit |

`journalctl -u mesh-proxy` shows each packet's direction, plus scheduler stats
every 5 minutes (CAD hits, false positives, CRC errors, noise floor).

Hardware measurements behind the defaults are in `docs/hw-measurements.md`.

## Releasing

CI (`.github/workflows/ci.yml`) runs `nix flake check`, fmt, clippy and
`just dist` on every push and pull request. To release:

1. Bump `version` in `Cargo.toml` (and `Cargo.lock` with `cargo check`), then merge.
2. `git tag vX.Y.Z && git push origin vX.Y.Z`

The release workflow checks the tag matches `Cargo.toml`, runs the checks,
builds the `.deb`s and tarballs with `just dist`, and publishes the GitHub
Release with generated notes.
