# Evaluate a NixOS system with the module enabled and check the unit it
# generates, both with the shipped default config and with Nix settings.
{ self, nixpkgs, pkgs }:

let
  unitFor = serviceCfg:
    (nixpkgs.lib.nixosSystem {
      modules = [
        self.nixosModules.default
        {
          nixpkgs.hostPlatform = pkgs.stdenv.hostPlatform.system;
          boot.isContainer = true;
          system.stateVersion = "25.11";
          services.mesh-proxy = { enable = true; } // serviceCfg;
        }
      ];
    }).config.systemd.units."mesh-proxy.service".unit;

  default = unitFor { extraArgs = [ "--no-tx" ]; };
  custom = unitFor {
    settings = {
      radio = {
        tcxo_voltage = 1.8;
        tcxo_delay_us = 1000;
        pins = { cs = 21; irq = 16; busy = 20; reset = 18; txen = 13; rxen = 12; };
      };
      profiles.meshcore = {
        frequency_hz = 910525000;
        bandwidth_hz = 62500;
        spreading_factor = 7;
        coding_rate = 5;
        sync_word = 18;
        preamble_len = 32;
      };
      meshcore.profile = "meshcore";
    };
  };
  exe = pkgs.lib.getExe self.packages.${pkgs.stdenv.hostPlatform.system}.default;
in
pkgs.runCommand "mesh-proxy-module-check" { } ''
  set -eu
  configOf() { sed -n 's/^ExecStart=.* -c \([^ ]*\) serve.*/\1/p' "$1"; }

  u=${default}/mesh-proxy.service
  grep -qx 'Type=notify' $u
  grep -qx 'RuntimeDirectory=mesh-proxy' $u
  grep -q '^Before=.*meshtasticd.service' $u
  grep -q '^ExecStart=.*/bin/mesh-proxy -c .*/share/mesh-proxy/mesh-proxy.toml.example serve --no-tx' $u
  ${exe} -c "$(configOf $u)" check

  c=${custom}/mesh-proxy.service
  ${exe} -c "$(configOf $c)" check | tee result
  grep -q 'meshcore (meshcore' result
  touch $out
''
