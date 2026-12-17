//! Celo reth node binary.

use alloy_celo_evm::blocklist::FeeCurrencyBlocklist;
use alloy_primitives::Address;
use celo_reth::{
    CeloEvmConfig,
    celo_migrate_v2::CeloMigrateV2Command,
    chainspec::CeloChainSpecParser,
    download_repair::{
        PostDownloadAction, ensure_config_keeps_bodies, ensure_download_keeps_bodies,
        post_download_action, reconcile_migrated_index_checkpoints, url_download_requested,
    },
    node::{CeloConsensus, CeloNode, RollupArgs},
    payload::{
        DEFAULT_FEE_CURRENCY_LIMIT_FRACTION, FeeCurrencyLimits, parse_fee_currency_fraction,
    },
    proofs_rpc::CeloEthApiProofs,
    rpc::{
        celo_admin_module, celo_fee_history_module, celo_gas_price_module, celo_tx_module,
        make_celo_fee_api,
    },
    snapshot_manifest::CeloSnapshotManifestCommand,
    state_import::ImportCeloStateCommand,
};
use clap::{ArgGroup, ArgMatches, CommandFactory, FromArgMatches, Parser};
use futures_util::FutureExt;
use reth_chainspec::EthChainSpec;
use reth_cli_commands::{
    common::EnvironmentArgs,
    db,
    download::{DownloadCommand, DownloadDefaults},
    p2p, prune, re_execute, stage,
};
use reth_cli_runner::CliRunner;
use reth_cli_util::parse_duration_from_secs_or_ms;
use reth_db::DatabaseEnv;
use reth_db_api::database_metrics::DatabaseMetrics;
use reth_node_builder::{FullNodeComponents, NodeBuilder, WithLaunchContext};
use reth_node_core::{
    args::{DefaultPruningValues, LogArgs, OtlpInitStatus, OtlpLogsStatus, PruningArgs, TraceArgs},
    version::{default_reth_version_metadata, try_init_version_metadata},
};
use reth_node_metrics::recorder::install_prometheus_recorder;
use reth_optimism_chainspec::OpChainSpec;
use reth_optimism_cli::{Cli, commands::op_proofs};
use reth_optimism_exex::OpProofsExEx;
use reth_optimism_rpc::{
    debug::{DebugApiExt, DebugApiOverrideServer},
    eth::proofs::EthApiOverrideServer,
};
use reth_optimism_trie::{OpProofsStorage, db::MdbxProofsStorage};
use reth_prune_types::MINIMUM_UNWIND_SAFE_DISTANCE;
use reth_rpc_server_types::RethRpcModule;
use reth_tasks::TaskExecutor;
use reth_tracing::{Layers, TracingGuards};
use std::{collections::HashMap, ffi::OsString, path::Path, sync::Arc, time::Duration};
use tokio::time::sleep;
use tracing::{info, warn};

/// Subcommand name for the Celo state import.
const IMPORT_CELO_STATE: &str = "import-celo-state";
const STAGE: &str = "stage";
const DB: &str = "db";
const P2P: &str = "p2p";
const PRUNE: &str = "prune";
const RE_EXECUTE: &str = "re-execute";
const DOWNLOAD: &str = "download";
const SNAPSHOT_MANIFEST: &str = "snapshot-manifest";
const CELO_MIGRATE_V2: &str = "celo-migrate-v2";
const PROOFS: &str = "proofs";

/// All Celo-intercepted subcommand names. Each one is dispatched in `run_celo_subcommand`
/// against `CeloNode` instead of letting op-reth's `Cli` route it to `OpNode`.
const CELO_SUBCOMMANDS: &[&str] = &[
    IMPORT_CELO_STATE,
    STAGE,
    DB,
    P2P,
    PRUNE,
    RE_EXECUTE,
    DOWNLOAD,
    SNAPSHOT_MANIFEST,
    CELO_MIGRATE_V2,
    PROOFS,
];

/// Default snapshot manifest URLs for `celo-reth download`, served from the cLabs-operated
/// `snapshots.celo.org` publication endpoint. Override the upstream `--manifest-url` default
/// (empty → interactive selection against `snapshots.reth.rs`, an Ethereum-mainnet-only host).
///
/// The applied default is selected by `--chain`: `celo-sepolia` resolves to
/// [`DEFAULT_MANIFEST_URL_SEPOLIA`]; every other value — including the `--chain celo` default —
/// resolves to [`DEFAULT_MANIFEST_URL_MAINNET`]. Wired up in [`celo_cli_command`].
const DEFAULT_MANIFEST_URL_MAINNET: &str = "https://snapshots.celo.org/mainnet/manifest.json";
const DEFAULT_MANIFEST_URL_SEPOLIA: &str = "https://snapshots.celo.org/celo-sepolia/manifest.json";

/// Default chain ID embedded in `celo-reth snapshot-manifest` output. Overrides the upstream
/// `--chain-id` default of `1` (Ethereum mainnet).
const DEFAULT_CHAIN_ID: &str = "42220";

/// Public snapshot root for `celo-reth download` snapshot discovery — `--list-snapshots` and the
/// latest-snapshot auto-discovery (used when no `--url` / `--manifest-url` / `--manifest-path` is
/// given). Overrides the upstream Ethereum-only `snapshots.reth.rs`; the discovery API is derived
/// as `<SNAPSHOTS_SOURCE_URL>/api/snapshots`, a JSON index that must be published alongside the
/// snapshots for `--list-snapshots` to return results. Wired up in [`init_celo_download_defaults`].
const SNAPSHOTS_SOURCE_URL: &str = "https://snapshots.celo.org";

/// Top-level Celo-only subcommand wrapper.
///
/// Used only when intercepting Celo-owned paths from the binary's argv before handing the rest of
/// the CLI off to the upstream op-reth `Cli`.
#[derive(Debug, Parser)]
#[command(name = "celo-reth")]
struct CeloCli {
    #[command(subcommand)]
    command: CeloCommand,

    #[command(flatten)]
    logs: LogArgs,

    #[command(flatten)]
    traces: TraceArgs,
}

