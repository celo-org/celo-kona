//! Execution verifier for Celo Kona
//!
//! This binary provides execution verification functionality for the Celo Kona project.

mod metrics;

use alloy_celo_evm::CeloEvmFactory;
use alloy_network::Ethereum;
use alloy_provider::{Provider, ProviderBuilder, RootProvider};
use alloy_pubsub::Subscription;
use alloy_rpc_types_eth::Header;
use alloy_transport_ipc::IpcConnect;
use anyhow::Result;
use celo_executor::{
    CeloStatelessL2Builder,
    test_utils::{fetch_block_replay_inputs, witness_trie_provider},
};
use celo_otel::{logger::init_tracing, metrics::build_meter_provider, resource::build_resource};
use celo_registry::ROLLUP_CONFIGS;
use clap::{ArgAction, Parser};
use futures::stream::StreamExt;
use kona_executor::TrieDBProvider;
use kona_mpt::NoopTrieHinter;
use metrics::Metrics;
use op_alloy_rpc_types_engine::OpPayloadAttributes;
use opentelemetry::global;
use parking_lot::Mutex;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicUsize},
};
use tokio::{
    sync::mpsc,
    task::JoinSet,
    time::{Duration, Instant, interval},
};

use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

mod verified_block_tracker;
use verified_block_tracker::VerifiedBlockTracker;

const PERSISTANCE_INTERVAL: Duration = Duration::from_secs(10);

/// the version string injected by Cargo at compile time
pub const PKG_VERSION: &str = env!("CARGO_PKG_VERSION");

/// the packag name string injected by Cargo at compile time
pub const PKG_NAME: &str = env!("CARGO_PKG_NAME");

/// The execution verifier command
#[derive(Parser, Debug, Clone)]
#[command(
    about = "Verifies local execution for a range of blocks retrieved from the provided L2 RPC"
)]
pub struct ExecutionVerifierCommand {
    /// Verbosity level (0-5).
    /// If set to 0, no logs are printed.
    /// By default, the verbosity level is set to 3 (info level).
    #[arg(long, short, default_value = "3", action = ArgAction::Count)]
    pub v: u8,
    /// The rpc connection to use, can be either an http or https URL or a file path to an IPC
    /// socket.
    #[arg(long)]
    pub l2_rpc: String,
    /// Path to a Celo `rollup.json`, including Espresso settings. Takes precedence over the
    /// registry lookup and supports chains absent from the registry, such as dev/e2e chains.
    #[arg(long)]
    pub rollup_config: Option<PathBuf>,
    /// L2 inclusive starting block number to execute.
    #[arg(long)]
    pub start_block: Option<u64>,
    /// L2 inclusive ending block number to execute.
    #[arg(long)]
    pub end_block: Option<u64>,
    /// Number of concurrent tasks to run.
    /// Zero would spawn no verification tasks at all, which reports success
    /// without replaying a block, so the range starts at one.
    #[arg(
        long,
        default_value = "25",
        value_parser = clap::builder::RangedU64ValueParser::<usize>::new().range(1..)
    )]
    pub concurrency: usize,
    /// File that persists the highest verified block number.
    /// If this exists already, the persisted number will be
    /// read and overwrite the start-block option
    #[arg(long)]
    pub state_file: Option<PathBuf>,
    /// enable otel metrics and log exports, if true then all the OTEL_
    /// env-vars can be used as per the standard
    #[arg(long, default_value_t = false)]
    pub telemetry: bool,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = ExecutionVerifierCommand::parse();

    if cli.start_block.is_none() &&
        let Some(end_block) = cli.end_block
    {
        return Err(anyhow::anyhow!("end-block {end_block} provided without start-block"));
    }

    // Construct the OTel resources.
    let otel_resource = build_resource(PKG_NAME.to_string(), PKG_VERSION.to_string());

    // set up the metrics
    // If cli.telemetry is false this will not use any OTLP exporters
    global::set_meter_provider(build_meter_provider(otel_resource.clone(), cli.telemetry));

    // This filter shows all logs from this code but doesn't show logs from the block builder,
    // since it is very verbose.
    // set up the logs
    // If cli.telemetry is false this will not use any OTLP exporters
    let filter = EnvFilter::new("trace").add_directive("block_builder=off".parse().unwrap());
    init_tracing(cli.v, Some(filter), otel_resource.clone(), cli.telemetry)?;

    if cli.telemetry {
        tracing::info!("OTLP export for tracing and metrics enabled");
    }
    let cancel_token = CancellationToken::new();
    run(cli, cancel_token).await
}

