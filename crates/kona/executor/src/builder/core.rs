//! The [CeloStatelessL2Builder] is a block builder that pulls state from a [TrieDB] during
//! execution.

use alloc::{string::ToString, vec::Vec};
use alloy_celo_evm::{
    CeloEvmFactory,
    block::{CeloAlloyReceiptBuilder, CeloBlockExecutorFactory, executor::CgtV2UpgradeFailed},
    cip64_storage::Cip64Storage,
};
use alloy_consensus::{Header, Sealed, crypto::RecoveryError};
use alloy_evm::{
    EvmFactory, RecoveredTx,
    block::{BlockExecutionResult, BlockExecutor, BlockExecutorFactory},
};
use alloy_op_evm::{OpBlockExecutionCtx, PostExecMode};
use alloy_op_hardforks::OpHardforks;
use alloy_primitives::B256;
use celo_alloy_consensus::{CeloReceiptEnvelope, cgt_v2_group::CgtV2UpgradeGroup};
use celo_alloy_rpc_types_engine::CeloPayloadAttributesExt;
use celo_genesis::CeloRollupConfig;
use core::fmt::Debug;
use kona_executor::{ExecutorError, ExecutorResult, TrieDB, TrieDBError, TrieDBProvider};
use kona_mpt::TrieHinter;
use op_alloy_consensus::parse_post_exec_payload_from_transactions;
use op_alloy_rpc_types_engine::OpPayloadAttributes;
use revm::{
    context::BlockEnv,
    database::{BundleState, State, states::bundle_state::BundleRetention},
};

/// The [`CeloStatelessL2Builder`] is a Celo block builder that traverses a merkle patricia trie
/// via the [`TrieDB`] during execution.
#[derive(Debug)]
pub struct CeloStatelessL2Builder<'a, P, H>
where
    P: TrieDBProvider,
    H: TrieHinter,
{
    /// The [CeloRollupConfig].
    pub(crate) config: &'a CeloRollupConfig,
    /// The inner trie database.
    pub(crate) trie_db: TrieDB<P, H>,
    #[allow(rustdoc::broken_intra_doc_links)]
    /// The executor factory, used to create new [`celo_revm::CeloEvm`] instances for block
    /// building routines. Each `create_executor` call constructs a fresh
    /// [`CeloAlloyReceiptBuilder`] bound to that EVM's own [`Cip64Storage`].
    pub(crate) factory: CeloBlockExecutorFactory<CeloAlloyReceiptBuilder, CeloRollupConfig>,
}

struct ExecutedBlock {
    parent_hash: B256,
    block_env: BlockEnv,
    execution_result: BlockExecutionResult<CeloReceiptEnvelope>,
    receipt_builder: CeloAlloyReceiptBuilder,
    cip64_storage: Cip64Storage,
    bundle: BundleState,
}