#[derive(Debug, clap::Subcommand)]
enum CeloCommand {
    /// Initialize a Celo Mainnet datadir from an L1 state dump.
    #[command(name = IMPORT_CELO_STATE)]
    ImportCeloState(Box<ImportCeloStateCommand>),
    /// Manipulate individual stages using Celo primitives.
    #[command(name = STAGE)]
    Stage(Box<stage::Command<CeloChainSpecParser>>),
    /// Database debugging utilities.
    #[command(name = DB)]
    Db(db::Command<CeloChainSpecParser>),
    /// P2P debugging utilities.
    #[command(name = P2P)]
    P2P(Box<p2p::Command<CeloChainSpecParser>>),
    /// Prune according to the configuration without any limits.
    #[command(name = PRUNE)]
    Prune(prune::PruneCommand<CeloChainSpecParser>),
    /// Re-execute blocks in parallel to verify historical sync correctness.
    #[command(name = RE_EXECUTE)]
    ReExecute(re_execute::Command<CeloChainSpecParser>),
    /// Download a Celo reth snapshot. Defaults `--manifest-url` to the cLabs-operated
    /// `snapshots.celo.org` endpoint for the selected `--chain` (Mainnet or Celo Sepolia);
    /// pass `--url`, `--manifest-url`, or `--manifest-path` to override. `--list-snapshots`
    /// lists available Celo snapshots from `snapshots.celo.org`.
    #[command(name = DOWNLOAD)]
    Download(Box<DownloadCommand<CeloChainSpecParser>>),
    /// Generate a chunked snapshot manifest from a local datadir (publisher tool).
    /// Defaults `--chain-id` to Celo Mainnet (42220).
    #[command(name = SNAPSHOT_MANIFEST)]
    SnapshotManifest(Box<CeloSnapshotManifestCommand>),
    /// Celo-aware v1 → v2 storage migration (skips the upstream stage-reset that would
    /// force a pipeline rebuild over the dummy pre-migration blocks).
    #[command(name = CELO_MIGRATE_V2)]
    CeloMigrateV2(Box<CeloMigrateV2Command>),
    /// Manage storage of historical proofs in expanded trie db in fault proof window.
    #[command(name = PROOFS)]
    Proofs(Box<op_proofs::Command<CeloChainSpecParser>>),
}

impl CeloCommand {
    fn chain_spec(&self) -> Option<&Arc<OpChainSpec>> {
        match self {
            Self::ImportCeloState(_) => None,
            Self::Stage(command) => command.chain_spec(),
            Self::Db(command) => command.chain_spec(),
            Self::P2P(command) => command.chain_spec(),
            Self::Prune(command) => command.chain_spec(),
            Self::ReExecute(command) => command.chain_spec(),
            Self::Download(command) => command.chain_spec(),
            Self::SnapshotManifest(_) => None,
            Self::CeloMigrateV2(_) => None,
            Self::Proofs(command) => command.chain_spec(),
        }
    }
}

/// Build the Celo clap [`Command`] with Celo-specific argument defaults applied. The defaults
/// override upstream values that are Ethereum-mainnet-centric (chain id 1, snapshots.reth.rs).
fn celo_cli_command() -> clap::Command {
    CeloCli::command()
        .mut_subcommand(SNAPSHOT_MANIFEST, |sub| {
            sub.mut_arg("chain_id", |a| a.default_value(DEFAULT_CHAIN_ID))
        })
        .mut_subcommand(DOWNLOAD, |sub| {
            // Per-chain default: only an explicit `--chain celo-sepolia` swaps in the Sepolia
            // manifest; everything else (incl. the `--chain celo` default and an omitted flag)
            // keeps the mainnet `default_value`.
            sub.mut_arg("manifest_url", |a| {
                a.default_value(DEFAULT_MANIFEST_URL_MAINNET).default_value_if(
                    "chain",
                    "celo-sepolia",
                    DEFAULT_MANIFEST_URL_SEPOLIA,
                )
            })
            // `--minimal` is rejected at runtime, see `reject_minimal_download`.
            .mut_arg("minimal", |a| a.hide(true))
            .mut_arg("non_interactive", |a| {
                a.help("Skip interactive component selection. Without `--with-*` flags, downloads the full node set.")
                    .long_help(None)
            })
            // `--url` (legacy single-archive) is rejected at runtime; hide it so the modular
            // manifest flags are the only advertised download path.
            .mut_arg("url", |a| a.hide(true))
            // Without enough transactions, upstream falls back to the minimal preset's body pruning,
            // which breaks op-node derivation.
            .group(ArgGroup::new("txs").args(["with_txs", "with_txs_since", "with_txs_distance"]))
            .mut_args(|a| match a.get_id().as_str() {
                "with_txs_distance" => a.value_parser(parse_txs_distance),
                id if id.starts_with("with_") && !id.starts_with("with_txs") => a.requires("txs"),
                _ => a,
            })
        })
}

/// Parse `download --with-txs-distance`, rejecting distances upstream raises to its minimum.
fn parse_txs_distance(value: &str) -> Result<u64, String> {
    let distance: u64 = value.parse().map_err(|e| format!("{e}"))?;
    if distance <= MINIMUM_UNWIND_SAFE_DISTANCE {
        return Err(format!(
            "must exceed {MINIMUM_UNWIND_SAFE_DISTANCE}: upstream raises smaller values to it, and \
             that few block bodies break op-node derivation"
        ));
    }
    Ok(distance)
}

/// Build the upstream op-reth clap [`Command`] with Celo-specific argument defaults applied.
///
/// `--rpc.txfeecap` defaults to 1000 CELO (matching op-geth's Celo fork) instead of upstream's
/// 1: at Celo gas prices a full-block tx costs several CELO, so the upstream default would
/// reject legitimate locally signed txs. The flag stays fully overridable, including `0` to
/// disable the cap. The order-preserving `mut_subcommands`/`mut_args` keep `node --help` in
/// upstream order.
fn upstream_cli_command() -> clap::Command {
    Cli::<CeloChainSpecParser, CeloArgs>::command_with_denied_args_hidden().mut_subcommands(|sub| {
        if sub.get_name() != "node" {
            return sub;
        }
        sub.mut_args(|a| if a.get_id() == "rpc_tx_fee_cap" { a.default_value("1000") } else { a })
    })
}