/// Validates the block range that will actually be verified.
///
/// This runs on the *resolved* start block rather than on `--start-block`, because a
/// `--state-file` overrides the argument (see [`run`]) and so can reintroduce a value the
/// argument itself was checked against. A start block of zero has no parent to replay from
/// and reaches `block_number - 1` in the fetch path, which wraps rather than panicking
/// (the workspace disables overflow checks).
fn validate_block_range(start_block: Option<u64>, end_block: Option<u64>) -> anyhow::Result<()> {
    let Some(start_block) = start_block else {
        return Ok(());
    };

    if start_block == 0 {
        return Err(anyhow::anyhow!("start_block {start_block} must be > 0 (need parent block)"));
    }

    if let Some(end_block) = end_block &&
        start_block > end_block
    {
        return Err(anyhow::anyhow!("start_block {start_block} must be <= end_block {end_block}"));
    }

    Ok(())
}

async fn run(cli: ExecutionVerifierCommand, cancel_token: CancellationToken) -> anyhow::Result<()> {
    // Use the stored starting block or the CLI-provided one, but only
    // if a persistence-file option is given
    let start_block = match cli.state_file {
        None => cli.start_block,
        Some(ref f) => read_verified_block(f)
            .inspect(|verified_block| {
                tracing::info!(
                    persisted_block_number = verified_block,
                    start_block_number = cli.start_block,
                    "Found persisted highest verified block number, overwriting `start-block` argument"
                );
            })
            .or(cli.start_block),
    };

    validate_block_range(start_block, cli.end_block)?;

    match cli.end_block {
        Some(end) => tracing::info!(
            start_block_number = start_block,
            end_block_number = end,
            "Using fixed block range"
        ),
        None => tracing::info!(start_block_number = start_block, "Following the head"),
    }

    // Check if l2_rpc is a URL or a file path
    let provider: RootProvider<Ethereum> = match cli.l2_rpc.as_str() {
        url if url.starts_with("ws://") || url.starts_with("wss://") => {
            ProviderBuilder::new().connect(url).await?.root().clone()
        }
        file_path => {
            if !std::path::Path::new(file_path).exists() {
                return Err(anyhow::anyhow!(
                    "Invalid L2 RPC {}. Only WS/WSS URLs and ipc file paths are supported.",
                    cli.l2_rpc,
                ));
            }
            let ipc = IpcConnect::new(cli.l2_rpc);
            ProviderBuilder::new().connect_ipc(ipc).await?.root().clone()
        }
    };

    let provider = Arc::new(provider);

    let mut handles = JoinSet::new();

    let subscription = provider.subscribe_blocks().await?;

    let chain_id = provider
        .get_chain_id()
        .await
        .map_err(|e| anyhow::anyhow!("Failed to get chain ID: {e}"))?;
    let rollup_config = match &cli.rollup_config {
        Some(path) => {
            let file = std::fs::File::open(path).map_err(|e| {
                anyhow::anyhow!("Failed to open rollup config {}: {e}", path.display())
            })?;
            let config: celo_registry::CeloRollupConfig =
                serde_json::from_reader(file).map_err(|e| {
                    anyhow::anyhow!("Failed to parse rollup config {}: {e}", path.display())
                })?;
            anyhow::ensure!(
                config.l2_chain_id == chain_id,
                "rollup config L2 chain ID {} does not match the RPC's chain ID {chain_id}",
                config.l2_chain_id
            );
            config
        }
        None => ROLLUP_CONFIGS
            .get(&chain_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Rollup config not found for chain ID {chain_id} \
                     (pass --rollup-config for chains not in the registry)"
                )
            })?
            .clone(),
    };

    let tracker = Arc::new(Mutex::new(VerifiedBlockTracker::new(start_block)));

    // Spawn the repeating task in the background
    let tracker_handle = tracker.clone();
    let cancel_token_clone = cancel_token.clone();
    let state_file_clone = cli.state_file.clone();
    let verified_block_store_task = tokio::spawn(async move {
        let mut interval = interval(PERSISTANCE_INTERVAL);

        loop {
            tokio::select! {
                _ = cancel_token_clone.cancelled() => {
                    break;
                }
                _ = interval.tick() => {
                    let tracker = tracker_handle.clone();
                    if let Err(e) = persist_verified_block(tracker,state_file_clone.as_ref()).await {
                        eprintln!("Error storing verified block: {e}");
                    }
                }
            }
        }
    });

    let metrics = Arc::new(Mutex::new(Metrics::new(Some(tracker.clone()))));
    if let (Some(start_block), Some(end_block)) = (start_block, cli.end_block) {
        handles.spawn(verify_block_range(
            start_block,
            end_block,
            provider.clone(),
            rollup_config.clone(),
            cli.concurrency,
            cancel_token.clone(),
            metrics.clone(),
            tracker.clone(),
        ));
    } else if let Some(start_block) = start_block {
        // Use dynamic concurrency for verify_new_heads
        // verify_block_range is running => 1
        // verify_block_range completes  => full capacity
        let verify_new_heads_concurrency = Arc::new(AtomicUsize::new(1));

        // The first head sets the end of the block range.
        let first_head_block = spawn_until_first_head(&mut handles, |first_head_tx| {
            verify_new_heads(
                provider.clone(),
                rollup_config.clone(),
                subscription,
                cancel_token.clone(),
                Some(first_head_tx),
                metrics.clone(),
                tracker.clone(),
                verify_new_heads_concurrency.clone(),
            )
        })
        .await?;
        let end = first_head_block - 1;
        let concurrency_handle = verify_new_heads_concurrency.clone();
        handles.spawn({
            let cancel_token = cancel_token.clone();
            let tracker = tracker.clone();
            async move {
                let result = verify_block_range(
                    start_block,
                    end,
                    provider.clone(),
                    rollup_config.clone(),
                    std::cmp::max(1, cli.concurrency - 1),
                    cancel_token.clone(),
                    metrics.clone(),
                    tracker.clone(),
                )
                .await;

                finish_backfill(result, &concurrency_handle, cli.concurrency)
            }
        });
    } else {
        handles.spawn(verify_new_heads(
            provider.clone(),
            rollup_config.clone(),
            subscription,
            cancel_token.clone(),
            None,
            metrics.clone(),
            tracker.clone(),
            Arc::new(AtomicUsize::new(cli.concurrency)),
        ));
    };

    // Process results as they complete, cancel on first error
    while let Some(result) = handles.join_next().await {
        match result {
            Ok(Err(e)) => {
                // Cancel any outstanding tasks, and wait for all tasks to finish
                cancel_token.cancel();
                handles.join_all().await;
                // Best effort: a persist failure must not mask the task error.
                if let Err(persist_err) =
                    persist_verified_block(tracker.clone(), cli.state_file.as_ref()).await
                {
                    tracing::error!("Error storing verified block: {persist_err}");
                }
                return Err(e);
            }
            Err(e) => {
                // Cancel any outstanding tasks, and wait for all tasks to finish
                cancel_token.cancel();
                handles.join_all().await;
                // Best effort: a persist failure must not mask the panic.
                if let Err(persist_err) =
                    persist_verified_block(tracker.clone(), cli.state_file.as_ref()).await
                {
                    tracing::error!("Error storing verified block: {persist_err}");
                }
                return Err(anyhow::anyhow!("Task panicked: {e}"));
            }
            _ => {}
        }
    }

    // Persist progress before exiting so short-lived runs don't lose work
    cancel_token.cancel();
    verified_block_store_task.await?;
    persist_verified_block(tracker.clone(), cli.state_file.as_ref()).await?;
    let highest_verified_block = tracker.lock().highest_verified_block();
    match cli.end_block {
        Some(end) if highest_verified_block < Some(end) => tracing::warn!(
            end_block_number = end,
            highest_verified_block,
            "Verification finished with unverified blocks in range"
        ),
        _ => tracing::info!(
            end_block_number = cli.end_block,
            highest_verified_block,
            "Verification finished"
        ),
    }
    Ok(())
}

