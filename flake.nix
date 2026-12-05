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
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
      };
      toolchain = pkgs.rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" "clippy" "rustfmt" ];
        targets = [ "x86_64-unknown-linux-gnu" "aarch64-unknown-linux-musl" ];
      };
      aarch64Cc = pkgs.pkgsCross.aarch64-multiplatform-musl.stdenv.cc;
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          toolchain
          aarch64Cc
          pkgs.protobuf
          pkgs.cargo-nextest
          pkgs.cargo-deb
          pkgs.just
          pkgs.socat
          (pkgs.python3.withPackages (ps: [ ps.protobuf ps.meshtastic ps.cryptography ]))
        ];
        CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER = "${aarch64Cc}/bin/${aarch64Cc.targetPrefix}cc";
        CC_aarch64_unknown_linux_musl = "${aarch64Cc}/bin/${aarch64Cc.targetPrefix}cc";
        PROTOC = "${pkgs.protobuf}/bin/protoc";
      };
    };
}