/// Refuse to start on a reth.toml with minimal body pruning, as datadirs from earlier minimal
/// downloads have, unless the command line sets body pruning, which takes precedence.
fn ensure_node_keeps_bodies(
    pruning: &PruningArgs,
    chain: &OpChainSpec,
    config_path: &Path,
) -> eyre::Result<()> {
    if pruning.prune_config(chain).is_some_and(|prune| prune.segments.bodies_history.is_some()) {
        return Ok(());
    }
    ensure_config_keeps_bodies(
        config_path,
        "Start `node` with `--full`, or rerun `download` with `--full --force`.",
    )
}

/// Parse `argv` into the upstream op-reth [`Cli`] with the Celo defaults from
/// [`upstream_cli_command`], rejecting op-reth's denied arguments (e.g. `--minimal`).
///
/// op-reth's `try_parse_with_denied_args_from` builds its own command, so it cannot carry our
/// defaults; it runs only for its denied-argument check and its result is discarded. Our
/// command parses first so `--help` shows the Celo defaults.
fn parse_upstream_cli(
    argv: &[OsString],
) -> Result<Cli<CeloChainSpecParser, CeloArgs>, clap::error::Error> {
    let mut matches = upstream_cli_command().try_get_matches_from(argv)?;
    Cli::<CeloChainSpecParser, CeloArgs>::try_parse_with_denied_args_from(argv)?;
    Cli::<CeloChainSpecParser, CeloArgs>::from_arg_matches_mut(&mut matches)
}

#[global_allocator]
static ALLOC: reth_cli_util::allocator::Allocator = reth_cli_util::allocator::new_allocator();

/// Celo-specific CLI extension arguments.
#[derive(Debug, Clone, clap::Args)]
pub struct CeloArgs {
    /// OP Stack rollup arguments.
    #[command(flatten)]
    pub rollup: RollupArgs,

    /// How long the payload builder waits for the shared sparse trie before falling back to a
    /// synchronous state-root calculation. Bare values are interpreted as seconds; use an
    /// explicit unit such as `500ms` or `2s`. Defaults to 750ms.
    ///
    /// This only takes effect when `--engine.share-sparse-trie-with-payload-builder` is enabled,
    /// state-root computation is enabled, and reth detects at least five available CPUs.
    #[arg(
        long = "builder.state-root-wait",
        value_name = "DURATION",
        value_parser = parse_duration_from_secs_or_ms,
    )]
    pub payload_state_root_wait: Option<Duration>,

    /// Per-fee-currency block space limits as fraction of block gas.
    ///
    /// Format: `address=fraction,address=fraction,...`
    /// Example: `0x765DE816845861e75A25fCA122bb6898B8B1282a=0.9,
    /// 0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73=0.5`
    #[arg(long = "celo.feecurrency.limits", value_name = "LIMITS")]
    pub fee_currency_limits: Option<String>,

    /// Default block space fraction for fee currencies not listed in `--celo.feecurrency.limits`.
    ///
    /// Native CELO transactions are always unrestricted regardless of this setting.
    #[arg(
        long = "celo.feecurrency.default",
        value_name = "FRACTION",
        default_value_t = DEFAULT_FEE_CURRENCY_LIMIT_FRACTION,
        value_parser = parse_fee_currency_fraction,
    )]
    pub fee_currency_default: f64,
}

/// Renders fee currency limits as `address=fraction,...`, sorted by address.
///
/// Sorted because `HashMap` iteration order is nondeterministic. The output uses the syntax
/// [`FeeCurrencyLimits::parse_limits`] accepts, so a logged value pastes back into
/// `--celo.feecurrency.limits`.
fn render_fee_currency_limits(limits: &HashMap<Address, f64>) -> String {
    let mut entries: Vec<(&Address, &f64)> = limits.iter().collect();
    entries.sort_unstable_by_key(|(addr, _)| *addr);
    entries.iter().map(|(addr, frac)| format!("{addr}={frac}")).collect::<Vec<_>>().join(",")
}

/// Rejects shared sparse-trie configurations that Reth would silently leave inactive.
fn validate_shared_sparse_trie(
    share_sparse_trie_with_payload_builder: bool,
    skip_state_root: bool,
    has_enough_parallelism: bool,
) -> eyre::Result<()> {
    if !share_sparse_trie_with_payload_builder {
        return Ok(())
    }

    eyre::ensure!(
        !skip_state_root,
        "--engine.share-sparse-trie-with-payload-builder cannot be used with --debug.skip-state-root"
    );
    eyre::ensure!(
        has_enough_parallelism,
        "--engine.share-sparse-trie-with-payload-builder requires at least five available CPUs"
    );
    Ok(())
}

/// Augment reth's version metadata with the celo-kona git SHA so `celo-reth --version` shows
/// both the upstream reth commit and the celo-kona commit that built the binary.
///
/// Must run before any clap command building that surfaces `--version`. The underlying global
/// is a [`OnceLock`], so the first call wins; we ignore the `Err` (already-set) case for safety
/// in tests or other entry points.
///
/// `CELO_KONA_GIT_SHA` / `CELO_KONA_GIT_SHA_LONG` are injected at compile time by
/// `crates/celo-reth/build.rs` from either the `CELO_KONA_GIT_SHA` build env (Docker build-arg
/// path) or `git rev-parse HEAD` (local cargo build path).
fn init_celo_version_metadata() {
    let mut meta = default_reth_version_metadata();
    let celo_sha = env!("CELO_KONA_GIT_SHA");
    let celo_sha_long = env!("CELO_KONA_GIT_SHA_LONG");
    // `short_version` is what reth's clap renders for `--version`. Keep reth's existing string
    // (which already includes reth's short SHA + build profile) and append the celo-kona SHA.
    meta.short_version = format!("{} / celo-kona {}", meta.short_version, celo_sha).into();
    // `long_version` is the multi-line output for `--version --verbose` style consumers.
    meta.long_version =
        format!("{}\nCelo-Kona Commit SHA: {}", meta.long_version, celo_sha_long).into();
    let _ = try_init_version_metadata(meta);
}