fn finish_backfill(
    result: Result<()>,
    head_concurrency: &AtomicUsize,
    full_concurrency: usize,
) -> Result<()> {
    head_concurrency.store(full_concurrency, std::sync::atomic::Ordering::Relaxed);
    if let Err(error) = result {
        tracing::error!("Backfill verification failed; continuing to follow heads: {error:#}");
    }
    Ok(())
}

/// Spawns `follow_heads` and waits for the first head it sends.
///
/// `follow_heads` must own the only sender: that is how its exit ends the wait.
async fn spawn_until_first_head<F>(
    handles: &mut JoinSet<Result<()>>,
    follow_heads: impl FnOnce(mpsc::Sender<u64>) -> F,
) -> Result<u64>
where
    F: Future<Output = Result<()>> + Send + 'static,
{
    let (first_head_tx, mut first_head_rx) = mpsc::channel(1);
    handles.spawn(follow_heads(first_head_tx));
    first_head_rx
        .recv()
        .await
        .ok_or_else(|| anyhow::anyhow!("New-heads subscription ended before the first head"))
}

#[allow(clippy::too_many_arguments)]
async fn verify_new_heads(
    provider: Arc<RootProvider<Ethereum>>,
    rollup_config: celo_registry::CeloRollupConfig,
    subscription: Subscription<Header>,
    cancel_token: CancellationToken,
    first_head_tx: Option<mpsc::Sender<u64>>,
    metrics: Arc<Mutex<Metrics>>,
    tracker: Arc<Mutex<VerifiedBlockTracker>>,
    concurrency: Arc<AtomicUsize>,
) -> Result<()> {
    let mut first_block = true;

    let mut stream = subscription.into_stream();

    let mut last_verified_height: Option<u64> = None;

    while let Some(header) = stream.next().await {
        if cancel_token.is_cancelled() {
            break;
        }
        let num = header.number;

        if first_block {
            if let Some(first_head_tx) = &first_head_tx {
                first_head_tx.send(num).await?;
            }
            first_block = false;
        }

        let (start_block, end_block) = last_verified_height
            .map_or((num, num), |last_verified_height| (last_verified_height + 1, num));

        let current_concurrency = concurrency.load(std::sync::atomic::Ordering::Relaxed);
        if end_block > start_block {
            // Some heights skipped since last iteration
            tracing::info!(
                last_verified = start_block - 1,
                latest = end_block,
                gap = end_block - start_block + 1, // includes the latest head
                concurrency = current_concurrency,
                "Subscription gap detected, backfilling missing blocks"
            );
        }

        let result = verify_block_range(
            start_block,
            end_block,
            provider.clone(),
            rollup_config.clone(),
            current_concurrency,
            cancel_token.clone(),
            metrics.clone(),
            tracker.clone(),
        )
        .await;
        match result {
            Ok(_) => tracing::info!(block_number = header.number, "Head block verified"),
            Err(e) => tracing::warn!(
                block_number = header.number,
                "Head block verification failed: {}",
                e
            ),
        }
        last_verified_height = Some(num);
    }

    anyhow::ensure!(cancel_token.is_cancelled(), "New-heads subscription ended");
    Ok(())
}

