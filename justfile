target := "aarch64-unknown-linux-musl"
pi := env_var_or_default("PI_HOST", "meshpi")

build-pi:
    cargo build --release --target {{target}}

test:
    cargo test

# Build the arm64 .deb (target/debian/).
deb:
    cargo deb --target {{target}}

# Copy the binary to the Pi without installing it.
deploy: build-pi
    scp target/{{target}}/release/mesh-proxy {{pi}}:/tmp/mesh-proxy

# Build the .deb and install (or upgrade) it on the Pi.
install-pi: deb
    #!/bin/sh
    set -eu
    deb=$(ls -t target/debian/mesh-proxy_*_arm64.deb | head -1)
    scp -q "$deb" {{pi}}:/tmp/
    ssh {{pi}} "sudo DEBIAN_FRONTEND=noninteractive apt-get install -y --reinstall /tmp/$(basename "$deb")"

# Build release artifacts into dist/: a .deb and a tarball per architecture
# (static musl binaries for x86_64 and aarch64) plus SHA256SUMS.
dist:
    #!/usr/bin/env bash
    set -euo pipefail
    name=mesh-proxy
    version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -1)
    rm -rf dist && mkdir dist
    for triple in x86_64-unknown-linux-musl aarch64-unknown-linux-musl; do
        cargo deb --target "$triple" --output dist/
        stage=$(mktemp -d)
        dir="$name-$version-$triple"
        mkdir "$stage/$dir"
        cp "target/$triple/release/$name" LICENSE README.md "$name.toml.example" "$stage/$dir/"
        tar -C "$stage" --owner=0 --group=0 --numeric-owner -czf "dist/$dir.tar.gz" "$dir"
        rm -rf "$stage"
    done
    (cd dist && sha256sum -- * > SHA256SUMS)
    ls -l dist