/// Point `celo-reth download`'s snapshot discovery at the cLabs-operated `snapshots.celo.org`
/// endpoint instead of the upstream Ethereum-only `snapshots.reth.rs`.
///
/// This drives `--list-snapshots` and the "latest snapshot" auto-discovery (both GET
/// `<source>/api/snapshots`), plus the generated `--url` help text. It is independent of the
/// `--manifest-url` default set in [`celo_cli_command`], which the normal download path uses — a
/// download with an explicit or defaulted `--manifest-url` never consults this discovery API, so
/// this only affects `--list-snapshots` and no-URL discovery.
///
/// The underlying global is a [`OnceLock`](std::sync::OnceLock), so the first call wins; the `Err`
/// (already-set) case is ignored for safety in tests / other entry points.
fn init_celo_download_defaults() {
    let _ = DownloadDefaults::default().with_snapshot_source_url(SNAPSHOTS_SOURCE_URL).try_init();
}

/// Pruning defaults whose minimal preset is the full one.
///
/// op-reth rejects `node --minimal` because the preset prunes block bodies, which op-node
/// derivation needs. `download` rejects `--minimal` too, but still uses the preset for
/// `--non-interactive` and as the interactive default.
fn celo_pruning_defaults() -> DefaultPruningValues {
    let mut defaults = DefaultPruningValues::default();
    defaults.minimal_prune_modes = defaults.full_prune_modes.clone();
    defaults
}

/// Reject `download --minimal`, matching op-reth's rejection of `node --minimal`.
fn reject_minimal_download(matches: &ArgMatches) -> eyre::Result<()> {
    if matches.get_flag("minimal") {
        eyre::bail!(
            "--minimal is not supported: it prunes block bodies, which op-node derivation needs. \
             Use --full or --archive."
        );
    }
    Ok(())
}

fn main() {
    init_celo_version_metadata();
    init_celo_download_defaults();
    celo_pruning_defaults().try_init().expect("pruning defaults are set only here");
    reth_cli_util::sigsegv_handler::install();

    if std::env::var_os("RUST_BACKTRACE").is_none() {
        unsafe {
            std::env::set_var("RUST_BACKTRACE", "1");
        }
    }

    // Intercept Celo-specific command paths before handing argv off to the upstream op-reth `Cli`.
    // We try parsing with `CeloCli` first; if it succeeds we own the dispatch. Position-independent
    // global flags (`-v`, `--chain`, OTLP flags …) make plain `argv[1]` matching unsafe — e.g.
    // `celo-reth -v stage unwind --chain celo` would otherwise fall through to op-reth and run
    // `stage` against `OpNode` primitives, reintroducing the CIP-64 decode panic this path exists
    // to avoid. On parse failure we fall through to op-reth, except when a Celo subcommand sits in
    // the subcommand slot (where we surface clap's own help/version/error output instead of a
    // confusing "unrecognized subcommand" from op-reth).
    let argv: Vec<OsString> = std::env::args_os().collect();
    let parsed = celo_cli_command()
        .try_get_matches_from(&argv)
        .and_then(|m| CeloCli::from_arg_matches(&m).map(|cli| (cli, m)));
    match parsed {
        Ok((cli, matches)) => {
            if let Err(err) = run_celo_subcommand(cli, &matches) {
                eprintln!("Error: {err:?}");
                std::process::exit(1);
            }
            return;
        }
        Err(e) if is_celo_subcommand_invocation(&argv) => e.exit(),
        Err(_) => { /* fall through to upstream `Cli` */ }
    }

    if let Err(err) = parse_upstream_cli(&argv).unwrap_or_else(|err| err.exit()).run(
        async move |builder, celo_args| {
            let node_config = builder.config();
            ensure_node_keeps_bodies(
                &node_config.pruning,
                &node_config.chain,
                &node_config.config.clone().unwrap_or_else(|| node_config.datadir().config()),
            )?;
            let tree_config = builder.config().tree_config();
            validate_shared_sparse_trie(
                tree_config.share_sparse_trie_with_payload_builder(),
                tree_config.skip_state_root(),
                tree_config.has_enough_parallelism(),
            )?;

            let rollup_args = celo_args.rollup;

            // Parse fee currency limits from CLI args.
            // If no explicit limits are provided, fall back to the chain's
            // built-in defaults (mainnet and Celo Sepolia; empty elsewhere).
            let chain_id = builder.config().chain.chain().id();
            let limits = celo_args.fee_currency_limits.as_deref().map_or_else(
                || FeeCurrencyLimits::defaults_for_chain(chain_id),
                FeeCurrencyLimits::parse_limits,
            );
            let fee_currency_limits =
                FeeCurrencyLimits { limits, default_limit: celo_args.fee_currency_default };

            // A registered currency missing from this map takes `default_limit` with no other
            // signal, and a key that names no registered currency is inert. Both are easy to
            // cause: `--celo.feecurrency.limits` replaces the chain defaults rather than merging
            // into them, and drops malformed entries silently. Log the resolved map so the
            // operator can see what actually took effect.
            let limits_source = if celo_args.fee_currency_limits.is_some() {
                "--celo.feecurrency.limits"
            } else {
                "chain defaults"
            };
            info!(
                target: "celo::payload",
                chain_id,
                source = limits_source,
                default_limit = fee_currency_limits.default_limit,
                limits = %render_fee_currency_limits(&fee_currency_limits.limits),
                "Resolved fee currency block space limits"
            );

            // Snapshot the historical-proofs fields before moving rollup_args into CeloNode.
            let RollupArgs {
                proofs_history,
                history,
                proofs_history_window,
                proofs_history_verification_interval,
                ..
            } = rollup_args.clone();
            let proofs_history_window = proofs_history_window.window;

            let blocklist = FeeCurrencyBlocklist::default();
            let node = CeloNode::new(rollup_args)
                .with_blocklist(blocklist.clone())
                .with_fee_currency_limits(fee_currency_limits);
            let node = if let Some(wait) = celo_args.payload_state_root_wait {
                node.with_payload_state_root_wait(wait)
            } else {
                node
            };

            // Historical-proofs ExEx (Bounded History Sidecar). When --proofs-history is
            // set, hand the MDBX store to `launch_celo_node`. When it is unset we still go
            // through `launch_celo_node` (with `None`), so the Celo RPC modules are wired
            // identically on every path.
            if proofs_history {
                let path = history.resolve_storage_path(builder.config().datadir().as_ref());
                info!(target: "reth::cli", "Using on-disk storage for proofs history");
                let mdbx = Arc::new(
                    MdbxProofsStorage::new(&path)
                        .map_err(|e| eyre::eyre!("Failed to create MdbxProofsStorage: {e}"))?,
                );
                if mdbx.holds_only_legacy_v1_data()? {
                    eyre::bail!(
                        "Proofs storage at {} only holds legacy v1 data. Delete the proofs \
                         storage directory (or use a fresh --proofs-history.storage-path), then \
                         run 'celo-reth proofs init --proofs-history.storage-path <PATH>'.",
                        path.display()
                    );
                }
                let proofs = ProofsHistoryConfig {
                    mdbx,
                    window: proofs_history_window,
                    verification_interval: proofs_history_verification_interval,
                };
                launch_celo_node(builder, node, blocklist, Some(proofs)).await
            } else {
                launch_celo_node(builder, node, blocklist, None).await
            }
        },
    ) {
        eprintln!("Error: {err:?}");
        std::process::exit(1);
    }
}

