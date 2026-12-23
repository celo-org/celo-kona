//!Handler related to Celo chain

use crate::{
    CeloContext,
    constants::{
        CELO_SYSTEM_ADDRESS, FEE_BALANCE_READ_MARKER, FEE_BASE_FEE_OVERFLOW_PREFIX,
        FEE_CREDIT_ERROR_PREFIX, FEE_DEBIT_ERROR_PREFIX, get_addresses,
    },
    contracts::{CoreContractError, core_contracts::debug_assert_call_depth_unchanged, erc20},
    evm::CeloEvm,
    fee_currency_context::FeeCurrencyContext,
    transaction::{CeloTxTr, Cip64Info},
    units::{Fc, FcU256, NativeU256},
};
use alloy_primitives::{Address, B256, b256, keccak256};
use celo_alloy_consensus::CeloTxType;
use op_revm::{
    L1BlockInfo, OpHaltReason, OpSpecId,
    constants::{L1_FEE_RECIPIENT, OPERATOR_FEE_RECIPIENT},
    handler::IsTxError,
    transaction::{OpTransactionError, OpTxTr, deposit::DEPOSIT_TRANSACTION_TYPE},
};
use revm::{
    Database, Inspector,
    context::{LocalContextTr, journal::JournalInner, result::InvalidTransaction},
    context_interface::{
        Block, Cfg, ContextTr, JournalTr, Transaction,
        cfg::{GasId, gas_params::Eip2780TxInfo},
        journaled_state::account::JournaledAccountTr,
        result::{EVMError, ExecutionResult, FromStringError},
    },
    handler::{
        EvmTr, FrameResult, Handler, PrecompileProvider, SYSTEM_ADDRESS,
        evm::FrameTr,
        handler::EvmTrError,
        pre_execution::validate_account_nonce_and_code,
        validation::{validate_initial_tx_gas_with_gas_params, validate_priority_fee_tx},
    },
    inspector::InspectorHandler,
    interpreter::{GasTracker, InitialAndFloorGas, InterpreterResult, interpreter::EthInterpreter},
    primitives::U256,
};
use std::{boxed::Box, format, string::ToString};
use tracing::{info, trace, warn};

/// Transactions with wrong chain IDs that were accepted historically due to a bug in
/// op-geth's EIP-2930 sender recovery (tx.ChainId() instead of the network's chain ID).
/// They must be accepted during historical sync to avoid a hard fork.
/// See <https://github.com/celo-org/op-geth/issues/454>.
///
/// Each entry: `(tx_hash, network_chain_id, block_number)`.
const LEGACY_CHAIN_ID_EXCEPTIONS: [(B256, u64, u64); 2] = [
    // Celo Sepolia block 12531083 - tx had chain_id 11162320 instead of 11142220
    (
        b256!("4564b9903cfe18814ffc2696e1ad141d9cc3a549dc4f5726e15f7be2e0ccaa25"),
        11142220, // Celo Sepolia chain ID
        12531083,
    ),
    // Celo Mainnet block 53619115 - tx had chain_id 44787 instead of 42220
    (
        b256!("d6bdf3261df7e7a4db6bbc486bf091eb62dfd2883e335c31219b6a37d3febca1"),
        42220, // Celo Mainnet chain ID
        53619115,
    ),
];

/// CIP-64 transactions that were included in a canonical block even though the sender's
/// fee-currency balance did not cover `gas_limit * max_fee_per_gas`. celo-revm enforced only
/// the `gas_limit * effective_gas_price` that `debitGasFees` charges, while op-geth has always
/// enforced the stricter EIP-1559 rule (`canPayFee`, `core/celo_state_transition.go`). Once
/// celo-revm enforces it too — see [`CeloHandler::cip64_check_max_fee_balance`] — replaying
/// these transactions would reject them and invalidate their blocks, so they must keep being
/// accepted during historical sync to avoid a hard fork.
/// See <https://github.com/celo-org/celo-kona/issues/292>.
///
/// An entry bypasses the max-fee balance check and nothing else; the `debitGasFees` charge
/// still has to succeed. The list must be identical to op-geth's.
///
/// Each entry: `(tx_hash, network_chain_id, block_number)`.
const CIP64_MAX_FEE_EXCEPTIONS: [(B256, u64, u64); 1] = [
    // Celo Mainnet block 75046581, tx index 29 — 200000 gas * 29097136819 max fee
    // = 5819427363800000 required in 0x0E2A3e05bc9A16F5292A6170456A710cb89C6f72, while sender
    // 0x1De6939e8A03DF7bDc970A951B67628d2D138eD9 held 5295000000000000. The 12161345100
    // effective price made the actual debit 2432269020000000, which was affordable.
    (
        b256!("e9e0248cf5b02ce016b195690fbb168f08eeeff7b9b353a52ecf98f4229ba834"),
        42220, // Celo Mainnet chain ID
        75046581,
    ),
];

fn is_legacy_chain_id_exception(
    network_chain_id: u64,
    block_number: u64,
    enveloped_tx: Option<&[u8]>,
) -> bool {
    is_pinned_exception(
        &LEGACY_CHAIN_ID_EXCEPTIONS,
        network_chain_id,
        block_number,
        enveloped_tx,
    )
}

fn is_cip64_max_fee_exception(
    network_chain_id: u64,
    block_number: u64,
    enveloped_tx: Option<&[u8]>,
) -> bool {
    is_pinned_exception(
        &CIP64_MAX_FEE_EXCEPTIONS,
        network_chain_id,
        block_number,
        enveloped_tx,
    )
}

/// Whether `enveloped_tx` is one of the `(tx_hash, network_chain_id, block_number)` entries in
/// `exceptions`.
fn is_pinned_exception(
    exceptions: &[(B256, u64, u64)],
    network_chain_id: u64,
    block_number: u64,
    enveloped_tx: Option<&[u8]>,
) -> bool {
    // Filter on (network, block_number) before hashing. Live mempool traffic
    // can never reach the keccak path: the attacker can't choose `block.number`,
    // so any tx outside the pinned historical blocks short-circuits. A block may
    // pin more than one exception, so compare against every matching entry.
    let mut matching = exceptions
        .iter()
        .filter(|(_, net, block)| *net == network_chain_id && *block == block_number)
        .peekable();
    if matching.peek().is_none() {
        return false;
    }
    let Some(tx) = enveloped_tx else {
        return false;
    };
    let tx_hash = keccak256(tx);
    matching.any(|(expected_hash, _, _)| tx_hash == *expected_hash)
}

pub struct CeloHandler<EVM, ERROR, FRAME> {
    pub op: op_revm::handler::OpHandler<EVM, ERROR, FRAME>,
    /// When set, [`Self::execution_result`] skips `commit_tx` so the transaction's journal
    /// entries survive for an enclosing `checkpoint` / `checkpoint_revert` to commit or revert.
    /// Set only by [`Self::run_system_call_no_commit`]; every other entry point commits.
    no_commit: bool,
}

// The wrapped revm handlers are not `Debug`, so the fields are elided.
impl<EVM, ERROR, FRAME> core::fmt::Debug for CeloHandler<EVM, ERROR, FRAME> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("CeloHandler").finish_non_exhaustive()
    }
}

impl<EVM, ERROR, FRAME> CeloHandler<EVM, ERROR, FRAME> {
    pub fn new() -> Self {
        Self {
            op: op_revm::handler::OpHandler::new(),
            no_commit: false,
        }
    }
}

impl<EVM, ERROR, FRAME> Default for CeloHandler<EVM, ERROR, FRAME> {
    fn default() -> Self {
        Self::new()
    }
}

impl<ERROR, DB, INSP, P>
    CeloHandler<CeloEvm<DB, INSP, P>, ERROR, revm::handler::EthFrame<EthInterpreter>>