/// Verifies execution for a single block
async fn verify_block(
    block_number: u64,
    provider: &RootProvider<Ethereum>,
    rollup_config: &celo_registry::CeloRollupConfig,
    metrics: Arc<Mutex<Metrics>>,
    tracker: Arc<Mutex<VerifiedBlockTracker>>,
) -> Result<u64> {
    let start = Instant::now();

    let (parent_header, executing_header, payload_attrs) =
        fetch_block_replay_inputs(provider, rollup_config, block_number)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

    fn execute<P: TrieDBProvider + std::fmt::Debug>(
        rollup_config: &celo_registry::CeloRollupConfig,
        trie_provider: P,
        parent_header: alloy_consensus::Sealed<alloy_consensus::Header>,
        payload_attrs: OpPayloadAttributes,
        block_number: u64,
    ) -> Result<celo_executor::CeloBlockBuildingOutcome> {
        CeloStatelessL2Builder::new(
            rollup_config,
            CeloEvmFactory::default(),
            trie_provider,
            NoopTrieHinter,
            parent_header,
        )
        .build_block(payload_attrs)
        .map_err(|e| anyhow::anyhow!("Failed to execute block {block_number}: {e}"))
    }

    // Preimages come from the node's execution witness, served by reth.
    let witness_provider = witness_trie_provider(provider, block_number).await.map_err(|e| {
        anyhow::anyhow!("block {block_number}: debug_executionWitness unavailable: {e}")
    })?;
    let outcome =
        execute(rollup_config, witness_provider, parent_header, payload_attrs, block_number)
            .inspect_err(|_| {
                metrics.lock().block_verification_completed(false, start.elapsed());
            })?;

    // Verify the result
    let verified = outcome.header.inner() == &executing_header;
    if !verified {
        tracing::warn!(
            block_number = block_number,
            expected_header = ?executing_header,
            actual_header = ?outcome.header.inner(),
            "Block verification failed header mismatch"
        );
    }
    metrics.lock().block_verification_completed(verified, start.elapsed());
    // Track mismatched blocks too: holding the watermark at a permanent mismatch would stop it and
    // the gauge for good. A fixed-range rerun therefore skips them; the warning above and the
    // `failed` metric report them.
    tracker.lock().add_verified_block(block_number);
    anyhow::ensure!(
        verified,
        "block {block_number}: locally executed header does not match the canonical header"
    );
    Ok(block_number)
}