/// Whether `argv` invokes one of the Celo-owned subcommands (routes `main` to `CeloCli`).
///
/// We can't just scan argv for a subcommand name: that would also match the name appearing as an
/// option *value* (e.g. `node --datadir db`), wrongly routing upstream commands to `CeloCli`.
/// Instead we do a lenient re-parse (`ignore_errors`) that lets clap skip unknown/invalid tokens
/// but still resolve the real subcommand position past any global flags, then check that slot.
///
/// Help/version are disabled on this routing-only parse so clap treats `--help`/`--version` as
/// ordinary (now-unknown) flags that `ignore_errors` skips, rather than short-circuiting with no
/// subcommand resolved. That keeps routing correct for `<celo-subcommand> --help` (→ `CeloCli`, so
/// it prints that command's help) while top-level `--help` still resolves no subcommand (→ op-reth,
/// which owns the full command surface). The real dispatch below uses the unmodified args, so the
/// chosen CLI still renders help/version normally.
///
/// Additionally accepts `help <celo-subcommand>` (clap's auto-generated form). clap's `help`
/// subcommand short-circuits parsing before `subcommand_matches` populates, so we can't detect it
/// via the sniff above — fall back to a direct positional check at argv[1..=2]. Kept narrow
/// (not a full walk skipping global flags) so that a global flag value happening to equal `help`
/// can't mis-route an upstream invocation.
fn is_celo_subcommand_invocation(argv: &[OsString]) -> bool {
    if CeloCli::command()
        .ignore_errors(true)
        .disable_help_flag(true)
        .disable_version_flag(true)
        .try_get_matches_from(argv)
        .ok()
        .and_then(|matches| matches.subcommand_name().map(str::to_owned))
        .is_some_and(|name| CELO_SUBCOMMANDS.contains(&name.as_str()))
    {
        return true;
    }
    matches!(
        (argv.get(1), argv.get(2)),
        (Some(first), Some(second))
            if first == "help" && CELO_SUBCOMMANDS.iter().any(|s| second == *s)
    )
}

/// Dispatch the Celo-specific subcommand path.
///
/// Mirrors upstream `CliApp::run`: scope log dir to the chain name, init tracing (OTLP layers
/// then file/stdout), install the global Prometheus recorder so `--metrics` exporters in
/// subcommands have something to record, then dispatch the command.
fn run_celo_subcommand(mut cli: CeloCli, matches: &ArgMatches) -> eyre::Result<()> {
    if let Some(chain_spec) = cli.command.chain_spec() {
        cli.logs.log_file_directory =
            cli.logs.log_file_directory.join(chain_spec.chain().to_string());
    }

    let runner = CliRunner::try_default_runtime()?;
    let _guard = init_tracing(&runner, &mut cli.logs, &mut cli.traces)?;
    install_prometheus_recorder();

    let components = |spec: Arc<OpChainSpec>| {
        (CeloEvmConfig::celo(spec.clone()), Arc::new(CeloConsensus::new(spec)))
    };

    match cli.command {
        CeloCommand::ImportCeloState(cmd) => {
            let runtime = runner.runtime();
            runner.run_blocking_until_ctrl_c(cmd.execute(runtime))
        }
        CeloCommand::Stage(cmd) => {
            runner.run_command_until_exit(|ctx| cmd.execute::<CeloNode, _>(ctx, components))
        }
        CeloCommand::Db(cmd) => {
            runner.run_blocking_command_until_exit(|ctx| cmd.execute::<CeloNode>(ctx))
        }
        CeloCommand::P2P(cmd) => runner.run_until_ctrl_c(cmd.execute::<CeloNode>()),
        CeloCommand::Prune(cmd) => {
            runner.run_command_until_exit(|ctx| cmd.execute::<CeloNode>(ctx))
        }
        CeloCommand::ReExecute(cmd) => {
            let runtime = runner.runtime();
            runner.run_until_ctrl_c(cmd.execute::<CeloNode>(components, runtime))
        }
        // Download is chain-agnostic file shuttling; CeloNode satisfies the `N` type bound
        // without requiring Celo-aware decoding (archives are tarballs over MDBX + static files).
        // After it completes, transparently reconcile the index-stage checkpoints a
        // `rocksdb_indices`-less preset (`--full`/`--minimal`) reset to 0, so a migrated Celo chain
        // rebuilds them from the migration block instead of crash-looping on the header-only gap.
        CeloCommand::Download(cmd) => {
            let download_matches =
                matches.subcommand_matches(DOWNLOAD).expect("download subcommand matches present");
            if url_download_requested(download_matches) {
                eyre::bail!(
                    "celo-reth does not support `download --url` (legacy single-archive): it bypasses \
                     the modular finalizer and the migrated-chain checkpoint reconciliation. Use \
                     --manifest-url or --manifest-path.",
                );
            }
            reject_minimal_download(download_matches)?;
            let env = EnvironmentArgs::<CeloChainSpecParser>::from_arg_matches(download_matches)?;
            // Decide the post-download step from the parsed args before the async download runs, so
            // the borrowed `ArgMatches` isn't captured by the `'static` future.
            let action = post_download_action(download_matches);
            if action == PostDownloadAction::Reconcile && !download_matches.get_flag("force") {
                ensure_config_keeps_bodies(
                    &env.datadir.clone().resolve_datadir(env.chain.chain()).config(),
                    "`download` keeps it unless `--force` replaces the datadir.",
                )?;
            }
            runner.run_until_ctrl_c(async move {
                cmd.execute::<CeloNode>().await?;
                match action {
                    PostDownloadAction::Reconcile => {
                        ensure_download_keeps_bodies(&env)?;
                        reconcile_migrated_index_checkpoints(env)
                    }
                    PostDownloadAction::Skip => Ok(()),
                }
            })
        }
        // Snapshot manifest generation is synchronous: it reconciles lagging migrated-chain
        // stage checkpoints (MDBX read-write), then tars static files. No runtime needed.
        CeloCommand::SnapshotManifest(cmd) => cmd.execute(),
        CeloCommand::CeloMigrateV2(cmd) => {
            let runtime = runner.runtime();
            runner.run_blocking_until_ctrl_c(cmd.execute(runtime))
        }
        CeloCommand::Proofs(cmd) => {
            let runtime = runner.runtime();
            runner.run_blocking_until_ctrl_c(cmd.execute::<CeloNode>(runtime))
        }
    }
}

