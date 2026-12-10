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
