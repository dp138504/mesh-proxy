{
  description = "mesh-proxy: share one SX1262 between meshtasticd and MeshCore";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = { self, nixpkgs, rust-overlay }:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # Development happens on x86_64; releases are static musl builds for
      # x86_64 and aarch64.
      devSystem = "x86_64-linux";
      devPkgs = import nixpkgs {
        system = devSystem;
        overlays = [ rust-overlay.overlays.default ];
      };
      toolchain = devPkgs.rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        targets = [ "x86_64-unknown-linux-gnu" "x86_64-unknown-linux-musl" "aarch64-unknown-linux-musl" ];
      };
      aarch64Cc = devPkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc;
      x86_64MuslCc = devPkgs.pkgsCross.musl64.stdenv.cc;
    in
    {
      packages = forAllSystems (pkgs: rec {
        mesh-proxy = pkgs.callPackage ./nix/package.nix { };
        default = mesh-proxy;
      });

      overlays.default = final: _prev: {
        mesh-proxy = final.callPackage ./nix/package.nix { };
      };

      nixosModules.default = import ./nix/module.nix self;
      nixosModules.mesh-proxy = self.nixosModules.default;

      checks = forAllSystems (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        module = import ./nix/module-check.nix { inherit self nixpkgs pkgs; };
      });

      devShells.${devSystem}.default = devPkgs.mkShell {
        packages = [
          toolchain
          aarch64Cc
          x86_64MuslCc
          devPkgs.protobuf
          devPkgs.cargo-nextest
          devPkgs.cargo-deb
          devPkgs.just
          devPkgs.socat
          (devPkgs.python3.withPackages (ps: [ ps.protobuf ps.meshtastic ps.cryptography ]))
        ];
        CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "${aarch64Cc}/bin/${aarch64Cc.targetPrefix}cc";
        CC_aarch64_unknown_linux_musl = "${aarch64Cc}/bin/${aarch64Cc.targetPrefix}cc";
        CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "${x86_64MuslCc}/bin/${x86_64MuslCc.targetPrefix}cc";
        CC_x86_64_unknown_linux_musl = "${x86_64MuslCc}/bin/${x86_64MuslCc.targetPrefix}cc";
        PROTOC = "${devPkgs.protobuf}/bin/protoc";
      };
    };
}