impl<'a, P, H> CeloStatelessL2Builder<'a, P, H>
where
    P: TrieDBProvider + Debug,
    H: TrieHinter + Debug,
{
    /// Creates a new [CeloStatelessL2Builder] instance.
    pub fn new(
        config: &'a CeloRollupConfig,
        evm_factory: CeloEvmFactory,
        provider: P,
        hinter: H,
        parent_header: Sealed<Header>,
    ) -> Self {
        let trie_db = TrieDB::new(parent_header, provider, hinter);
        let factory = CeloBlockExecutorFactory::new(config.clone(), evm_factory);
        Self { config, trie_db, factory }
    }

    /// Builds a new block on top of the parent state, using the given [`OpPayloadAttributes`].
    pub fn build_block(
        &mut self,
        attrs: OpPayloadAttributes,
    ) -> ExecutorResult<CeloBlockBuildingOutcome> {
        let ExecutedBlock {
            parent_hash,
            block_env,
            execution_result,
            receipt_builder,
            cip64_storage,
            bundle,
        } = self.execute_block(&attrs, true)?;
        let header = self.seal_block(
            &attrs,
            parent_hash,
            &block_env,
            &execution_result,
            &receipt_builder,
            bundle,
        )?;

        info!(
            target: "block_builder",
            number = header.number,
            hash = ?header.seal(),
            state_root = ?header.state_root,
            transactions_root = ?header.transactions_root,
            receipts_root = ?header.receipts_root,
            "Sealed new block",
        );

        // Use the sealed header as the parent for the next block.
        self.trie_db.set_parent_block_header(header.clone());
        Ok(CeloBlockBuildingOutcome { header, execution_result, cip64_storage })
    }

    /// Probes the migration candidate without sealing a block or advancing the parent.
    pub fn cgt_v2_attempt_failed(&mut self, attrs: &OpPayloadAttributes) -> ExecutorResult<bool> {
        match self.execute_block(attrs, false) {
            Ok(_) => Ok(false),
            Err(ExecutorError::ExecutionError(ref error))
                if CgtV2UpgradeFailed::from_block_error(error).is_some() =>
            {
                Ok(true)
            }
            Err(error) => Err(error),
        }
    }

    fn execute_block(
        &mut self,
        attrs: &OpPayloadAttributes,
        request_payload_witness: bool,
    ) -> ExecutorResult<ExecutedBlock> {
        // Step 1. Set up the execution environment.
        let (base_fee_params, min_base_fee) = Self::active_base_fee_params(
            self.config,
            self.trie_db.parent_block_header(),
            attrs.payload_attributes.timestamp,
        )?;
        let evm_env = self.evm_env(
            self.trie_db.parent_block_header(),
            attrs,
            &base_fee_params,
            min_base_fee,
        )?;
        let block_env = evm_env.block_env().clone();
        let parent_hash = self.trie_db.parent_block_header().seal();
        // Computed here, before `self.trie_db` is borrowed mutably below.
        let no_user_tx_activation_block = self.config.is_no_user_tx_activation_block(
            self.trie_db.parent_block_header().timestamp,
            attrs.payload_attributes.timestamp,
        ) || attrs
            .transactions
            .iter()
            .flatten()
            .any(|tx| CgtV2UpgradeGroup::is_activation_encoded(tx));

        // A failed migration can have no payload witness. Probe with individual account
        // and storage hints rooted at the parent, so the prover can reproduce the revert.
        if request_payload_witness {
            self.trie_db
                .hinter
                .hint_execution_witness(parent_hash, attrs)
                .map_err(|e| TrieDBError::Provider(e.to_string()))?;
        }

        info!(
            target: "block_builder",
            block_number = %block_env.number,
            block_timestamp = %block_env.timestamp,
            block_gas_limit = block_env.gas_limit,
            transactions = attrs.transactions.as_ref().map_or(0, |txs| txs.len()),
            "Beginning block building."
        );

        // Step 2. Create the executor, using the trie database.
        let mut state =
            State::builder().with_database(&mut self.trie_db).with_bundle_update().build();
        let evm = self.factory.evm_factory().create_evm(&mut state, evm_env);

        // Grab the EVM's own CIP-64 storage before handing the EVM to the executor — the
        // factory binds a fresh receipt builder to it inside `create_executor`, and we
        // also need a handle to return in `CeloBlockBuildingOutcome` so callers (e.g.
        // CIP-64 gas-accounting tests) can read post-execution entries.
        let cip64_storage = evm.cip64_storage().clone();
        // Keep a receipt builder bound to the same storage for header assembly. The executor
        // consumes its builder, unlike upstream's long-lived `OpBlockExecutorFactory`.
        let receipt_builder = CeloAlloyReceiptBuilder::from(cip64_storage.clone());

        // Step 3. Decode and validate the block transactions within the payload attributes.
        let transactions = attrs
            .celo_recovered_transactions_with_encoded()
            .collect::<Result<Vec<_>, RecoveryError>>()
            .map_err(ExecutorError::Recovery)?;
        let sdm_active = self.config.is_sdm_active(block_env.timestamp.saturating_to());
        let post_exec_mode = parse_post_exec_payload_from_transactions(
            transactions.iter().map(RecoveredTx::tx),
            block_env.number.saturating_to(),
            sdm_active,
        )
        .map_err(|err| ExecutorError::InvalidPostExecPayload(err.into_string()))?
        .map(|parsed| PostExecMode::Verify(parsed.payload))
        .unwrap_or_default();

        let ctx = OpBlockExecutionCtx {
            parent_hash,
            no_user_tx_activation_block,
            parent_beacon_block_root: attrs.payload_attributes.parent_beacon_block_root,
            // This field is unused for individual block building jobs.
            extra_data: Default::default(),
            post_exec_mode,
        };
        let executor = self.factory.create_executor(evm, ctx);

        let execution_result = executor.execute_block(transactions.iter())?;

        info!(
            target: "block_builder",
            gas_used = execution_result.gas_used,
            gas_limit = block_env.gas_limit,
            "Finished block execution."
        );

        // Step 4. Merge state transitions for block sealing.
        state.merge_transitions(BundleRetention::Reverts);
        let bundle = state.take_bundle();
        Ok(ExecutedBlock {
            parent_hash,
            block_env,
            execution_result,
            receipt_builder,
            cip64_storage,
            bundle,
        })
    }
}