/// Verifies execution for a range of blocks concurrently
#[allow(clippy::too_many_arguments)]
async fn verify_block_range(
    start_block: u64,
    end_block: u64,
    provider: Arc<RootProvider<Ethereum>>,
    rollup_config: celo_registry::CeloRollupConfig,
    concurrency: usize,
    cancel_token: CancellationToken,
    metrics: Arc<Mutex<Metrics>>,
    tracker: Arc<Mutex<VerifiedBlockTracker>>,
) -> Result<()> {
    let mut handles = JoinSet::new();
    let mut next_block = start_block;

    let spawn_verify = |handles: &mut JoinSet<Result<u64>>, block_number: u64| {
        let rollup_config = rollup_config.clone();
        let provider = provider.clone();
        let metrics = metrics.clone();
        let tracker = tracker.clone();
        handles.spawn(async move {
            verify_block(block_number, provider.as_ref(), &rollup_config, metrics, tracker).await
        });
    };

    // Spawn initial batch
    for _ in 0..concurrency {
        if cancel_token.is_cancelled() {
            break;
        }
        if next_block <= end_block {
            spawn_verify(&mut handles, next_block);
            next_block += 1;
        }
    }

    // Process results and spawn new tasks continuously. Failures don't stop the range — every
    // block gets verified and reported — but they must not vanish into the JoinSet either:
    // range-mode callers rely on the returned error for a non-zero exit code.
    let mut failures = 0u64;
    while let Some(joined) = handles.join_next().await {
        match joined {
            Ok(Ok(_)) => {}
            // A failed fetch/execution would otherwise vanish silently while the
            // persisted watermark stalls; surface it and keep verifying.
            Ok(Err(e)) => {
                tracing::error!("Block verification task failed: {e:#}");
                failures += 1;
            }
            Err(e) => {
                tracing::error!("Block verification task panicked: {e}");
                failures += 1;
            }
        }
        // Spawn next task if available
        if next_block <= end_block && !cancel_token.is_cancelled() {
            spawn_verify(&mut handles, next_block);
            next_block += 1;
        }
    }

    anyhow::ensure!(
        failures == 0,
        "{failures} block(s) in range [{start_block}, {end_block}] failed verification"
    );
    Ok(())
}

async fn persist_verified_block<P: AsRef<Path>>(
    tracker: Arc<Mutex<VerifiedBlockTracker>>,
    file_path: Option<P>,
) -> Result<()> {
    let mut tracker = tracker.lock();
    tracker.update_highest_verified_block();

    if let Some(highest_block) = tracker.highest_verified_block() {
        tracing::info!("Current highest verified block: {:?}", highest_block);
        if let Some(f) = file_path {
            let path = f.as_ref();
            let temp_path = path.with_extension("tmp");

            // Write to temporary file first
            std::fs::write(&temp_path, format!("{highest_block}")).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to write highest verified block to temp file {}: {}",
                    temp_path.display(),
                    e
                )
            })?;

            // Atomically rename to final file
            return std::fs::rename(&temp_path, path).map_err(|e| {
                anyhow::anyhow!(
                    "Failed to rename temp file {} to {}: {}",
                    temp_path.display(),
                    path.display(),
                    e
                )
            });
        }
    }
    Ok(())
}