/// Wire OTLP layers, init file/stdout tracing, then surface the OTLP init status as
/// `info!`/`warn!` so users can tell whether their `--otlp.*` flags actually took effect.
/// Mirrors upstream `CliApp::init_tracing` (rust/op-reth/crates/cli/src/app.rs).
fn init_tracing(
    runner: &CliRunner,
    logs: &mut LogArgs,
    traces: &mut TraceArgs,
) -> eyre::Result<TracingGuards> {
    let mut layers = Layers::new();
    let otlp_status = runner.block_on(traces.init_otlp_tracing(&mut layers))?;
    let otlp_logs_status = runner.block_on(traces.init_otlp_logs(&mut layers))?;

    let guard = logs.init_tracing_with_layers(layers, false)?;
    info!(target: "reth::cli", "Initialized tracing, debug log directory: {}", logs.log_file_directory);

    match otlp_status {
        OtlpInitStatus::Started(endpoint) => {
            info!(target: "reth::cli", "Started OTLP {:?} tracing export to {endpoint}", traces.protocol);
        }
        OtlpInitStatus::NoFeature => {
            warn!(target: "reth::cli", "Provided OTLP tracing arguments do not have effect, compile with the `otlp` feature");
        }
        OtlpInitStatus::Disabled => {}
    }

    match otlp_logs_status {
        OtlpLogsStatus::Started(endpoint) => {
            info!(target: "reth::cli", "Started OTLP {:?} logs export to {endpoint}", traces.protocol);
        }
        OtlpLogsStatus::NoFeature => {
            warn!(target: "reth::cli", "Provided OTLP logs arguments do not have effect, compile with the `otlp-logs` feature");
        }
        OtlpLogsStatus::Disabled => {}
    }

    Ok(guard)
}

/// Configuration for the historical-proofs ExEx.
struct ProofsHistoryConfig {
    /// The MDBX-backed proofs store.
    mdbx: Arc<MdbxProofsStorage>,
    /// Number of blocks of proof history to retain.
    window: u64,
    /// Trie re-verification cadence in blocks (`0` disables verification).
    verification_interval: u64,
}

