//! Celo fee-currency-aware payload transaction filtering.
//!
//! Implements block space limits per fee abstraction token as specified at
//! <https://specs.celo.org/fee_abstraction.html#block-space-limits-per-fee-abstraction-token>.
//!
//! Each non-native fee currency is limited to a configurable fraction of the block gas limit.
//! Native CELO transactions are unrestricted. A transaction is admitted if its gas limit fits the
//! currency's remaining space, and is charged the gas it used.
//!
//! The same filter also drops transactions paying a blocklisted fee currency, and transactions
//! priced below the block's base fee.

use crate::{payload_metrics::committed_gas, pool::CeloPoolTx};
use alloy_celo_evm::blocklist::FeeCurrencyBlocklist;
use alloy_consensus::{Transaction, Typed2718};
use alloy_primitives::Address;
use reth_optimism_payload_builder::builder::OpPayloadTransactions;
use reth_payload_util::{BestPayloadTransactions, PayloadTransactions};
use reth_transaction_pool::{PoolTransaction, TransactionPool};
use std::collections::HashMap;

// ---------------------------------------------------------------------------
// FeeCurrencyLimits — parsed CLI configuration
// ---------------------------------------------------------------------------

/// Default fraction of block gas allowed for fee currencies that are not
/// explicitly configured. Matches op-geth's `DefaultFeeCurrencyLimit`.
pub const DEFAULT_FEE_CURRENCY_LIMIT_FRACTION: f64 = 0.5;

/// Parse and validate a fee-currency block-space fraction (the value of
/// `--celo.feecurrency.default`).
///
/// Rejects non-finite and out-of-range values at parse time. The field is a plain `f64`, and
/// the downstream cap is computed as `(block_gas_limit as f64 * fraction) as u64`. `clamp`
/// would let `NaN` through and `NaN as u64 == 0`, silently zeroing the default cap so the
/// sequencer drops every fee-currency tx not named in `--celo.feecurrency.limits`.
/// `(0.0..=1.0).contains` is `false` for `NaN` (and infinities), so this rejects them.
pub fn parse_fee_currency_fraction(s: &str) -> Result<f64, String> {
    let value: f64 = s.parse().map_err(|_| format!("`{s}` is not a valid number"))?;
    if (0.0..=1.0).contains(&value) {
        Ok(value)
    } else {
        Err(format!("fee currency fraction must be in [0.0, 1.0], got `{s}`"))
    }
}

/// Per-fee-currency block space limits.
///
/// Each entry maps a fee currency address to the maximum fraction of block gas
/// it may consume. Currencies not in the map use the `default_limit`.
/// Native CELO (fee_currency = None) is always unlimited.
#[derive(Debug, Clone)]
pub struct FeeCurrencyLimits {
    /// Per-currency gas fraction limits (0.0–1.0).
    pub limits: HashMap<Address, f64>,
    /// Default limit for currencies not explicitly listed.
    pub default_limit: f64,
}

impl Default for FeeCurrencyLimits {
    fn default() -> Self {
        Self { limits: HashMap::new(), default_limit: DEFAULT_FEE_CURRENCY_LIMIT_FRACTION }
    }
}

impl FeeCurrencyLimits {
    /// Returns the built-in per-currency gas limit defaults for the given chain.
    ///
    /// Keys must be addresses the chain's `FeeCurrencyDirectory` registers, since that is what a
    /// CIP-64 transaction carries in `feeCurrency`. USDT and USDC are 6-decimal and Celo prices
    /// gas in 18 decimals, so the directory registers a scaling *adapter* for each and the token
    /// address itself is never a valid `feeCurrency`. The cStables are 18-decimal and are
    /// registered directly. The fractions match op-geth's `miner/celo_defaults.go`.
    ///
    /// Other chains get an empty map and fall back to `default_limit` for every currency.
    pub fn defaults_for_chain(chain_id: u64) -> HashMap<Address, f64> {
        use alloy_primitives::address;
        match chain_id {
            celo_revm::constants::CELO_MAINNET_CHAIN_ID => HashMap::from([
                (address!("765DE816845861e75A25fCA122bb6898B8B1282a"), 0.9), // cUSD
                (address!("0E2A3e05bc9A16F5292A6170456A710cb89C6f72"), 0.9), // USDT adapter
                (address!("2F25deB3848C207fc8E0c34035B3Ba7fC157602B"), 0.9), // USDC adapter
                (address!("D8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73"), 0.5), // cEUR
                (address!("e8537a3d056DA446677B9E9d6c5dB704EaAb4787"), 0.5), // cREAL
            ]),
            celo_revm::constants::CELO_SEPOLIA_CHAIN_ID => HashMap::from([
                (address!("EF4d55D6dE8e8d73232827Cd1e9b2F2dBb45bC80"), 0.9), // cUSD
                (address!("e19447B12cb0d0220B2a501D8382be2f61CcF92a"), 0.9), // USDT
                (address!("bf1441Ea57f43f35f713431001f35742c88071c7"), 0.9), // USDC
                (address!("6B172e333e2978484261D7eCC3DE491E79764BbC"), 0.5), // cEUR
                (address!("13d68A1Bf4a8cB7d9feF54EF70401871b666269c"), 0.5), // cREAL
            ]),
            _ => HashMap::new(),
        }
    }