fn read_verified_block<P: AsRef<Path>>(file_path: P) -> Option<u64> {
    let content = std::fs::read_to_string(file_path).ok()?;
    content.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    /// The arguments every invocation needs, so each case only varies what it tests.
    fn args(extra: &[&str]) -> Vec<String> {
        ["execution-verifier", "--l2-rpc", "ws://localhost:8546"]
            .iter()
            .chain(extra.iter())
            .map(|s| (*s).to_string())
            .collect()
    }

    fn parse(extra: &[&str]) -> Result<ExecutionVerifierCommand, clap::Error> {
        ExecutionVerifierCommand::try_parse_from(args(extra))
    }

    #[tokio::test]
    async fn failed_backfill_does_not_fail_head_following_task_group() {
        let responses = alloy_transport::mock::Asserter::new();
        responses.push_failure_msg("block RPC unavailable");
        let provider = ProviderBuilder::new().connect_mocked_client(responses).root().clone();
        let cancel = CancellationToken::new();
        let tracker = Arc::new(Mutex::new(VerifiedBlockTracker::new(Some(1))));
        let result = verify_block_range(
            1,
            1,
            Arc::new(provider),
            ROLLUP_CONFIGS.get(&42220).unwrap().clone(),
            1,
            cancel.clone(),
            Arc::new(Mutex::new(Metrics::new(None))),
            tracker.clone(),
        )
        .await;

        // Bounded range mode must still fail when its block cannot be verified.
        assert!(result.is_err());
        let head_concurrency = AtomicUsize::new(1);
        finish_backfill(result, &head_concurrency, 25)
            .expect("background backfill must not fail the head-following task group");
        assert_eq!(head_concurrency.load(std::sync::atomic::Ordering::Relaxed), 25);
        assert!(!cancel.is_cancelled());
        assert_eq!(tracker.lock().highest_verified_block(), None);
    }

    /// A closed subscription must fail the process, so a supervisor restarts it.
    #[tokio::test]
    async fn ended_head_subscription_is_an_error_unless_cancelled() {
        let follow_closed_subscription = |cancel_token, first_head_tx| {
            let (_, rx) = tokio::sync::broadcast::channel(1);
            let subscription =
                alloy_pubsub::RawSubscription { rx, local_id: Default::default() }.into_typed();
            let provider = ProviderBuilder::new()
                .connect_mocked_client(alloy_transport::mock::Asserter::new())
                .root()
                .clone();
            verify_new_heads(
                Arc::new(provider),
                ROLLUP_CONFIGS.get(&42220).unwrap().clone(),
                subscription,
                cancel_token,
                first_head_tx,
                Arc::new(Mutex::new(Metrics::new(None))),
                Arc::new(Mutex::new(VerifiedBlockTracker::new(None))),
                Arc::new(AtomicUsize::new(1)),
            )
        };

        let cancel = CancellationToken::new();
        let err = follow_closed_subscription(cancel.clone(), None).await.unwrap_err();
        assert!(err.to_string().contains("subscription ended"), "unexpected: {err}");

        let mut handles = JoinSet::new();
        let first_head = spawn_until_first_head(&mut handles, |first_head_tx| {
            follow_closed_subscription(cancel.clone(), Some(first_head_tx))
        });
        let err = tokio::time::timeout(Duration::from_secs(5), first_head)
            .await
            .expect("waiting for the first head hung")
            .unwrap_err();
        assert!(err.to_string().contains("before the first head"), "unexpected: {err}");

        cancel.cancel();
        follow_closed_subscription(cancel, None).await.expect("cancellation is a clean exit");
    }

    #[test]
    fn concurrency_rejects_zero() {
        // Zero spawns no tasks, so every mode reports success having verified nothing.
        let err = parse(&["--concurrency", "0"]).expect_err("zero concurrency must be rejected");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
    }

    #[test]
    fn concurrency_accepts_one_and_above() {
        assert_eq!(parse(&["--concurrency", "1"]).unwrap().concurrency, 1);
        assert_eq!(parse(&["--concurrency", "64"]).unwrap().concurrency, 64);
    }

    #[test]
    fn concurrency_defaults_to_25() {
        assert_eq!(parse(&[]).unwrap().concurrency, 25);
    }

    #[test]
    fn no_start_block_is_unconstrained() {
        // Follow-only mode: the tracker anchors on the first head it verifies.
        assert!(validate_block_range(None, None).is_ok());
    }

    #[test]
    fn start_block_zero_is_rejected() {
        let err = validate_block_range(Some(0), None).unwrap_err();
        assert!(err.to_string().contains("must be > 0"), "unexpected message: {err}");
    }

    #[test]
    fn start_block_zero_is_rejected_with_an_end_block() {
        // The zero check must precede the ordering check, so the message names the real fault.
        let err = validate_block_range(Some(0), Some(100)).unwrap_err();
        assert!(err.to_string().contains("must be > 0"), "unexpected message: {err}");
    }

    #[test]
    fn start_block_after_end_block_is_rejected() {
        let err = validate_block_range(Some(201), Some(200)).unwrap_err();
        assert!(err.to_string().contains("must be <= end_block"), "unexpected message: {err}");
    }

    #[test]
    fn range_bounds_are_inclusive() {
        assert!(validate_block_range(Some(200), Some(200)).is_ok());
        assert!(validate_block_range(Some(100), Some(200)).is_ok());
        assert!(validate_block_range(Some(1), None).is_ok());
    }

    /// Runs [`run`] with `--state-file` holding `contents` and returns its error.
    ///
    /// `--l2-rpc` names an IPC path that does not exist, so a range that passes validation
    /// fails at the provider step with "Invalid L2 RPC" instead of connecting anywhere.
    async fn run_with_state_file(contents: &str, extra: &[&str]) -> anyhow::Error {
        let dir = tempfile::tempdir().unwrap();
        let state_file = dir.path().join("state.txt");
        std::fs::write(&state_file, contents).unwrap();
        let l2_rpc = dir.path().join("missing.ipc");

        let mut argv = vec![
            "execution-verifier",
            "--l2-rpc",
            l2_rpc.to_str().unwrap(),
            "--state-file",
            state_file.to_str().unwrap(),
        ];
        argv.extend_from_slice(extra);
        let cli = ExecutionVerifierCommand::try_parse_from(argv).unwrap();

        run(cli, CancellationToken::new()).await.expect_err("run must fail")
    }

    /// A `--state-file` overrides `--start-block`, so the file's contents must face the
    /// same validation the argument does. Unchecked, a file holding `0` reaches the fetch
    /// path and wraps `block_number - 1` to `u64::MAX`, and a file holding a number past
    /// `--end-block` verifies nothing while exiting successfully.
    #[tokio::test]
    async fn run_validates_the_state_file_value_not_just_the_argument() {
        let err = run_with_state_file("0", &["--start-block", "1"]).await;
        assert!(err.to_string().contains("start_block 0 must be > 0"), "unexpected: {err}");

        let err = run_with_state_file("500", &["--start-block", "100", "--end-block", "200"]).await;
        assert!(
            err.to_string().contains("start_block 500 must be <= end_block 200"),
            "unexpected: {err}"
        );
    }

    /// An unparseable state file falls back to `--start-block`, which must still be
    /// validated.
    #[tokio::test]
    async fn run_validates_the_argument_when_the_state_file_is_unparseable() {
        let err = run_with_state_file("not a block number", &["--start-block", "0"]).await;
        assert!(err.to_string().contains("start_block 0 must be > 0"), "unexpected: {err}");
    }

    /// A valid resolved range gets past validation to the provider step.
    #[tokio::test]
    async fn run_accepts_a_valid_state_file_value() {
        let err = run_with_state_file("150", &["--start-block", "100", "--end-block", "200"]).await;
        assert!(err.to_string().contains("Invalid L2 RPC"), "unexpected: {err}");
    }
}
