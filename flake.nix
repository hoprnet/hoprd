{
  description = "hoprd — HOPR node daemon and REST API";

  inputs = {
    flake-utils.url = "github:numtide/flake-utils";
    flake-parts.url = "github:hercules-ci/flake-parts";
    # nix-lib is the anchor for the heavy pins: nixpkgs, nixpkgs-unstable, rust-overlay and crane
    # come from its lock, so every hoprnet flake on the same nix-lib release evaluates against the
    # same revisions and shares one set of store paths. To bump them, point nix-lib.url at the new
    # release tag, then run `nix flake update nix-lib`.
    nix-lib.url = "github:hoprnet/nix-lib/v2.2.8";
    nixpkgs.follows = "nix-lib/nixpkgs";
    nixpkgs-unstable.follows = "nix-lib/nixpkgs-unstable";
    rust-overlay.follows = "nix-lib/rust-overlay";
    crane.follows = "nix-lib/crane";
    # No `hoprnet` input. It existed for one output — `binary-ticket-inspector` — which is now
    # built here instead; see `ticketInspectorBuildArgs` for why and how.
    foundry.url = "github:hoprnet/foundry.nix/tb/202505-add-xz";
    pre-commit.url = "github:cachix/git-hooks.nix";
    treefmt-nix.url = "github:numtide/treefmt-nix";
    flake-root.url = "github:srid/flake-root";
    # The Curvy Groth16 proving artifacts (zkeys and witness graphs) the `strategy-pix-curvy`
    # pool reads from `CURVY_ZK_KEYS_DIR`, packaged by the rs-sdk flake, which fetches the release
    # its checkout's version names. `hopr-strategy` pins the `curvy-*` crates of the same release,
    # so the two move together: change the ref here and in `hopr-strategy`, then
    # `nix flake update curvy-zk-artifacts`.
    # Stays on v0.2.0 under the 0.2.2 crates: same zkey/graph hashes, and the flake regex in v0.2.2
    # to v0.2.4 fails to evaluate on CI ("invalid regular expression").
    curvy-zk-artifacts.url = "github:0xCurvy/rs-sdk/v0.2.0";

    curvy-zk-artifacts.inputs.nixpkgs.follows = "nixpkgs";
    flake-parts.inputs.nixpkgs-lib.follows = "nixpkgs";
    foundry.inputs.flake-utils.follows = "flake-utils";
    foundry.inputs.nixpkgs.follows = "nixpkgs";
    nix-lib.inputs.flake-utils.follows = "flake-utils";
    nix-lib.inputs.flake-parts.follows = "flake-parts";
    nix-lib.inputs.treefmt-nix.follows = "treefmt-nix";
    pre-commit.inputs.nixpkgs.follows = "nixpkgs";
    treefmt-nix.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-unstable,
      flake-utils,
      flake-parts,
      rust-overlay,
      crane,
      nix-lib,
      foundry,
      pre-commit,
      ...
    }@inputs:
    flake-parts.lib.mkFlake { inherit inputs; } {
      imports = [
        inputs.treefmt-nix.flakeModule
        inputs.flake-root.flakeModule
      ];
      perSystem =
        {
          config,
          lib,
          system,
          ...
        }:
        let
          rev = toString (self.shortRev or self.dirtyShortRev);
          fs = lib.fileset;

          profileDeps = with pkgs; [
            gdb
            binutils # objdump/addr2line required by jeprof for symbol resolution
            rust-bin.stable.latest.minimal
          ];

          localSystem = system;
          baseOverlays = [
            (import rust-overlay)
            foundry.overlay
          ];
          pkgs-unstable = import nixpkgs-unstable {
            inherit localSystem;
            overlays = baseOverlays;
          };
          pkgs = import nixpkgs {
            inherit localSystem;
            overlays = baseOverlays;
          };
          buildPlatform = pkgs.stdenv.buildPlatform;

          nixLib = nix-lib.lib.${system};

          nightlyToolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain-nightly.toml;

          rustfmtWrapper = pkgs.writeShellScriptBin "rustfmt" ''
            export DYLD_LIBRARY_PATH="${nightlyToolchain}/lib:$DYLD_LIBRARY_PATH"
            exec "${nightlyToolchain}/bin/rustfmt" "$@"
          '';

          # Patched jeprof with fixed shebang for Docker compatibility
          # jeprof uses #!/usr/bin/env perl which doesn't work in minimal containers
          jeprofPatched = pkgs.stdenv.mkDerivation {
            name = "jeprof-patched";
            src = pkgs.jemalloc;
            dontUnpack = true;
            buildInputs = [ pkgs.perl ];
            installPhase = ''
              mkdir -p $out/bin
              cp ${pkgs.jemalloc}/bin/jeprof $out/bin/jeprof
              chmod +x $out/bin/jeprof
            '';
            fixupPhase = ''
              # Replace #!/usr/bin/env perl with direct perl path
              sed -i "1s|#!.*perl|#!${pkgs.perl}/bin/perl|" $out/bin/jeprof
              patchShebangs --host $out/bin/jeprof
            '';
          };

          craneLib = (crane.mkLib pkgs).overrideToolchain (p: p.rust-bin.stable.latest.default);
          hoprdCrateInfoOriginal = craneLib.crateNameFromCargoToml {
            cargoToml = ./hoprd/Cargo.toml;
          };
          hoprdCrateInfo = {
            pname = "hoprd";
            version = pkgs.lib.strings.concatStringsSep "." (
              pkgs.lib.lists.take 3 (builtins.splitVersion hoprdCrateInfoOriginal.version)
            );
          };

          depsSrc = nixLib.mkDepsSrc {
            root = ./.;
            inherit fs;
          };
          src = nixLib.mkSrc {
            root = ./.;
            inherit fs;
            extraFiles = [
              ./deploy/compose/hoprd/conf/hoprd.cfg.yaml
              ./deploy/nfpm/hoprd-sample.cfg.yaml
            ];
          };
          testSrc = nixLib.mkTestSrc {
            root = ./.;
            inherit fs;
            extraFiles = [
              ./deploy/compose/hoprd/conf/hoprd.cfg.yaml
              ./deploy/nfpm/hoprd-sample.cfg.yaml
              (fs.fileFilter (file: file.hasExt "snap") ./.)
            ];
          };

          builders = nixLib.mkRustBuilders {
            inherit localSystem;
            rustToolchainFile = ./rust-toolchain.toml;
          };

          rust-builder-local = builders.local;
          rust-builder-x86_64-linux = builders.x86_64-linux;
          rust-builder-x86_64-darwin = builders.x86_64-darwin;
          rust-builder-aarch64-linux = builders.aarch64-linux;
          rust-builder-aarch64-darwin = builders.aarch64-darwin;

          rust-builder-local-nightly = nixLib.mkRustBuilder {
            inherit localSystem;
            rustToolchainFile = ./rust-toolchain-nightly.toml;
          };
          rust-builder-local-coverage = builders.localCoverage;

          projectBuildArgs = {
            inherit src depsSrc rev;
            cargoExtraArgs = "-p hoprd -p hoprd-api";
            cargoToml = ./hoprd/Cargo.toml;
            extraNativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.autoPatchelfHook ];
            extraBuildInputs = [
              pkgs.openssl
              pkgs.stdenv.cc.cc.lib
            ];
          };
          # The relay-only artifact: `relay` without `exit` links no Session code at all (no Session
          # transport, REST endpoints, server forwarder or PIX). The default feature set of the
          # package above is the relaying exit. `scripts/check-entity-fencing.sh` proves the split.
          relayFeatures = "relay,runtime-tokio,telemetry,transport-quic,allocator-jemalloc,state-dump";
          relayBuildArgs = projectBuildArgs // {
            cargoExtraArgs = "-p hoprd -p hoprd-api --no-default-features -F ${relayFeatures}";
          };
          localclusterBuildArgs = {
            inherit src depsSrc rev;
            cargoExtraArgs = "-p hoprd-localcluster";
            cargoToml = ./localcluster/Cargo.toml;
            extraNativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.autoPatchelfHook ];
            extraBuildInputs = [
              pkgs.openssl
              pkgs.stdenv.cc.cc.lib
            ];
          };

          # `ticket-inspector` is a diagnostic CLI for the node's tickets database. It is a binary
          # target of `hopr-ticket-manager`, which this workspace already depends on — but as a
          # registry crate, so `cargo build -p` cannot reach it from here and it needs a
          # derivation of its own over the published tarball.
          #
          # It used to come from a `hoprnet` flake input. hoprnet extracted `hopr-ticket-manager`
          # to `hopr-impls` and consumes it from crates.io itself now, but its flake still points
          # `cargoToml` at the deleted `impls/ticket-manager/Cargo.toml`, so that output stopped
          # evaluating ("unable to infer crate name and version"). Their own CI does not catch it:
          # the only job that builds it is gated on a `build:candidate` label.
          #
          # Version and hash are read out of `Cargo.lock` rather than written down here, so the
          # inspector is built from the exact bytes the node links and cannot drift from it. That
          # invariant is the whole point — an inspector built against a different
          # `hopr-ticket-manager` than the node writes with is reading someone else's schema — and
          # deriving it is worth more than the comment that used to assert it.
          #
          # Two entries would mean the graph carries two majors and picking either one silently
          # reintroduces exactly that mismatch, so this refuses rather than choosing.
          ticketInspectorLockEntry =
            let
              lock = builtins.fromTOML (builtins.readFile ./Cargo.lock);
              matches = lib.filter (p: p.name == "hopr-ticket-manager") lock.package;
            in
            if lib.length matches == 1 then
              lib.head matches
            else
              throw "expected exactly one hopr-ticket-manager in Cargo.lock, found ${toString (lib.length matches)}";

          # `fetchurl`, not `fetchCrate`: the latter unpacks via `fetchzip`, whose hash covers the
          # extracted tree rather than the tarball, and so cannot be checked against the lock.
          ticketInspectorSrc =
            pkgs.runCommand "hopr-ticket-manager-${ticketInspectorLockEntry.version}-src" { }
              ''
                mkdir -p "$out"
                tar -xzf ${
                  pkgs.fetchurl {
                    name = "hopr-ticket-manager-${ticketInspectorLockEntry.version}.tar.gz";
                    url = "https://static.crates.io/crates/hopr-ticket-manager/${ticketInspectorLockEntry.version}/download";
                    sha256 = ticketInspectorLockEntry.checksum;
                  }
                } --strip-components=1 -C "$out"
              '';

          ticketInspectorBuildArgs = {
            inherit rev;
            src = ticketInspectorSrc;
            # The published tarball is a single self-contained package with its own `Cargo.lock`,
            # so there is no larger tree to trim down to a dependency-only source, and no source
            # churn for that trimming to buy anything against.
            depsSrc = ticketInspectorSrc;
            cargoToml = "${ticketInspectorSrc}/Cargo.toml";
            # `cli` and `redb` are the binary's `required-features`; `serde` matches the feature
            # set the workspace enables on the same crate in `Cargo.toml`.
            cargoExtraArgs = "--bin ticket-inspector -F redb,serde,cli";
            extraNativeBuildInputs = pkgs.lib.optionals pkgs.stdenv.isLinux [ pkgs.autoPatchelfHook ];
            extraBuildInputs = [
              pkgs.openssl
              pkgs.stdenv.cc.cc.lib
            ];
          };

          # Build args for the memory-profiling variant (Linux).
          # Linux gets full jemalloc profiling: stats + dump-on-interval.
          memprofBuildArgs = projectBuildArgs // {
            CARGO_PROFILE = "memprof";
            cargoExtraArgs = "-F capture -F allocator-jemalloc-stats -F allocator-jemalloc-profiling";
            extraNativeBuildInputs = projectBuildArgs.extraNativeBuildInputs ++ [
              pkgs.autoconf
              pkgs.perl
            ];
          };
          # jemalloc profiling is Linux-only; on macOS the system allocator is
          # used, so darwin profile builds only enable the capture feature.
          memprofDarwinBuildArgs = projectBuildArgs // {
            CARGO_PROFILE = "memprof";
            cargoExtraArgs = "-F capture";
          };

          fixUtoipaEmbedPaths =
            drv:
            drv.overrideAttrs (old: {
              preBuild = ''
                find target -name 'embed.rs' -path '*/utoipa-swagger-ui*/out/*' \
                  -exec sed -E -i "s|/nix/var/nix/builds/[^/]+/source|$PWD|g" {} +
                if find target -name 'embed.rs' -path '*/utoipa-swagger-ui*/out/*' \
                     -exec grep -H '/nix/var/nix/builds/' {} + \
                     | grep -Fv "$PWD" | grep -q .; then
                  echo "error: stale /nix/var/nix/builds/ paths remain in utoipa-swagger-ui embed.rs after substitution" >&2
                  exit 1
                fi
              ''
              + (old.preBuild or "");
            });

          qualityCargoExtraArgs = "-p hoprd -p hoprd-api --no-default-features -F runtime-tokio,telemetry,transport-quic,exit,state-dump";

          clippyDerivation = rust-builder-local.callPackage nixLib.mkRustPackage (
            projectBuildArgs
            // {
              runClippy = true;
              cargoExtraArgs = qualityCargoExtraArgs;
            }
          );

          # Reuse Clippy's dev-profile dependency artifacts for Cargo check.
          checkDerivation = clippyDerivation.overrideAttrs (_: {
            pname = "hoprd-check";
            buildPhase = ''
              runHook preBuild
              cargo check ${qualityCargoExtraArgs}
              runHook postBuild
            '';
            installPhase = ''
              mkdir -p "$out"
            '';
          });

          # Type-check the localcluster integration tests.
          #
          # `binary-hoprd-localcluster` builds only the binary, and the six integration test
          # binaries under `localcluster/tests/` are `#[ignore]`d behind a chain container, so
          # until this existed nothing in CI so much as compiled them — a rename in their
          # shared `tests/common` module broke five files silently and stayed broken until
          # somebody ran them by hand. Type-checking needs no container and no chain.
          #
          # Its own derivation rather than adding `--all-targets` to `qualityCargoExtraArgs`:
          # that argument list carries hoprd's feature selection, which is not localcluster's,
          # and widening it would also start linting test code in two other crates.
          #
          # `cargo check`, not Clippy — the point is to catch what does not compile. Promoting
          # it is a separate decision, once the lint backlog in that test code is known.
          localclusterTestCheckDerivation =
            (fixUtoipaEmbedPaths (
              rust-builder-local.callPackage nixLib.mkRustPackage (
                localclusterBuildArgs // { CARGO_PROFILE = "dev"; }
              )
            )).overrideAttrs
              (_: {
                pname = "hoprd-localcluster-test-check";
                # `cargo check` emits no binaries, so the install hook that would otherwise
                # look for them in cargo's build log has nothing to find.
                doNotPostBuildInstallCargoBinaries = true;
                buildPhase = ''
                  runHook preBuild
                  cargo check -p hoprd-localcluster --all-targets
                  runHook postBuild
                '';
                installPhase = ''
                  mkdir -p "$out"
                '';
              });

          # Documentation uses the same feature set and dependency artifacts as
          # Clippy, while retaining strict rustdoc warnings.
          docsDerivation = clippyDerivation.overrideAttrs (_: {
            pname = "hoprd-docs";
            buildPhase = ''
              runHook preBuild
              RUSTDOCFLAGS="-D warnings" cargo doc ${qualityCargoExtraArgs} \
                --no-deps --document-private-items
              runHook postBuild
            '';
            installPhase = ''
              mkdir -p "$out/share/doc"
              cp -r "target/''${CARGO_BUILD_TARGET}/doc/." "$out/share/doc/"
            '';
          });

          mkPixTestHoprdBinary =
            builder:
            builder.callPackage nixLib.mkRustPackage (
              projectBuildArgs
              // {
                cargoExtraArgs = "-p hoprd -p hoprd-api -F strategy-pix-test";
              }
            );

          mkCurvyHoprdBinary =
            builder: buildOverrides:
            let
              zkKeysDefault = {
                CURVY_ZK_KEYS_DIR_DEFAULT = "${curvyZkArtifacts}";
              };
            in
            (builder.callPackage nixLib.mkRustPackage (
              projectBuildArgs
              // {
                cargoExtraArgs = "-p hoprd -p hoprd-api -F strategy-pix-curvy";
              }
              // buildOverrides
            )).overrideAttrs
              (
                previous:
                {
                  cargoArtifacts = previous.cargoArtifacts.overrideAttrs (_: zkKeysDefault);
                }
                // zkKeysDefault
              );

          hoprdPackages = {
            binary-hoprd = rust-builder-local.callPackage nixLib.mkRustPackage projectBuildArgs;
            binary-hoprd-relay = rust-builder-local.callPackage nixLib.mkRustPackage relayBuildArgs;
            binary-hoprd-relay-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage relayBuildArgs;
            binary-hoprd-relay-aarch64-linux = rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage relayBuildArgs;
            binary-hoprd-localcluster = rust-builder-local.callPackage nixLib.mkRustPackage localclusterBuildArgs;
            binary-hoprd-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage projectBuildArgs;
            binary-hoprd-localcluster-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage localclusterBuildArgs;

            binary-hoprd-dev-x86_64-linux = mkCurvyHoprdBinary rust-builder-x86_64-linux {
              CARGO_PROFILE = "dev";
              cargoExtraArgs = "-p hoprd -p hoprd-api -F strategy-pix-curvy,capture";
            };
            binary-hoprd-dev-aarch64-linux = mkCurvyHoprdBinary rust-builder-aarch64-linux {
              CARGO_PROFILE = "dev";
              cargoExtraArgs = "-p hoprd -p hoprd-api -F strategy-pix-curvy,capture";
            };
            binary-hoprd-pix-test-x86_64-linux = mkPixTestHoprdBinary rust-builder-x86_64-linux;
            binary-hoprd-pix-test-aarch64-linux = mkPixTestHoprdBinary rust-builder-aarch64-linux;
            # The production PIX pool. Same binary shape as `pix-test`, plus the proving artifacts
            # the pool needs at run time: `curvy-witnesscalc` compiles the store path of
            # `curvyZkArtifacts` in as its fallback location, so the binary finds them with nothing
            # set and Nix carries them in its closure. `CURVY_ZK_KEYS_DIR` still overrides at run
            # time. Set on the dependency build too, since that is where the crate is compiled.
            binary-hoprd-pix-curvy-x86_64-linux = mkCurvyHoprdBinary rust-builder-x86_64-linux { };
            binary-hoprd-pix-curvy-aarch64-linux = mkCurvyHoprdBinary rust-builder-aarch64-linux { };
            # The artifacts on their own, for a node built outside Nix: `nix build
            # .#curvy-zk-artifacts` and point `CURVY_ZK_KEYS_DIR` at `result`.
            curvy-zk-artifacts = curvyZkArtifacts;
            binary-hoprd-aarch64-linux = rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage projectBuildArgs;
            binary-hoprd-x86_64-darwin = rust-builder-x86_64-darwin.callPackage nixLib.mkRustPackage projectBuildArgs;
            binary-hoprd-aarch64-darwin = rust-builder-aarch64-darwin.callPackage nixLib.mkRustPackage projectBuildArgs;

            # Diagnostic CLI over the tickets database, shipped in every hoprd image.
            binary-ticket-inspector = rust-builder-local.callPackage nixLib.mkRustPackage ticketInspectorBuildArgs;
            binary-ticket-inspector-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage ticketInspectorBuildArgs;
            binary-ticket-inspector-aarch64-linux = rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage ticketInspectorBuildArgs;

            binary-hoprd-profile-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage memprofBuildArgs;
            binary-hoprd-profile-aarch64-linux = rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage memprofBuildArgs;
            binary-hoprd-profile-x86_64-darwin = rust-builder-x86_64-darwin.callPackage nixLib.mkRustPackage memprofDarwinBuildArgs;
            binary-hoprd-profile-aarch64-darwin = rust-builder-aarch64-darwin.callPackage nixLib.mkRustPackage memprofDarwinBuildArgs;

            binary-hoprd-api-schema-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage {
              inherit src depsSrc rev;
              cargoExtraArgs = "-p hoprd-api --bin hoprd-api-schema";
              cargoToml = ./rest-api/Cargo.toml;
            };
            binary-hoprd-api-schema-aarch64-linux =
              rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage
                {
                  inherit src depsSrc rev;
                  cargoExtraArgs = "-p hoprd-api --bin hoprd-api-schema";
                  cargoToml = ./rest-api/Cargo.toml;
                };

            binary-hoprd-cfg-x86_64-linux = rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage {
              inherit src depsSrc rev;
              cargoExtraArgs = "-p hoprd --bin hoprd-cfg";
              cargoToml = ./hoprd/Cargo.toml;
            };
            binary-hoprd-cfg-aarch64-linux = rust-builder-aarch64-linux.callPackage nixLib.mkRustPackage {
              inherit src depsSrc rev;
              cargoExtraArgs = "-p hoprd --bin hoprd-cfg";
              cargoToml = ./hoprd/Cargo.toml;
            };

            test-unit =
              (fixUtoipaEmbedPaths (
                rust-builder-local.callPackage nixLib.mkRustPackage (
                  projectBuildArgs
                  // {
                    src = testSrc;
                    cargoExtraArgs = "-p hoprd -p hoprd-api";
                    runTests = true;
                    prependPackageName = false;
                    cargoTestExtraArgs = "--lib";
                    extraNativeBuildInputs = projectBuildArgs.extraNativeBuildInputs ++ [ pkgs.cargo-nextest ];
                  }
                )
              )).overrideAttrs
                (_: {
                  checkPhase = ''
                    runHook preCheck
                    cargo nextest run ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} --lib
                    runHook postCheck
                  '';
                });

            test-nightly =
              (fixUtoipaEmbedPaths (
                rust-builder-local-nightly.callPackage nixLib.mkRustPackage (
                  projectBuildArgs
                  // {
                    src = testSrc;
                    cargoExtraArgs = "-p hoprd -p hoprd-api -Z panic-abort-tests";
                    runTests = true;
                    prependPackageName = false;
                    cargoTestExtraArgs = "--lib";
                    extraNativeBuildInputs = projectBuildArgs.extraNativeBuildInputs ++ [ pkgs.cargo-nextest ];
                  }
                )
              )).overrideAttrs
                (_: {
                  checkPhase = ''
                    runHook preCheck
                    cargo nextest run ''${CARGO_PROFILE:+--cargo-profile $CARGO_PROFILE} -Z panic-abort-tests --lib
                    runHook postCheck
                  '';
                });

            coverage =
              (fixUtoipaEmbedPaths (
                rust-builder-local-coverage.callPackage nixLib.mkRustPackage (
                  projectBuildArgs
                  // {
                    src = testSrc;
                    # nix-lib prepares instrumented dependencies workspace-wide.
                    cargoExtraArgs = "";
                    runCoverage = true;
                    prependPackageName = false;
                    cargoLlvmCovCommand = "nextest";
                    cargoLlvmCovExtraArgs = "--lcov --output-path $out --lib";
                    extraNativeBuildInputs = projectBuildArgs.extraNativeBuildInputs ++ [ pkgs.cargo-nextest ];
                  }
                )
              )).overrideAttrs
                (_: {
                  # Retain hoprd's existing two-package unit-coverage scope.
                  buildPhase = ''
                    runHook preBuild
                    cargo llvm-cov nextest --cargo-profile test \
                      -p hoprd -p hoprd-api --no-clean \
                      --lcov --output-path "$out" --lib
                    runHook postBuild
                  '';
                });

            check = checkDerivation;
            clippy = clippyDerivation;
            binary-hoprd-dev = rust-builder-local.callPackage nixLib.mkRustPackage (
              projectBuildArgs
              // {
                CARGO_PROFILE = "dev";
                cargoExtraArgs = "-p hoprd -p hoprd-api -F capture";
              }
            );
          };

          mkHoprdCandidate =
            cargoExtraArgs:
            if buildPlatform.isLinux && buildPlatform.isx86_64 then
              rust-builder-x86_64-linux.callPackage nixLib.mkRustPackage (
                projectBuildArgs
                // {
                  inherit cargoExtraArgs;
                  CARGO_PROFILE = "candidate";
                }
              )
            else
              rust-builder-local.callPackage nixLib.mkRustPackage (
                projectBuildArgs
                // {
                  inherit cargoExtraArgs;
                  CARGO_PROFILE = "candidate";
                }
              );

          dockerHoprdEntrypoint = pkgs.writeShellScriptBin "docker-entrypoint.sh" (
            builtins.readFile ./deploy/docker/docker-entrypoint.sh
          );

          analyzeMemoryScript = pkgs.writeShellScriptBin "analyze_memory.sh" (
            builtins.readFile ./profiling/analyze_memory.sh
          );

          hoprd-man = nixLib.mkManPage {
            pname = "hoprd";
            binary = hoprdPackages.binary-hoprd-dev;
            description = "HOPR node executable";
          };

          # The Curvy proving artifacts come from the rs-sdk flake (see the `curvy-zk-artifacts`
          # input), which fetches them by the digests `curvy-witnesscalc` checks on load, so a wrong
          # or stale file fails there at build time, never here as a bad proof. One flat directory,
          # the layout the crate expects; `binary-hoprd-pix-curvy-x86_64-linux` compiles its path in.
          curvyZkArtifacts = inputs.curvy-zk-artifacts.packages.${system}.curvy-zk-artifacts;

          mkHoprdDocker =
            {
              name,
              binary,
              architecture,
              # The relay-only binary has no Session listen host to configure.
              withSessions ? true,
            }:
            nixLib.mkDockerImage {
              inherit name;
              # nix-lib's mkDockerImage defaults to a hardcoded x86_64-linux
              # nixpkgs import for the image-building tooling (base.json,
              # layers.json, etc). Building that tooling for x86_64-linux can
              # fail on non-x86_64 Linux runners, so pass the ambient pkgs
              # (native for the current runner) explicitly.
              pkgsLinux = if pkgs.stdenv.isLinux then pkgs else null;
              pathsToLink = [
                "/bin"
              ];
              extraContents = [
                dockerHoprdEntrypoint
                pkgs.tini
                binary
                hoprdPackages."binary-ticket-inspector-${architecture}"
                pkgs.curl
              ];
              Entrypoint = [
                "/bin/tini"
                "--"
                "/bin/docker-entrypoint.sh"
              ];
              Cmd = [ "hoprd" ];
              env = [
                "TMPDIR=/app/.tmp"
              ]
              ++ pkgs.lib.optional withSessions "HOPRD_DEFAULT_SESSION_LISTEN_HOST=auto:0";
            };

          mkHoprdProfileDocker =
            architecture:
            nixLib.mkDockerImage {
              name = "hoprd-profile";
              pkgsLinux = if pkgs.stdenv.isLinux then pkgs else null;
              pathsToLink = [
                "/bin"
              ];
              extraContents = [
                dockerHoprdEntrypoint
                pkgs.tini
                hoprdPackages."binary-hoprd-profile-${architecture}"
                pkgs.curl
                analyzeMemoryScript
                (pkgs.runCommand "jemalloc-lib-only" { } ''
                  mkdir -p $out/lib
                  cp -r ${pkgs.jemalloc}/lib/* $out/lib/
                '')
                jeprofPatched
                pkgs.graphviz
                pkgs.perl
              ]
              ++ profileDeps;
              Entrypoint = [
                "/bin/tini"
                "--"
                "/bin/docker-entrypoint.sh"
              ];
              Cmd = [ "hoprd" ];
              env = [
                "TMPDIR=/app/.tmp"
                "HOPRD_DEFAULT_SESSION_LISTEN_HOST=auto:0"
                "_RJEM_MALLOC_CONF=prof:true,prof_active:true,prof_final:true,prof_prefix=/app/.tmp/jeprof,lg_prof_sample:19"
              ];
            };

          hoprdDocker = {
            # the environment at run time (`HOPRD_CURVY_OPERATOR_PRIVATE_KEY` by default).
            # The proving artifacts ride along in the binary's closure (see
            # `binary-hoprd-pix-curvy-x86_64-linux`), so the image neither links nor names them.
            docker-hoprd-x86_64-linux = mkHoprdDocker {
              name = "hoprd";
              binary = hoprdPackages.binary-hoprd-pix-curvy-x86_64-linux;
              architecture = "x86_64-linux";
            };
            docker-hoprd-aarch64-linux = mkHoprdDocker {
              name = "hoprd";
              binary = hoprdPackages.binary-hoprd-pix-curvy-aarch64-linux;
              architecture = "aarch64-linux";
            };
            docker-hoprd-dev-x86_64-linux = mkHoprdDocker {
              name = "hoprd";
              binary = hoprdPackages.binary-hoprd-dev-x86_64-linux;
              architecture = "x86_64-linux";
            };
            docker-hoprd-dev-aarch64-linux = mkHoprdDocker {
              name = "hoprd";
              binary = hoprdPackages.binary-hoprd-dev-aarch64-linux;
              architecture = "aarch64-linux";
            };
            # The relay-only image: no Session stack, so no exit and no PIX.
            docker-hoprd-relay-x86_64-linux = mkHoprdDocker {
              name = "hoprd-relay";
              binary = hoprdPackages.binary-hoprd-relay-x86_64-linux;
              architecture = "x86_64-linux";
              withSessions = false;
            };
            docker-hoprd-relay-aarch64-linux = mkHoprdDocker {
              name = "hoprd-relay";
              binary = hoprdPackages.binary-hoprd-relay-aarch64-linux;
              architecture = "aarch64-linux";
              withSessions = false;
            };
            docker-hoprd-pix-test-x86_64-linux = mkHoprdDocker {
              name = "hoprd-pix-test";
              binary = hoprdPackages.binary-hoprd-pix-test-x86_64-linux;
              architecture = "x86_64-linux";
            };
            docker-hoprd-pix-test-aarch64-linux = mkHoprdDocker {
              name = "hoprd-pix-test";
              binary = hoprdPackages.binary-hoprd-pix-test-aarch64-linux;
              architecture = "aarch64-linux";
            };
            docker-hoprd-profile-x86_64-linux = mkHoprdProfileDocker "x86_64-linux";
            docker-hoprd-profile-aarch64-linux = mkHoprdProfileDocker "aarch64-linux";

            docker-hoprd-localcluster-x86_64-linux = nixLib.mkDockerImage {
              name = "hoprd-localcluster";
              pkgsLinux = if pkgs.stdenv.isLinux then pkgs else null;
              pathsToLink = [
                "/bin"
              ];
              extraContents = [
                hoprdPackages.binary-hoprd-x86_64-linux
                hoprdPackages.binary-hoprd-localcluster-x86_64-linux
                hoprdPackages.binary-ticket-inspector-x86_64-linux
              ];
              Entrypoint = [ "hoprd-localcluster" ];
              env = [ "TMPDIR=/app/.tmp" ];
            };
          };

          docs = docsDerivation;

          pre-commit-lightweight = pkgs.pre-commit.overridePythonAttrs {
            nativeCheckInputs = [ ];
            doCheck = false;
            doInstallCheck = false;
            dontUsePytestCheck = true;
            preCheck = "";
            postCheck = "";
          };

          pre-commit-check = pre-commit.lib.${system}.run {
            src = ./.;
            package = pre-commit-lightweight;
            hooks = {
              check-executables-have-shebangs.enable = true;
              check-shebang-scripts-are-executable.enable = true;
              check-case-conflicts.enable = true;
              check-symlinks.enable = true;
              check-merge-conflicts.enable = true;
              check-added-large-files.enable = true;
              commitizen.enable = true;
              renovate-config-validator = {
                enable = true;
                name = "Renovate config validator";
                entry = "${pkgs.renovate}/bin/renovate-config-validator";
                files = "renovate\\.json$";
                language = "system";
                pass_filenames = true;
              };
              actionlint.enable = true;
              pinact = {
                enable = true;
                name = "pinact";
                description = "Check GitHub Action refs are SHA-pinned and resolvable";
                entry = "${pkgs.writeShellScript "pinact-check" ''
                  token="''${GITHUB_TOKEN:-$(${pkgs.gh}/bin/gh auth token 2>/dev/null || true)}"
                  if [ -z "$token" ]; then
                    echo "pinact: skipping — no GITHUB_TOKEN and gh not authenticated" >&2
                    exit 0
                  fi
                  export GITHUB_TOKEN="$token"
                  exec ${pkgs.pinact}/bin/pinact run --check
                ''}";
                files = "^\\.github/workflows/.*\\.ya?ml$";
                language = "system";
                pass_filenames = false;
              };
              dependabot-validator = {
                enable = true;
                name = "Dependabot config validator";
                entry = "${pkgs.check-jsonschema}/bin/check-jsonschema --builtin-schema vendor.dependabot";
                files = "\\.github/dependabot\\.yml$";
                language = "system";
                pass_filenames = true;
              };
            };
          };

          # Build with `--cfg tokio_unstable` so the hoprnet crates (incl. the
          # utilities/transport stack) get Tokio's improved cooperative yielding.
          # The flags already come from `.cargo/config.toml`: Cargo merges nix-lib's
          # CARGO_BUILD_RUSTFLAGS with its `[build] rustflags` rather than replacing
          # them, so this hook only repeats them, which is harmless. On
          # aarch64-apple-darwin the config's target table overrides
          # `build.rustflags`, so this variable is ignored there entirely.
          # `--check-cfg` keeps the workspace clean under `-D warnings`.
          tokioUnstableHook = ''
            export CARGO_BUILD_RUSTFLAGS="''${CARGO_BUILD_RUSTFLAGS:-} --cfg tokio_unstable --check-cfg cfg(tokio_unstable)"
          '';

          devShell = nixLib.mkDevShell {
            rustToolchainFile = ./rust-toolchain.toml;
            shellName = "hoprd Development";
            treefmtWrapper = config.treefmt.build.wrapper;
            treefmtPrograms = pkgs.lib.attrValues config.treefmt.build.programs;
            extraPackages = with pkgs; [
              gh
              pkgs-unstable.cargo-audit
              cargo-machete
              cargo-shear
              cargo-insta
              cargo-nextest
              foundry-bin
              nfpm
              envsubst
              # localcluster/scripts/pix-demo.sh does its arithmetic with bc
              bc
            ];
            shellHook = ''
              # Runner-provided Nix binaries must not load libraries from this
              # shell's newer glibc closure.
              _hopr_ld_library_path="''${LD_LIBRARY_PATH-}"
              unset LD_LIBRARY_PATH

              export GITHUB_TOKEN="''${GITHUB_TOKEN:-$(gh auth token 2>/dev/null || true)}"
              ${tokioUnstableHook}
              ${pre-commit-check.shellHook}

              if [ -n "$_hopr_ld_library_path" ]; then
                export LD_LIBRARY_PATH="$_hopr_ld_library_path"
              else
                unset LD_LIBRARY_PATH
              fi
              unset _hopr_ld_library_path
            '';
          };

          ciShell = nixLib.mkDevShell {
            rustToolchainFile = ./rust-toolchain.toml;
            shellName = "hoprd CI";
            treefmtWrapper = config.treefmt.build.wrapper;
            treefmtPrograms = pkgs.lib.attrValues config.treefmt.build.programs;
            extraPackages = with pkgs; [
              act
              gh
              google-cloud-sdk
              pkgs-unstable.cargo-audit
              cargo-machete
              cargo-shear
              swagger-codegen3
              vacuum-go
              zizmor
              gnupg
              perl
            ];
            shellHook = tokioUnstableHook;
          };

          testShell = nixLib.mkDevShell {
            rustToolchainFile = ./rust-toolchain.toml;
            shellName = "hoprd Testing";
            treefmtWrapper = config.treefmt.build.wrapper;
            treefmtPrograms = pkgs.lib.attrValues config.treefmt.build.programs;
            extraPackages = with pkgs; [
              foundry-bin
              cargo-nextest
            ];
            shellHook = tokioUnstableHook;
          };

          run-check = nixLib.mkCheckApp { inherit system; };
          run-audit = nixLib.mkAuditApp {
            rustToolchainFile = ./rust-toolchain.toml;
          };

          shellcheckDockerEntrypoint =
            pkgs.runCommand "shellcheck-docker-entrypoint"
              {
                nativeBuildInputs = [ pkgs.shellcheck ];
              }
              ''
                shellcheck ${./deploy/docker/docker-entrypoint.sh}
                touch $out
              '';

          shellcheckLocalclusterSmoke =
            pkgs.runCommand "shellcheck-localcluster-smoke"
              {
                nativeBuildInputs = [ pkgs.shellcheck ];
              }
              ''
                shellcheck ${./scripts/localcluster-smoke.sh}
                touch $out
              '';

          # Cacheable equivalent of the complete lint app: formatting, Cargo
          # check, Clippy, and the Docker entrypoint shell check.
          quick = pkgs.linkFarm "quick" [
            {
              name = "format";
              path = config.treefmt.build.check self;
            }
            {
              name = "check";
              path = checkDerivation;
            }
            {
              name = "clippy";
              path = clippyDerivation;
            }
            {
              name = "shellcheck-docker-entrypoint";
              path = shellcheckDockerEntrypoint;
            }
            {
              name = "shellcheck-localcluster-smoke";
              path = shellcheckLocalclusterSmoke;
            }
            {
              name = "localcluster-test-check";
              path = localclusterTestCheckDerivation;
            }
          ];
        in
        {
          treefmt = {
            inherit (config.flake-root) projectRootFile;

            settings.global.excludes = [
              "**/*.id"
              "**/.cargo-ok"
              "**/.gitignore"
              ".actrc"
              ".dockerignore"
              ".editorconfig"
              ".gcloudignore"
              ".gitattributes"
              ".yamlfmt"
              "LICENSE"
              "Makefile"
              "rest-api-client/src/codegen/*"
              "deploy/compose/grafana/config.monitoring"
              "deploy/nfpm/nfpm.yaml"
              "target/*"
            ];

            programs.shfmt.enable = true;
            settings.formatter.shfmt.includes = [
              "*.sh"
              "deploy/compose/.env.sample"
              "deploy/compose/.env-secrets.sample"
            ];

            programs.yamlfmt.enable = true;
            settings.formatter.yamlfmt.includes = [
              ".github/labeler.yml"
              ".github/workflows/*.yaml"
            ];
            settings.formatter.yamlfmt.settings = {
              formatter.type = "basic";
              formatter.max_line_length = 120;
              formatter.trim_trailing_whitespace = true;
              formatter.scan_folded_as_literal = true;
              formatter.include_document_start = true;
            };

            programs.prettier.enable = true;
            settings.formatter.prettier.includes = [
              "*.md"
              "*.json"
            ];
            settings.formatter.prettier.excludes = [
              "*.yml"
              "*.yaml"
            ];
            programs.rustfmt.enable = true;
            programs.nixfmt.enable = true;
            programs.taplo.enable = true;

            settings.formatter.rustfmt = {
              command = "${rustfmtWrapper}/bin/rustfmt";
            };
          };

          checks = {
            inherit (hoprdPackages) check clippy;
            shellcheck-docker-entrypoint = shellcheckDockerEntrypoint;
            shellcheck-localcluster-smoke = shellcheckLocalclusterSmoke;
            localcluster-test-check = localclusterTestCheckDerivation;
          };

          apps = {
            check = run-check;
            audit = run-audit;
          };

          packages =
            hoprdPackages
            // hoprdDocker
            // {
              inherit docs;
              inherit pre-commit-check;
              inherit hoprd-man;
              inherit quick;
              default = hoprdPackages.binary-hoprd;
              hoprd-candidate = (mkHoprdCandidate "-p hoprd -p hoprd-api");
            };

          devShells.default = devShell;
          devShells.ci = ciShell;
          devShells.test = testShell;

          formatter = config.treefmt.build.wrapper;
        };
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
    };
}