where
    DB: Database,
    INSP: Inspector<CeloContext<DB>, EthInterpreter>,
    P: PrecompileProvider<CeloContext<DB>, Output = InterpreterResult>,
    ERROR: EvmTrError<CeloEvm<DB, INSP, P>>
        + From<OpTransactionError>
        + From<EVMError<DB::Error, OpTransactionError>>
        + FromStringError
        + IsTxError,
{
    fn contract_failure_or_fatal(
        error: CoreContractError<DB::Error>,
        fee_currency: Address,
        phase: &'static str,
    ) -> Result<CoreContractError<DB::Error>, ERROR> {
        error.into_contract_failure().map_err(|error| {
            warn!(
                target: "celo",
                phase,
                %fee_currency,
                %error,
                "Fatal fee-currency call failure; aborting execution"
            );
            ERROR::from(error)
        })
    }

    fn load_fee_currency_context(&self, evm: &mut CeloEvm<DB, INSP, P>) -> Result<(), ERROR> {
        let current_block = evm.ctx().block().number();
        if evm.fee_currency_context.updated_at_block != Some(current_block) {
            // Update the chain with the new fee currency context.
            // If core contracts are missing, we'll get an empty context (for non-celo test environments).
            let fee_currency_context =
                FeeCurrencyContext::new_from_evm(evm).map_err(ERROR::from)?;
            evm.fee_currency_context = fee_currency_context;

            // Context loading is internal: it reads on-chain fee-currency config and is not
            // an EVM operation the transaction itself performs. It must therefore leave the
            // transaction's warm/cold accounting untouched, or the transaction pays less gas
            // than its own accesses should cost.
            //
            // But loading reads that config by calling into the FeeCurrencyDirectory and the
            // currency oracles, which leaves the accounts and storage slots it touches warm.
            // revm keys warmth off the journal `transaction_id`, and those calls run at the
            // transaction's own id, so the accesses stay warm for the transaction. Its first
            // SLOAD of such a slot would then cost 100 gas instead of the correct 2100.
            //
            // Advancing the transaction id resets that: everything loaded above now reads
            // cold. The id only ever increases (`commit_tx` bumps it per transaction), so it
            // is never reused and the warmth cannot leak into a later transaction either.
            // Resetting account status alone would miss the storage slots, which are also
            // keyed off the transaction id.
            //
            // Note the interplay with `core_contracts::call`: it *restores* `transaction_id`
            // to the surrounding tx's value after each system call, deliberately keeping that
            // warmth for its other callers (the erc20 debit/credit). For context loading we
            // want the opposite, so we advance one past the id `call` restored to.
            evm.ctx().journal_mut().transaction_id.increment();
        }

        Ok(())
    }

    fn cip64_get_base_fee_in_erc20(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        fee_currency: Option<Address>,
        basefee: u64,
    ) -> Result<Fc, ERROR> {
        let fee_currency_context = &evm.fee_currency_context;
        let base_fee_in_erc20 = fee_currency_context
            .celo_to_currency(fee_currency, NativeU256::new(U256::from(basefee)))
            .map_err(|e| InvalidTransaction::from(e.to_string()))?;
        // Narrow FcU256 → Fc. Downstream u128 gas-price multiplications saturate,
        // so a silent truncation here would mask only catastrophic on-chain rates —
        // we want a hard error instead.
        let v: u128 = base_fee_in_erc20
            .into_inner()
            .try_into()
            .map_err(|_| InvalidTransaction::from(FEE_BASE_FEE_OVERFLOW_PREFIX))?;
        Ok(Fc::new(v))
    }

    fn cip64_max_allowed_gas_cost(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        fee_currency: Option<Address>,
    ) -> Result<u64, ERROR> {
        let fee_currency_context = &evm.fee_currency_context;
        let max_allowed_gas_cost = fee_currency_context
            .max_allowed_currency_intrinsic_gas_cost(fee_currency.unwrap())
            .map_err(|e| InvalidTransaction::from(e.to_string()))?;
        Ok(max_allowed_gas_cost)
    }

    // For CIP-64 transactions, we need to credit the fee currency, which does everything
    // in the same call:
    // - refund
    // - reward beneficiary
    // - reward caller
    // - pay for l1 cost
    fn cip64_credit_fee_currency(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        exec_result: &mut FrameResult,
    ) -> Result<(), ERROR> {
        let ctx = evm.ctx();
        let is_deposit = ctx.tx().tx_type() == DEPOSIT_TRANSACTION_TYPE;
        let fee_currency = ctx.tx().fee_currency();
        let fees_in_celo = ctx.tx().is_fee_in_celo();
        let is_balance_check_disabled = ctx.cfg().is_balance_check_disabled();
        let is_base_fee_disabled = ctx.cfg().is_base_fee_check_disabled();

        if is_deposit || fees_in_celo || is_balance_check_disabled || is_base_fee_disabled {
            return Ok(());
        }

        // `build_execution_result` runs this hook for *every* system call too (the CIP-64
        // debit's own `call_no_commit`, `call_read_only`, ...), not just the main tx. Those
        // sub-transactions carry a system caller and no fee currency, so the `fees_in_celo`
        // arm of the early return above already excluded them — the credit never re-enters.
        // Pin that: reaching here with a system caller and a real fee currency would
        // recursively debit/credit.
        //
        // Gate the assert on EIP-3607 being enforced. RPC entry points disable EIP-3607 and
        // default an omitted `from` to the zero address (== `CELO_SYSTEM_ADDRESS`); most also
        // disable the base-fee/balance checks and so return above, but `eth_simulateV1` with
        // `validation: true` keeps those checks on and can legitimately reach this hook with a
        // system caller — it must not panic a debug node. EIP-3607 is only enforced during block
        // execution, where a system-caller CIP-64 credit really is the bug this guards.
        let caller = ctx.tx().caller();
        debug_assert!(
            ctx.cfg().is_eip3607_disabled()
                || (caller != SYSTEM_ADDRESS && caller != CELO_SYSTEM_ADDRESS),
            "CIP-64 credit hook reached for a system-caller sub-transaction (should be native)"
        );

        // Extract all values first to avoid borrowing conflicts
        let basefee = ctx.block().basefee();
        let chain_id = ctx.cfg().chain_id();
        let fee_handler = get_addresses(chain_id).fee_handler;
        let mut fee_recipient = ctx.block().beneficiary();

        // Not all fee currencies can handle a receiver being the zero address.
        // In that case send the fee to the base fee recipient, which we know is non-zero.
        if fee_recipient == Address::ZERO {
            fee_recipient = fee_handler;
        }

        let base_fee_in_erc20: Fc = self.cip64_get_base_fee_in_erc20(evm, fee_currency, basefee)?;
        let effective_gas_price = Fc::new(
            evm.ctx()
                .tx()
                .effective_gas_price(base_fee_in_erc20.into_inner()),
        );
        let tip_gas_price = effective_gas_price
            .checked_sub(base_fee_in_erc20)
            .expect("effective_gas_price >= base_fee_in_erc20 enforced by validate_env");

        // EIP-8037 reservoir TODO (inert until an Amsterdam-equivalent OpSpecId
        // activates; `gas().reservoir()` is always 0 before that): this CIP-64 credit
        // split does not handle a non-zero reservoir. The debit prepaid the full
        // `tx.gas_limit` (reservoir included), but `refund_in_erc20` below reimburses
        // only `remaining + refunded` and omits the leftover `reservoir()`, so the user
        // would be over-charged by `effective_gas_price * reservoir()`; the tip/base
        // split is also metered on `spent_sub_refunded()` (regular-budget gas), not the
        // true consumed gas. op-revm subtracts the reservoir in its native path, but only
        // after resetting `Gas` to the full tx limit, so that formula does not port onto
        // this frame's `Gas` (limit == regular budget). Rework the debit+credit accounting
        // for reservoir>0 here when Amsterdam lands, with a credit conservation test.
        let tx_fee_tip_in_erc20 = FcU256::new(U256::from(
            tip_gas_price
                .into_inner()
                .saturating_mul(exec_result.gas().spent_sub_refunded() as u128),
        ));

        // Return balance of not spent gas.
        let refund_in_erc20 =
            FcU256::new(U256::from(effective_gas_price.into_inner().saturating_mul(
                (exec_result.gas().remaining() + exec_result.gas().refunded() as u64) as u128,
            )));

        let base_tx_charge = FcU256::new(U256::from(
            base_fee_in_erc20
                .into_inner()
                .saturating_mul(exec_result.gas().spent_sub_refunded() as u128),
        ));

        // Subtract raw debit gas (before refunds) to match op-geth, which computes
        // gasUsed = maxIntrinsicGasCost - leftoverGas (no refund adjustment).
        let debit_gas_spent = evm
            .ctx()
            .tx()
            .cip64_tx_info
            .as_ref()
            .unwrap()
            .debit_gas_spent;
        let max_allowed_gas_cost = self
            .cip64_max_allowed_gas_cost(evm, fee_currency)?
            .saturating_sub(debit_gas_spent);

        let (credit_logs, credit_gas_spent) = erc20::credit_gas_fees(
            evm,
            fee_currency.unwrap(),
            caller,
            fee_recipient,
            fee_handler,
            refund_in_erc20.into_inner(),
            tx_fee_tip_in_erc20.into_inner(),
            base_tx_charge.into_inner(),
            max_allowed_gas_cost,
        )
        .map_err(|e| {
            match Self::contract_failure_or_fatal(e, fee_currency.unwrap(), "credit") {
                Err(error) => error,
                Ok(error) => ERROR::from(InvalidTransaction::from(format!(
                    "{FEE_CREDIT_ERROR_PREFIX}: {error}"
                ))),
            }
        })?;

        evm.ctx().journal_mut().logs.extend(credit_logs);

        let info = evm.ctx().tx.cip64_tx_info.as_mut().unwrap();
        info.credit_gas_spent = credit_gas_spent;
        self.log_and_warn_gas_cost(evm, fee_currency)?;
        Ok(())
    }

    /// Logs a summary of the CIP-64 gas costs and warns if they exceed the intrinsic gas cost.
    fn log_and_warn_gas_cost(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        fee_currency: Option<Address>,
    ) -> Result<(), ERROR> {
        // Compute the intrinsic gas cost first so the `evm.ctx()` borrow below can live to the
        // end of the function without conflicting with the `fee_currency_context` access here.
        let intrinsic_gas_cost = evm
            .fee_currency_context
            .currency_intrinsic_gas_cost(fee_currency)
            .map_err(|e| InvalidTransaction::from(e.to_string()))?;

        let ctx = evm.ctx();
        let info = ctx.tx().cip64_tx_info.as_ref().unwrap();

        // Log the gas summary for debugging and verification
        // gas_spent is the raw gas before refunds (what op-geth calls gasUsed)
        trace!(
            target: "celo_handler",
            "CIP-64 gas summary: fee_currency={:?}, \
            debit(gas_spent={}), \
            credit(gas_spent={}), \
            intrinsic_gas={}",
            fee_currency,
            info.debit_gas_spent,
            info.credit_gas_spent,
            intrinsic_gas_cost
        );

        // Compare raw gas (before refunds) against intrinsic gas limit
        let total_raw_gas = info.debit_gas_spent + info.credit_gas_spent;
        if total_raw_gas > intrinsic_gas_cost {
            if total_raw_gas > intrinsic_gas_cost * 2 {
                warn!(
                    target: "celo_handler",
                    "Gas usage for debit+credit exceeds intrinsic gas: {} > {}",
                    total_raw_gas,
                    intrinsic_gas_cost
                );
            } else {
                info!(
                    target: "celo_handler",
                    "Gas usage for debit+credit exceeds intrinsic gas, within a factor of 2: {} > {}",
                    total_raw_gas,
                    intrinsic_gas_cost
                );
            }
        }
        Ok(())
    }

    /// Enforces EIP-1559's max-fee affordability rule in fee-currency units:
    /// `balanceOf(caller) >= gas_limit * max_fee_per_gas`.
    ///
    /// This is the fee-currency arm of op-geth's `canPayFee`
    /// (`core/celo_state_transition.go`). The `debitGasFees` call that follows only charges
    /// `gas_limit * effective_gas_price`, so without this the two clients disagree for every
    /// sender whose balance lands in `[gas_limit * effective_gas_price, gas_limit *
    /// max_fee_per_gas)` — the divergence that stalled op-geth on Celo Mainnet block 75046581
    /// (<https://github.com/celo-org/celo-kona/issues/292>).
    ///
    /// For a currency whose `balanceOf` and `debitGasFees` share one accounting, the cap also
    /// implies the debit is affordable, so a transaction can no longer flip between includable
    /// and not on an exchange-rate move alone. That is a property of the currency, not
    /// something enforced here: an adapter that scales decimals, or a token with a transfer
    /// hook, can report a balance covering the cap and still fail the debit. The debit is what
    /// actually charges, and its failure still rejects the transaction — the pool makes the
    /// same assumption and hedges it the same way, by simulating `debitGasFees` after its own
    /// balance check (`CeloExchangeRateApplier`, `celo-reth/src/pool.rs`).
    ///
    /// `canPayFee`'s other arm covers `value`, which is CELO-denominated even for a CIP-64 tx;
    /// [`Self::debit_and_deduct_caller`] checks it against the caller's native balance.
    /// L1 and operator costs are structurally zero on Celo chains (see the note at the debit),
    /// so op-geth's `balanceCheck` additions for them are omitted here too.
    ///
    /// The `balanceOf` read runs through `call_read_only`, which rolls back the account/slot
    /// warmth it causes, so `debitGasFees` still reads cold state and the enclosing
    /// transaction's gas accounting is unchanged — the same precaution op-geth takes with the
    /// snapshot/revert in `CeloBackend.CallContract`. The read is not gated on
    /// `is_balance_check_disabled`: its only caller already runs solely when the balance and
    /// base-fee checks are enabled.
    fn cip64_check_max_fee_balance(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        fee_currency: Address,
        caller: Address,
        gas_limit: u64,
    ) -> Result<(), ERROR> {
        let ctx = evm.ctx();
        if is_cip64_max_fee_exception(
            ctx.cfg().chain_id(),
            ctx.block().number().saturating_to::<u64>(),
            ctx.tx().enveloped_tx().map(|b| b.as_ref()),
        ) {
            // A canonical transaction from before this check existed; see
            // [`CIP64_MAX_FEE_EXCEPTIONS`]. Returning before the read also keeps the
            // exception free of any observable side effect.
            return Ok(());
        }

        // `gas_limit` is a `u64` and `max_fee_per_gas` a `u128`, so the product is at most
        // 2^192 — op-geth's "required balance exceeds 256 bits" arm is unreachable here.
        let max_gas_cost = FcU256::new(
            U256::from(gas_limit).saturating_mul(U256::from(ctx.tx().max_fee_per_gas())),
        );

        // Reuse the debit prefix: the sequencing blocklist in `alloy-celo-evm` only classifies
        // errors carrying it, and a fee currency whose `balanceOf` halts is the same
        // unambiguous currency fault a halting `debitGasFees` was.
        let balance = FcU256::new(erc20::get_balance(evm, fee_currency, caller, None).map_err(
            |e| match Self::contract_failure_or_fatal(e, fee_currency, "balance_of") {
                Err(error) => error,
                Ok(error) => ERROR::from(InvalidTransaction::from(format!(
                    "{FEE_DEBIT_ERROR_PREFIX}: {FEE_BALANCE_READ_MARKER}: {error}"
                ))),
            },
        )?);

        if balance < max_gas_cost {
            return Err(InvalidTransaction::LackOfFundForMaxFee {
                fee: Box::new(max_gas_cost.into_inner()),
                balance: Box::new(balance.into_inner()),
            }
            .into());
        }

        Ok(())
    }

    fn cip64_validate_erc20_and_debit_gas_fees(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
    ) -> Result<(), ERROR> {
        let ctx = evm.ctx();
        let tx = ctx.tx();
        let fee_currency = tx.fee_currency();
        let caller_addr = tx.caller();
        let gas_limit = tx.gas_limit();
        let basefee = ctx.block().basefee();

        let fee_currency_context = &evm.fee_currency_context;

        // For CIP-64 transactions, debit the erc20 for fees before borrowing caller_account
        // Check if the fee currency is registered. Propagate the typed error rather than a
        // literal: its `Display` carries `FEE_CURRENCY_NOT_REGISTERED_PREFIX`, which is what the
        // sequencing classifier in `alloy-celo-evm` matches on, plus the currency address.
        fee_currency_context
            .currency_exchange_rate(fee_currency)
            .map_err(|e| InvalidTransaction::from(e.to_string()))?;

        let base_fee_in_erc20: Fc = self.cip64_get_base_fee_in_erc20(evm, fee_currency, basefee)?;
        let effective_gas_price = Fc::new(
            evm.ctx()
                .tx()
                .effective_gas_price(base_fee_in_erc20.into_inner()),
        );

        // Get ERC20 balance using the erc20 module
        let fee_currency_addr = fee_currency.unwrap();

        self.cip64_check_max_fee_balance(evm, fee_currency_addr, caller_addr, gas_limit)?;

        let gas_cost = FcU256::new(
            (gas_limit as u128)
                .checked_mul(effective_gas_price.into_inner())
                .map(U256::from)
                .ok_or(InvalidTransaction::OverflowPaymentInTransaction)?,
        );

        // Note: Unlike op-reth, we do not add L1 cost or operator fee to the ERC20 debit.
        // On Celo chains, l1BaseFeeScalar, l1BlobBaseFeeScalar, and operatorFeeScalar are
        // always zero by design, so these costs are structurally zero.

        let max_allowed_gas_cost = self.cip64_max_allowed_gas_cost(evm, fee_currency)?;

        // For CIP-64 transactions, deduct gas from the fee currency by calling erc20::debit_gas_fees.
        // Note: load_fee_currency_context() already advanced the journal transaction_id after
        // context loading, so the accounts and storage slots it warmed now read cold here.
        let (debit_logs, debit_gas_spent) = erc20::debit_gas_fees(
            evm,
            fee_currency_addr,
            caller_addr,
            gas_cost.into_inner(),
            max_allowed_gas_cost,
        )
        .map_err(|e| {
            match Self::contract_failure_or_fatal(e, fee_currency_addr, "debit") {
                Err(error) => error,
                Ok(error) => ERROR::from(InvalidTransaction::from(format!(
                    "{FEE_DEBIT_ERROR_PREFIX}: {error}"
                ))),
            }
        })?;

        // Journaled before the main call's checkpoint, so the debit's logs survive a revert.
        evm.ctx().journal_mut().logs.extend(debit_logs);

        // `Cip64Info` and `CeloTransaction::effective_gas_price` are serialized public
        // types; we narrow back to `u128` at this boundary rather than widening them.
        let tx = &mut evm.ctx().tx;
        tx.cip64_tx_info = Some(Cip64Info {
            debit_gas_spent,
            credit_gas_spent: 0,
            base_fee_in_erc20: Some(base_fee_in_erc20.into_inner()),
        });
        tx.effective_gas_price = Some(effective_gas_price.into_inner());

        Ok(())
    }

    /// Runs the CIP-64 ERC20 fee debit together with the caller-state validation and native
    /// deduction as a single **rollbackable** unit.
    ///
    /// The debit mutates the payer's ERC20 fee-currency balance, yet a CIP-64 tx can still be
    /// *rejected* by a later state check (nonce / EIP-3607 / insufficient native funds). To
    /// stop a rejected tx from leaking a committed debit into the block, the debit runs
    /// through the non-committing system-call path (its journal entries survive), bracketed
    /// by a journal `checkpoint`:
    /// - on success the checkpoint is committed and the debit's transient storage is cleared
    ///   (EIP-1153), reproducing the committing `call` path's bookkeeping;
    /// - on any rejection the checkpoint is reverted, undoing the debit — state, account/slot
    ///   warmth, transient storage, and logs — together with the aborted validation.
    ///
    /// `transaction_id` is never bumped by the non-committing path, so on the success path the
    /// debit's warmed fee-currency slots stay warm for the main transaction exactly as the
    /// committing `call`'s `transaction_id` restore keeps them: warm/cold gas accounting is
    /// unchanged. Because the checkpoint spans the debit, the affordability checks in
    /// [`Self::debit_and_deduct_caller`] read post-debit state, so a fee currency that
    /// (non-conformantly) touched the payer's native account is handled by ordinary
    /// validation rather than a dedicated guard — on the include path celo-revm keeps the
    /// change and converges with op-geth (both run the same `debitGasFees`); on the reject
    /// path it is rolled back.
    ///
    /// `debit_erc20_fees` gates whether an ERC20 debit — and thus a checkpoint — is needed;
    /// for native-CELO and deposit txs it is `false` and this is a plain validate-and-deduct.
    fn cip64_rollbackable_debit_and_deduct_caller(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        debit_erc20_fees: bool,
        additional_cost: U256,
    ) -> Result<(), ERROR> {
        // Native / deposit txs make no irreversible pre-validation charge, so they need no
        // rollback checkpoint — this is a plain validate-and-deduct with no bracketing.
        if !debit_erc20_fees {
            return self.debit_and_deduct_caller(evm, false, additional_cost);
        }

        // Snapshot the call-stack depth so we can assert the checkpoint bracket below balances
        // it (via `checkpoint_commit` on Ok / `checkpoint_revert` on Err); see
        // [`debug_assert_call_depth_unchanged`] for the full rationale.
        let prev_depth = evm.ctx().journal_ref().depth;

        // The ERC20 debit makes an irreversible pre-validation charge, so bracket it in a
        // checkpoint that commits it into the tx (include) or reverts it whole (reject).
        let checkpoint = evm.ctx().journal_mut().checkpoint();

        let result = self.debit_and_deduct_caller(evm, true, additional_cost);

        match &result {
            Ok(()) => {
                let journal = evm.ctx().journal_mut();
                // Keep the debit's journal entries; the enclosing transaction owns them now.
                journal.checkpoint_commit();

                // Reproduce the committing `call` path's `commit_tx` per-tx cleanup for the two
                // fields `checkpoint_commit` does not touch (it only folds state/warmth into the
                // parent and decrements depth). Destructure the whole `JournalInner` — no `..` —
                // so that a future revm field addition fails to compile *here*, forcing a
                // decision on whether the debit must clean it up, exactly as upstream `commit_tx`
                // destructures for the same reason. This site already silently missed
                // `selfdestructed_addresses` once (commit 0edc56ca).
                let JournalInner {
                    transient_storage,
                    selfdestructed_addresses,
                    // Folded into the parent by `checkpoint_commit` or owned by the enclosing tx;
                    // nothing to reset per-debit.
                    state: _,
                    logs: _,
                    depth: _,
                    journal: _,
                    transaction_id: _,
                    cfg: _,
                    warm_addresses: _,
                } = &mut journal.inner;
                // Clear the debit's transient storage (EIP-1153), matching the committing
                // `call` path. Nothing in the main tx has run yet, so transient storage is
                // empty before the debit and this clears only the debit's own writes.
                transient_storage.clear();
                // Drop any self-destructs the debit recorded, matching `commit_tx`'s
                // `selfdestructed_addresses.clear()`. Without this a fee currency whose
                // `debitGasFees` SELFDESTRUCTs a contract would leave the list populated for
                // the main tx — a spurious EIP-7708 burn log (and receipt divergence) once a
                // spec that emits them is enabled. Truncating back to the checkpoint's index
                // (empty before the debit) reproduces `commit_tx`'s clear.
                selfdestructed_addresses.truncate(checkpoint.selfdestructed_i);
            }
            Err(_) => {
                evm.ctx().journal_mut().checkpoint_revert(checkpoint);
                // Fatal (non-revert) errors can unwind past a frame checkpoint without reverting it,
                // leaving depth inflated; force it back like call_read_only's error arm.
                evm.ctx().journal_mut().depth = prev_depth;
            }
        }

        // Both arms leave depth balanced — `checkpoint_commit` on Ok, `checkpoint_revert` plus
        // the force-restore above on Err — so assert rather than force it here.
        debug_assert_call_depth_unchanged(evm, prev_depth);

        result
    }

    /// The fallible body wrapped by [`Self::cip64_rollbackable_debit_and_deduct_caller`]:
    /// runs the ERC20 debit (when `debit_erc20_fees`), validates the caller's nonce/code and
    /// native affordability **against post-debit state**, and applies the caller mutations
    /// (native gas deduction + nonce bump). Every early return here is a tx rejection that the
    /// caller rolls back via the enclosing checkpoint; on `Ok` the caller commits it.
    fn debit_and_deduct_caller(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
        debit_erc20_fees: bool,
        additional_cost: U256,
    ) -> Result<(), ERROR> {
        // CIP-64 ERC20 fee debit (rollbackable). Runs first, so the checks below validate the
        // caller against post-debit state.
        if debit_erc20_fees {
            self.cip64_validate_erc20_and_debit_gas_fees(evm)?;
        }

        let ctx = evm.ctx();
        let basefee = ctx.block().basefee() as u128;
        let blob_price = ctx.block().blob_gasprice().unwrap_or_default();
        let is_deposit = ctx.tx().tx_type() == DEPOSIT_TRANSACTION_TYPE;
        let fees_in_celo = ctx.tx().is_fee_in_celo();
        let is_balance_check_disabled = ctx.cfg().is_balance_check_disabled();
        let is_fee_charge_disabled = ctx.cfg().is_fee_charge_disabled();
        let is_eip3607_disabled = ctx.cfg().is_eip3607_disabled();
        let is_nonce_check_disabled = ctx.cfg().is_nonce_check_disabled();

        let mint = if is_deposit {
            ctx.tx().mint().unwrap_or_default()
        } else {
            0
        };

        let (tx, journal) = evm.ctx().tx_journal_mut();

        let mut caller_account = journal.load_account_with_code_mut(tx.caller())?.data;

        if !is_deposit {
            // validates account nonce and code
            validate_account_nonce_and_code(
                &caller_account.account().info,
                tx.nonce(),
                is_eip3607_disabled,
                is_nonce_check_disabled,
            )?;
        }

        // If the transaction is a deposit with a `mint` value, add the mint value
        // in wei to the caller's balance. This should be persisted to the database
        // prior to the rest of execution.
        let mut new_balance = caller_account.balance().saturating_add(U256::from(mint));

        // With fee charging disabled (`eth_call` and similar simulations), skip the balance and
        // value checks and the fee deduction, as revm's `calculate_caller_fee` does. Deposits
        // ignore the flag, as in op-revm.
        if !is_fee_charge_disabled || is_deposit {
            let max_balance_spending = tx.max_balance_spending()?.saturating_add(additional_cost);

            if fees_in_celo {
                // Check if account has enough balance for `gas_limit * max_fee`` and value transfer.
                // Transfer will be done inside `*_inner` functions.
                if !is_deposit && max_balance_spending > new_balance && !is_balance_check_disabled {
                    // skip max balance check for deposit transactions.
                    // this check for deposit was skipped previously in `validate_tx_against_state` function
                    return Err(InvalidTransaction::LackOfFundForMaxFee {
                        fee: Box::new(max_balance_spending),
                        balance: Box::new(new_balance),
                    }
                    .into());
                }

                let effective_balance_spending =
                    tx.effective_balance_spending(basefee, blob_price).expect(
                        "effective balance is always smaller than max balance so it can't overflow",
                    );

                // subtracting max balance spending with value that is going to be deducted later in the call.
                let gas_balance_spending = effective_balance_spending - tx.value();

                // If the transaction is not a deposit transaction, subtract the L1 data fee from the
                // caller's balance directly after minting the requested amount of ETH.
                // Additionally deduct the operator fee from the caller's account.
                //
                // In case of deposit additional cost will be zero.
                let op_gas_balance_spending = gas_balance_spending.saturating_add(additional_cost);

                new_balance = new_balance.saturating_sub(op_gas_balance_spending);
            } else {
                // Check CELO balance for value transfer (value is always in CELO)
                assert!(
                    !is_deposit,
                    "gas for deposit txs can't be paid in erc20 tokens"
                );
                if tx.value() > new_balance && !is_balance_check_disabled {
                    return Err(InvalidTransaction::LackOfFundForMaxFee {
                        fee: Box::new(tx.value()),
                        balance: Box::new(new_balance),
                    }
                    .into());
                }
            }

            if is_balance_check_disabled {
                // Make sure the caller's balance is at least the value of the transaction.
                // Not consensus critical: block execution never disables the check, only tests and
                // reth's engine prewarming do.
                new_balance = new_balance.max(tx.value());
            }
        }

        // make changes to the account
        //(for cip64, the set balance won't journal if the balance is the same)
        caller_account.set_balance(new_balance);
        if tx.kind().is_call() {
            caller_account.bump_nonce();
        }

        Ok(())
    }

    /// Validates the transaction's intrinsic gas.
    ///
    /// [`validate_initial_tx_gas_with_gas_params`] holds every gas rule revm knows: the
    /// EIP-7623 floor override, the EIP-8037 state-gas gate, and the EIP-8037
    /// `tx_gas_limit_cap` check. It reads its values from `cfg().gas_params()`, so a
    /// configured gas table applies.
    ///
    /// CIP-64's per-currency intrinsic surcharge is the one Celo-specific input, and it
    /// reaches revm as a bumped `tx_base_stipend` on a local `GasParams`. That table entry
    /// feeds `initial_regular_gas` and nothing else — the EIP-7623 floor is built from the
    /// separate `tx_floor_cost_base_gas` — which is CIP-64's rule: the surcharge raises the
    /// initial gas and leaves the floor alone. Carrying it in the table puts it in front of
    /// revm's checks, which therefore see the surcharged value.
    ///
    /// The surcharge is clamped so that revm's recomputed `initial_regular_gas` saturates at
    /// `u64::MAX` instead of wrapping: revm sums the table entries with an unchecked `+`, and
    /// `overflow-checks` is off in every profile. An `intrinsicGas` too large for a `u64`
    /// arrives here capped at `u64::MAX` rather than rejected, so without the clamp such a
    /// currency would wrap the sum down to a tiny intrinsic gas and admit transactions that
    /// must be rejected with `CallGasCostMoreThanGasLimit`.
    ///
    /// MAINTENANCE: the bumped params must stay a local. Installing them into `cfg` would
    /// misprice every opcode for the rest of the transaction.
    ///
    /// The surcharge counting toward EIP-8037's `tx_gas_limit_cap` has no consensus
    /// consequence: that check compares `initial_regular_gas().max(floor_gas())`, and
    /// `floor_gas` — which carries no surcharge — dominates the `max()` at every size where
    /// the cap is in reach.
    fn validate_celo_initial_tx_gas(
        &self,
        evm: &mut CeloEvm<DB, INSP, P>,
    ) -> Result<InitialAndFloorGas, ERROR> {
        // Read the surcharge first: it borrows `fee_currency_context`, which cannot be held
        // across the `ctx_ref()` borrow below. Native transactions resolve to 0.
        let fee_currency = evm.ctx().tx().fee_currency();
        let surcharge = evm
            .fee_currency_context
            .currency_intrinsic_gas_cost(fee_currency)
            .map_err(|e| InvalidTransaction::from(e.to_string()))?;

        let ctx = evm.ctx_ref();
        let cfg = ctx.cfg();
        let spec = *cfg.spec();
        let eip2780 = cfg.is_amsterdam_eip2780_enabled().then(|| Eip2780TxInfo {
            value: ctx.tx().value(),
            is_self_transfer: ctx.tx().kind().to() == Some(&ctx.tx().caller()),
        });

        let surcharged;
        let gas_params = if surcharge == 0 {
            cfg.gas_params()
        } else {
            let mut params = cfg.gas_params().clone();
            let base = params
                .initial_tx_gas_for_tx(ctx.tx(), eip2780)
                .initial_regular_gas();
            let clamped = surcharge.min(u64::MAX - base);
            params.override_gas([(
                GasId::tx_base_stipend(),
                params.tx_base_stipend().saturating_add(clamped),
            )]);
            surcharged = params;
            &surcharged
        };

        validate_initial_tx_gas_with_gas_params(
            ctx.tx(),
            spec.into_eth_spec(),
            gas_params,
            cfg.is_eip7623_disabled(),
            cfg.is_amsterdam_eip8037_enabled(),
            cfg.tx_gas_limit_cap(),
            eip2780,
        )
        .map_err(Into::into)
    }

    /// Builds the [`ExecutionResult`] for a finished transaction **without**
    /// committing the journal.
    ///
    /// This is the body of [`Self::execution_result`] up to — but excluding — the
    /// `commit_tx()` / teardown at the end (it runs the CIP-64 credit hook and
    /// `post_execution::output`). `execution_result` calls it and then does the teardown,
    /// gating `commit_tx` on the `no_commit` flag, so both the committing path and
    /// [`Self::run_system_call_no_commit`] share this body; the latter leaves the journal's
    /// revert log intact so an enclosing `checkpoint` can roll the call back (see
    /// [`crate::contracts::core_contracts::call_read_only`]).
    ///
    /// MAINTENANCE: the `call_and_call_no_commit_agree_on_outcome_and_state` test guards that
    /// the committing and no-commit paths stay in lockstep across revm bumps.
    fn build_execution_result(
        &mut self,
        evm: &mut CeloEvm<DB, INSP, P>,
        mut frame_result: FrameResult,
        result_gas: revm::context_interface::result::ResultGas,
    ) -> Result<ExecutionResult<OpHaltReason>, ERROR> {
        // Surface any DB / custom context error recorded during execution.
        revm::context_interface::context::take_error::<ERROR, _>(evm.ctx().error())?;

        // CIP-64: Credit fee currency AFTER reward_beneficiary but BEFORE finalizing result
        // This matches the old revm 24.0 flow where it was called in the `end` function
        // as a separate step after reward_beneficiary
        self.cip64_credit_fee_currency(evm, &mut frame_result)?;

        // Call post_execution::output to get ExecutionResult
        let exec_result =
            revm::handler::post_execution::output(evm.ctx(), frame_result, result_gas)
                .map_haltreason(OpHaltReason::Base);

        if exec_result.is_halt() {
            // Post-regolith, if the transaction is a deposit transaction and it halts,
            // we bubble up to the global return handler. The mint value will be persisted
            // and the caller nonce will be incremented there.
            let is_deposit = evm.ctx().tx().tx_type() == DEPOSIT_TRANSACTION_TYPE;
            if is_deposit && evm.ctx().cfg().spec().is_enabled_in(OpSpecId::REGOLITH) {
                return Err(ERROR::from(OpTransactionError::HaltedDepositPostRegolith));
            }
        }

        Ok(exec_result)
    }

    /// Runs a system call like [`Handler::run_system_call`], but **without**
    /// committing the transaction journal.
    ///
    /// [`commit_tx`](revm::context_interface::JournalTr::commit_tx) does a bare
    /// `journal.clear()` that empties the shared revert log. Skipping it leaves the
    /// call's journal entries (state changes, warmed accounts/slots, transient
    /// storage, logs) in place so a surrounding `checkpoint` / `checkpoint_revert`
    /// pair can undo them — which is what makes
    /// [`call_read_only`](crate::contracts::core_contracts::call_read_only) an actual
    /// read-only call.
    ///
    /// This is the trait-default [`Handler::run_system_call`] with one Celo tweak: the
    /// `no_commit` flag makes [`Self::execution_result`] skip `commit_tx` (the rest of its
    /// teardown — L1-cost cache, local context, frame stack — still runs). Delegating rather
    /// than hand-copying the trait body removes the per-revm-bump re-diff burden the old inlined
    /// copy carried.
    ///
    /// On its own this method *keeps* the call's effects; the caller must bracket it with
    /// `checkpoint` / `checkpoint_revert` to discard them.
    pub(crate) fn run_system_call_no_commit(
        &mut self,
        evm: &mut CeloEvm<DB, INSP, P>,
    ) -> Result<ExecutionResult<OpHaltReason>, ERROR> {
        // Skip `commit_tx` in `execution_result` so the call's journal entries survive for the
        // enclosing `checkpoint` to own. Handlers are constructed fresh per system call
        // (`run_system_tx`), so this flag never leaks into a committing call.
        self.no_commit = true;

        let result = self.run_system_call(evm);

        // Reset `no_commit` so it can never leak into a committing call.
        self.no_commit = false;

        result
    }
}