/// Launch the Celo node, optionally installing the historical-proofs sidecar.
///
/// This is the single launch path for the binary. It always wires the Celo RPC modules
/// (gas price / fee history / tx / admin), and — when `proofs` is `Some` — additionally
/// installs the proofs-history ExEx, its metrics task, and the `eth_getProof` RPC
/// override, all bound to the given MDBX store.
///
/// reth's builder treats `extend_rpc_modules` as a single-slot set/replace, so calling it
/// twice silently discards the first hook — the bug that shipped in PR #175 (the
/// proofs-history override was overwritten by the Celo modules override, and `eth_getProof`
/// always fell back to the slow historical-state path). The proofs override and the Celo
/// modules therefore share one closure. Routing the no-proofs case through here too keeps
/// that closure — and the Celo module wiring — defined exactly once.
async fn launch_celo_node(
    builder: WithLaunchContext<NodeBuilder<DatabaseEnv, OpChainSpec>>,
    node: CeloNode,
    blocklist: FeeCurrencyBlocklist,
    proofs: Option<ProofsHistoryConfig>,
) -> eyre::Result<()> {
    let mut node_builder = builder.node(node);

    // When enabled, install the ExEx + metrics task and keep the storage handle for the
    // RPC override below.
    let proofs_storage_rpc: Option<OpProofsStorage<Arc<MdbxProofsStorage>>> =
        if let Some(ProofsHistoryConfig { mdbx, window, verification_interval }) = proofs {
            let storage: OpProofsStorage<Arc<MdbxProofsStorage>> = mdbx.clone().into();
            let storage_exec = storage.clone();

            node_builder = node_builder
                .on_node_started(move |node| {
                    spawn_proofs_db_metrics(
                        node.task_executor,
                        mdbx,
                        node.config.metrics.push_gateway_interval,
                    );
                    Ok(())
                })
                .install_exex("proofs-history", async move |exex_context| {
                    Ok(OpProofsExEx::builder(exex_context, storage_exec)
                        .with_proofs_history_window(window)
                        .with_verification_interval(verification_interval)
                        .build()
                        .run()
                        .boxed())
                });

            Some(storage)
        } else {
            None
        };

    // Single consolidated extend_rpc_modules. Installs:
    //   1. proofs-history CeloEthApiProofs + DebugApiExt (override eth_getProof on the RPC and auth
    //      ports, and the debug_* sidecar methods) — only when enabled
    //   2. Celo gas / fee-history / tx modules — always; admin module only on transports where the
    //      `admin` namespace is enabled
    let handle = node_builder
        .extend_rpc_modules(move |ctx| {
            // 1. proofs-history RPC overrides (if enabled). Mirrors the OP launcher in
            //    ethereum-optimism/optimism @ kona-node/v1.5.1:
            //    rust/op-reth/crates/node/src/proof_history.rs.
            if let Some(storage_rpc) = proofs_storage_rpc {
                info!(
                    target: "reth::cli",
                    "Installing proofs-history RPC overrides (eth_getProof, debug_executePayload)"
                );
                let api_ext =
                    CeloEthApiProofs::new(ctx.registry.eth_api().clone(), storage_rpc.clone());
                let auth_api_ext =
                    CeloEthApiProofs::new(ctx.registry.eth_api().clone(), storage_rpc.clone());
                let debug_ext = DebugApiExt::new(
                    ctx.node().provider().clone(),
                    ctx.registry.eth_api().clone(),
                    storage_rpc,
                    ctx.node().task_executor().clone(),
                    ctx.node().evm_config().clone(),
                );
                let eth_replaced = ctx.modules.replace_configured(api_ext.into_rpc())?;
                let auth_eth_replaced =
                    ctx.auth_module.replace_auth_methods(auth_api_ext.into_rpc())?;
                let debug_replaced = ctx.modules.replace_configured(debug_ext.into_rpc())?;
                info!(
                    target: "reth::cli",
                    eth_replaced,
                    auth_eth_replaced,
                    debug_replaced,
                    "Proofs-history RPC overrides installed"
                );
            }

            // 2. Celo modules.
            let chain_id = ctx.config().chain.chain().id();
            let fee_currency_directory =
                celo_revm::constants::get_addresses(chain_id).fee_currency_directory;
            let fee_api = make_celo_fee_api(ctx.registry.eth_api().clone(), fee_currency_directory);
            let fee_api = std::sync::Arc::new(fee_api);
            let gas_module = celo_gas_price_module(fee_api.clone());
            ctx.modules.replace_configured(gas_module)?;

            let tx_module = celo_tx_module(fee_api.clone());
            ctx.modules.replace_configured(tx_module)?;

            let fee_history_module = celo_fee_history_module(fee_api);
            ctx.modules.replace_configured(fee_history_module)?;

            // Celo admin (fee-currency blocklist) methods, gated per transport on the
            // `admin` namespace via reth's own `merge_if_module_configured`: it installs
            // the methods on http/ws/ipc only when that transport's configured selection
            // contains `admin` (it checks `contains_http`/`contains_ws`/`contains_ipc`).
            // The default http/ws selection is eth/net/web3, which excludes admin, so these
            // blocklist methods are not exposed there unless the operator opts in. IPC
            // selects all modules and is on unless `--ipcdisable`, so they are on the IPC
            // socket by default; as in geth, the local socket's permissions guard it.
            // (`merge_configured` would also install them on http/ws without `admin`.)
            let admin_module = celo_admin_module(blocklist);
            ctx.modules.merge_if_module_configured(RethRpcModule::Admin, admin_module)?;
            Ok(())
        })
        .launch_with_debug_capabilities()
        .await?;
    handle.node_exit_future.await
}