/// The outcome of a block building operation, returning the sealed block [`Header`] and the
/// [`BlockExecutionResult`].
#[derive(Debug, Clone)]
pub struct CeloBlockBuildingOutcome {
    /// The block header.
    pub header: Sealed<Header>,
    /// The block execution result.
    pub execution_result: BlockExecutionResult<CeloReceiptEnvelope>,
    /// Storage containing CIP-64 transaction execution metrics (gas used, refunds, etc.)
    pub cip64_storage: Cip64Storage,
}

#[cfg(test)]
mod test {
    use crate::test_utils::run_test_fixture;
    use rstest::rstest;
    use std::path::PathBuf;

    #[tokio::test]
    async fn cgt_v2_proof_rejects_user_transactions_before_signal() {
        use super::*;
        use crate::test_utils::{LoadedCeloExecutorTestFixture, load_test_fixture};
        use alloy_eips::Encodable2718;
        use alloy_primitives::{Sealable, U256};
        use celo_alloy_consensus::cgt_v2_group::CgtV2UpgradeGroup;
        use kona_mpt::NoopTrieHinter;

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("testdata/mainnet-token-duality-transfer-from-tx_block-43396452.tar.gz");
        let LoadedCeloExecutorTestFixture { fixture_dir: _fixture_dir, mut fixture, provider } =
            load_test_fixture(path).await;
        fixture.executing_payload.transactions.as_mut().unwrap().push(
            CgtV2UpgradeGroup::deposits(1337, U256::from(600))
                .unwrap()
                .remove(0)
                .encoded_2718()
                .into(),
        );
        let mut builder = CeloStatelessL2Builder::new(
            &fixture.rollup_config,
            CeloEvmFactory::default(),
            provider,
            NoopTrieHinter,
            fixture.parent_header.seal_slow(),
        );
        let error = builder.build_block(fixture.executing_payload).unwrap_err();
        assert!(
            error.to_string().contains("unexpected non-deposit transactions"),
            "proof execution must reject user txs before reaching the signal: {error}",
        );
    }

    /// A high-`s` signature (EIP-2) recovers to the original signer, so a batch poster can flip
    /// `s` without the user's key. celo-reth rejects such a transaction, and the proof must agree.
    #[rstest]
    #[case::eip1559("sepolia-native-celo-tx_block-2343822.tar.gz")]
    #[case::cip64("sepolia-cip64-erc20-transfer-tx_block-2346450.tar.gz")]
    #[tokio::test]
    async fn high_s_transaction_makes_payload_invalid(#[case] fixture_name: &str) {
        use super::*;
        use crate::test_utils::{LoadedCeloExecutorTestFixture, load_test_fixture};
        use alloy_consensus::{SignableTransaction, crypto::InvalidSignatureS};
        use alloy_eips::{Decodable2718, Encodable2718};
        use alloy_primitives::{Sealable, Signature, U256, uint};
        use celo_alloy_consensus::CeloTxEnvelope;
        use kona_mpt::NoopTrieHinter;

        const SECP256K1N: U256 =
            uint!(0xFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141_U256);
        let flip_s = |sig: &Signature| Signature::new(sig.r(), SECP256K1N - sig.s(), !sig.v());

        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata").join(fixture_name);
        let LoadedCeloExecutorTestFixture { fixture_dir: _fixture_dir, mut fixture, provider } =
            load_test_fixture(path).await;
        let mut flipped = 0;
        for raw in fixture.executing_payload.transactions.as_mut().unwrap() {
            let tx: CeloTxEnvelope = match CeloTxEnvelope::decode_2718(&mut raw.as_ref()).unwrap() {
                CeloTxEnvelope::Deposit(_) => continue,
                CeloTxEnvelope::Eip1559(tx) => {
                    let sig = flip_s(tx.signature());
                    tx.strip_signature().into_signed(sig).into()
                }
                CeloTxEnvelope::Cip64(tx) => {
                    let sig = flip_s(tx.signature());
                    tx.strip_signature().into_signed(sig).into()
                }
                tx => panic!("unexpected transaction in fixture: {tx:?}"),
            };
            *raw = tx.encoded_2718().into();
            flipped += 1;
        }
        assert_eq!(flipped, 1, "fixture must contain one user transaction");

        let mut builder = CeloStatelessL2Builder::new(
            &fixture.rollup_config,
            CeloEvmFactory::default(),
            provider,
            NoopTrieHinter,
            fixture.parent_header.seal_slow(),
        );
        let error = builder.build_block(fixture.executing_payload).unwrap_err();
        let ExecutorError::Recovery(err) = &error else { panic!("unexpected error: {error}") };
        assert!(
            core::error::Error::source(err).is_some_and(|source| source.is::<InvalidSignatureS>()),
            "must fail on the EIP-2 low-s rule, not on decoding: {err:?}"
        );
        assert!(error.is_invalid_payload(), "must trigger the deposit-only replacement");
    }

