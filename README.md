# hoprd

Full HOPR node daemon and REST API. Runs a HOPR node that participates in the privacy-preserving messaging network and exposes a REST API for interaction.

## Quick Start

### Docker

```bash
docker run --rm -it \
  -v $(pwd)/hoprd-data:/app/hoprd-data \
  -p 9091:9091/udp \
  -p 3001:3001 \
  gcr.io/hoprassociation/hoprd:stable \
  --identity /app/hoprd-data/hopr.id \
  --data /app/hoprd-data \
  --password yourpassword \
  --apiPort 3001 \
  --apiToken yourtoken
```

### Binary

Download from [releases](https://github.com/hoprnet/hoprd/releases) or build from source:

```bash
nix build .#hoprd-candidate
./result/bin/hoprd --help
```

## Build

### Nix (recommended)

```bash
# Fast iterative build (opt-level 2, no LTO)
nix build .#hoprd-candidate

# Release build
nix build .#binary-hoprd

# Docker image
nix build .#docker-hoprd-x86_64-linux
```

### Cargo

```bash
# Debug build
nix develop -c cargo build

# Release build
cargo build --profile release
```

### Reproducible builds

The Linux release binaries are built to be reproducible: anyone who builds the same commit with Nix on a Linux machine of the same architecture gets byte-identical files. Nix makes this possible:

- `flake.lock` and `Cargo.lock` pin the Rust toolchain, every dependency, and the build tools.
- Each build runs in the Nix sandbox, with no network access and nothing from the host system. Nix enables the sandbox on Linux by default. If your Nix configuration sets `sandbox = false`, a build can use the network and host files, and its output may differ.
- The build writes a fixed path into the binary in place of the local build directory.

Each release tag points at the commit that CI built. The release uses the version in `Cargo.toml` as it is, so building the tag on the same architecture should give the same binary as the release.

To check a release binary yourself, build its tag on a machine of the release's architecture, then compare the hash with the `.sha256` file published with the release:

```bash
version=5.0.7        # the release to check
arch=x86_64-linux    # or aarch64-linux, on an aarch64-linux machine

git clone https://github.com/hoprnet/hoprd && cd hoprd
git checkout "v${version}"
nix build ".#binary-hoprd-${arch}"
nix build ".#binary-hoprd-${arch}" --rebuild
sha256sum result/bin/hoprd
curl -sL "https://github.com/hoprnet/hoprd/releases/download/v${version}/hoprd-${arch}.sha256"
```

The first `nix build` may download the result from a binary cache. `--rebuild` then builds `hoprd` again on your machine and fails if the two results differ, so the hash you compare comes from your own build. Its dependencies can still come from a binary cache. To compile everything from source, add `--option substitute false` to both commands. This takes much longer.

The output also contains `hoprd-cfg` and `hoprd-api-schema`, which are released the same way.

CI builds each architecture natively. On an `x86_64-linux` machine, `binary-hoprd-aarch64-linux` is a cross build, which gives a different binary from the release.

Builds with Cargo, the `hoprd-candidate` and development builds, and the macOS binaries are not part of this guarantee. The macOS binaries are code-signed.

## Configuration

Generate default config:

```bash
# Print default YAML config
cargo run --release -p hoprd --bin hoprd-cfg -- --default

# Validate existing config
cargo run --release -p hoprd --bin hoprd-cfg -- --validate /path/to/hoprd.yaml
```

Key config options:

| Option                       | Description                                                |
| ---------------------------- | ---------------------------------------------------------- |
| `host`                       | P2P listen address                                         |
| `apiPort`                    | REST API port (default 3001)                               |
| `apiToken`                   | Authentication token for REST API                          |
| `enableExplicitPathSessions` | Enables the deprecated explicit-path REST session endpoint |
| `identity`                   | Path to node identity file                                 |
| `data`                       | Data directory for node state                              |
| `password`                   | Identity file password                                     |
| `network`                    | Network to connect to (e.g. `dufour`)                      |

### Public IPv6 address

A node can listen on and announce one public IPv6 address. Bracket it on the command line and leave the brackets out in the config file:

```bash
hoprd --host '[2001:db8::1]:9091'   # or HOPRD_HOST='[2001:db8::1]:9091'
```

```yaml
hopr:
  host:
    address:
      IPv6: "2001:db8::1"
    port: 9091
```

- Only peers with IPv6 connectivity can reach a node that announces an IPv6 address.
- A domain is announced as `/dns4/` if it has an A record, otherwise as `/dns6/`. On an IPv6-only host, use the IPv6 address or an AAAA-only name.
- In a container, enable IPv6 and publish the P2P port on IPv6. An address not on a local interface makes the node listen on `[::]`.

## REST API

OpenAPI spec is generated at build time. Served at `http://localhost:3001/scalar` (Scalar UI) and `http://localhost:3001/swagger-ui` when the node is running.

## Development

```bash
# Enter dev shell
nix develop

# Unit tests
cargo nextest run --lib

# Integration tests (single-threaded — shared cluster resources)
cargo nextest run --test '*' -j 1

# Lints
nix run -L .#check
```

## Protocol contributions

Protocol libraries (`hopr-lib`, `hopr-transport-*`, `hopr-crypto-*`, etc.) live in [hoprnet/hoprnet](https://github.com/hoprnet/hoprnet). Submit protocol-level changes there.

## Local cluster

Spin up a multi-node HOPR network locally with `hoprd-localcluster`. See [`docs/localcluster/README.md`](docs/localcluster/README.md) for full setup instructions.

## Memory Profiling

`hoprd` supports detailed heap profiling using `jemalloc` and `jeprof`.

- **[General Profiling Guide](profiling/memory-profiling.md)**: How to build and run the profiling variants.
- **[VM Setup](profiling/profiling_vm.md)**: Setting up a Linux VM (OrbStack example) for profiling on macOS.
- **[VM Usage Helper](profiling/jeprof-vm-usage.md)**: Using the `jeprof-vm.sh` script to drive builds and analysis.