    /// Parse the `--celo.feecurrency.limits` CLI value.
    ///
    /// Format: `address=fraction,address=fraction,...`
    /// Addresses are not expected to be checksummed.
    pub fn parse_limits(s: &str) -> HashMap<Address, f64> {
        let mut map = HashMap::new();
        for pair in s.split(',') {
            let pair = pair.trim();
            if pair.is_empty() {
                continue;
            }
            if let Some((addr_str, frac_str)) = pair.split_once('=') &&
                let (Ok(addr), Ok(frac)) =
                    (addr_str.trim().parse::<Address>(), frac_str.trim().parse::<f64>()) &&
                (0.0..=1.0).contains(&frac)
            {
                map.insert(addr, frac);
            }
        }
        map
    }

    /// Returns the gas limit for a given fee currency address.
    /// Returns `None` (unlimited) for native CELO.
    fn max_gas_for_currency(
        &self,
        fee_currency: Option<Address>,
        block_gas_limit: u64,
    ) -> Option<u64> {
        let fc = fee_currency?;
        let fraction = self.limits.get(&fc).copied().unwrap_or(self.default_limit).clamp(0.0, 1.0);
        Some((block_gas_limit as f64 * fraction) as u64)
    }
}

// ---------------------------------------------------------------------------
// CeloPayloadTransactions — OpPayloadTransactions impl
// ---------------------------------------------------------------------------

/// Implements [`OpPayloadTransactions`] for Celo, wrapping the pool's best
/// transactions with per-fee-currency gas limit filtering.
///
/// **Note:** These per-currency gas limits only apply during sequencing (block
/// building from the pool). During derivation, `ConfigureEngineEvm::tx_iterator_for_payload`
/// in `lib.rs` bypasses `CeloPayloadTransactions` entirely, iterating over
/// the L2 block's pre-determined transaction list without any per-currency limits.
#[derive(Debug, Clone)]
pub struct CeloPayloadTransactions {
    limits: FeeCurrencyLimits,
    blocklist: FeeCurrencyBlocklist,
}

impl CeloPayloadTransactions {
    /// Create a new instance with the given fee currency limits and blocklist.
    pub const fn new(limits: FeeCurrencyLimits, blocklist: FeeCurrencyBlocklist) -> Self {
        Self { limits, blocklist }
    }

    /// Wrap a pool transaction iterator in the Celo sequencing filter: fee-currency blocklist,
    /// per-currency block space limits, and the base-fee guard.
    ///
    /// `attr` carries the base fee of the payload being built, the same value the builder uses
    /// to compute each transaction's miner tip.
    // Exposed for the integration tests under `tests/`, which drive the real payload builder
    // over this filter.
    #[doc(hidden)]
    pub fn filter_pool_transactions<I>(
        &self,
        inner: I,
        block_gas_limit: u64,
        attr: reth_transaction_pool::BestTransactionsAttributes,
    ) -> impl PayloadTransactions<Transaction = CeloPoolTx> + use<I>
    where
        I: PayloadTransactions<Transaction = CeloPoolTx>,
    {
        CeloFeeCurrencyFilter {
            inner,
            limits: self.limits.clone(),
            blocklist: self.blocklist.clone(),
            block_gas_limit,
            base_fee: attr.basefee,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        }
    }
}

impl OpPayloadTransactions<CeloPoolTx> for CeloPayloadTransactions {
    fn best_transactions<Pool>(
        &self,
        pool: Pool,
        attr: reth_transaction_pool::BestTransactionsAttributes,
    ) -> impl PayloadTransactions<Transaction = CeloPoolTx>
    where
        Pool: TransactionPool<Transaction = CeloPoolTx>,
    {
        // Evict stale blocklist entries before filtering. This is the only production caller of
        // `evict`; without it, txs in a blocklisted currency would be rejected by
        // `CeloFeeCurrencyFilter` below indefinitely — even past the 7200s TTL. Wall clock is
        // acceptable because the blocklist is a best-effort sequencing heuristic, not consensus
        // state; `FeeCurrencyBlocklist::evict` documents how it differs from the block
        // timestamps entries are recorded at.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        self.blocklist.evict(now);

        let block_gas_limit = pool.block_info().block_gas_limit;
        self.filter_pool_transactions(
            BestPayloadTransactions::new(pool.best_transactions_with_attributes(attr)),
            block_gas_limit,
            attr,
        )
    }
}