/// Spawns a task that periodically reports metrics for the proofs DB.
///
/// Ported from ethereum-optimism/optimism @ kona-node/v1.5.1:
///   rust/op-reth/crates/node/src/proof_history.rs
fn spawn_proofs_db_metrics<S>(
    executor: TaskExecutor,
    storage: Arc<S>,
    metrics_report_interval: Duration,
) where
    S: DatabaseMetrics + Send + Sync + 'static,
{
    executor.spawn_critical_task("op-proofs-storage-metrics", async move {
        info!(
            target: "reth::cli",
            ?metrics_report_interval,
            "Starting op-proofs-storage metrics task"
        );

        loop {
            sleep(metrics_report_interval).await;
            storage.report_metrics();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Args as _;

    #[test]
    fn test_builder_state_root_wait_accepts_duration_override() {
        let matches = CeloArgs::augment_args(clap::Command::new("test"))
            .try_get_matches_from(["test", "--builder.state-root-wait", "2s"])
            .expect("state-root wait override should parse");

        assert_eq!(
            matches.get_one::<Duration>("payload_state_root_wait"),
            Some(&Duration::from_secs(2)),
        );
    }

    #[test]
    fn test_shared_sparse_trie_validation_matches_payload_builder_gate() {
        assert!(validate_shared_sparse_trie(false, true, false).is_ok());
        assert!(validate_shared_sparse_trie(true, false, true).is_ok());

        let err = validate_shared_sparse_trie(true, true, true).unwrap_err();
        assert!(err.to_string().contains("--debug.skip-state-root"), "unexpected error: {err}");

        let err = validate_shared_sparse_trie(true, false, false).unwrap_err();
        assert!(
            err.to_string().contains("at least five available CPUs"),
            "unexpected error: {err}"
        );
    }

    /// The Celo download source URL must derive the `/api/snapshots` discovery endpoint that
    /// `--list-snapshots` (and latest-snapshot auto-discovery) query, so the CLI lists Celo
    /// snapshots from `snapshots.celo.org` instead of the upstream Ethereum-only
    /// `snapshots.reth.rs`.
    #[test]
    fn test_celo_download_source_derives_celo_snapshot_api() {
        let defaults = DownloadDefaults::default().with_snapshot_source_url(SNAPSHOTS_SOURCE_URL);
        assert_eq!(defaults.snapshot_api_url.as_ref(), "https://snapshots.celo.org/api/snapshots");
    }

    #[test]
    fn test_render_fee_currency_limits_is_sorted_and_reparsable() {
        let limits =
            FeeCurrencyLimits::defaults_for_chain(celo_revm::constants::CELO_MAINNET_CHAIN_ID);
        let rendered = render_fee_currency_limits(&limits);

        let addrs: Vec<Address> =
            rendered.split(',').map(|e| e.split_once('=').unwrap().0.parse().unwrap()).collect();
        assert_eq!(addrs.len(), 5);
        assert!(addrs.windows(2).all(|w| w[0] < w[1]), "not sorted by address: {rendered}");

        assert_eq!(FeeCurrencyLimits::parse_limits(&rendered), limits);
    }

    /// `proofs unwind` decodes block bodies, so it must dispatch against `CeloNode`. If the Celo
    /// parse rejects it, argv falls through to op-reth's `OpNode` dispatch and panics on CIP-64.
    #[test]
    fn test_proofs_routes_to_celo_cli() {
        let argv = argv(&["celo-reth", "-v", "proofs", "unwind", "--target", "5"]);
        let matches = celo_cli_command().try_get_matches_from(&argv).expect("proofs must parse");
        let cli = CeloCli::from_arg_matches(&matches).expect("proofs must parse");
        assert!(matches!(cli.command, CeloCommand::Proofs(_)));
    }

    #[test]
    fn test_render_fee_currency_limits_of_an_empty_map_is_empty() {
        assert_eq!(render_fee_currency_limits(&HashMap::new()), "");
    }

    /// `--minimal` prunes block bodies to a fixed 10,064-block window, which derivation cannot
    /// tolerate. Only op-reth's denied-args parser rejects it; `clap::Parser::parse` builds the
    /// upstream command directly and accepts it silently.
    #[test]
    fn minimal_is_rejected() {
        let err = parse_upstream_cli(&argv(&["celo-reth", "node", "--minimal"]))
            .expect_err("--minimal must be rejected");
        assert!(err.to_string().contains("--minimal is not supported"), "unexpected error: {err}");
    }

    #[test]
    fn minimal_preset_matches_full() {
        let defaults = celo_pruning_defaults();
        assert_eq!(defaults.minimal_prune_modes, defaults.full_prune_modes);
        assert_eq!(defaults.minimal_prune_modes.bodies_history, None);
    }

    #[test]
    fn download_rejects_minimal() {
        let download = |args: &[&str]| {
            let matches = celo_cli_command()
                .try_get_matches_from(["celo-reth", "download"].iter().chain(args))
                .unwrap();
            reject_minimal_download(matches.subcommand_matches(DOWNLOAD).unwrap())
        };
        let err = download(&["--minimal"]).unwrap_err();
        assert!(err.to_string().contains("--minimal is not supported"), "{err}");
        for args in [[].as_slice(), &["--full"], &["-y"], &["--archive"]] {
            download(args).unwrap();
        }
    }

    #[test]
    fn download_requires_enough_transactions() {
        use clap::error::ErrorKind;
        let parse = |args: &str| {
            celo_cli_command().try_get_matches_from(
                ["celo-reth", "download"].into_iter().chain(args.split_whitespace()),
            )
        };

        for args in [
            "--with-receipts",
            "--with-receipts-since 1",
            "--with-receipts-distance 1",
            "--with-state-history",
            "--with-state-history-since 1",
            "--with-state-history-distance 1",
            "--with-rocksdb",
        ] {
            assert_eq!(
                parse(args).unwrap_err().kind(),
                ErrorKind::MissingRequiredArgument,
                "{args}"
            );
            for txs in ["--with-txs", "--with-txs-since 1", "--with-txs-distance 10065"] {
                parse(&format!("{args} {txs}")).unwrap();
            }
        }
        for distance in ["1", "10064"] {
            let err = parse(&format!("--with-txs-distance {distance}")).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::ValueValidation, "{distance}");
        }
        for args in ["", "--minimal", "--full", "-y --archive --without-rocksdb"] {
            parse(args).unwrap();
        }
    }

    #[test]
    fn node_without_denied_args_still_parses() {
        parse_upstream_cli(&argv(&["celo-reth", "node"]))
            .expect("a plain `node` invocation must still parse");
    }

    #[test]
    fn node_refuses_short_body_window_in_reth_toml() {
        use reth_optimism_cli::commands::Commands;
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("reth.toml");
        std::fs::write(&config_path, "[prune.segments.bodies_history]\ndistance = 10064\n")
            .unwrap();
        let check = |args: &[&str]| {
            let base = ["celo-reth", "node", "--chain", "celo-sepolia"];
            let cli = parse_upstream_cli(&argv(&[base.as_slice(), args].concat())).unwrap();
            let Commands::Node(node) = cli.command else { panic!("expected node") };
            ensure_node_keeps_bodies(&node.pruning, &node.chain, &config_path)
        };

        assert!(check(&[]).is_err());
        assert!(check(&["--prune.receipts.distance", "100000"]).is_err());
        for args in [["--full"].as_slice(), &["--prune.bodies.distance", "50000"]] {
            check(args).unwrap();
        }
    }

    fn argv(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn parsed_tx_fee_cap(args: &[&str]) -> u128 {
        use reth_optimism_cli::commands::Commands;
        match parse_upstream_cli(&argv(args)).expect("node invocation must parse").command {
            Commands::Node(node) => node.rpc.rpc_tx_fee_cap,
            other => panic!("expected the node command, got {other:?}"),
        }
    }

    /// `node`'s `--rpc.txfeecap` must default to 1000 CELO (op-geth Celo fork parity) instead
    /// of upstream's 1.
    #[test]
    fn test_txfeecap_defaults_to_1000_celo() {
        assert_eq!(parsed_tx_fee_cap(&["celo-reth", "node"]), 1000 * 10u128.pow(18));
    }

    /// An explicit `--rpc.txfeecap` must still override the raised default, including `0`
    /// (cap disabled).
    #[test]
    fn test_txfeecap_flag_overrides_default() {
        for (value, expected) in [("1", 10u128.pow(18)), ("0", 0), ("2.5", 25 * 10u128.pow(17))] {
            assert_eq!(
                parsed_tx_fee_cap(&["celo-reth", "node", "--rpc.txfeecap", value]),
                expected,
                "--rpc.txfeecap {value} must override the default"
            );
        }
    }

    /// The Celo default must show up in `node --help`, which is rendered from our command.
    #[test]
    fn test_txfeecap_help_shows_celo_default() {
        let err = parse_upstream_cli(&argv(&["celo-reth", "node", "--help"]))
            .expect_err("--help exits through clap's error path");
        let help = err.to_string();
        let line = help
            .lines()
            .skip_while(|l| !l.contains("--rpc.txfeecap"))
            .take_while(|l| !l.trim_start().starts_with("--") || l.contains("--rpc.txfeecap"))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(line.contains("[default: 1000]"), "unexpected help for --rpc.txfeecap:\n{line}");
    }
}