impl<ERROR, DB, INSP, P> Handler
    for CeloHandler<CeloEvm<DB, INSP, P>, ERROR, revm::handler::EthFrame<EthInterpreter>>
where
    DB: Database,
    INSP: Inspector<CeloContext<DB>, EthInterpreter>,
    P: PrecompileProvider<CeloContext<DB>, Output = InterpreterResult>,
    ERROR: EvmTrError<CeloEvm<DB, INSP, P>>
        + From<OpTransactionError>
        + From<EVMError<DB::Error, OpTransactionError>>
        + FromStringError
        + IsTxError,
{
    type Evm = CeloEvm<DB, INSP, P>;
    type Error = ERROR;
    type HaltReason = OpHaltReason;

    fn validate(&self, evm: &mut Self::Evm) -> Result<InitialAndFloorGas, Self::Error> {
        self.validate_env(evm)?;
        let mut init_and_floor_gas = self.validate_celo_initial_tx_gas(evm)?;
        self.validate_against_state_and_deduct_caller(evm, &mut init_and_floor_gas)?;
        Ok(init_and_floor_gas)
    }

    fn tx_gas(&self, evm: &mut Self::Evm, init_and_floor_gas: &InitialAndFloorGas) -> GasTracker {
        self.op.tx_gas(evm, init_and_floor_gas)
    }

    fn validate_env(&self, evm: &mut Self::Evm) -> Result<(), Self::Error> {
        self.load_fee_currency_context(evm)?;
        // Do not perform any extra validation for deposit transactions, they are pre-verified on
        // L1.

        let tx_type = evm.ctx().tx().tx_type();

        match CeloTxType::try_from(tx_type).map_err(|e| InvalidTransaction::from(e.to_string()))? {
            CeloTxType::Deposit => {
                let is_system_transaction = evm.ctx().tx().is_system_transaction();
                // Do not allow for a system transaction to be processed if Regolith is enabled.
                if is_system_transaction && evm.ctx().cfg().spec().is_enabled_in(OpSpecId::REGOLITH)
                {
                    return Err(OpTransactionError::DepositSystemTxPostRegolith.into());
                }
                return Ok(());
            }
            CeloTxType::Cip64 => {
                let max_fee = evm.ctx().tx().max_fee_per_gas();
                let max_priority_fee = evm
                    .ctx()
                    .tx()
                    .max_priority_fee_per_gas()
                    .unwrap_or_default();
                let base_fee = evm.ctx().block().basefee();
                let fee_currency = evm.ctx().tx().fee_currency();

                if Some(evm.ctx().cfg().chain_id()) != evm.ctx().tx().chain_id() {
                    return Err(InvalidTransaction::InvalidChainId.into());
                }

                // Skip base fee check when disabled (e.g. during eth_estimateGas).
                // `validate_priority_fee_tx` takes raw `u128`s; max_fee and
                // max_priority_fee come from the CIP-64 envelope (FC-denominated)
                // and base_fee_for_check is the FC-converted base fee — all three
                // share FC denomination, so calling `.into_inner()` here is safe.
                let base_fee_for_check = if evm.ctx().cfg().is_base_fee_check_disabled() {
                    None
                } else {
                    Some(
                        self.cip64_get_base_fee_in_erc20(evm, fee_currency, base_fee)?
                            .into_inner(),
                    )
                };
                validate_priority_fee_tx(max_fee, max_priority_fee, base_fee_for_check, false)?;
                // CIP-64-specific validation (chain-ID + priority fee) is complete.
                // Fall through to `self.op.mainnet.validate_env(evm)` for generic
                // checks (block gas limit, EIP-7825 gas cap, EIP-3860 initcode
                // size). CIP-64 maps to `Custom` in revm, so its gas-price
                // match arm is a no-op and chain-ID is re-checked harmlessly.
            }
            _ => {
                // Ethereum's tx types will be handled in the "self.op.mainnet.validate_env(evm)" call below
                // where not only those transactions are validated, but also the block specifics.
            }
        }

        if is_legacy_chain_id_exception(
            evm.ctx().cfg().chain_id(),
            evm.ctx().block().number().saturating_to::<u64>(),
            evm.ctx().tx().enveloped_tx().map(|b| b.as_ref()),
        ) {
            // Temporarily disable chain ID check for these historical exception txs,
            // preserving the original value to restore afterward
            let original_tx_chain_id_check = evm.ctx().cfg().tx_chain_id_check;
            evm.ctx().modify_cfg(|cfg| cfg.tx_chain_id_check = false);
            let result = self.op.mainnet.validate_env(evm);
            evm.ctx()
                .modify_cfg(|cfg| cfg.tx_chain_id_check = original_tx_chain_id_check);
            return result;
        }

        self.op.mainnet.validate_env(evm)
    }

    fn validate_against_state_and_deduct_caller(
        &self,
        evm: &mut Self::Evm,
        _init_and_floor_gas: &mut InitialAndFloorGas,
    ) -> Result<(), Self::Error> {
        self.load_fee_currency_context(evm)?;

        let ctx = evm.ctx();

        let basefee = ctx.block().basefee();
        let is_deposit = ctx.tx().tx_type() == DEPOSIT_TRANSACTION_TYPE;
        let is_cip64 = ctx.tx().is_cip64();
        let fee_currency = ctx.tx().fee_currency();
        let fees_in_celo = ctx.tx().is_fee_in_celo();
        let spec = *ctx.cfg().spec();
        let block_number = ctx.block().number();
        let is_balance_check_disabled = ctx.cfg().is_balance_check_disabled();

        let mut additional_cost = U256::ZERO;

        // The L1-cost fee is only computed for Optimism non-deposit transactions.
        if !is_deposit {
            // L1 block info is stored in the context for later use.
            // and it will be reloaded from the database if it is not for the current block.
            if ctx.chain().l2_block != Some(block_number) {
                *ctx.chain_mut() = L1BlockInfo::try_fetch(ctx.db_mut(), block_number, spec)?;
            }

            // For CIP-64 txs, L1+operator costs are handled in the fee currency debit/credit,
            // so we only compute additional_cost for native CELO transactions.
            if fees_in_celo && !ctx.cfg().is_fee_charge_disabled() {
                // account for additional cost of l1 fee and operator fee
                let enveloped_tx = ctx
                    .tx()
                    .enveloped_tx()
                    .expect("all not deposit tx have enveloped tx")
                    .clone();

                // compute L1 cost
                additional_cost = ctx.chain_mut().calculate_tx_l1_cost(&enveloped_tx, spec);

                // compute operator fee
                if spec.is_enabled_in(OpSpecId::ISTHMUS) {
                    let gas_limit = U256::from(ctx.tx().gas_limit());
                    let operator_fee_charge =
                        ctx.chain()
                            .operator_fee_charge(&enveloped_tx, gas_limit, spec);
                    additional_cost = additional_cost.saturating_add(operator_fee_charge);
                }
            }
        }

        // The CIP-64 ERC20 fee debit runs only for a non-deposit tx paying in an ERC20 fee
        // currency, and only when the base-fee / balance checks are enabled. When it is
        // skipped, the block below stands in for the two things it would have written:
        // `cip64_tx_info` and `effective_gas_price`.
        let is_base_fee_disabled = evm.ctx().cfg().is_base_fee_check_disabled();
        let debit_erc20_fees =
            !is_balance_check_disabled && !is_base_fee_disabled && !fees_in_celo && !is_deposit;

        // The debit is the only other writer of `cip64_tx_info`, so whenever it is skipped a
        // CIP-64 tx would reach the receipt builder with nothing stored — and `build_cip64_receipt`
        // asserts that every *successful* CIP-64 tx has receipt data. Store a minimal
        // `Cip64Info` here so the receipt carries `base_fee: Some(..)` rather than `None`.
        //
        // Four shapes reach this branch:
        //   - native-fee CIP-64 (`feeCurrency` unset): always, block execution included.
        //     Consensus-critical — without it the receipt encoding would differ from the
        //     historical behavior and break receipt roots.
        //   - ERC20-fee CIP-64 with the base-fee check off on a *receipt-building* executor:
        //     `eth_simulateV1` (default `validation=false`). This is the shape that panicked
        //     at receipt build.
        //   - ERC20-fee CIP-64 with the base-fee check off on a *loose, store-disabled* EVM:
        //     `eth_call` / `eth_estimateGas`. What we write is taken and dropped again by
        //     `transact_raw`, so the store never sees it — noted so the condition is not
        //     misread as reachable only from simulateV1.
        //   - ERC20-fee CIP-64 with the balance check off, also on a store-disabled EVM: reth's
        //     engine prewarming. Its state is never committed, but slots that only the debit and
        //     credit touch are neither prewarmed nor hinted to the state-root task.
        // No ERC20 shape is block execution: there the debit runs and supplies the real info,
        // so none can change consensus.
        //
        // `celo_to_currency` passes native amounts through unchanged, so one conversion covers
        // all four. It cannot fail as NotRegistered here: `validate_celo_initial_tx_gas` already
        // rejected unregistered currencies via `currency_intrinsic_gas_cost`. It *can* fail as
        // "overflows u128" on an absurd registered rate (basefee * rate > 2^128), which turns a
        // simulation that used to run into a rejection. That is deliberate — the same narrowing
        // already guards the debit path, and a silently truncated gas price is the worse
        // failure — but it is a behaviour change for `eth_call`, not just for simulateV1.
        if is_cip64 && !debit_erc20_fees {
            let base_fee_in_erc20 = self.cip64_get_base_fee_in_erc20(evm, fee_currency, basefee)?;
            let tx = &mut evm.ctx().tx;
            tx.cip64_tx_info = Some(Cip64Info {
                base_fee_in_erc20: Some(base_fee_in_erc20.into_inner()),
                ..Default::default()
            });
            if !fees_in_celo {
                // The debit is also what pins `effective_gas_price` to the fee-currency rate.
                // Without it `GASPRICE` inside a simulated ERC20-fee tx reads native while the
                // receipt reports a fee-currency base fee — two denominations in one result.
                // Same expression the debit uses, so a simulation sees the price execution
                // would have produced.
                //
                // Only for the ERC20 shapes: this whole `if` also covers native-fee CIP-64 on
                // the consensus path, where the price already *is* native and pinning the field
                // would route `effective_balance_spending` — and with it the caller's native gas
                // deduction — around revm's own computation.
                let effective_gas_price = tx.effective_gas_price(base_fee_in_erc20.into_inner());
                tx.effective_gas_price = Some(effective_gas_price);
            }
        }

        // The ERC20 debit (if any) plus the caller-state validation and native gas deduction
        // run as a single rollbackable unit: the debit's journal entries are bracketed by a
        // checkpoint that is reverted if any post-debit rejection check (nonce / EIP-3607 /
        // insufficient funds) fails, so a rejected CIP-64 tx charges no fee. The affordability
        // checks therefore validate the caller against post-debit state.
        self.cip64_rollbackable_debit_and_deduct_caller(evm, debit_erc20_fees, additional_cost)
    }

    fn last_frame_result(
        &mut self,
        evm: &mut Self::Evm,
        frame_result: &mut FrameResult,
        parent_gas: &mut GasTracker,
    ) -> Result<(), Self::Error> {
        self.op.last_frame_result(evm, frame_result, parent_gas)
    }

    fn reimburse_caller(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut FrameResult,
    ) -> Result<(), Self::Error> {
        // For CIP-64 transactions with a fee currency, we credit the fee currency all in
        // the same place (in reward_beneficiary). Txs that pay fees in native CELO (no
        // `feeCurrency`) use the native reimbursement path here.
        let fees_in_celo = evm.ctx().tx().is_fee_in_celo();
        if fees_in_celo {
            self.op.mainnet.reimburse_caller(evm, exec_result)?;
        }

        let context = evm.ctx();
        if context.tx().tx_type() != DEPOSIT_TRANSACTION_TYPE
            && fees_in_celo
            && !context.cfg().is_fee_charge_disabled()
        {
            let caller = context.tx().caller();
            let spec = *context.cfg().spec();
            let operator_fee_refund = context.chain().operator_fee_refund(exec_result.gas(), spec);

            // In additional to the normal transaction fee, additionally refund the caller
            // for the operator fee.
            evm.ctx()
                .journal_mut()
                .balance_incr(caller, operator_fee_refund)?;
        }

        Ok(())
    }

    fn refund(
        &self,
        evm: &mut Self::Evm,
        exec_result: &mut FrameResult,
        eip7702_refund: i64,
    ) -> Result<(), Self::Error> {
        // The main call prices its SSTOREs against the slot values from before the CIP-64
        // debit, so refilling a slot the debit cleared takes back the debit's clearing refund.
        // The debit's refunds are not counted (the intrinsic surcharge pays for its gas), so
        // that take-back can leave the counter negative, which `set_final_refund` would read as
        // a huge `u64` and cap to the maximum refund. Without a debit the counter never goes
        // negative. Blocks before Karst keep the wrapped refund.
        //
        // The clamp fixes only the wrap. The main call's writes to slots the debit wrote stay
        // dirty-priced, and restoring a debited value still earns the EIP-2200 restore refund,
        // so the main call can be over- or undercharged by up to ~2800 gas per such slot.
        if exec_result.gas().refunded() < 0 {
            debug_assert!(
                evm.ctx()
                    .tx()
                    .cip64_tx_info
                    .as_ref()
                    .is_some_and(|info| info.debit_gas_spent > 0),
                "negative refund counter without a CIP-64 debit"
            );
            if evm.ctx().cfg().spec().is_enabled_in(OpSpecId::KARST) {
                exec_result.gas_mut().set_refund(0);
            }
        }
        self.op.refund(evm, exec_result, eip7702_refund)
    }

    fn reward_beneficiary(
        &self,
        evm: &mut Self::Evm,
        frame_result: &mut <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
    ) -> Result<(), Self::Error> {
        let is_deposit = evm.ctx().tx().tx_type() == DEPOSIT_TRANSACTION_TYPE;

        // Transfer fee to coinbase/beneficiary.
        // For CIP-64 txs paying in a fee currency, fee distribution happens in
        // `cip64_credit_fee_currency`; native-fee txs go through the normal payout path below.
        if is_deposit || !evm.ctx().tx().is_fee_in_celo() {
            return Ok(());
        }

        self.op.mainnet.reward_beneficiary(evm, frame_result)?;
        let basefee = evm.ctx().block().basefee() as u128;

        // If the transaction is not a deposit transaction, fees are paid out
        // to both the Base Fee Vault as well as the L1 Fee Vault.
        let ctx = evm.ctx();
        let enveloped = ctx.tx().enveloped_tx().cloned();
        let spec = *ctx.cfg().spec();
        let l1_block_info = &mut ctx.chain_mut();

        let Some(enveloped_tx) = &enveloped else {
            return Err(ERROR::from_string(
                "[OPTIMISM] Failed to load enveloped transaction.".into(),
            ));
        };

        // EIP-8037 reservoir TODO (inert until an Amsterdam-equivalent OpSpecId
        // activates; `gas().used()` is reservoir-free before that): the caller refund
        // (`reimburse_caller`) and the coinbase tip (`self.op.mainnet.reward_beneficiary`
        // above) delegate to the mainnet handler and inherit its reservoir handling, but
        // the celo-specific base-fee and operator-fee distribution below meters on raw
        // `frame_result.gas().used()`. Once the reservoir can be non-zero, `used()` must
        // be reservoir-adjusted (true consumed gas) here so the FeeHandler and operator-
        // fee recipient are not paid on reserved-but-unused state gas. Fix alongside the
        // CIP-64 credit TODO in `cip64_credit_fee_currency`.
        let l1_cost = l1_block_info.calculate_tx_l1_cost(enveloped_tx, spec);
        let operator_fee_cost = if spec.is_enabled_in(OpSpecId::ISTHMUS) {
            l1_block_info.operator_fee_charge(
                enveloped_tx,
                U256::from(frame_result.gas().used()),
                spec,
            )
        } else {
            U256::ZERO
        };
        // Send the base fee of the transaction to the FeeHandler.
        let fee_handler = get_addresses(ctx.cfg().chain_id()).fee_handler;
        let base_fee_amount = U256::from(basefee.saturating_mul(frame_result.gas().used() as u128));

        // Send fees to their respective recipients
        for (recipient, amount) in [
            (L1_FEE_RECIPIENT, l1_cost),
            (fee_handler, base_fee_amount),
            (OPERATOR_FEE_RECIPIENT, operator_fee_cost),
        ] {
            ctx.journal_mut().balance_incr(recipient, amount)?;
        }

        Ok(())
    }

    fn execution_result(
        &mut self,
        evm: &mut Self::Evm,
        frame_result: <<Self::Evm as EvmTr>::Frame as FrameTr>::FrameResult,
        result_gas: revm::context_interface::result::ResultGas,
    ) -> Result<ExecutionResult<Self::HaltReason>, Self::Error> {
        let exec_result = self.build_execution_result(evm, frame_result, result_gas)?;

        // Commit journal, clear frame stack, clear l1_block_info.
        //
        // `commit_tx` is skipped in `no_commit` mode: it does a bare `journal.clear()` that
        // empties the shared revert log, which would make a surrounding `checkpoint_revert` a
        // no-op. Leaving the entries in place is exactly what lets `run_system_call_no_commit`'s
        // callers roll the call back (see `core_contracts::call_read_only`). The rest of the
        // teardown (L1-cost cache, local context, frame stack) runs either way.
        if !self.no_commit {
            evm.ctx().journal_mut().commit_tx();
        }
        evm.ctx().chain_mut().clear_tx_l1_cost();
        evm.ctx().local_mut().clear();
        evm.frame_stack().clear();

        Ok(exec_result)
    }

    /// Preserve the enclosing journal when a non-committing system call fails.
    ///
    /// The pinned op-revm calls `discard_tx` for failed non-deposit transactions.
    /// Inside a bracketed system call this would drain the enclosing revert log
    /// and reset warmth. The caller owns rollback and depth restoration.
    ///
    /// Fatal errors propagate, but directory readers may absorb contract failures,
    /// and pool balance revalidation can reuse the EVM after a failed read. Skip
    /// journal discard under `no_commit`; keep the upstream L1-cost, local-context
    /// and frame-stack cleanup on both paths.
    fn catch_error(
        &self,
        evm: &mut Self::Evm,
        error: Self::Error,
    ) -> Result<ExecutionResult<Self::HaltReason>, Self::Error> {
        if self.no_commit {
            evm.ctx().chain_mut().clear_tx_l1_cost();
            evm.ctx().local_mut().clear();
            evm.frame_stack().clear();
            return Err(error);
        }

        self.op.catch_error(evm, error)
    }
}

