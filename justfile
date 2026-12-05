target := "aarch64-unknown-linux-musl"
pi := env_var_or_default("PI_HOST", "meshpi")
stage := "/tmp/mesh-proxy-install"

build-pi:
    cargo build --release --target {{target}}

test:
    cargo test

# Copy the binary to the Pi without installing it.
deploy: build-pi
    scp target/{{target}}/release/mesh-proxy {{pi}}:/tmp/mesh-proxy

# Install the binary, config and systemd units; pass --enable to start them.
install-pi *args: build-pi
    ssh {{pi}} 'rm -rf {{stage}} && mkdir -p {{stage}}'
    scp -rq target/{{target}}/release/mesh-proxy mesh-proxy.toml.example deploy {{pi}}:{{stage}}/
    ssh {{pi}} 'sudo sh {{stage}}/deploy/install.sh {{args}}'