    #[rstest]
    #[tokio::test]
    async fn test_statelessly_execute_block(
        #[base_dir = "./testdata"]
        #[files("*.tar.gz")]
        path: PathBuf,
    ) {
        run_test_fixture(path).await;
    }
}

/// Tests for CIP-64 gas calculation verification.
///
/// These tests verify that the gas costs for CIP-64 debit/credit operations
/// match the expected values from op-geth for the same transactions.
#[cfg(test)]
mod cip64_gas_tests {
    use crate::test_utils::load_and_execute_fixture;
    use celo_revm::Cip64Info;
    use std::path::PathBuf;

    /// Runs a test fixture by name and returns the CIP-64 gas metrics directly from execution.
    async fn run_fixture_and_get_cip64_info(fixture_name: &str) -> Option<Cip64Info> {
        // Find the fixture path
        let testdata_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
        let fixture_path = testdata_dir
            .read_dir()
            .ok()?
            .filter_map(|e| e.ok())
            .find(|e| e.file_name().to_string_lossy().contains(fixture_name))?
            .path();

        let (outcome, _fixture) = load_and_execute_fixture(fixture_path).await;

        // Get the first CIP-64 entry from the accumulated storage
        outcome.cip64_storage.all_entries().into_iter().next().map(|data| data.cip64_info)
    }

    /// Test that verifies the CIP-64 gas calculation matches op-geth for the
    /// sepolia-cip64-erc20-transfer fixture.
    ///
    /// Expected values from op-geth (raw gas, before refunds):
    /// - Debit: 47756
    /// - Credit: 22997
    /// These values are taken from the call_tracer/celo-kona-comparison.json test in op-geth.
    ///
    /// op-geth calculates: `gasUsed = maxIntrinsicGasCost - leftoverGas`
    /// which equals revm's `total_gas_spent`.
    #[tokio::test]
    async fn test_cip64_gas_matches_opgeth_sepolia_erc20_transfer() {
        let cip64_info = run_fixture_and_get_cip64_info("sepolia-cip64-erc20-transfer")
            .await
            .expect("Should get CIP-64 info from sepolia-cip64-erc20-transfer fixture");

        // These values match op-geth's gas calculation for the same transaction
        // See: https://github.com/celo-org/op-geth/blob/main/contracts/fee_currencies.go
        //
        // op-geth calculates: gasUsed = maxIntrinsicGasCost - leftoverGas
        // which equals revm's total_gas_spent
        const EXPECTED_DEBIT_RAW_GAS: u64 = 47756;
        const EXPECTED_CREDIT_RAW_GAS: u64 = 22997;

        assert_eq!(
            cip64_info.debit_gas_spent, EXPECTED_DEBIT_RAW_GAS,
            "Debit raw gas (spent before refunds) should match op-geth"
        );

        assert_eq!(
            cip64_info.credit_gas_spent, EXPECTED_CREDIT_RAW_GAS,
            "Credit raw gas (spent before refunds) should match op-geth"
        );
    }
}

#[cfg(test)]
mod missing_preimages;