impl<ERROR, DB, INSP, P> InspectorHandler
    for CeloHandler<CeloEvm<DB, INSP, P>, ERROR, revm::handler::EthFrame<EthInterpreter>>
where
    DB: Database,
    INSP: Inspector<CeloContext<DB>, EthInterpreter>,
    P: PrecompileProvider<CeloContext<DB>, Output = InterpreterResult>,
    ERROR: EvmTrError<CeloEvm<DB, INSP, P>>
        + From<OpTransactionError>
        + From<EVMError<DB::Error, OpTransactionError>>
        + FromStringError
        + IsTxError,
{
    type IT = EthInterpreter;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CeloBuilder, CeloContext, DefaultCelo};
    use op_revm::L1BlockInfo;
    use revm::{
        context::{Context, TransactionType},
        context_interface::result::{EVMError, InvalidTransaction},
        database::InMemoryDB,
        database_interface::EmptyDB,
        handler::EthFrame,
        interpreter::{CallOutcome, Gas, InstructionResult, InterpreterResult},
        primitives::{Address, B256, Bytes, Log, bytes},
        state::{AccountInfo, Bytecode},
    };
    use rstest::rstest;

    /// Creates frame result.
    fn call_last_frame_return(
        ctx: CeloContext<EmptyDB>,
        instruction_result: InstructionResult,
        gas: Gas,
    ) -> Gas {
        let mut evm = ctx.build_celo();

        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: instruction_result,
                output: Bytes::new(),
                gas,
            },
            0..0,
        ));

        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        let mut tx_gas = handler.tx_gas(&mut evm, &InitialAndFloorGas::new(0, 0));
        handler
            .last_frame_result(&mut evm, &mut exec_result, &mut tx_gas)
            .unwrap();
        handler.refund(&mut evm, &mut exec_result, 0).unwrap();
        *exec_result.gas()
    }

    #[test]
    fn test_revert_gas() {
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.gas_limit = 100;
                tx.op_tx.enveloped_tx = None;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::BEDROCK);

        let gas = call_last_frame_return(ctx, InstructionResult::Revert, Gas::new(90));
        assert_eq!(gas.remaining(), 90);
        assert_eq!(gas.total_gas_spent(), 10);
        assert_eq!(gas.refunded(), 0);
    }

    #[test]
    fn test_consume_gas() {
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.gas_limit = 100;
                tx.op_tx.deposit.source_hash = B256::ZERO;
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);

        let gas = call_last_frame_return(ctx, InstructionResult::Stop, Gas::new(90));
        assert_eq!(gas.remaining(), 90);
        assert_eq!(gas.total_gas_spent(), 10);
        assert_eq!(gas.refunded(), 0);
    }

    #[test]
    fn test_consume_gas_with_refund() {
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.gas_limit = 100;
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.deposit.source_hash = B256::ZERO;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);

        let mut ret_gas = Gas::new(90);
        ret_gas.record_refund(20);

        let gas = call_last_frame_return(ctx.clone(), InstructionResult::Stop, ret_gas);
        assert_eq!(gas.remaining(), 90);
        assert_eq!(gas.total_gas_spent(), 10);
        assert_eq!(gas.refunded(), 2); // min(20, 10/5)

        let gas = call_last_frame_return(ctx, InstructionResult::Revert, ret_gas);
        assert_eq!(gas.remaining(), 90);
        assert_eq!(gas.total_gas_spent(), 10);
        assert_eq!(gas.refunded(), 0);
    }

    #[test]
    fn test_consume_gas_deposit_tx() {
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.base.gas_limit = 100;
                tx.op_tx.deposit.source_hash = B256::ZERO;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::BEDROCK);
        let gas = call_last_frame_return(ctx, InstructionResult::Stop, Gas::new(90));
        assert_eq!(gas.remaining(), 0);
        assert_eq!(gas.total_gas_spent(), 100);
        assert_eq!(gas.refunded(), 0);
    }

    #[test]
    fn test_consume_gas_sys_deposit_tx() {
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.base.gas_limit = 100;
                tx.op_tx.deposit.source_hash = B256::ZERO;
                tx.op_tx.deposit.is_system_transaction = true;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::BEDROCK);
        let gas = call_last_frame_return(ctx, InstructionResult::Stop, Gas::new(90));
        assert_eq!(gas.remaining(), 100);
        assert_eq!(gas.total_gas_spent(), 0);
        assert_eq!(gas.refunded(), 0);
    }

    #[test]
    fn test_commit_mint_value() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(1000),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            ..Default::default()
        };

        let mut ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);
        ctx.modify_tx(|celo_tx| {
            let tx = &mut celo_tx.op_tx;
            tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
            tx.deposit.source_hash = B256::ZERO;
            tx.deposit.mint = Some(10);
        });

        let mut evm = ctx.build_celo();

        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        // Check the account balance is updated.
        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.data.info.balance, U256::from(1010));
    }

    #[test]
    fn test_remove_l1_cost_non_deposit() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(1000),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            ..Default::default()
        };

        let ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH)
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.gas_limit = 100;
                tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.deposit.mint = Some(10);
                tx.enveloped_tx = Some(bytes!("FACADE"));
                tx.deposit.source_hash = B256::ZERO;
            });

        let mut evm = ctx.build_celo();

        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        // Check the account balance is updated.
        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.data.info.balance, U256::from(1010));
    }

    #[test]
    fn test_remove_l1_cost() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(1049),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            l2_block: Some(U256::from(0)),
            ..Default::default()
        };

        let ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH)
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.gas_limit = 100;
                tx.deposit.source_hash = B256::ZERO;
                tx.enveloped_tx = Some(bytes!("FACADE"));
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // l1block cost is 1048 fee.
        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        // Check the account balance is updated.
        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.info.balance, U256::from(1));
    }

    #[test]
    fn test_remove_operator_cost_isthmus() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(151),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(10_000_000)),
            operator_fee_constant: Some(U256::from(50)),
            l2_block: Some(U256::from(0)),
            ..Default::default()
        };

        let ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::ISTHMUS)
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.gas_limit = 10;
                tx.enveloped_tx = Some(bytes!("FACADE"));
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Under Isthmus the operator fee cost is operator_fee_scalar * gas_limit / 1e6 + operator_fee_constant
        // 10_000_000 * 10 / 1_000_000 + 50 = 150
        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        // Check the account balance is updated.
        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.info.balance, U256::from(1));
    }

    #[test]
    fn test_remove_operator_cost_jovian() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(2_051),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            operator_fee_scalar: Some(U256::from(2)),
            operator_fee_constant: Some(U256::from(50)),
            l2_block: Some(U256::from(0)),
            ..Default::default()
        };

        let ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::JOVIAN)
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.gas_limit = 10;
                tx.enveloped_tx = Some(bytes!("FACADE"));
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Under Jovian the operator fee cost is operator_fee_scalar * gas_limit * 100 + operator_fee_constant
        // 2 * 10 * 100 + 50 = 2_050
        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.info.balance, U256::from(1));
    }

    #[test]
    fn test_remove_l1_cost_lack_of_funds() {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(48),
                ..Default::default()
            },
        );

        let l1_block_info = L1BlockInfo {
            l1_base_fee: U256::from(1_000),
            l1_fee_overhead: Some(U256::from(1_000)),
            l1_base_fee_scalar: U256::from(1_000),
            l2_block: Some(U256::from(0)),
            ..Default::default()
        };

        let ctx = Context::celo()
            .with_db(db)
            .with_chain(l1_block_info)
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH)
            .modify_tx_chained(|tx| {
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            });

        // l1block cost is 1048 fee.
        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // l1block cost is 1048 fee.
        assert_eq!(
            handler.validate_against_state_and_deduct_caller(&mut evm, &mut Default::default()),
            Err(EVMError::Transaction(
                InvalidTransaction::LackOfFundForMaxFee {
                    fee: Box::new(U256::from(1048)),
                    balance: Box::new(U256::from(48)),
                }
                .into(),
            ))
        );
    }

    /// With fee charging disabled (`eth_call`), a native-fee tx neither checks nor deducts the
    /// gas fee, matching revm's `calculate_caller_fee`.
    #[cfg(feature = "optional_fee_charge")]
    #[rstest]
    #[case::unfunded(0)]
    #[case::funded(1_000_000_000)]
    fn test_native_fee_charge_disabled(#[case] balance: u64) {
        let caller = Address::ZERO;
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            caller,
            AccountInfo {
                balance: U256::from(balance),
                ..Default::default()
            },
        );

        let ctx = Context::celo()
            .with_db(db)
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::ISTHMUS;
                cfg.disable_fee_charge = true;
            })
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip1559 as u8;
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.gas_price = 1_000;
                tx.op_tx.base.gas_priority_fee = Some(1);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.data.info.balance, U256::from(balance));
    }

    /// Deposits ignore the fee-charge flag, as in op-revm: the disabled-balance-check floor
    /// still lifts the caller's balance to the deposit's value.
    #[cfg(all(feature = "optional_fee_charge", feature = "optional_balance_check"))]
    #[test]
    fn test_deposit_ignores_fee_charge_disabled() {
        let caller = Address::ZERO;
        let ctx = Context::celo()
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.disable_fee_charge = true;
                cfg.disable_balance_check = true;
            })
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.base.caller = caller;
                tx.base.value = U256::from(500);
                tx.deposit.source_hash = B256::ZERO;
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        let account = evm.ctx().journal_mut().load_account(caller).unwrap();
        assert_eq!(account.data.info.balance, U256::from(500));
    }

    /// The L1 block info is loaded even with fee charging disabled, as in op-revm, so later
    /// stages see the real L1 and operator fee parameters.
    #[cfg(feature = "optional_fee_charge")]
    #[test]
    fn test_l1_block_info_fetched_when_fee_charge_disabled() {
        let ctx = Context::celo()
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::ISTHMUS;
                cfg.disable_fee_charge = true;
            })
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip1559 as u8;
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| block.number = U256::from(7));

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap();

        assert_eq!(evm.ctx().chain().l2_block, Some(U256::from(7)));
    }

    /// With fee charging disabled, the caller paid no operator fee, so none is refunded.
    #[cfg(feature = "optional_fee_charge")]
    #[test]
    fn test_operator_fee_refund_fee_charge_disabled() {
        const SENDER: Address = Address::ZERO;
        const OP_FEE_MOCK_PARAM: u128 = 0xFFFF;

        let ctx = Context::celo()
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.tx_type = TransactionType::Eip1559 as u8;
                tx.base.gas_price = 0xFF;
                tx.base.gas_priority_fee = None;
                tx.base.caller = SENDER;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::ISTHMUS;
                cfg.disable_fee_charge = true;
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        evm.ctx().chain.operator_fee_scalar = Some(U256::from(OP_FEE_MOCK_PARAM));
        evm.ctx().chain.operator_fee_constant = Some(U256::from(OP_FEE_MOCK_PARAM));

        let mut gas = Gas::new(100);
        gas.set_spent(10);
        assert!(
            evm.ctx()
                .chain()
                .operator_fee_refund(&gas, OpSpecId::ISTHMUS)
                > U256::ZERO
        );
        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: InstructionResult::Return,
                output: Default::default(),
                gas,
            },
            0..0,
        ));

        handler
            .reimburse_caller(&mut evm, &mut exec_result)
            .unwrap();

        let account = evm.ctx().journal_mut().load_account(SENDER).unwrap();
        assert_eq!(account.data.info.balance, U256::ZERO);
    }

    #[test]
    fn test_validate_sys_tx() {
        // mark the tx as a system transaction.
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.deposit.is_system_transaction = true;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        assert_eq!(
            handler.validate_env(&mut evm),
            Err(EVMError::Transaction(
                OpTransactionError::DepositSystemTxPostRegolith
            ))
        );

        evm.ctx().modify_cfg(|cfg| cfg.spec = OpSpecId::BEDROCK);

        // Pre-regolith system transactions should be allowed.
        assert!(handler.validate_env(&mut evm).is_ok());
    }

    #[test]
    fn test_validate_deposit_tx() {
        // Set source hash.
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.deposit.source_hash = B256::ZERO;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        assert!(handler.validate_env(&mut evm).is_ok());
    }

    #[test]
    fn test_validate_tx_against_state_deposit_tx() {
        // Set source hash.
        let ctx = Context::celo()
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.deposit.source_hash = B256::ZERO;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::REGOLITH);

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Nonce and balance checks should be skipped for deposit transactions.
        assert!(handler.validate_env(&mut evm).is_ok());
    }

    #[rstest]
    #[case::deposit(true)]
    #[case::dyn_fee(false)]
    fn test_operator_fee_refund(#[case] is_deposit: bool) {
        const SENDER: Address = Address::ZERO;
        const GAS_PRICE: u128 = 0xFF;
        const OP_FEE_MOCK_PARAM: u128 = 0xFFFF;

        let ctx = Context::celo()
            .modify_tx_chained(|celo_tx| {
                let tx = &mut celo_tx.op_tx;
                tx.base.tx_type = if is_deposit {
                    DEPOSIT_TRANSACTION_TYPE
                } else {
                    TransactionType::Eip1559 as u8
                };
                tx.base.gas_price = GAS_PRICE;
                tx.base.gas_priority_fee = None;
                tx.base.caller = SENDER;
            })
            .modify_cfg_chained(|cfg| cfg.spec = OpSpecId::ISTHMUS);

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Set the operator fee scalar & constant to non-zero values in the L1 block info.
        evm.ctx().chain.operator_fee_scalar = Some(U256::from(OP_FEE_MOCK_PARAM));
        evm.ctx().chain.operator_fee_constant = Some(U256::from(OP_FEE_MOCK_PARAM));

        let mut gas = Gas::new(100);
        gas.set_spent(10);
        let mut exec_result = FrameResult::Call(CallOutcome::new(
            InterpreterResult {
                result: InstructionResult::Return,
                output: Default::default(),
                gas,
            },
            0..0,
        ));

        // Reimburse the caller for the unspent portion of the fees.
        handler
            .reimburse_caller(&mut evm, &mut exec_result)
            .unwrap();

        // Compute the expected refund amount. If the transaction is a deposit, the operator fee
        // refund never applies. If the transaction is not a deposit, the operator fee
        // refund is added to the refund amount.
        let mut expected_refund =
            U256::from(GAS_PRICE * (gas.remaining() + gas.refunded() as u64) as u128);
        let op_fee_refund = evm
            .ctx()
            .chain()
            .operator_fee_refund(&gas, OpSpecId::ISTHMUS);
        assert!(op_fee_refund > U256::ZERO);

        if !is_deposit {
            expected_refund += op_fee_refund;
        }

        // Check that the caller was reimbursed the correct amount of ETH.
        let account = evm.ctx().journal_mut().load_account(SENDER).unwrap();
        assert_eq!(account.data.info.balance, expected_refund);
    }

    #[test]
    fn test_legacy_chain_id_exception() {
        // Test that transactions with wrong chain ID are rejected normally
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip2930 as u8;
                tx.op_tx.base.chain_id = Some(999999); // Wrong chain ID
                tx.op_tx.enveloped_tx = Some(bytes!("deadbeef")); // Not an exception tx
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 42220; // Celo mainnet
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Should fail due to chain ID mismatch
        assert_eq!(
            handler.validate_env(&mut evm),
            Err(EVMError::Transaction(
                InvalidTransaction::InvalidChainId.into()
            ))
        );
    }

    /// Builds the EIP-2718 encoded Sepolia exception transaction.
    /// Celo Sepolia block 12531083 - tx had chain_id 11162320 instead of 11142220
    fn build_sepolia_exception_tx() -> Bytes {
        use alloy_consensus::{SignableTransaction, TxEip2930};
        use alloy_primitives::{Signature, U256, address};

        let tx = TxEip2930 {
            chain_id: 11162320, // Wrong chain ID (should be 11142220)
            nonce: 0,
            gas_price: 25001000000,
            gas_limit: 21000,
            to: address!("52BCbd8Bf68EE24A15adcD05951a49aE6c168A14").into(),
            value: U256::from(1),
            input: bytes!(""),
            access_list: Default::default(),
        };

        let sig = Signature::from_scalars_and_parity(
            b256!("c96e8be6c653d8eb6f03842ffdc29347745c8122893f9cc9b64809d1bc49302d"),
            b256!("49b51c8d25cff880327495cb1f322ebfbcb42151e9b617466eee2c737737f259"),
            false, // yParity: 0
        );

        let signed = tx.into_signed(sig);
        let mut encoded = Vec::new();
        signed.eip2718_encode(&mut encoded);
        encoded.into()
    }

    /// Builds the EIP-2718 encoded Mainnet exception transaction.
    /// Celo Mainnet block 53619115 - tx had chain_id 44787 instead of 42220
    fn build_mainnet_exception_tx() -> Bytes {
        use alloy_consensus::{SignableTransaction, TxEip2930};
        use alloy_primitives::{Signature, U256, address};

        let tx = TxEip2930 {
            chain_id: 44787, // Wrong chain ID (should be 42220)
            nonce: 5,
            gas_price: 30000000000,
            gas_limit: 30000,
            to: address!("C04b2FFAcc30C7FE19741E27ea150ccCc212e072").into(),
            value: U256::from(200000000000000_u64),
            input: bytes!(""),
            access_list: Default::default(),
        };

        let sig = Signature::from_scalars_and_parity(
            b256!("197400aceb14cacc9a75710ebb4d3cba85538fc96a2b254d51a0db742c24ad08"),
            b256!("2c18b58821fe02d107ff1fa9f4fd157bafb571bb83867d56618de3e1045141bb"),
            true, // yParity: 1
        );

        let signed = tx.into_signed(sig);
        let mut encoded = Vec::new();
        signed.eip2718_encode(&mut encoded);
        encoded.into()
    }

    #[test]
    fn test_legacy_chain_id_exception_sepolia_tx_hash() {
        // Verify the encoded tx hashes to the expected exception hash
        let encoded = build_sepolia_exception_tx();
        assert_eq!(keccak256(&encoded), LEGACY_CHAIN_ID_EXCEPTIONS[0].0);
        assert!(is_legacy_chain_id_exception(
            11142220,
            12531083,
            Some(&encoded)
        ));
        // Should not match on wrong network
        assert!(!is_legacy_chain_id_exception(
            42220,
            12531083,
            Some(&encoded)
        ));
        // Should not match at the wrong block height (live-traffic case)
        assert!(!is_legacy_chain_id_exception(
            11142220,
            12531084,
            Some(&encoded)
        ));
    }

    #[test]
    fn test_legacy_chain_id_exception_mainnet_tx_hash() {
        // Verify the encoded tx hashes to the expected exception hash
        let encoded = build_mainnet_exception_tx();
        assert_eq!(keccak256(&encoded), LEGACY_CHAIN_ID_EXCEPTIONS[1].0);
        assert!(is_legacy_chain_id_exception(
            42220,
            53619115,
            Some(&encoded)
        ));
        // Should not match on wrong network
        assert!(!is_legacy_chain_id_exception(
            11142220,
            53619115,
            Some(&encoded)
        ));
        // Should not match at the wrong block height (live-traffic case)
        assert!(!is_legacy_chain_id_exception(
            42220,
            53619116,
            Some(&encoded)
        ));
    }

    #[test]
    fn test_pinned_exception_matches_every_entry_in_a_block() {
        // A block may pin more than one exception; entries after the first must
        // still match.
        let first = b"first pinned tx";
        let second = b"second pinned tx";
        let exceptions = [
            (keccak256(first), 42220, 75046581),
            (keccak256(second), 42220, 75046581),
        ];
        assert!(is_pinned_exception(
            &exceptions,
            42220,
            75046581,
            Some(first)
        ));
        assert!(is_pinned_exception(
            &exceptions,
            42220,
            75046581,
            Some(second)
        ));
        assert!(!is_pinned_exception(
            &exceptions,
            42220,
            75046581,
            Some(b"unpinned tx")
        ));
        assert!(!is_pinned_exception(&exceptions, 42220, 75046581, None));
        // Wrong network / block still short-circuits for both entries.
        assert!(!is_pinned_exception(
            &exceptions,
            11142220,
            75046581,
            Some(second)
        ));
        assert!(!is_pinned_exception(
            &exceptions,
            42220,
            75046582,
            Some(second)
        ));
    }

    /// Builds the EIP-2718 encoded Celo Mainnet CIP-64 max-fee exception transaction:
    /// block 75046581, tx index 29, paying in the USD₮ adapter
    /// 0x0E2A3e05bc9A16F5292A6170456A710cb89C6f72.
    ///
    /// Fields taken verbatim from `eth_getTransactionByHash` on Celo Mainnet.
    fn build_cip64_max_fee_exception_tx() -> Bytes {
        use alloy_consensus::SignableTransaction;
        use alloy_primitives::{Signature, U256, address};
        use celo_alloy_consensus::TxCip64;

        let tx = TxCip64 {
            chain_id: 42220,
            nonce: 0x1d,
            gas_limit: 200_000,
            max_fee_per_gas: 29_097_136_819,
            max_priority_fee_per_gas: 150_487_100,
            to: address!("48065fbbe25f71c9282ddf5e1cd6d6a887483d5e").into(),
            value: U256::ZERO,
            access_list: Default::default(),
            fee_currency: Some(address!("0e2a3e05bc9a16f5292a6170456a710cb89c6f72")),
            input: bytes!(
                "a9059cbb00000000000000000000000003d904993bf9a19e3fe78bed6bec435603d2e6150000000000000000000000000000000000000000000000000000000000105f46"
            ),
        };

        let signature = Signature::new(
            U256::from_str_radix(
                "3c6f794c1d0150430f72a84840900b64f3095bac2329b22d427cd2ce1845d5c5",
                16,
            )
            .unwrap(),
            U256::from_str_radix(
                "6ae569be2db73db63ec20ebf618098c130949ca79b4a34cadcfe60cfb1992035",
                16,
            )
            .unwrap(),
            true,
        );

        let signed = tx.into_signed(signature);
        let mut encoded = Vec::new();
        signed.eip2718_encode(&mut encoded);
        encoded.into()
    }

    /// The pinned exception must be the real Celo Mainnet transaction, and must match only at
    /// its own (chain, block) — a same-shaped tx replayed elsewhere gets no leniency.
    #[test]
    fn test_cip64_max_fee_exception_tx_hash() {
        let encoded = build_cip64_max_fee_exception_tx();
        assert_eq!(keccak256(&encoded), CIP64_MAX_FEE_EXCEPTIONS[0].0);
        assert!(is_cip64_max_fee_exception(42220, 75046581, Some(&encoded)));
        // Should not match on wrong network
        assert!(!is_cip64_max_fee_exception(
            11142220,
            75046581,
            Some(&encoded)
        ));
        // Should not match at the wrong block height (live-traffic case)
        assert!(!is_cip64_max_fee_exception(42220, 75046582, Some(&encoded)));
        // Should not match a different tx in the pinned block
        assert!(!is_cip64_max_fee_exception(
            42220,
            75046581,
            Some(&bytes!("deadbeef"))
        ));
    }

    #[test]
    fn test_legacy_chain_id_exception_sepolia_validate_env_passes() {
        // Test that the Sepolia exception tx passes validate_env despite wrong chain ID
        let encoded = build_sepolia_exception_tx();

        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip2930 as u8;
                tx.op_tx.base.chain_id = Some(11162320); // Wrong chain ID in tx
                tx.op_tx.base.gas_limit = 21000;
                tx.op_tx.base.gas_price = 25001000000;
                tx.op_tx.enveloped_tx = Some(encoded);
            })
            .modify_block_chained(|block| {
                block.number = U256::from(12531083u64); // historical exception block
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 11142220; // Correct network chain ID
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Should pass validation because this is an exception tx
        assert!(handler.validate_env(&mut evm).is_ok());

        // Verify tx_chain_id_check is restored to true after validation
        assert!(evm.ctx().cfg().tx_chain_id_check);
    }

    #[test]
    fn test_legacy_chain_id_exception_mainnet_validate_env_passes() {
        // Test that the Mainnet exception tx passes validate_env despite wrong chain ID
        let encoded = build_mainnet_exception_tx();

        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip2930 as u8;
                tx.op_tx.base.chain_id = Some(44787); // Wrong chain ID in tx
                tx.op_tx.base.gas_limit = 30000;
                tx.op_tx.base.gas_price = 30000000000;
                tx.op_tx.enveloped_tx = Some(encoded);
            })
            .modify_block_chained(|block| {
                block.number = U256::from(53619115u64); // historical exception block
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 42220; // Correct network chain ID
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Should pass validation because this is an exception tx
        assert!(handler.validate_env(&mut evm).is_ok());

        // Verify tx_chain_id_check is restored to true after validation
        assert!(evm.ctx().cfg().tx_chain_id_check);
    }

    #[test]
    fn test_legacy_chain_id_exception_correct_chain_id_still_works() {
        // Test that a tx with matching chain ID still works (no exception needed)
        let ctx = Context::celo()
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = TransactionType::Eip2930 as u8;
                tx.op_tx.base.chain_id = Some(42220); // Correct chain ID
                tx.op_tx.base.gas_limit = 21000;
                tx.op_tx.base.gas_price = 1000000000;
                tx.op_tx.enveloped_tx = Some(bytes!("deadbeef"));
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 42220;
            });

        let mut evm = ctx.build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        // Should pass - chain IDs match, no exception logic triggered
        assert!(handler.validate_env(&mut evm).is_ok());
    }

    // -----------------------------------------------------------------------
    // CIP-64 debit/credit handler tests
    // -----------------------------------------------------------------------

    use crate::contracts::core_contracts::tests::{
        TEST_FEE_CURRENCY, make_celo_test_db_with_fee_currency,
    };
    use alloy_primitives::address;
    use revm::{ExecuteEvm, inspector::NoOpInspector, primitives::TxKind};

    /// Build a `CeloEvm` primed to run a single CIP-64 transaction paying in
    /// [`TEST_FEE_CURRENCY`], over a caller-supplied `db` so tests can pre-seed the sender's
    /// nonce, a stub target contract, or a non-conformant fee currency. Everything else — the
    /// tx caller/fees/kind/nonce/gas, the block basefee/beneficiary, and the REGOLITH chain-0
    /// cfg — is wired the same way for every CIP-64 handler test. [`run_cip64_tx`] is a thin
    /// replay wrapper over this.
    #[allow(clippy::too_many_arguments)]
    fn build_cip64_evm(
        db: InMemoryDB,
        sender: Address,
        beneficiary: Address,
        nonce: u64,
        kind: TxKind,
        gas_limit: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        basefee: u64,
    ) -> CeloEvm<InMemoryDB, NoOpInspector> {
        build_cip64_ctx(
            db,
            sender,
            beneficiary,
            nonce,
            kind,
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            basefee,
        )
        .build_celo()
    }

    /// The context [`build_cip64_evm`] builds from, before `build_celo()`, so a test needing a
    /// different chain/block/envelope chains its own `modify_*` onto the shared wiring.
    #[allow(clippy::too_many_arguments)]
    fn build_cip64_ctx(
        db: InMemoryDB,
        sender: Address,
        beneficiary: Address,
        nonce: u64,
        kind: TxKind,
        gas_limit: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        basefee: u64,
    ) -> CeloContext<InMemoryDB> {
        Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = Some(TEST_FEE_CURRENCY);
                tx.op_tx.base.gas_limit = gas_limit;
                tx.op_tx.base.gas_price = max_fee_per_gas;
                tx.op_tx.base.gas_priority_fee = Some(max_priority_fee_per_gas);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = nonce;
                tx.op_tx.base.kind = kind;
                tx.op_tx.base.chain_id = Some(0); // test chain uses chain_id 0
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = basefee;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0; // match test chain
            })
    }

    /// Run a CIP-64 transaction through the full handler pipeline and return the
    /// execution result.
    fn run_cip64_tx(
        sender: Address,
        fc_balance: U256,
        gas_limit: u64,
        max_fee_per_gas: u128,
        max_priority_fee_per_gas: u128,
        basefee: u64,
        beneficiary: Address,
    ) -> Result<
        revm::context_interface::result::ExecutionResult<OpHaltReason>,
        EVMError<<InMemoryDB as revm::Database>::Error, OpTransactionError>,
    > {
        let db = make_celo_test_db_with_fee_currency(sender, fc_balance);
        // Default kind matches `TxEnv`'s own default (`Call(Address::ZERO)`).
        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(Address::ZERO),
            gas_limit,
            max_fee_per_gas,
            max_priority_fee_per_gas,
            basefee,
        );
        evm.replay().map(|r| r.result)
    }

    #[test]
    fn test_cip64_happy_path() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        // Give sender plenty of ERC20 balance
        let fc_balance = U256::from(1_000_000_000_000u128);
        // basefee=1, rate=20/10=2x, so base_fee_in_erc20=2
        // effective_gas_price = min(max_fee, basefee_erc20 + priority) = min(100, 2+10) = 12
        // gas_cost = 100_000 * 12 = 1_200_000
        let result = run_cip64_tx(sender, fc_balance, 100_000, 100, 10, 1, beneficiary);
        assert!(
            result.is_ok(),
            "CIP-64 happy path should succeed: {result:?}"
        );
        let exec = result.unwrap();
        assert!(exec.is_success(), "Execution should succeed: {exec:?}");
    }

    #[test]
    fn test_cip64_unregistered_currency() {
        // Use a fee currency that is NOT registered in the FeeCurrencyDirectory.
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let db = make_celo_test_db_with_fee_currency(sender, U256::from(1_000_000u64));

        // Set fee_currency to an unregistered address
        let unregistered_fc = address!("0xdeaddeaddeaddeaddeaddeaddeaddeaddeaddead");
        let ctx = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = Some(unregistered_fc);
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.gas_price = 100;
                tx.op_tx.base.gas_priority_fee = Some(10);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = 0;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = 1;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0;
            });

        let mut evm = ctx.build_celo();
        let result = evm.replay();
        // Should fail during validation — unregistered fee currency
        assert!(
            result.is_err(),
            "Unregistered currency should be rejected: {result:?}"
        );
        let err_str = format!("{:?}", result.unwrap_err());
        assert!(
            err_str.contains("unregistered") || err_str.contains("not registered"),
            "Error should mention unregistered currency: {err_str}"
        );
    }

    #[test]
    fn test_cip64_insufficient_balance() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        // Give sender very little ERC20 balance — not enough for gas
        // basefee=1, rate=20/10=2x, base_fee_in_erc20=2
        // effective_gas_price = min(100, 2+10) = 12
        // gas_cost = 100_000 * 12 = 1_200_000, but balance is only 100
        let fc_balance = U256::from(100u64);
        let result = run_cip64_tx(sender, fc_balance, 100_000, 100, 10, 1, beneficiary);
        // Should fail — debitGasFees will fail due to insufficient balance
        assert!(
            result.is_err(),
            "Insufficient ERC20 balance should be rejected: {result:?}"
        );
    }

    /// A CIP-64 sender whose fee-currency balance covers the effective price but not the fee
    /// cap must be rejected, matching op-geth's `canPayFee`. This is the window the two
    /// clients used to disagree over — celo-revm let the transaction through because
    /// `debitGasFees` was affordable.
    ///
    /// basefee=1, rate=20/10=2x -> base_fee_in_erc20=2, effective_gas_price=min(100, 2+10)=12.
    /// The debit is 100_000 * 12 = 1_200_000, but the cap is 100_000 * 100 = 10_000_000.
    #[test]
    fn test_cip64_max_fee_balance_rejected_between_effective_and_max() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

        let fc_balance = U256::from(5_000_000u64);
        let result = run_cip64_tx(sender, fc_balance, 100_000, 100, 10, 1, beneficiary);
        assert_eq!(
            result.unwrap_err(),
            EVMError::Transaction(
                InvalidTransaction::LackOfFundForMaxFee {
                    fee: Box::new(U256::from(10_000_000u64)),
                    balance: Box::new(fc_balance),
                }
                .into()
            ),
            "a balance in [gas_limit * effective_price, gas_limit * max_fee) must be rejected"
        );

        // Exactly the cap is affordable — the bound is inclusive, as in op-geth.
        let result = run_cip64_tx(
            sender,
            U256::from(10_000_000u64),
            100_000,
            100,
            10,
            1,
            beneficiary,
        );
        assert!(
            result.is_ok_and(|exec| exec.is_success()),
            "a balance equal to gas_limit * max_fee must be accepted"
        );
    }

    /// The pinned Celo Mainnet transaction must keep being accepted with a balance that fails
    /// the max-fee check, or replaying block 75046581 would invalidate it. Same numbers as
    /// [`test_cip64_max_fee_balance_rejected_between_effective_and_max`], run at the pinned
    /// (chain, block) with the real envelope attached.
    #[test]
    fn test_cip64_max_fee_exception_skips_the_check() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let fc_balance = U256::from(5_000_000u64);

        // The shared CIP-64 wiring, moved onto the pinned (chain, block) with the real
        // envelope attached. chain 42220 resolves to the same system-contract addresses the
        // test DB is built at (`get_addresses` falls back to Celo Mainnet for chain 0).
        let run = |enveloped_tx: Bytes, block_number: u64| {
            build_cip64_ctx(
                make_celo_test_db_with_fee_currency(sender, fc_balance),
                sender,
                beneficiary,
                0,
                TxKind::Call(Address::ZERO),
                100_000,
                100,
                10,
                1,
            )
            .modify_tx_chained(|tx| {
                tx.op_tx.base.chain_id = Some(42220);
                tx.op_tx.enveloped_tx = Some(enveloped_tx);
            })
            .modify_block_chained(|block| block.number = U256::from(block_number))
            .modify_cfg_chained(|cfg| cfg.chain_id = 42220)
            .build_celo()
            .replay()
            .map(|r| r.result)
        };

        let exception_tx = build_cip64_max_fee_exception_tx();
        assert!(
            run(exception_tx.clone(), 75046581).is_ok_and(|exec| exec.is_success()),
            "the pinned transaction must still be accepted at its own block"
        );
        // The leniency is scoped to that block: one block later the same envelope is rejected.
        assert!(
            run(exception_tx, 75046582).is_err(),
            "the exception must not extend beyond the pinned block"
        );
    }

    #[test]
    fn test_cip64_exchange_rate_conversion() {
        // Verify that base_fee_in_erc20 is correctly converted using the exchange rate.
        // The test DB has rate = 20/10 (numerator=20, denominator=10),
        // meaning 1 CELO = 2 FC (or equivalently, base_fee * numerator / denominator).
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let fc_balance = U256::from(1_000_000_000_000u128);

        // basefee=100, rate=20/10 → base_fee_in_erc20 = 100 * 20 / 10 = 200
        // max_fee=500, priority=50
        // effective_gas_price = min(500, 200+50) = 250
        // gas_cost = 100_000 * 250 = 25_000_000
        let result = run_cip64_tx(sender, fc_balance, 100_000, 500, 50, 100, beneficiary);
        assert!(
            result.is_ok(),
            "Exchange rate conversion should work: {result:?}"
        );
        let exec = result.unwrap();
        assert!(exec.is_success(), "Execution should succeed: {exec:?}");
    }

    #[test]
    fn test_cip64_zero_beneficiary_fallback() {
        // When beneficiary is Address::ZERO, fees should go to the fee_handler instead.
        // This tests the zero-beneficiary fallback in cip64_credit_fee_currency.
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let fc_balance = U256::from(1_000_000_000_000u128);

        let result = run_cip64_tx(sender, fc_balance, 100_000, 100, 10, 1, Address::ZERO);
        assert!(
            result.is_ok(),
            "Zero beneficiary should fall back to fee_handler: {result:?}"
        );
        let exec = result.unwrap();
        assert!(
            exec.is_success(),
            "Execution should succeed with zero beneficiary: {exec:?}"
        );
    }

    #[test]
    fn test_cip64_native_fee_uses_native_path() {
        // A CIP-64 tx with no `feeCurrency` pays in native CELO throughout the handler:
        // charged in `validate_against_state_and_deduct_caller`, reimbursed in
        // `reimburse_caller`, beneficiary paid in `reward_beneficiary`. See PR #144 review.
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        // Use fc_balance=0 — the tx must NOT touch any ERC20 state.
        let db = make_celo_test_db_with_fee_currency(sender, U256::ZERO);

        let ctx = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = None;
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.gas_price = 100;
                tx.op_tx.base.gas_priority_fee = Some(10);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = 0;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = 1;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0;
            });

        let mut evm = ctx.build_celo();
        let output = evm
            .replay()
            .expect("native-fee CIP-64 should use the native path");
        assert!(
            output.result.is_success(),
            "Execution should succeed: {:?}",
            output.result
        );

        // Native fee path: caller's CELO balance must have dropped to cover gas,
        // and the beneficiary must have received a portion. Verify both sides of
        // the balance accounting.
        let sender_balance = output
            .state
            .get(&sender)
            .map(|a| a.info.balance)
            .expect("sender account should exist in post-state");
        let beneficiary_balance = output
            .state
            .get(&beneficiary)
            .map(|a| a.info.balance)
            .unwrap_or(U256::ZERO);
        assert!(
            sender_balance < U256::from(1_000_000_000_000_000_000u128),
            "Sender CELO balance should have decreased: {sender_balance}"
        );
        assert!(
            beneficiary_balance > U256::ZERO,
            "Beneficiary should receive native CELO fees, got {beneficiary_balance}"
        );
    }

    #[test]
    fn test_cip64_zero_address_fee_currency_is_unregistered() {
        // The zero address is not a native-fee alias. op-geth's `feeCurrency` is a nil-able
        // pointer where only nil means native, so it rejects this shape at the pool and
        // marks a block containing it invalid. Reject it here the same way, so celo-reth
        // and kona never accept a block op-geth cannot execute.
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let db = make_celo_test_db_with_fee_currency(sender, U256::from(1_000_000u64));

        let ctx = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = Some(Address::ZERO);
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.gas_price = 100;
                tx.op_tx.base.gas_priority_fee = Some(10);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = 0;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = 1;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0;
            });

        let mut evm = ctx.build_celo();
        let result = evm.replay();
        assert!(
            result.is_err(),
            "zero-address fee currency must be rejected: {result:?}"
        );
        let err_str = format!("{:?}", result.unwrap_err());
        assert!(
            err_str.contains("not registered"),
            "Error should mention an unregistered currency: {err_str}"
        );
    }

    /// With the base-fee check on, `validate_env` rejects the zero address first, through the
    /// base-fee conversion; with it off (the `eth_call` / `eth_estimateGas` shape) the rejection
    /// must come from `validate_celo_initial_tx_gas`. The release-line backports carry an extra
    /// guard there, so this pins the path a backport rewrite could reopen.
    ///
    /// `CfgEnv::disable_base_fee` only exists behind revm's `optional_no_base_fee` feature.
    #[cfg(feature = "optional_no_base_fee")]
    #[test]
    fn test_cip64_zero_address_fee_currency_is_unregistered_without_base_fee_check() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let db = make_celo_test_db_with_fee_currency(sender, U256::from(1_000_000u64));

        let ctx = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = Some(Address::ZERO);
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.gas_price = 100;
                tx.op_tx.base.gas_priority_fee = Some(10);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = 0;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = 1;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0;
                cfg.disable_base_fee = true;
            });

        let mut evm = ctx.build_celo();
        let result = evm.replay();
        assert!(
            result.is_err(),
            "zero-address fee currency must be rejected: {result:?}"
        );
        let err_str = format!("{:?}", result.unwrap_err());
        assert!(
            err_str.contains("not registered"),
            "Error should mention an unregistered currency: {err_str}"
        );
    }

    #[test]
    fn test_cip64_gas_accounting() {
        // Verify that debit/credit gas is tracked in Cip64Info and stays within
        // the intrinsic gas budget (50_000 from the test DB × 3 = 150_000 max).
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let fc_balance = U256::from(1_000_000_000_000u128);

        let db = make_celo_test_db_with_fee_currency(sender, fc_balance);
        let ctx = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = CeloTxType::Cip64 as u8;
                tx.fee_currency = Some(TEST_FEE_CURRENCY);
                tx.op_tx.base.gas_limit = 200_000;
                tx.op_tx.base.gas_price = 100;
                tx.op_tx.base.gas_priority_fee = Some(10);
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.nonce = 0;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_block_chained(|block| {
                block.basefee = 1;
                block.beneficiary = beneficiary;
            })
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::REGOLITH;
                cfg.chain_id = 0;
            });

        let mut evm = ctx.build_celo();

        // Use the handler directly to inspect the tx after debit
        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let result = handler.run(&mut evm);
        assert!(result.is_ok(), "Handler run should succeed: {result:?}");

        // Check that cip64_tx_info was populated with gas values
        let ctx = evm.ctx();
        let cip64_info = ctx.tx().cip64_tx_info.as_ref();
        assert!(
            cip64_info.is_some(),
            "CIP-64 info should be set after execution"
        );
        let info = cip64_info.unwrap();

        // Debit and credit should have used some gas
        assert!(info.debit_gas_spent > 0, "Debit should use gas");
        assert!(info.credit_gas_spent > 0, "Credit should use gas");

        // Total raw gas (before refunds) should be within the max allowed (50_000 * 3 = 150_000)
        let total_raw = info.debit_gas_spent + info.credit_gas_spent;
        assert!(
            total_raw <= 150_000,
            "Total debit+credit gas ({total_raw}) should be within intrinsic budget (150_000)"
        );
    }

    /// Fee currency that logs the called selector as its only topic, then returns `0xffffffff`,
    /// which is enough when read as a balance. It moves no balances.
    const LOGGING_FEE_CURRENCY_CODE: Bytes =
        bytes!("60003560e01c60006000a163ffffffff60005260206000f3");

    fn code_account(code: Bytes) -> AccountInfo {
        let code = Bytecode::new_raw(code);
        AccountInfo {
            code_hash: code.hash_slow(),
            code: Some(code),
            ..Default::default()
        }
    }

    /// The result carries every log the receipt needs, in order: debit, main call, credit. A
    /// reverting or halting main call drops only its own.
    #[rstest]
    #[case::success(bytes!("60006000a000"), true)] // LOG0, STOP
    #[case::revert(bytes!("60006000a060006000fd"), false)] // LOG0, REVERT
    #[case::halt(bytes!("60006000a0fe"), false)] // LOG0, INVALID
    fn test_cip64_result_logs_are_debit_main_credit(#[case] code: Bytes, #[case] success: bool) {
        use crate::contracts::erc20::IFeeCurrencyERC20::{creditGasFeesCall, debitGasFeesCall};
        use alloy_sol_types::SolCall;

        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let emitter = address!("0xcccccccccccccccccccccccccccccccccccccccc");

        let mut db = make_celo_test_db_with_fee_currency(sender, U256::ZERO);
        db.insert_account_info(TEST_FEE_CURRENCY, code_account(LOGGING_FEE_CURRENCY_CODE));
        db.insert_account_info(emitter, code_account(code));

        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(emitter),
            200_000,
            100,
            10,
            1,
        );
        let result = evm.replay().unwrap().result;
        assert_eq!(result.is_success(), success, "{result:?}");

        let fee_log = |selector: [u8; 4]| {
            let topic = B256::left_padding_from(&selector);
            Log::new_unchecked(TEST_FEE_CURRENCY, std::vec![topic], Bytes::new())
        };
        let mut expected = std::vec![fee_log(debitGasFeesCall::SELECTOR)];
        if success {
            expected.push(Log::new_unchecked(emitter, std::vec![], Bytes::new()));
        }
        expected.push(fee_log(creditGasFeesCall::SELECTOR));
        assert_eq!(result.logs(), expected);
    }

    /// Regression test for a storage-warmth leak from fee-currency context loading.
    ///
    /// Loading the context system-calls the FeeCurrencyDirectory (a proxy), reading its
    /// storage. That read is internal config loading, not part of the transaction's own
    /// execution, so it must not pre-warm any slot for the transaction. revm tracks warmth
    /// per `transaction_id`, and the system call runs at the surrounding transaction's id,
    /// so those slots used to stay *warm* — under-charging the transaction's first SLOAD of
    /// them. (A plain account-status reset missed slots, whose warmth is transaction_id
    /// based.) `load_fee_currency_context` now bumps the journal transaction id so
    /// everything touched during loading reads cold.
    #[test]
    fn test_context_loading_does_not_leak_storage_warmth() {
        use crate::contracts::core_contracts::tests::make_celo_test_db;
        use revm::{context_interface::ContextTr, handler::EvmTr};

        let ctx = Context::celo().with_db(make_celo_test_db());
        let mut evm = ctx.build_celo();

        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        let id_before = evm.ctx().journal_mut().transaction_id;
        handler
            .load_fee_currency_context(&mut evm)
            .expect("loading the fee-currency context should succeed");
        let tx_id = evm.ctx().journal_mut().transaction_id;

        // The bump is the mechanism that isolates context-loading warmth; without it the
        // leak returns. This deterministically guards the fix.
        assert!(
            tx_id > id_before,
            "context loading must advance the transaction id (was {id_before:?}, now {tx_id:?})"
        );

        // Guard against a vacuous test: loading must actually have read FeeCurrencyDirectory
        // storage, otherwise the cold-warmth assertions below would pass over an empty journal.
        let directory = get_addresses(0).fee_currency_directory;
        let journal = evm.ctx().journal_mut();
        let dir_acct = journal
            .state
            .get(&directory)
            .expect("context loading should have loaded the FeeCurrencyDirectory account");
        assert!(
            !dir_acct.storage.is_empty(),
            "context loading should have read FeeCurrencyDirectory storage; an empty journal \
             would make the warmth assertions below vacuous"
        );

        // Every account and storage slot touched while loading — the directory, the oracle
        // behind it, and the system caller — must now read cold to the surrounding
        // transaction. (Precompiles live in WarmAddresses, not journal state, so they
        // correctly never appear here and stay warm.)
        for (addr, acct) in journal.state.iter() {
            assert!(
                acct.is_cold_transaction_id(tx_id),
                "account {addr} leaked warmth from context loading"
            );
            for (slot_key, slot) in acct.storage.iter() {
                assert!(
                    slot.is_cold_transaction_id(tx_id),
                    "slot {slot_key} of {addr} leaked warmth from context loading \
                     (would under-charge the transaction's first SLOAD)"
                );
            }
        }
    }

    /// The `_balances[account]` slot of the `FEE_CURRENCY_BYTECODE` ERC20 (Solidity
    /// mapping in slot 0): `keccak256(abi.encode(account, uint256(0)))`.
    fn fee_currency_balance_slot(account: Address) -> U256 {
        let mut buf = [0u8; 64];
        buf[12..32].copy_from_slice(account.as_slice());
        U256::from_be_bytes(keccak256(buf).0)
    }

    // -----------------------------------------------------------------------
    // A CIP-64 tx rejected by a state check that runs *after* the ERC20 fee debit must
    // leak no debit into the block: the rollbackable debit is reverted with the tx.
    //
    // The debit runs first (early), charging the sender's fee-currency balance, and only
    // then does `validate_against_state_and_deduct_caller` run the nonce / EIP-3607 /
    // affordability checks. Because the debit is bracketed by a journal checkpoint
    // (`cip64_rollbackable_debit_and_deduct_caller`), a rejection here reverts it. If the
    // debit instead committed irreversibly (the pre-fix behavior), the block builder —
    // which reuses one journal across the block, skips the invalid tx, and finalizes once —
    // would seal the orphaned debit, while a validator re-executing only the *included* txs
    // never applies it: the fee-currency balance (hence the state root) diverges — a
    // consensus split. This test rejects a nonce-too-low CIP-64 tx and asserts nothing is
    // debited.
    //
    // Driven through the bare handler (`handler.run` + a manual `finalize`), then asserting the
    // finalized fee-currency balance. On the rejection path op-revm's `catch_error` override
    // does no journal work for these non-deposit txs — it neither commits nor discards — so what
    // reaches `finalize` is whatever the debit left in the journal. Against a committing debit,
    // `commit_tx` already folded the charge into state and cleared the revert log, so the
    // rejected tx leaks the debit. The rollbackable (non-committing) debit keeps its revert-log
    // entries and `checkpoint_revert` unwinds them on the Err arm of
    // `cip64_rollbackable_debit_and_deduct_caller`, so nothing is debited.
    #[test]
    fn rejected_cip64_tx_reverts_the_fee_debit() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let fc_balance = U256::from(1_000_000_000_000u128);

        let mut db = make_celo_test_db_with_fee_currency(sender, fc_balance);
        // Advance the sender's on-chain nonce to 1 so a tx with nonce 0 is rejected as
        // nonce-too-low — a check that runs after the debit. (The helper gives the sender
        // 1 CELO at nonce 0; we only bump the nonce.)
        db.insert_account_info(
            sender,
            AccountInfo {
                balance: U256::from(1_000_000_000_000_000_000u128),
                nonce: 1,
                ..Default::default()
            },
        );

        // tx nonce 0 vs the on-chain nonce 1 seeded above → NonceTooLow, a check that runs
        // after the debit.
        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(Address::ZERO),
            100_000,
            100,
            10,
            1,
        );

        // Mirror the builder: run the (rejected) tx through the handler, then finalize the
        // journal (the builder reuses one journal across the block and finalizes once).
        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let err = handler
            .run(&mut evm)
            .expect_err("a nonce-too-low CIP-64 tx must be rejected");
        let err_str = format!("{err:?}");
        assert!(
            err_str.contains("Nonce") || err_str.contains("nonce"),
            "tx must be rejected by the nonce check (which runs after the debit), got: {err_str}"
        );

        let state = evm.finalize();

        // If the debit was rolled back, the slot is either absent from the post-state or
        // carries its original value; either way the balance is unchanged.
        let balance_slot = fee_currency_balance_slot(sender);
        let final_balance = state
            .get(&TEST_FEE_CURRENCY)
            .and_then(|acct| acct.storage.get(&balance_slot))
            .map(|slot| slot.present_value)
            .unwrap_or(fc_balance);

        assert_eq!(
            final_balance, fc_balance,
            "rejected CIP-64 tx leaked an ERC20 fee debit into the block \
             (balance {final_balance} != original {fc_balance}); the rollbackable debit \
             must be reverted when a later rejection check fails"
        );
    }

    /// Rejecting a CIP-64 tx must also roll back the debit's logs: the block builder reuses the
    /// journal, so a leaked log could land in the next transaction's receipt.
    #[test]
    fn rejected_cip64_tx_drops_the_debit_logs() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");

        let mut db = make_celo_test_db_with_fee_currency(sender, U256::ZERO);
        db.insert_account_info(TEST_FEE_CURRENCY, code_account(LOGGING_FEE_CURRENCY_CODE));

        // Nonce 1 on a fresh account is too high, a check that runs after the debit.
        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            1,
            TxKind::Call(Address::ZERO),
            100_000,
            100,
            10,
            1,
        );
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        // Not `handler.run`: its `catch_error` discards the journal, hiding a leak from here.
        let err = handler
            .validate_against_state_and_deduct_caller(&mut evm, &mut Default::default())
            .unwrap_err();
        assert!(format!("{err:?}").contains("NonceTooHigh"), "{err:?}");
        assert_eq!(evm.ctx().journal_ref().logs, []);
    }

    // -----------------------------------------------------------------------
    // Caveat: revert-on-rejection must NOT become revert-on-execution-revert. A CIP-64 tx
    // that is *included* but whose EVM execution reverts still owes gas — the fee stays
    // debited (the checkpoint is committed in validation, before execution runs, so an
    // execution-time revert cannot unwind it). This pins that boundary.
    #[test]
    fn included_but_reverted_cip64_tx_still_pays_the_fee() {
        use revm::state::Bytecode;

        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let fc_balance = U256::from(1_000_000_000_000u128);

        // A contract that always reverts: PUSH1 0x00; PUSH1 0x00; REVERT.
        let revert_stub = address!("0x00000000000000000000000000000000000000dd");
        let mut db = make_celo_test_db_with_fee_currency(sender, fc_balance);
        let bytecode = Bytecode::new_raw(bytes!("60006000fd"));
        db.insert_account_info(
            revert_stub,
            AccountInfo {
                balance: U256::ZERO,
                nonce: 0,
                code_hash: bytecode.hash_slow(),
                account_id: None,
                code: Some(bytecode),
            },
        );

        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(revert_stub),
            200_000,
            100,
            10,
            1,
        );

        let out = evm.replay().expect("an included tx must not be rejected");
        assert!(
            matches!(out.result, ExecutionResult::Revert { .. }),
            "the main execution should revert: {:?}",
            out.result
        );

        // The debit must have stuck despite the execution revert: the checkpoint is
        // committed in validation, so only a *pre-inclusion rejection* reverts it.
        let balance_slot = fee_currency_balance_slot(sender);
        let final_balance = out
            .state
            .get(&TEST_FEE_CURRENCY)
            .and_then(|acct| acct.storage.get(&balance_slot))
            .map(|slot| slot.present_value)
            .expect("fee-currency balance slot must be present — the debit ran");
        assert!(
            final_balance < fc_balance,
            "an included-but-reverted CIP-64 tx must still pay its fee \
             (balance {final_balance} was not reduced from {fc_balance})"
        );
    }

    /// Runtime bytecode of a fee-currency stub whose response to *any* call transfers 1 wei of
    /// its own native balance to `sink`, then returns `type(uint256).max` as a single word:
    ///
    ///   PUSH1 00 (retLen) PUSH1 00 (retOff) PUSH1 00 (argLen) PUSH1 00 (argOff)
    ///   PUSH1 01 (value)  PUSH20 <sink> (addr) GAS CALL POP
    ///   PUSH1 00 NOT PUSH1 00 MSTORE PUSH1 20 PUSH1 00 RETURN
    ///
    /// Stands in for a non-conformant fee currency whose `debitGasFees` mutates *native* state,
    /// not just its own ERC20 storage slot. The returned word is ignored by the void
    /// `debitGasFees` / `creditGasFees` calls and read as an unbounded balance by the max-fee
    /// check's `balanceOf`, keeping the tests focused on the native mutation.
    fn native_transfer_fee_currency_code(sink: Address) -> revm::state::Bytecode {
        let mut code = vec![
            0x60, 0x00, // PUSH1 0  -- retLength
            0x60, 0x00, // PUSH1 0  -- retOffset
            0x60, 0x00, // PUSH1 0  -- argsLength
            0x60, 0x00, // PUSH1 0  -- argsOffset
            0x60, 0x01, // PUSH1 1  -- value (1 wei)
            0x73, //       PUSH20   -- address
        ];
        code.extend_from_slice(sink.as_slice());
        code.extend_from_slice(&[
            0x5a, // GAS     -- forward all remaining gas
            0xf1, // CALL
            0x50, // POP     -- discard the success flag
            0x60, 0x00, // PUSH1 0
            0x19, // NOT     -- type(uint256).max
            0x60, 0x00, // PUSH1 0
            0x52, // MSTORE
            0x60, 0x20, // PUSH1 32 -- retLength
            0x60, 0x00, // PUSH1 0  -- retOffset
            0xf3, // RETURN
        ]);
        revm::state::Bytecode::new_raw(code.into())
    }

    // -----------------------------------------------------------------------
    // A fee currency whose `debitGasFees` mutates *native* state (here: transfers native CELO
    // out of itself) must have that mutation rolled back when the CIP-64 tx is rejected after
    // the debit. The rollback checkpoint spans native balances, not only the ERC20 balance
    // slot, so this closes the gap the removed conformance guard covered: a non-conformant
    // currency that touches native accounts is reverted with the tx on the reject path.
    //
    // Positive control: the same stub on an *included* tx does land its native transfer, so a
    // silently-skipped transfer (e.g. the inner CALL running out of gas) cannot make the
    // reject-path assertion pass for the wrong reason.
    #[test]
    fn rejected_cip64_tx_reverts_native_mutation_by_fee_currency() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let sink = address!("0x00000000000000000000000000000000000000ee");
        let fc_balance = U256::from(1_000_000_000_000u128);
        // Pre-fund the sink so the fee currency's CALL is not a (pricier) new-account write.
        let sink_seed = U256::from(1_000u64);

        // Build a DB whose fee currency transfers native CELO to `sink` on any call, holding
        // enough native balance to do so. `sender_nonce` sets the sender's on-chain nonce.
        let build_evm = |sender_nonce: u64, tx_nonce: u64, kind: TxKind| {
            let mut db = make_celo_test_db_with_fee_currency(sender, fc_balance);
            let code = native_transfer_fee_currency_code(sink);
            db.insert_account_info(
                TEST_FEE_CURRENCY,
                AccountInfo {
                    balance: U256::from(1_000_000u64),
                    nonce: 0,
                    code_hash: code.hash_slow(),
                    account_id: None,
                    code: Some(code),
                },
            );
            db.insert_account_info(
                sink,
                AccountInfo {
                    balance: sink_seed,
                    ..Default::default()
                },
            );
            db.insert_account_info(
                sender,
                AccountInfo {
                    balance: U256::from(1_000_000_000_000_000_000u128),
                    nonce: sender_nonce,
                    ..Default::default()
                },
            );

            build_cip64_evm(db, sender, beneficiary, tx_nonce, kind, 200_000, 100, 10, 1)
        };

        let sink_balance = |state: &revm::state::EvmState| {
            state
                .get(&sink)
                .map(|acct| acct.info.balance)
                .unwrap_or(sink_seed)
        };

        // Positive control: a valid, included CIP-64 tx. The fee currency's native transfer
        // during the debit (and credit) actually lands, so the sink balance grows.
        let mut included = build_evm(0, 0, TxKind::Call(beneficiary));
        let out = included
            .replay()
            .expect("a valid CIP-64 tx must be included");
        assert!(
            matches!(out.result, ExecutionResult::Success { .. }),
            "control tx should succeed: {:?}",
            out.result
        );
        assert!(
            sink_balance(&out.state) > sink_seed,
            "control: the fee currency's native transfer must land on an included tx \
             (sink {} not increased from {sink_seed})",
            sink_balance(&out.state)
        );

        // Reject path: on-chain nonce 1, tx nonce 0 -> NonceTooLow, which runs after the debit.
        // The fee currency's native transfer done during the debit must be rolled back.
        let mut rejected = build_evm(1, 0, TxKind::Call(beneficiary));
        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let err = handler
            .run(&mut rejected)
            .expect_err("a nonce-too-low CIP-64 tx must be rejected");
        let err_str = format!("{err:?}");
        assert!(
            err_str.contains("Nonce") || err_str.contains("nonce"),
            "tx must be rejected by the nonce check (which runs after the debit), got: {err_str}"
        );
        let state = rejected.finalize();
        assert_eq!(
            sink_balance(&state),
            sink_seed,
            "rejected CIP-64 tx leaked a native mutation made by the fee currency's debitGasFees; \
             the rollbackable debit must revert native balance changes, not only the ERC20 slot"
        );
    }

    // -----------------------------------------------------------------------
    // Initial transaction gas
    // -----------------------------------------------------------------------

    /// An independent implementation of Celo's intrinsic-gas rules, computed straight from
    /// revm's primitives instead of through `validate_initial_tx_gas_with_gas_params`.
    ///
    /// It covers the rules that apply below Amsterdam: base intrinsic gas plus the CIP-64
    /// surcharge on the initial gas alone, the gas-limit check, and the EIP-7623 floor check
    /// from Prague onward. It has no EIP-8037 state-gas gate and no `tx_gas_limit_cap`
    /// check, so it agrees with the handler exactly while EIP-8037 is disabled and is
    /// expected to disagree once an Amsterdam-equivalent `OpSpecId` enables it. Retire it at
    /// that point rather than teaching it the EIP-8037 rules: a second implementation that
    /// tracks every upstream gas rule is worth nothing against the one it checks.
    fn reference_validate_celo_initial_tx_gas(
        evm: &mut CeloEvm<InMemoryDB, NoOpInspector>,
    ) -> Result<InitialAndFloorGas, InvalidTransaction> {
        use revm::{
            interpreter::gas::calculate_initial_tx_gas_for_tx, primitives::hardfork::SpecId,
        };

        let ctx = evm.ctx();
        let fee_currency = ctx.tx().fee_currency();
        let gas_limit = ctx.tx().gas_limit();
        let spec = *ctx.cfg().spec();

        let mut gas = calculate_initial_tx_gas_for_tx(ctx.tx(), spec.into_eth_spec(), None);

        if fee_currency.is_some() {
            let intrinsic_gas_for_erc20 = evm
                .fee_currency_context
                .currency_intrinsic_gas_cost(fee_currency)
                .map_err(|e| InvalidTransaction::from(e.to_string()))?;
            gas.initial_regular_gas = gas
                .initial_regular_gas
                .saturating_add(intrinsic_gas_for_erc20);
        }

        if gas.initial_total_gas() > gas_limit {
            return Err(InvalidTransaction::CallGasCostMoreThanGasLimit {
                gas_limit,
                initial_gas: gas.initial_total_gas(),
            });
        }

        if spec.into_eth_spec().is_enabled_in(SpecId::PRAGUE) && gas.floor_gas > gas_limit {
            return Err(InvalidTransaction::GasFloorMoreThanGasLimit {
                gas_floor: gas.floor_gas,
                gas_limit,
            });
        };

        Ok(gas)
    }

    /// A `CeloEvm` carrying a synthetic fee-currency context, so the CIP-64 surcharge is a
    /// direct test input instead of something read back out of a seeded directory contract.
    fn evm_for_initial_gas(
        spec: OpSpecId,
        fee_currency: Option<Address>,
        surcharge: u64,
        gas_limit: u64,
        kind: TxKind,
        data: Bytes,
    ) -> CeloEvm<InMemoryDB, NoOpInspector> {
        let mut evm = Context::celo()
            .with_db(InMemoryDB::default())
            .modify_tx_chained(|tx| {
                tx.fee_currency = fee_currency;
                tx.op_tx.base.gas_limit = gas_limit;
                tx.op_tx.base.kind = kind;
                tx.op_tx.base.data = data;
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_cfg_chained(|cfg| cfg.spec = spec)
            .build_celo();

        evm.fee_currency_context = FeeCurrencyContext::new(
            [(
                TEST_FEE_CURRENCY,
                crate::fee_currency_context::FeeCurrencyInfo {
                    exchange_rate: (U256::from(1), U256::from(1)),
                    intrinsic_gas: surcharge,
                },
            )]
            .into_iter()
            .collect(),
            Some(U256::ZERO),
        );
        evm
    }

    #[rstest]
    #[case::native_no_surcharge(
        OpSpecId::ISTHMUS,
        None,
        0,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::native_ignores_context_surcharge(
        OpSpecId::ISTHMUS,
        None,
        50_000,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_plain_call(
        OpSpecId::ISTHMUS,
        Some(TEST_FEE_CURRENCY),
        50_000,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_zero_surcharge(
        OpSpecId::ISTHMUS,
        Some(TEST_FEE_CURRENCY),
        0,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_with_calldata(OpSpecId::ISTHMUS, Some(TEST_FEE_CURRENCY), 50_000, 1_000_000, TxKind::Call(Address::ZERO), Bytes::from(vec![0xAB; 512]))]
    #[case::cip64_zero_calldata(OpSpecId::ISTHMUS, Some(TEST_FEE_CURRENCY), 50_000, 1_000_000, TxKind::Call(Address::ZERO), Bytes::from(vec![0x00; 512]))]
    #[case::cip64_create(OpSpecId::ISTHMUS, Some(TEST_FEE_CURRENCY), 50_000, 1_000_000, TxKind::Create, Bytes::from(vec![0xAB; 128]))]
    #[case::cip64_gas_limit_below_intrinsic(
        OpSpecId::ISTHMUS,
        Some(TEST_FEE_CURRENCY),
        50_000,
        21_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_gas_limit_exactly_intrinsic(
        OpSpecId::ISTHMUS,
        Some(TEST_FEE_CURRENCY),
        50_000,
        71_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_floor_above_gas_limit(OpSpecId::ISTHMUS, Some(TEST_FEE_CURRENCY), 0, 30_000, TxKind::Call(Address::ZERO), Bytes::from(vec![0xAB; 2048]))]
    // A currency whose registered `intrinsicGas` exceeds `u64::MAX` reaches the handler capped
    // at `u64::MAX`. revm sums the gas table with an unchecked `+`, so without the clamp the
    // calldata case wraps to a tiny intrinsic gas and is admitted instead of rejected.
    #[case::cip64_surcharge_saturates(
        OpSpecId::ISTHMUS,
        Some(TEST_FEE_CURRENCY),
        u64::MAX,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::cip64_surcharge_saturates_with_calldata(OpSpecId::ISTHMUS, Some(TEST_FEE_CURRENCY), u64::MAX, 1_000_000, TxKind::Call(Address::ZERO), Bytes::from(vec![0xAB; 512]))]
    #[case::unregistered_fee_currency(
        OpSpecId::ISTHMUS,
        Some(Address::repeat_byte(0x9A)),
        50_000,
        1_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    #[case::pre_prague_skips_floor_check(OpSpecId::HOLOCENE, Some(TEST_FEE_CURRENCY), 50_000, 30_000, TxKind::Call(Address::ZERO), Bytes::from(vec![0xAB; 2048]))]
    #[case::osaka_gas_limit_cap_inert_without_eip8037(
        OpSpecId::KARST,
        Some(TEST_FEE_CURRENCY),
        50_000,
        20_000_000,
        TxKind::Call(Address::ZERO),
        Bytes::new()
    )]
    fn initial_tx_gas_matches_reference_below_amsterdam(
        #[case] spec: OpSpecId,
        #[case] fee_currency: Option<Address>,
        #[case] surcharge: u64,
        #[case] gas_limit: u64,
        #[case] kind: TxKind,
        #[case] data: Bytes,
    ) {
        let mut handler_evm =
            evm_for_initial_gas(spec, fee_currency, surcharge, gas_limit, kind, data.clone());
        let mut reference_evm =
            evm_for_initial_gas(spec, fee_currency, surcharge, gas_limit, kind, data);

        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        let from_handler = handler.validate_celo_initial_tx_gas(&mut handler_evm);
        let from_reference = reference_validate_celo_initial_tx_gas(&mut reference_evm);

        match (&from_handler, &from_reference) {
            (Ok(got), Ok(want)) => assert_eq!(got, want),
            (Err(got), Err(want)) => assert!(
                format!("{got:?}").contains(&format!("{want:?}")),
                "error mismatch: handler {got:?} does not carry reference {want:?}"
            ),
            _ => {
                panic!("outcome mismatch: handler {from_handler:?} vs reference {from_reference:?}")
            }
        }
    }

    /// CIP-64's surcharge reaches revm as a bumped `tx_base_stipend`, and that table entry
    /// feeds `initial_regular_gas` alone. If revm routes the base stipend into the EIP-7623
    /// floor as well, this fails — the signal to stop carrying the surcharge in the gas table.
    #[test]
    fn cip64_surcharge_bumps_initial_gas_and_leaves_the_eip7623_floor_untouched() {
        const SURCHARGE: u64 = 50_000;
        let data = Bytes::from(vec![0xAB; 512]);

        let mut native_evm = evm_for_initial_gas(
            OpSpecId::ISTHMUS,
            None,
            SURCHARGE,
            5_000_000,
            TxKind::Call(Address::ZERO),
            data.clone(),
        );
        let mut cip64_evm = evm_for_initial_gas(
            OpSpecId::ISTHMUS,
            Some(TEST_FEE_CURRENCY),
            SURCHARGE,
            5_000_000,
            TxKind::Call(Address::ZERO),
            data,
        );

        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();

        let native = handler
            .validate_celo_initial_tx_gas(&mut native_evm)
            .unwrap();
        let cip64 = handler
            .validate_celo_initial_tx_gas(&mut cip64_evm)
            .unwrap();

        assert_eq!(
            cip64.initial_regular_gas,
            native.initial_regular_gas + SURCHARGE,
            "the CIP-64 surcharge must land in the initial regular gas"
        );
        assert_eq!(
            cip64.floor_gas, native.floor_gas,
            "CIP-64 must not surcharge the EIP-7623 floor"
        );
        assert_eq!(cip64.initial_state_gas, native.initial_state_gas);
    }

    /// Caller validation moved into `Handler::validate` in revm 42. Both execution
    /// entry points must still deduct fees and increment the sender nonce once.
    #[rstest]
    #[case::native_transact(false, false)]
    #[case::native_inspect(false, true)]
    #[case::cip64_transact(true, false)]
    #[case::cip64_inspect(true, true)]
    fn upstream_validation_deducts_fees_once(#[case] cip64: bool, #[case] inspect: bool) {
        use revm::inspector::InspectEvm;

        let sender = Address::with_last_byte(0xaa);
        let beneficiary = Address::with_last_byte(0xbb);
        let initial_fc_balance = U256::from(1_000_000_000_000u64);
        let initial_native_balance = U256::from(1_000_000_000_000_000_000u64);
        let mut evm = build_cip64_ctx(
            make_celo_test_db_with_fee_currency(sender, initial_fc_balance),
            sender,
            beneficiary,
            0,
            TxKind::Call(Address::ZERO),
            200_000,
            100,
            10,
            1,
        )
        .modify_tx_chained(|tx| {
            if !cip64 {
                tx.op_tx.base.tx_type = CeloTxType::Eip1559 as u8;
                tx.fee_currency = None;
            }
        })
        .build_celo();
        let tx = evm.ctx().tx().clone();
        let result = if inspect {
            evm.inspect_one_tx(tx)
        } else {
            evm.transact_one(tx)
        }
        .expect("funded transaction must execute");
        assert!(result.is_success(), "transaction failed: {result:?}");
        let state = evm.finalize();
        assert_eq!(
            state[&sender].info.nonce, 1,
            "caller nonce must increment once"
        );
        if cip64 {
            let mut input = [0u8; 64];
            input[12..32].copy_from_slice(sender.as_slice());
            let slot = U256::from_be_bytes(alloy_primitives::keccak256(input).0);
            assert_eq!(
                state[&TEST_FEE_CURRENCY].storage[&slot].present_value,
                initial_fc_balance - U256::from(result.tx_gas_used()) * U256::from(12),
                "fee-currency debit and refund must charge the execution once",
            );
            assert_eq!(state[&sender].info.balance, initial_native_balance);
        } else {
            assert_eq!(
                state[&sender].info.balance,
                initial_native_balance - U256::from(result.tx_gas_used()) * U256::from(11),
                "native fee deduction and refund must charge the execution once",
            );
        }
    }

    #[rstest]
    #[case::native_transact(false, false)]
    #[case::native_inspect(false, true)]
    #[case::cip64_transact(true, false)]
    #[case::cip64_inspect(true, true)]
    fn upstream_validation_rejects_stale_nonce(#[case] cip64: bool, #[case] inspect: bool) {
        use revm::inspector::InspectEvm;

        let sender = Address::with_last_byte(0xaa);
        let mut db = make_celo_test_db_with_fee_currency(sender, U256::from(1_000_000_000_000u64));
        db.insert_account_info(
            sender,
            AccountInfo {
                nonce: 1,
                balance: U256::from(1_000_000_000_000_000_000u64),
                ..Default::default()
            },
        );
        let mut evm = build_cip64_ctx(
            db,
            sender,
            Address::with_last_byte(0xbb),
            0,
            TxKind::Call(Address::ZERO),
            200_000,
            100,
            10,
            1,
        )
        .modify_tx_chained(|tx| {
            if !cip64 {
                tx.op_tx.base.tx_type = CeloTxType::Eip1559 as u8;
                tx.fee_currency = None;
            }
        })
        .build_celo();
        let tx = evm.ctx().tx().clone();
        let error = if inspect {
            evm.inspect_one_tx(tx)
        } else {
            evm.transact_one(tx)
        }
        .expect_err("stale nonce must fail before execution");
        assert!(
            matches!(
                error,
                EVMError::Transaction(OpTransactionError::Base(
                    InvalidTransaction::NonceTooLow { .. }
                ))
            ),
            "unexpected error: {error:?}"
        );
        assert_eq!(evm.finalize()[&sender].info.nonce, 1);
    }

    #[rstest]
    #[case::replay(false)]
    #[case::inspect(true)]
    fn upstream_failed_replay_clears_journal(#[case] inspect: bool) {
        use revm::inspector::InspectEvm;

        let sender = Address::with_last_byte(0xaa);
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            sender,
            AccountInfo {
                nonce: 1,
                balance: U256::from(1_000_000_000_000_000_000u64),
                ..Default::default()
            },
        );
        let mut evm = Context::celo()
            .with_db(db)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.caller = sender;
                tx.op_tx.base.gas_limit = 100_000;
                tx.op_tx.base.chain_id = Some(0);
                tx.op_tx.base.nonce = 0;
                tx.op_tx.enveloped_tx = Some(bytes!("FACADE"));
            })
            .modify_cfg_chained(|cfg| {
                cfg.chain_id = 0;
                cfg.spec = OpSpecId::REGOLITH;
            })
            .build_celo();
        let tx = evm.ctx().tx().clone();
        let result = if inspect {
            evm.inspect_tx(tx)
        } else {
            evm.replay()
        };
        assert!(
            matches!(
                result,
                Err(EVMError::Transaction(OpTransactionError::Base(
                    InvalidTransaction::NonceTooLow { .. }
                )))
            ),
            "stale nonce must exercise the error path: {result:?}"
        );
        assert!(
            evm.finalize().is_empty(),
            "failed replay must clear all journal accounts"
        );
    }

    fn cold_sload_burner_runtime() -> Bytes {
        let mut code = Vec::new();
        for slot in 0u8..16 {
            code.extend_from_slice(&[0x60, slot, 0x54, 0x50]);
        }
        code.push(0x00);
        Bytes::from(code)
    }

    #[rstest]
    #[case::transact(false)]
    #[case::inspect(true)]
    fn upstream_deposit_is_exempt_from_tx_gas_cap(#[case] inspect: bool) {
        use revm::{bytecode::Bytecode, inspector::InspectEvm};

        const CAP: u64 = 30_000;
        let target = Address::with_last_byte(0x44);
        let runtime = cold_sload_burner_runtime();
        let mut db = InMemoryDB::default();
        db.insert_account_info(
            target,
            AccountInfo {
                code_hash: alloy_primitives::keccak256(&runtime),
                code: Some(Bytecode::new_raw(runtime)),
                ..Default::default()
            },
        );
        let mut evm = Context::celo()
            .with_db(db)
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::KARST;
                cfg.tx_gas_limit_cap = Some(CAP);
            })
            .modify_block_chained(|block| block.gas_limit = 60_000_000)
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.base.gas_limit = 200_000;
                tx.op_tx.base.kind = TxKind::Call(target);
                tx.op_tx.deposit.source_hash = B256::from([0x11; 32]);
            })
            .build_celo();
        let tx = evm.ctx().tx().clone();
        let result = if inspect {
            evm.inspect_tx(tx)
        } else {
            evm.transact(tx)
        }
        .expect("deposit must not be rejected")
        .result;
        assert!(
            result.is_success(),
            "deposit must receive its full gas limit: {result:?}"
        );
        assert!(
            result.tx_gas_used() > CAP,
            "burner must actually exceed the cap"
        );
    }

    #[rstest]
    #[case::explicit(Some(30_000), 200_000)]
    #[case::spec_derived(None, 2 * revm::primitives::eip7825::TX_GAS_LIMIT_CAP)]
    fn upstream_tx_gas_lifts_cap_for_deposits_only(
        #[case] resting_cap: Option<u64>,
        #[case] gas_limit: u64,
    ) {
        let cap = resting_cap.unwrap_or(revm::primitives::eip7825::TX_GAS_LIMIT_CAP);
        let intrinsic = InitialAndFloorGas::new(21_000, 0);
        let mut evm = Context::celo()
            .modify_cfg_chained(|cfg| {
                cfg.spec = OpSpecId::KARST;
                cfg.tx_gas_limit_cap = resting_cap;
            })
            .modify_tx_chained(|tx| {
                tx.op_tx.base.tx_type = DEPOSIT_TRANSACTION_TYPE;
                tx.op_tx.base.gas_limit = gas_limit;
                tx.op_tx.deposit.source_hash = B256::from([0x11; 32]);
            })
            .build_celo();
        let handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let gas = handler.tx_gas(&mut evm, &intrinsic);
        assert_eq!((gas.remaining(), gas.reservoir()), (gas_limit - 21_000, 0));
        evm.ctx().tx.op_tx.deposit.source_hash = B256::ZERO;
        evm.ctx().tx.op_tx.base.tx_type = CeloTxType::Eip1559 as u8;
        let gas = handler.tx_gas(&mut evm, &intrinsic);
        assert_eq!(
            (gas.remaining(), gas.reservoir()),
            (cap - 21_000, gas_limit - cap)
        );
        assert_eq!(evm.ctx().cfg().tx_gas_limit_cap, resting_cap);
    }

    #[rstest]
    #[case::native_transact(false, false)]
    #[case::native_inspect(false, true)]
    #[case::cip64_transact(true, false)]
    #[case::cip64_inspect(true, true)]
    fn upstream_non_deposit_above_cap_is_rejected(#[case] cip64: bool, #[case] inspect: bool) {
        use revm::inspector::InspectEvm;

        let sender = Address::with_last_byte(0xaa);
        let mut evm = build_cip64_ctx(
            make_celo_test_db_with_fee_currency(sender, U256::from(1_000_000_000_000u64)),
            sender,
            Address::with_last_byte(0xbb),
            0,
            TxKind::Call(Address::ZERO),
            200_000,
            100,
            10,
            1,
        )
        .modify_tx_chained(|tx| {
            if !cip64 {
                tx.op_tx.base.tx_type = CeloTxType::Eip1559 as u8;
                tx.fee_currency = None;
            }
        })
        .modify_cfg_chained(|cfg| {
            cfg.spec = OpSpecId::KARST;
            cfg.tx_gas_limit_cap = Some(30_000);
        })
        .build_celo();
        let tx = evm.ctx().tx().clone();
        let error = if inspect {
            evm.inspect_one_tx(tx)
        } else {
            evm.transact_one(tx)
        }
        .expect_err("non-deposit must obey the gas cap");
        assert!(
            matches!(
                error,
                EVMError::Transaction(OpTransactionError::Base(
                    InvalidTransaction::TxGasLimitGreaterThanCap { .. }
                ))
            ),
            "unexpected error: {error:?}"
        );
    }

    /// A debit that takes the payer's fee-currency balance to exactly zero clears the slot,
    /// banking the EIP-3529 refund in the debit's `Gas`; the credit writes the slot back and
    /// takes the claw-back in its own, finishing below zero. Each call's recorded gas must be
    /// the raw gas it spent, unaffected by that negative refund.
    ///
    /// basefee 1 and the fixture's 20/10 rate put the base fee at 2 in the fee currency, so a
    /// cap of 12 with a 10 tip prices the tx at 12 and a 100_000 gas limit debits exactly
    /// 1_200_000.
    #[test]
    fn cip64_gas_survives_a_negative_credit_refund() {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let gas_limit = 100_000u64;
        let debit = U256::from(gas_limit as u128 * 12);

        let db = make_celo_test_db_with_fee_currency(sender, debit);
        let mut evm = build_cip64_evm(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(Address::ZERO),
            gas_limit,
            12,
            10,
            1,
        );
        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let result = handler.run(&mut evm).expect("the tx must be accepted");
        assert!(result.is_success(), "{result:?}");

        let (debit_gas_spent, credit_gas_spent) = {
            let ctx = evm.ctx();
            let info = ctx.tx().cip64_tx_info.as_ref().expect("the debit ran");
            (info.debit_gas_spent, info.credit_gas_spent)
        };

        // The credit re-created the slot the debit zeroed.
        let balance_slot = fee_currency_balance_slot(sender);
        let slot = evm
            .finalize()
            .get(&TEST_FEE_CURRENCY)
            .and_then(|acct| acct.storage.get(&balance_slot))
            .cloned()
            .expect("the debit touched the payer's balance slot");
        assert_eq!(slot.original_value, debit);
        assert!(
            slot.present_value > U256::ZERO,
            "the credit refunds unused gas"
        );

        // A negative refund read as `u64` is ~1.8e19. Bounded per field: a sum wraps silently
        // under `overflow-checks = false`.
        assert!(debit_gas_spent > 0 && credit_gas_spent > 0);
        assert!(debit_gas_spent <= 150_000 && credit_gas_spent <= 150_000);
    }

    /// The main call in [`cip64_main_call_refund_for_a_slot_the_debit_cleared`].
    enum MainCall {
        /// `transferFrom(donor, sender, 1)`
        RefillSender,
        /// `transferFrom(donor, recipient, donor_balance)`
        ClearDonor,
        /// `balanceOf(donor)`
        ReadDonor,
    }

    enum Refund {
        Zero,
        Capped,
        Exact(u64),
    }

    /// The debit takes the payer's fee-currency balance to exactly zero (`totalSupply` stays
    /// non-zero, so that is the only slot it clears). Then the main call, to the fee currency:
    /// - refills the slot: its -4800 takes back a refund that is not counted. From Karst the
    ///   clamped counter yields no refund; before Karst it wraps to the cap.
    /// - clears the donor's slot instead: the clamp passes the +4800 through.
    /// - leaves both alone (`balanceOf`): the debit's refund is not counted either.
    ///
    /// Pricing as in [`cip64_gas_survives_a_negative_credit_refund`].
    #[rstest]
    #[case::refilled(MainCall::RefillSender, OpSpecId::KARST, Refund::Zero)]
    #[case::refilled_pre_karst(MainCall::RefillSender, OpSpecId::JOVIAN, Refund::Capped)]
    #[case::donor_cleared(MainCall::ClearDonor, OpSpecId::KARST, Refund::Exact(4800))]
    #[case::untouched(MainCall::ReadDonor, OpSpecId::KARST, Refund::Zero)]
    #[case::untouched_pre_karst(MainCall::ReadDonor, OpSpecId::JOVIAN, Refund::Zero)]
    fn cip64_main_call_refund_for_a_slot_the_debit_cleared(
        #[case] main_call: MainCall,
        #[case] spec: OpSpecId,
        #[case] expected: Refund,
    ) {
        let sender = address!("0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let beneficiary = address!("0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let donor = address!("0xcccccccccccccccccccccccccccccccccccccccc");
        let recipient = address!("0xdddddddddddddddddddddddddddddddddddddddd");
        let gas_limit = 100_000u64;
        let debit = U256::from(gas_limit as u128 * 12);

        let mut db = make_celo_test_db_with_fee_currency(sender, debit);
        let donor_balance = U256::from(1000);
        db.insert_account_storage(
            TEST_FEE_CURRENCY,
            fee_currency_balance_slot(donor),
            donor_balance,
        )
        .unwrap();
        // Non-zero, so `ClearDonor` does not pay 20k to create the recipient's slot.
        let recipient_balance = U256::from(1);
        db.insert_account_storage(
            TEST_FEE_CURRENCY,
            fee_currency_balance_slot(recipient),
            recipient_balance,
        )
        .unwrap();
        // `_totalSupply` (slot 2) covers the donor and recipient too, so the debit leaves it
        // non-zero.
        db.insert_account_storage(
            TEST_FEE_CURRENCY,
            U256::from(2),
            debit + donor_balance + recipient_balance,
        )
        .unwrap();
        // `_allowances[donor][sender] = max` (mapping in slot 1), so `transferFrom` skips the
        // allowance write.
        let allowance_slot = {
            let mut buf = [0u8; 64];
            buf[12..32].copy_from_slice(donor.as_slice());
            buf[63] = 1;
            let inner = keccak256(buf);
            buf[..32].fill(0);
            buf[12..32].copy_from_slice(sender.as_slice());
            buf[32..].copy_from_slice(inner.as_slice());
            U256::from_be_bytes(keccak256(buf).0)
        };
        db.insert_account_storage(TEST_FEE_CURRENCY, allowance_slot, U256::MAX)
            .unwrap();

        // `balanceOf` ignores the words after `donor`.
        let transfer_from = alloy_primitives::hex!("23b872dd");
        let (selector, to, amount) = match main_call {
            MainCall::RefillSender => (transfer_from, sender, U256::from(1)),
            MainCall::ClearDonor => (transfer_from, recipient, donor_balance),
            MainCall::ReadDonor => (alloy_primitives::hex!("70a08231"), sender, U256::from(1)),
        };
        let mut data = selector.to_vec();
        data.extend_from_slice(donor.into_word().as_slice());
        data.extend_from_slice(to.into_word().as_slice());
        data.extend_from_slice(&amount.to_be_bytes::<32>());

        let mut evm = build_cip64_ctx(
            db,
            sender,
            beneficiary,
            0,
            TxKind::Call(TEST_FEE_CURRENCY),
            gas_limit,
            12,
            10,
            1,
        )
        .modify_tx_chained(|tx| tx.op_tx.base.data = data.into())
        .modify_cfg_chained(|cfg| cfg.spec = spec)
        .build_celo();
        let mut handler =
            CeloHandler::<_, EVMError<_, OpTransactionError>, EthFrame<EthInterpreter>>::new();
        let result = handler.run(&mut evm).expect("the tx must be accepted");

        assert!(result.is_success(), "{result:?}");
        let gas = result.gas();
        let expected = match expected {
            Refund::Zero => 0,
            Refund::Capped => gas.total_gas_spent() / 5,
            Refund::Exact(refund) => refund,
        };
        assert_eq!(gas.inner_refunded(), expected);
    }
}
