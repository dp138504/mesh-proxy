{ lib, rustPlatform }:

let
  manifest = (lib.importTOML ../Cargo.toml).package;
in
rustPlatform.buildRustPackage {
  pname = manifest.name;
  inherit (manifest) version;

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      ../mesh-proxy.toml.example
    ];
  };

  cargoLock.lockFile = ../Cargo.lock;

  postInstall = ''
    install -Dm644 mesh-proxy.toml.example $out/share/mesh-proxy/mesh-proxy.toml.example
  '';

  meta = {
    description = manifest.description;
    license = lib.licenses.mit;
    mainProgram = "mesh-proxy";
    platforms = lib.platforms.linux;
  };
}