// ---------------------------------------------------------------------------
// CeloFeeCurrencyFilter — PayloadTransactions wrapper
// ---------------------------------------------------------------------------

/// The most recently yielded fee-currency transaction, not yet charged to its currency.
///
/// The builder executes at most this transaction before asking for the next one, so the gas
/// committed in between is the gas it used: zero if it was skipped or rejected.
#[derive(Debug, Clone, Copy)]
struct PendingFeeCurrencyCharge {
    fee_currency: Address,
    /// [`committed_gas`] when the transaction was yielded.
    committed_gas_before: u64,
}

/// Wraps a [`PayloadTransactions`] iterator and enforces per-fee-currency gas limits.
///
/// Transactions whose fee currency has exceeded its allotted fraction of block gas
/// are skipped (and their sender marked invalid). Native CELO transactions pass through
/// without any limit. The same skip-and-mark-invalid treatment applies to transactions paying
/// a blocklisted fee currency, and to transactions priced below the block's base fee.
#[derive(Debug)]
struct CeloFeeCurrencyFilter<I> {
    inner: I,
    limits: FeeCurrencyLimits,
    blocklist: FeeCurrencyBlocklist,
    /// Block gas limit from the pool, used to compute per-currency gas caps.
    block_gas_limit: u64,
    /// Base fee of the payload being built, in native CELO wei.
    base_fee: u64,
    /// Cumulative gas used per fee currency address.
    gas_used_per_currency: HashMap<Address, u64>,
    /// Charge for the most recently yielded fee-currency transaction, settled by the following
    /// `next` call.
    pending_charge: Option<PendingFeeCurrencyCharge>,
}

