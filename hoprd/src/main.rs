use std::{num::NonZeroUsize, process::ExitCode, str::FromStr};

use hopr_lib::{
    HoprKeys, IdentityRetrievalModes,
    api::types::{crypto::keypairs::Keypair, primitive::traits::ToHex},
};
use hoprd::{cli::CliArgs, config::HoprdConfig};
use validator::Validate;

// Avoid musl's default allocator due to degraded performance
//
// https://nickb.dev/blog/default-musl-allocator-considered-harmful-to-performance
#[cfg(all(feature = "allocator-mimalloc", feature = "allocator-jemalloc"))]
compile_error!(
    "feature \"allocator-jemalloc\" and feature \"allocator-mimalloc\" cannot be enabled at the same time"
);
#[cfg(all(target_os = "linux", feature = "allocator-mimalloc"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;
#[cfg(all(target_os = "linux", feature = "allocator-jemalloc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[cfg(feature = "telemetry")]
mod telemetry;
mod tracing_setup;

#[cfg(not(feature = "runtime-tokio"))]
compile_error!("The 'runtime-tokio' feature must be enabled");

#[cfg(feature = "runtime-tokio")]
fn main() -> ExitCode {
    if let Err(e) = tracing_setup::install_base_subscriber() {
        eprintln!("ERROR: failed to initialize base log subscriber: {e}");
        return ExitCode::FAILURE;
    }

    // Ensure the configured temporary directory exists before any component relies on it.
    // Container images set TMPDIR to a path that may not exist yet on first start.
    if let Ok(tmp_dir) = std::env::var("TMPDIR")
        && let Err(error) = std::fs::create_dir_all(&tmp_dir)
    {
        tracing::warn!(%error, tmp_dir, "failed to create TMPDIR");
    }

    let num_cpu_threads = std::env::var("HOPRD_NUM_CPU_THREADS").ok().and_then(|v| {
        usize::from_str(&v)
            .map_err(anyhow::Error::from)
            .and_then(|v| NonZeroUsize::try_from(v).map_err(anyhow::Error::from))
            .inspect_err(|error| tracing::error!(%error, "failed to parse HOPRD_NUM_CPU_THREADS"))
            .ok()
    });

    let num_io_threads = std::env::var("HOPRD_NUM_IO_THREADS").ok().and_then(|v| {
        usize::from_str(&v)
            .map_err(anyhow::Error::from)
            .and_then(|v| NonZeroUsize::try_from(v).map_err(anyhow::Error::from))
            .inspect_err(|error| tracing::error!(%error, "failed to parse HOPRD_NUM_IO_THREADS"))
            .ok()
    });

    let thread_stack_size = std::env::var("HOPRD_THREAD_STACK_SIZE").ok().and_then(|v| {
        usize::from_str(&v)
            .inspect_err(|error| tracing::error!(%error, "failed to parse HOPRD_THREAD_STACK_SIZE"))
            .ok()
            .filter(|&s| s > 0)
    });

    let args = <CliArgs as clap::Parser>::parse();
    let cfg = match HoprdConfig::try_from(args) {
        Ok(cfg) => cfg,
        Err(error) => {
            tracing::error!(%error, "hoprd exited with an error");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = cfg.validate() {
        tracing::error!(%error, "hoprd exited with an error");
        return ExitCode::FAILURE;
    }

    let maybe_keys = match &cfg.identity.private_key {
        Some(private_key) => IdentityRetrievalModes::FromPrivateKey { private_key },
        None => IdentityRetrievalModes::FromFile {
            password: &cfg.identity.password,
            id_path: &cfg.identity.file,
        },
    };

    let hopr_keys: HoprKeys = match maybe_keys.try_into() {
        Ok(hopr_keys) => hopr_keys,
        Err(error) => {
            // The underlying KeyPairError does not carry the path, so name the source here.
            match &cfg.identity.private_key {
                Some(_) => {
                    tracing::error!(%error, "failed to load identity keys from the provided private key")
                }
                None => {
                    tracing::error!(%error, identity_file = %cfg.identity.file, "failed to load or create identity keys")
                }
            }
            return ExitCode::FAILURE;
        }
    };

    #[cfg(feature = "telemetry")]
    let node_identity = telemetry::NodeTelemetryIdentity {
        node_address: Keypair::public(&hopr_keys.chain_key).to_address().to_hex(),
        node_peer_id: Keypair::public(&hopr_keys.packet_key).to_peerid_str(),
        extra_labels: std::env::var("HOPRD_OTEL_EXPORT_LABELS")
            .unwrap_or_default()
            .split(',')
            .filter_map(|pair| {
                let pair = pair.trim();
                match pair.split_once('=') {
                    Some((k, v)) => {
                        let k = k.trim();
                        let v = v.trim();
                        if k.is_empty() || v.is_empty() {
                            tracing::warn!(
                                "malformed HOPRD_OTEL_EXPORT_LABELS entry (empty key or value): {pair}"
                            );
                            None
                        } else {
                            Some((k.to_string(), v.to_string()))
                        }
                    }
                    None if !pair.is_empty() => {
                        tracing::warn!(
                            "malformed HOPRD_OTEL_EXPORT_LABELS entry (missing '='): {pair}"
                        );
                        None
                    }
                    None => None,
                }
            })
            .collect(),
    };

    #[cfg(feature = "tile-pipeline")]
    let runtime = if cfg.uses_tile_pipeline() {
        hopr_lib::prepare_tokio_runtime_for_tile(num_cpu_threads, num_io_threads, thread_stack_size)
    } else {
        hopr_lib::prepare_tokio_runtime(num_cpu_threads, num_io_threads, thread_stack_size)
    };
    #[cfg(not(feature = "tile-pipeline"))]
    let runtime =
        hopr_lib::prepare_tokio_runtime(num_cpu_threads, num_io_threads, thread_stack_size);

    runtime
        .and_then(|runtime| {
            runtime.block_on(async move {
                use hoprd::main_inner;

                #[cfg(feature = "telemetry")]
                let _telemetry = telemetry::init_logger(node_identity)?;

                main_inner(cfg, hopr_keys).await
            })
        })
        .map(|_| {
            tracing::info!("hoprd exited successfully");
            ExitCode::SUCCESS
        })
        .unwrap_or_else(|error| {
            tracing::error!(%error, backtrace = ?error.backtrace(), "hoprd exited with an error");
            ExitCode::FAILURE
        })
}
