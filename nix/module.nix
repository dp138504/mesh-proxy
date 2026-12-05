self:
{ config, lib, pkgs, ... }:

let
  cfg = config.services.mesh-proxy;
  toml = pkgs.formats.toml { };
  configFile =
    if cfg.configFile != null then
      cfg.configFile
    else if cfg.settings != { } then
      toml.generate "mesh-proxy.toml" cfg.settings
    else
      "${cfg.package}/share/mesh-proxy/mesh-proxy.toml.example";
in
{
  options.services.mesh-proxy = {
    enable = lib.mkEnableOption "mesh-proxy, which shares one SX1262 LoRa radio between meshtasticd and MeshCore";

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "mesh-proxy.packages.\${system}.default";
      description = "The mesh-proxy package to use.";
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      description = ''
        Contents of mesh-proxy.toml (see mesh-proxy.toml.example in the package).
        Left empty, the shipped example is used, which is set up for the
        MeshAdv-Pi E22-900M30S HAT with the US Meshtastic LongFast and MeshCore
        profiles and both bridges enabled.
      '';
      example = lib.literalExpression ''
        {
          radio = {
            tcxo_voltage = 1.8;
            tx_power_dbm = 22;
            tcxo_delay_us = 1000;
            pins = { cs = 21; irq = 16; busy = 20; reset = 18; txen = 13; rxen = 12; };
          };
          profiles.meshcore = {
            frequency_hz = 910525000; bandwidth_hz = 62500;
            spreading_factor = 7; coding_rate = 5; sync_word = 18; preamble_len = 32;
          };
          meshcore.profile = "meshcore";
        }
      '';
    };

    configFile = lib.mkOption {
      type = lib.types.nullOr lib.types.path;
      default = null;
      description = "Use this mesh-proxy.toml instead of `settings`.";
    };

    extraArgs = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "--no-tx" "--stats-secs" "60" ];
      description = "Extra arguments for `mesh-proxy serve`.";
    };

    logLevel = lib.mkOption {
      type = lib.types.str;
      default = "info";
      description = "RUST_LOG filter.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = cfg.settings == { } || cfg.configFile == null;
        message = "services.mesh-proxy: set either `settings` or `configFile`, not both.";
      }
    ];

    # The binary doubles as the diagnostics CLI (probe, listen, cad, rssi, ...).
    environment.systemPackages = [ cfg.package ];

    systemd.services.mesh-proxy = {
      description = "mesh-proxy: one SX1262 shared by meshtasticd and MeshCore";
      wantedBy = [ "multi-user.target" ];
      # The multicast join needs an interface; the KISS host needs our pty.
      wants = [ "network-online.target" ];
      after = [ "network-online.target" ];
      before = [ "meshtasticd.service" "openhop-repeater.service" ];
      environment.RUST_LOG = cfg.logLevel;
      serviceConfig = {
        # READY=1 is sent once the radio is up and the KISS link exists.
        Type = "notify";
        ExecStart = "${lib.getExe cfg.package} -c ${configFile} serve ${lib.escapeShellArgs cfg.extraArgs}";
        Restart = "on-failure";
        RestartSec = 3;
        TimeoutStopSec = 10;
        # Holds the pty link (/run/mesh-proxy/meshcore-kiss).
        RuntimeDirectory = "mesh-proxy";

        # Root is needed for /dev/spidev* and /dev/gpiochip*; keep the rest tight.
        NoNewPrivileges = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        PrivateTmp = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        ProtectHostname = true;
        RestrictAddressFamilies = [ "AF_INET" "AF_UNIX" ];
        RestrictNamespaces = true;
        LockPersonality = true;
        MemoryDenyWriteExecute = true;
        SystemCallArchitectures = "native";
      };
    };
  };
}