impl<I> PayloadTransactions for CeloFeeCurrencyFilter<I>
where
    I: PayloadTransactions<Transaction = CeloPoolTx>,
{
    type Transaction = CeloPoolTx;

    fn next(&mut self, ctx: ()) -> Option<Self::Transaction> {
        if let Some(charge) = self.pending_charge.take() {
            let committed = committed_gas();
            debug_assert!(
                committed >= charge.committed_gas_before,
                "committed gas went backwards: the filter must run on the builder's thread"
            );
            *self.gas_used_per_currency.entry(charge.fee_currency).or_insert(0) +=
                committed.saturating_sub(charge.committed_gas_before);
        }

        loop {
            let tx = self.inner.next(ctx)?;
            let fee_currency = tx.fee_currency();

            // Drop transactions the block's base fee prices out. The pool is supposed to never
            // offer one. The payload builder would also skip it (`effective_tip_per_gas` is
            // `None` → `mark_invalid`), but silently; this guard logs and counts it.
            // `CeloPoolTx` reports native-equivalent fees, so CIP-64 transactions are judged
            // against the base fee in native CELO, the same units the builder compares.
            if tx.effective_tip_per_gas(self.base_fee).is_none() {
                tracing::warn!(
                    target: "celo::payload",
                    tx_hash = ?tx.hash(),
                    sender = ?tx.sender(),
                    nonce = tx.nonce(),
                    tx_type = %format_args!("{:#x}", tx.ty()),
                    native_max_fee_per_gas = %tx.max_fee_per_gas(),
                    native_max_priority_fee_per_gas = ?tx.max_priority_fee_per_gas(),
                    ?fee_currency,
                    base_fee = self.base_fee,
                    "Skipping tx: fee cap below the block base fee"
                );
                metrics::counter!("celo_payload_skipped_total", "reason" => "underpriced")
                    .increment(1);
                self.inner.mark_invalid(tx.sender(), tx.nonce());
                continue;
            }

            // Check blocklist before gas limits
            if let Some(fc) = fee_currency &&
                self.blocklist.is_blocked(fc)
            {
                tracing::debug!(
                    target: "celo::payload",
                    ?fc,
                    "Skipping tx: fee currency is blocklisted"
                );
                metrics::counter!("celo_payload_skipped_total", "reason" => "blocklisted")
                    .increment(1);
                self.inner.mark_invalid(tx.sender(), tx.nonce());
                continue;
            }

            if let Some(max_gas) =
                self.limits.max_gas_for_currency(fee_currency, self.block_gas_limit)
            {
                let fc = fee_currency.unwrap(); // safe: max_gas is Some only when fee_currency is Some
                let used = self.gas_used_per_currency.get(&fc).copied().unwrap_or(0);
                if used + tx.gas_limit() > max_gas {
                    // This fee currency has exceeded its block space limit.
                    // Skip this tx and all descendants from the same sender.
                    tracing::debug!(
                        target: "celo::payload",
                        ?fc,
                        gas_used = used,
                        tx_gas = tx.gas_limit(),
                        max_gas,
                        "Skipping tx: fee currency block space limit exceeded"
                    );
                    metrics::counter!("celo_payload_skipped_total", "reason" => "gas_limit_exceeded")
                        .increment(1);
                    self.inner.mark_invalid(tx.sender(), tx.nonce());
                    continue;
                }
                self.pending_charge = Some(PendingFeeCurrencyCharge {
                    fee_currency: fc,
                    committed_gas_before: committed_gas(),
                });
            }
            // Native CELO (fee_currency = None): no limit applied

            return Some(tx);
        }
    }

    fn mark_invalid(&mut self, sender: Address, nonce: u64) {
        self.inner.mark_invalid(sender, nonce);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::address;

    #[test]
    fn test_parse_limits() {
        let limits = FeeCurrencyLimits::parse_limits(
            "0x765DE816845861e75A25fCA122bb6898B8B1282a=0.9,0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73=0.5",
        );
        assert_eq!(limits.len(), 2);
        assert_eq!(
            limits[&"0x765DE816845861e75A25fCA122bb6898B8B1282a".parse::<Address>().unwrap()],
            0.9
        );
        assert_eq!(
            limits[&"0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73".parse::<Address>().unwrap()],
            0.5
        );
    }

    #[test]
    fn test_parse_limits_empty() {
        let limits = FeeCurrencyLimits::parse_limits("");
        assert!(limits.is_empty());
    }

    #[test]
    fn test_parse_limits_invalid_address() {
        let limits = FeeCurrencyLimits::parse_limits("0xDEAD=0.5");
        assert!(limits.is_empty(), "Too-short address should be rejected");
    }

    #[test]
    fn test_parse_limits_invalid_fraction() {
        let limits = FeeCurrencyLimits::parse_limits(
            "0x765DE816845861e75A25fCA122bb6898B8B1282a=notanumber",
        );
        assert!(limits.is_empty(), "Non-numeric fraction should be rejected");
    }

    #[test]
    fn test_parse_limits_mixed_valid_invalid() {
        let limits = FeeCurrencyLimits::parse_limits(
            "0x765DE816845861e75A25fCA122bb6898B8B1282a=0.9,0xINVALID=0.5",
        );
        assert_eq!(limits.len(), 1, "Only valid entry should be kept");
        assert_eq!(
            limits[&"0x765DE816845861e75A25fCA122bb6898B8B1282a".parse::<Address>().unwrap()],
            0.9
        );
    }

    #[test]
    fn test_parse_limits_trailing_comma() {
        let limits =
            FeeCurrencyLimits::parse_limits("0x765DE816845861e75A25fCA122bb6898B8B1282a=0.9,");
        assert_eq!(limits.len(), 1, "Trailing comma should not cause error");
    }

    #[test]
    fn test_parse_limits_extra_whitespace() {
        let limits = FeeCurrencyLimits::parse_limits(
            " 0x765DE816845861e75A25fCA122bb6898B8B1282a = 0.9 , 0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73 = 0.5 ",
        );
        assert_eq!(limits.len(), 2, "Extra whitespace should be handled");
    }

    #[test]
    fn test_parse_limits_no_equals_sign() {
        let limits = FeeCurrencyLimits::parse_limits("0x765DE816845861e75A25fCA122bb6898B8B1282a");
        assert!(limits.is_empty(), "Entry without = should be ignored");
    }

    #[test]
    fn test_parse_limits_out_of_range_fractions() {
        let limits = FeeCurrencyLimits::parse_limits(
            "0x765DE816845861e75A25fCA122bb6898B8B1282a=-0.1,0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73=1.5",
        );
        assert!(limits.is_empty(), "Fractions outside 0.0..=1.0 should be rejected");
    }

    #[test]
    fn test_parse_limits_boundary_fractions_accepted() {
        let limits = FeeCurrencyLimits::parse_limits(
            "0x765DE816845861e75A25fCA122bb6898B8B1282a=0.0,0xD8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73=1.0",
        );
        assert_eq!(limits.len(), 2, "0.0 and 1.0 should both be accepted");
    }

    #[test]
    fn parse_fraction_accepts_unit_interval() {
        assert_eq!(parse_fee_currency_fraction("0.0").unwrap(), 0.0);
        assert_eq!(parse_fee_currency_fraction("0.5").unwrap(), 0.5);
        assert_eq!(parse_fee_currency_fraction("1.0").unwrap(), 1.0);
    }

    #[test]
    fn parse_fraction_rejects_nan_inf_and_out_of_range() {
        assert!(parse_fee_currency_fraction("NaN").is_err(), "NaN must be rejected");
        assert!(parse_fee_currency_fraction("inf").is_err(), "infinity must be rejected");
        assert!(parse_fee_currency_fraction("1.5").is_err(), "> 1.0 must be rejected");
        assert!(parse_fee_currency_fraction("-0.1").is_err(), "< 0.0 must be rejected");
        assert!(parse_fee_currency_fraction("abc").is_err(), "non-numeric must be rejected");
    }

    #[test]
    fn test_defaults_for_unknown_chain_is_empty() {
        let defaults = FeeCurrencyLimits::defaults_for_chain(0xdead_beef);
        assert!(defaults.is_empty(), "Unknown chains should fall back to default_limit");
    }

    /// Asserts `defaults_for_chain` returns exactly `expected`, address by address.
    fn assert_chain_defaults(chain_id: u64, expected: &[(Address, f64)]) {
        let defaults = FeeCurrencyLimits::defaults_for_chain(chain_id);
        assert_eq!(defaults.len(), expected.len(), "chain {chain_id}: wrong number of defaults");
        for (addr, fraction) in expected {
            assert_eq!(
                defaults.get(addr),
                Some(fraction),
                "chain {chain_id}: wrong limit for {addr}"
            );
        }
    }

    #[test]
    fn test_celo_sepolia_defaults() {
        assert_chain_defaults(
            celo_revm::constants::CELO_SEPOLIA_CHAIN_ID,
            &[
                (address!("EF4d55D6dE8e8d73232827Cd1e9b2F2dBb45bC80"), 0.9), // cUSD
                (address!("e19447B12cb0d0220B2a501D8382be2f61CcF92a"), 0.9), // USDT
                (address!("bf1441Ea57f43f35f713431001f35742c88071c7"), 0.9), // USDC
                (address!("6B172e333e2978484261D7eCC3DE491E79764BbC"), 0.5), // cEUR
                (address!("13d68A1Bf4a8cB7d9feF54EF70401871b666269c"), 0.5), // cREAL
            ],
        );
    }

    /// Mainnet USDT and USDC are reachable only through their `FeeCurrencyDirectory` adapters,
    /// so those are the addresses that must carry the 0.9 fraction.
    #[test]
    fn test_celo_mainnet_defaults() {
        assert_chain_defaults(
            celo_revm::constants::CELO_MAINNET_CHAIN_ID,
            &[
                (address!("765DE816845861e75A25fCA122bb6898B8B1282a"), 0.9), // cUSD
                (address!("0E2A3e05bc9A16F5292A6170456A710cb89C6f72"), 0.9), // USDT adapter
                (address!("2F25deB3848C207fc8E0c34035B3Ba7fC157602B"), 0.9), // USDC adapter
                (address!("D8763CBa276a3738E6DE85b4b3bF5FDed6D6cA73"), 0.5), // cEUR
                (address!("e8537a3d056DA446677B9E9d6c5dB704EaAb4787"), 0.5), // cREAL
            ],
        );

        // The underlying token addresses never appear in `feeCurrency`, so they must stay
        // absent from the map and fall back to the default limit.
        let defaults =
            FeeCurrencyLimits::defaults_for_chain(celo_revm::constants::CELO_MAINNET_CHAIN_ID);
        for (name, token) in [
            ("USDT", address!("48065fbbe25f71c9282ddf5e1cd6d6a887483d5e")),
            ("USDC", address!("cebA9300f2b948710d2653dD7B07f33A8B32118C")),
        ] {
            assert!(
                !defaults.contains_key(&token),
                "{name} token address must take the default limit, not a keyed one"
            );
        }
    }

    #[test]
    fn test_max_gas_for_currency_native() {
        let limits = FeeCurrencyLimits::default();
        // Native CELO (None) should be unlimited
        assert_eq!(limits.max_gas_for_currency(None, 30_000_000), None);
    }

    #[test]
    fn test_max_gas_for_currency_default() {
        let limits = FeeCurrencyLimits { limits: HashMap::new(), default_limit: 0.5 };
        let addr: Address = "0x765DE816845861e75A25fCA122bb6898B8B1282a".parse().unwrap();
        // Default 0.5 of 30M = 15M
        assert_eq!(limits.max_gas_for_currency(Some(addr), 30_000_000), Some(15_000_000));
    }

    #[test]
    fn test_max_gas_for_currency_specific() {
        let addr: Address = "0x765DE816845861e75A25fCA122bb6898B8B1282a".parse().unwrap();
        let mut map = HashMap::new();
        map.insert(addr, 0.9);
        let limits = FeeCurrencyLimits { limits: map, default_limit: 0.5 };
        // 0.9 of 30M = 27M
        assert_eq!(limits.max_gas_for_currency(Some(addr), 30_000_000), Some(27_000_000));
    }

    // -----------------------------------------------------------------------
    // CeloFeeCurrencyFilter tests
    // -----------------------------------------------------------------------

    use crate::{
        payload_metrics::record_committed_gas,
        pool::{CeloPoolTx, ExchangeRate},
    };
    use metrics_util::debugging::{DebugValue, DebuggingRecorder, Snapshotter};
    use reth_transaction_pool::PoolTransaction;

    /// Create a test CeloPoolTx with default fee values (1 Gwei fee cap, 100 wei tip).
    ///
    /// The identity exchange rate populates the native-fee cache, which CIP-64 txs leave empty
    /// at construction. Without it every fee accessor on a CIP-64 tx panics, and the filter
    /// reads fees on every tx it inspects.
    fn make_test_tx(fee_currency: Option<Address>, gas_limit: u64, sender: Address) -> CeloPoolTx {
        let mut tx =
            crate::test_utils::make_test_tx(fee_currency, gas_limit, 1_000_000_000, 100, sender);
        tx.apply_exchange_rate(ExchangeRate { numerator: 1, denominator: 1 });
        tx
    }

    /// A simple PayloadTransactions implementation backed by a Vec.
    struct VecPayloadTransactions {
        txs: Vec<CeloPoolTx>,
        invalid: Vec<(Address, u64)>,
    }

    impl PayloadTransactions for VecPayloadTransactions {
        type Transaction = CeloPoolTx;

        fn next(&mut self, _ctx: ()) -> Option<Self::Transaction> {
            if self.txs.is_empty() { None } else { Some(self.txs.remove(0)) }
        }

        fn mark_invalid(&mut self, sender: Address, nonce: u64) {
            self.invalid.push((sender, nonce));
            self.txs.retain(|tx| tx.sender() != sender);
        }
    }

    fn fc_addr(b: u8) -> Address {
        Address::with_last_byte(b)
    }

    #[test]
    fn filter_passes_native_celo_tx() {
        let sender = Address::with_last_byte(1);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(None, 21_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_some());
        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_native_celo_bypasses_the_per_currency_cap() {
        // A native CELO tx far above any per-currency cap (25M > 0.5*30M = 15M) must
        // still pass — native CELO is unlimited. (filter_passes_native_celo_tx only
        // uses a trivial 21k tx, so it never exercises "past the cap".)
        let sender = Address::with_last_byte(1);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(None, 25_000_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };
        assert!(filter.next(()).is_some(), "native CELO must bypass the per-currency cap");
        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_applies_per_currency_fraction_from_limits_map() {
        // fc_a configured at 0.9 (-> 27M cap), fc_b uses the 0.5 default (-> 15M cap)
        // on a 30M block. A 20M tx passes for fc_a but is skipped for fc_b — proving
        // the filter applies the per-address fraction, not just the default.
        let sender_a = Address::with_last_byte(1);
        let sender_b = Address::with_last_byte(2);
        let fc_a = fc_addr(10);
        let fc_b = fc_addr(11);
        let mut limits = FeeCurrencyLimits::default();
        limits.limits.insert(fc_a, 0.9);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc_a), 20_000_000, sender_a),
                    make_test_tx(Some(fc_b), 20_000_000, sender_b),
                ],
                invalid: vec![],
            },
            limits,
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };
        let t1 = filter.next(()).unwrap();
        assert_eq!(t1.fee_currency(), Some(fc_a), "fc_a 20M is under its 27M (0.9) cap");
        assert!(filter.next(()).is_none(), "fc_b 20M exceeds its 15M (0.5 default) cap");
    }

    #[test]
    fn filter_skips_when_gas_limit_exceeded() {
        let sender = Address::with_last_byte(1);
        let fc = fc_addr(10);
        // Limit = 0.5 * 30M = 15M. Tx with 16M gas should be skipped.
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(Some(fc), 16_000_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_tracks_gas_per_currency_independently() {
        let sender_a = Address::with_last_byte(1);
        let sender_b = Address::with_last_byte(2);
        let fc_a = fc_addr(10);
        let fc_b = fc_addr(11);
        // Each currency can use 15M (0.5 * 30M)
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc_a), 10_000_000, sender_a),
                    make_test_tx(Some(fc_b), 10_000_000, sender_b),
                    // This should be skipped: fc_a would be at 20M > 15M
                    make_test_tx(Some(fc_a), 10_000_000, sender_a),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        // First two should pass (different currencies)
        let tx1 = filter.next(()).unwrap();
        assert_eq!(tx1.fee_currency(), Some(fc_a));
        record_committed_gas(10_000_000);
        let tx2 = filter.next(()).unwrap();
        assert_eq!(tx2.fee_currency(), Some(fc_b));
        record_committed_gas(10_000_000);
        // Third should be skipped (fc_a exceeded)
        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_skips_blocklisted_currency() {
        let sender = Address::with_last_byte(1);
        let fc = fc_addr(10);
        let blocklist = FeeCurrencyBlocklist::default();
        blocklist.block_currency(fc, 1000);

        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(Some(fc), 21_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist,
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_exactly_at_gas_limit_passes() {
        // tx uses exactly 15M gas = 0.5 * 30M → condition is used + gas > max, so equal passes
        let sender = Address::with_last_byte(1);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(Some(fc), 15_000_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(), // max = 0.5 * 30M = 15M
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_some(), "Tx using exactly the gas limit should pass");
        assert!(filter.next(()).is_none());
    }

    #[test]
    fn filter_two_senders_same_currency_second_skipped() {
        // sender_a sends 10M gas, sender_b sends 8M gas, both using the same fc.
        // After sender_a's tx: used=10M. sender_b's 8M would bring total to 18M > 15M → skipped.
        let sender_a = Address::with_last_byte(1);
        let sender_b = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc), 10_000_000, sender_a),
                    make_test_tx(Some(fc), 8_000_000, sender_b),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(), // max = 15M
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        let tx1 = filter.next(()).expect("sender_a tx should pass");
        assert_eq!(tx1.fee_currency(), Some(fc));
        record_committed_gas(10_000_000);
        // sender_b's tx is skipped (cumulative 10M + 8M = 18M > 15M)
        assert!(filter.next(()).is_none(), "sender_b tx should be skipped");
    }

    #[test]
    fn filter_passes_after_blocklist_eviction() {
        let sender = Address::with_last_byte(1);
        let fc = fc_addr(10);
        let blocklist = FeeCurrencyBlocklist::default();

        // Block the currency at timestamp 1000
        blocklist.block_currency(fc, 1000);
        assert!(blocklist.is_blocked(fc));

        // Evict stale entries at timestamp 8201 (> 1000 + 7200 TTL)
        blocklist.evict(8201);
        assert!(!blocklist.is_blocked(fc), "Currency should be unblocked after TTL eviction");

        // Now the filter should pass the tx through
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(Some(fc), 21_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist,
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_some(), "Tx should pass after blocklist eviction");
    }

    #[test]
    fn filter_drops_rejected_fee_currency_charge() {
        let sender_a = Address::with_last_byte(1);
        let sender_b = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc), 10_000_000, sender_a),
                    make_test_tx(Some(fc), 8_000_000, sender_b),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        let rejected = filter.next(()).expect("first tx should fit");
        filter.mark_invalid(rejected.sender(), rejected.nonce());

        let next = filter.next(()).expect("rejected tx must not be charged");
        assert_eq!(next.sender(), sender_b);
        assert_eq!(next.fee_currency(), Some(fc));
    }

    #[test]
    fn filter_charges_gas_used_not_gas_limit() {
        // Cap: 0.5 * 30M = 15M. Charging A's 15M gas limit would leave no room for B.
        let sender_a = Address::with_last_byte(1);
        let sender_b = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc), 15_000_000, sender_a),
                    make_test_tx(Some(fc), 14_000_000, sender_b),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert_eq!(filter.next(()).unwrap().sender(), sender_a);
        record_committed_gas(71_000);
        assert_eq!(filter.next(()).unwrap().sender(), sender_b);
        assert_eq!(filter.gas_used_per_currency.get(&fc).copied(), Some(71_000));
    }

    #[test]
    fn filter_does_not_charge_native_gas_to_a_fee_currency() {
        let fc_sender = Address::with_last_byte(1);
        let native_sender = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(Some(fc), 1_000_000, fc_sender),
                    make_test_tx(None, 10_000_000, native_sender),
                    // Fits exactly if only the first tx's gas was charged to `fc`.
                    make_test_tx(Some(fc), 15_000_000 - 71_000, fc_sender),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert_eq!(filter.next(()).unwrap().sender(), fc_sender);
        record_committed_gas(71_000);
        assert_eq!(filter.next(()).unwrap().sender(), native_sender);
        record_committed_gas(10_000_000);
        assert_eq!(filter.next(()).unwrap().sender(), fc_sender);
        assert_eq!(filter.gas_used_per_currency.get(&fc).copied(), Some(71_000));
    }

    #[test]
    fn filter_native_rejection_does_not_change_fee_currency_charge() {
        let native_sender = Address::with_last_byte(1);
        let fee_currency_sender = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![
                    make_test_tx(None, 30_000_000, native_sender),
                    make_test_tx(Some(fc), 15_000_000, fee_currency_sender),
                ],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 0,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        let rejected = filter.next(()).expect("native tx should bypass the fee-currency cap");
        filter.mark_invalid(rejected.sender(), rejected.nonce());

        assert_eq!(filter.next(()).unwrap().sender(), fee_currency_sender);
    }

    // -----------------------------------------------------------------------
    // Base-fee guard
    // -----------------------------------------------------------------------

    /// Base fee used by the guard tests: far above `make_test_tx`'s 1 Gwei fee cap.
    const GUARD_BASE_FEE: u64 = 25_000_000_000;

    /// Drains `snapshotter` and returns the recorded value of one metric.
    fn metric_value(snapshotter: &Snapshotter, name: &str, labels: &[(&str, &str)]) -> DebugValue {
        snapshotter
            .snapshot()
            .into_vec()
            .into_iter()
            .find(|(key, _, _, _)| {
                key.key().name() == name &&
                    labels.iter().all(|(wanted_key, wanted_value)| {
                        key.key().labels().any(|label| {
                            label.key() == *wanted_key && label.value() == *wanted_value
                        })
                    })
            })
            .map(|(_, _, _, value)| value)
            .unwrap_or_else(|| panic!("missing metric {name} with labels {labels:?}"))
    }

    /// A CIP-64 tx with a 10 Gwei fee-currency fee cap, converted to native by `rate`.
    fn cip64_tx_at_rate(fc: Address, sender: Address, rate: ExchangeRate) -> CeloPoolTx {
        let mut tx = crate::test_utils::make_test_tx(
            Some(fc),
            21_000,
            10_000_000_000,
            1_000_000_000,
            sender,
        );
        tx.apply_exchange_rate(rate);
        tx
    }

    #[test]
    fn filter_drops_tx_priced_below_the_base_fee() {
        let sender = Address::with_last_byte(1);
        let recorder = DebuggingRecorder::new();
        let snapshotter = recorder.snapshotter();
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(None, 21_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: GUARD_BASE_FEE,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        metrics::with_local_recorder(&recorder, || {
            assert!(
                filter.next(()).is_none(),
                "a tx whose fee cap is below the base fee must not reach the builder"
            );
        });

        assert_eq!(filter.inner.invalid, vec![(sender, 0)], "the sender must be marked invalid");
        assert_eq!(
            metric_value(&snapshotter, "celo_payload_skipped_total", &[("reason", "underpriced")]),
            DebugValue::Counter(1),
        );
    }

    #[test]
    fn filter_keeps_tx_priced_exactly_at_the_base_fee() {
        // `make_test_tx` caps at 1 Gwei, so at a 1 Gwei base fee the miner tip is `Some(0)` —
        // a valid tip, and the builder executes the tx for free.
        let sender = Address::with_last_byte(1);
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(None, 21_000, sender)],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: 1_000_000_000,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        assert!(filter.next(()).is_some(), "a zero tip is a valid tip");
        assert!(filter.inner.invalid.is_empty(), "a zero-tip tx must not be marked invalid");
    }

    /// The guard compares native-equivalent fees, so a fee currency worth more than CELO keeps
    /// a tx whose fee-currency cap reads below the base fee.
    #[test]
    fn filter_judges_cip64_fee_caps_in_native_units() {
        let sender = Address::with_last_byte(1);
        let fc = fc_addr(10);

        // 1 FC = 10 native: the 10 Gwei cap is 100 Gwei native, above the 25 Gwei base fee.
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![cip64_tx_at_rate(
                    fc,
                    sender,
                    ExchangeRate { numerator: 1, denominator: 10 },
                )],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: GUARD_BASE_FEE,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };
        assert_eq!(
            filter.next(()).expect("native equivalent is above the base fee").fee_currency(),
            Some(fc),
        );

        // 1 FC = 1 native: the same 10 Gwei cap is below the 25 Gwei base fee.
        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![cip64_tx_at_rate(
                    fc,
                    sender,
                    ExchangeRate { numerator: 1, denominator: 1 },
                )],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: GUARD_BASE_FEE,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };
        assert!(filter.next(()).is_none(), "at a 1:1 rate the same cap is underpriced");
        assert_eq!(filter.inner.invalid, vec![(sender, 0)]);
    }

    #[test]
    fn filter_does_not_charge_an_underpriced_cip64_tx() {
        // The fee currency's cap is 0.5 * 30M = 15M, so a charge for the dropped
        // 15M tx would push the second one over it.
        let underpriced_sender = Address::with_last_byte(1);
        let priced_sender = Address::with_last_byte(2);
        let fc = fc_addr(10);
        let mut priced = crate::test_utils::make_test_tx(
            Some(fc),
            15_000_000,
            50_000_000_000,
            1_000_000_000,
            priced_sender,
        );
        priced.apply_exchange_rate(ExchangeRate { numerator: 1, denominator: 1 });

        let mut filter = CeloFeeCurrencyFilter {
            inner: VecPayloadTransactions {
                txs: vec![make_test_tx(Some(fc), 15_000_000, underpriced_sender), priced],
                invalid: vec![],
            },
            limits: FeeCurrencyLimits::default(),
            blocklist: FeeCurrencyBlocklist::default(),
            block_gas_limit: 30_000_000,
            base_fee: GUARD_BASE_FEE,
            gas_used_per_currency: HashMap::new(),
            pending_charge: None,
        };

        let yielded = filter.next(()).expect("the well-priced tx must still fit the cap");
        assert_eq!(yielded.sender(), priced_sender);
        record_committed_gas(1_000_000);
        assert!(filter.next(()).is_none());
        assert_eq!(
            filter.gas_used_per_currency.get(&fc).copied(),
            Some(1_000_000),
            "only the yielded tx may be charged against the currency's cap"
        );
        assert_eq!(filter.inner.invalid, vec![(underpriced_sender, 0)]);
    }
}
