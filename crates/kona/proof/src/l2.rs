//! Contains the concrete implementation of the [CeloOracleL2ChainProvider] trait for the client
//! program.
use alloc::{
    boxed::Box,
    collections::BTreeMap,
    string::{String, ToString},
    sync::Arc,
    vec::Vec,
};
use alloy_consensus::{BlockBody, Header, Sealed};
use alloy_eips::Decodable2718;
use alloy_primitives::{Address, B256, Bytes};
use async_trait::async_trait;
use celo_alloy_consensus::{CeloBlock, CeloTxEnvelope, cgt_v2_group::CgtV2UpgradeGroup};
use celo_derive::CgtV2RecoveryState;
use celo_executor::CeloStatelessL2Builder;
use celo_genesis::CeloRollupConfig;
use celo_protocol::convert_celo_block_to_op_block;
use kona_derive::L2ChainProvider;
use kona_driver::PipelineCursor;
use kona_executor::TrieDBProvider;
use kona_genesis::{RollupConfig, SystemConfig};
use kona_mpt::{OrderedListWalker, TrieHinter, TrieNode, TrieProvider};
use kona_preimage::CommsClient;
use kona_proof::{
    HintType, eip_2935_history_lookup, errors::OracleProviderError, l2::OracleL2ChainProvider,
};
use kona_protocol::{BatchValidationProvider, L2BlockInfo, to_system_config};
use op_alloy_rpc_types_engine::OpPayloadAttributes;
use spin::RwLock;

/// The oracle-backed L2 chain provider for the client program.
#[derive(Debug, Clone)]
pub struct CeloOracleL2ChainProvider<T: CommsClient> {
    /// The L2 safe head block hash.
    l2_head: B256,
    /// The rollup configuration.
    rollup_config: Arc<RollupConfig>,
    /// The preimage oracle client.
    oracle: Arc<T>,
    /// The derivation pipeline cursor
    cursor: Option<Arc<RwLock<PipelineCursor>>>,
    /// The L2 chain ID to use for the provider's hints.
    chain_id: Option<u64>,
    /// Cache of canonical headers and their hashes, keyed by block number, for ancestors of the
    /// L2 safe head.
    ///
    /// Entries are discovered by walking parent hashes (or EIP-2935 lookups) back from the safe
    /// head, so they are canonical by construction, and the safe head only advances along the
    /// same lineage within a program run, so entries never need invalidation. This turns the
    /// by-number lookups of span batch overlap validation (one per overlapped block, walked in
    /// ascending order) from a quadratic number of header preimage reads into a linear one, and
    /// mirrors [`OracleL1ChainProvider`](kona_proof::l1::OracleL1ChainProvider)'s by-number cache.
    ///
    /// The cache has to live on [`CeloOracleL2ChainProvider`] itself, not on the wrapped
    /// [`OracleL2ChainProvider`]: [`Self::to_oracle_l2_chain_provider`] builds a *fresh* inner
    /// provider on every delegation, so any state parked there would be discarded after a single
    /// call. Do not move it.
    header_by_number: BTreeMap<u64, (B256, Header)>,
}

impl<T: CommsClient> CeloOracleL2ChainProvider<T> {
    /// Creates a new [CeloOracleL2ChainProvider] with the given boot information and oracle client.
    pub const fn new(l2_head: B256, rollup_config: Arc<RollupConfig>, oracle: Arc<T>) -> Self {
        Self {
            l2_head,
            rollup_config,
            oracle,
            cursor: None,
            chain_id: None,
            header_by_number: BTreeMap::new(),
        }
    }

    /// Sets the L2 chain ID to use for the provider's hints.
    pub const fn set_chain_id(&mut self, chain_id: Option<u64>) {
        self.chain_id = chain_id;
    }

    /// Updates the derivation pipeline cursor
    pub fn set_cursor(&mut self, cursor: Arc<RwLock<PipelineCursor>>) {
        self.cursor = Some(cursor);
    }

    /// Fetches the latest known safe head block hash according to the derivation pipeline cursor
    /// or uses the initial l2_head value if no cursor is set.
    pub async fn l2_safe_head(&self) -> Result<B256, OracleProviderError> {
        self.cursor
            .as_ref()
            .map_or(Ok(self.l2_head), |cursor| Ok(cursor.read().l2_safe_head().block_info.hash))
    }

    /// Converts CeloOracleL2ChainProvider to OracleL2ChainProvider
    ///
    /// NOTE: this builds a *fresh* inner provider on every call, so it carries no state across
    /// calls. Anything that must persist (e.g. the `header_by_number` cache) belongs on
    /// [`CeloOracleL2ChainProvider`].
    pub fn to_oracle_l2_chain_provider(&self) -> OracleL2ChainProvider<T> {
        let mut provider = OracleL2ChainProvider::new(
            self.l2_head,
            Arc::clone(&self.rollup_config),
            Arc::clone(&self.oracle),
        );
        provider.set_chain_id(self.chain_id);
        if let Some(ref cursor) = self.cursor {
            provider.set_cursor(Arc::clone(cursor));
        }
        provider
    }

    /// Returns a [Header] corresponding to the given L2 block number, by walking back from the
    /// closest cached ancestor, or from the L2 safe head when nothing closer is cached.
    /// Re-implement here because header_by_number is private in OracleL2ChainProvider
    async fn header_by_number(&mut self, block_number: u64) -> Result<Header, OracleProviderError> {
        if let Some((_, header)) = self.header_by_number.get(&block_number) {
            return Ok(header.clone());
        }

        // Start from the closest cached ancestor whose number is greater than the target,
        // falling back to the L2 safe head when no usable cache entry exists.
        let cached_ancestor = block_number
            .checked_add(1)
            .and_then(|n| self.header_by_number.range(n..).next())
            .map(|(_, (hash, header))| (*hash, header.clone()));
        let (mut current_hash, mut header) = match cached_ancestor {
            Some(entry) => entry,
            None => {
                // Fetch the starting block header.
                let safe_hash = self.l2_safe_head().await?;
                let safe_header = self.header_by_hash(safe_hash)?;

                // Check if the block number is in range. If not, we can fail early.
                if block_number > safe_header.number {
                    return Err(OracleProviderError::BlockNumberPastHead(
                        block_number,
                        safe_header.number,
                    ));
                }
                self.header_by_number.insert(safe_header.number, (safe_hash, safe_header.clone()));
                (safe_hash, safe_header)
            }
        };

        let mut linear_fallback = false;
        while header.number > block_number {
            if self.rollup_config.is_isthmus_active(header.timestamp) && !linear_fallback {
                // If Isthmus is active, the EIP-2935 contract is used to perform leaping lookbacks
                // through consulting the ring buffer within the contract. If this
                // lookup fails for any reason, we fall back to linear walk back.
                let block_hash =
                    match eip_2935_history_lookup(&header, block_number, current_hash, self, self)
                        .await
                    {
                        Ok(hash) => hash,
                        Err(_) => {
                            // If the EIP-2935 lookup fails for any reason, attempt fallback to
                            // linear walk back.
                            linear_fallback = true;
                            continue;
                        }
                    };

                current_hash = block_hash;
                header = self.header_by_hash(block_hash)?;
            } else {
                // Walk back the block headers one-by-one until the desired block number is reached.
                current_hash = header.parent_hash;
                header = self.header_by_hash(header.parent_hash)?;
            }
            // Cache every header discovered on the walk, so later lookups at or below this
            // height resume from here instead of re-reading the chain above it.
            self.header_by_number.insert(header.number, (current_hash, header.clone()));
        }

        Ok(header)
    }
}

impl<T: CommsClient + Send + Sync> CeloOracleL2ChainProvider<T> {
    /// Returns the [`CeloBlock`] for the given L2 block number.
    pub async fn celo_block_by_number(
        &mut self,
        number: u64,
    ) -> Result<CeloBlock, OracleProviderError> {
        // Fetch the header for the given block number.
        let header = self.header_by_number(number).await?;
        let header_hash = header.hash_slow();
        self.celo_block_from_header(header, header_hash).await
    }

    /// Hydrates a [`Header`] into a full [`CeloBlock`] by walking its transactions trie.
    ///
    /// `header_hash` must be the hash of `header`; it is taken as an argument because callers that
    /// looked the header up by hash already have it.
    async fn celo_block_from_header(
        &self,
        header: Header,
        header_hash: B256,
    ) -> Result<CeloBlock, OracleProviderError> {
        let Header { transactions_root, timestamp, .. } = header;

        // Fetch the transactions in the block.
        HintType::L2Transactions
            .with_data(&[header_hash.as_ref()])
            .with_data(self.chain_id.map_or_else(Vec::new, |id| id.to_be_bytes().to_vec()))
            .send(self.oracle.as_ref())
            .await?;
        let trie_walker = OrderedListWalker::try_new_hydrated(transactions_root, self)
            .map_err(OracleProviderError::TrieWalker)?;
        // Decode the transactions within the transactions trie leniently, matching upstream
        // kona-proof's trie-leaf read. Canonical enforcement belongs at the payload-attributes
        // boundary (`celo_decoded_transactions`), not while reading committed block data.
        let transactions = trie_walker
            .into_iter()
            // Use `CeloTxEnvelope::decode_2718` to decode CIP-64 transactions, as they require
            // EIP-2718 decoding rather than standard RLP decoding.
            .map(|(_, rlp)| Ok(CeloTxEnvelope::decode_2718(&mut rlp.as_ref())?))
            .collect::<Result<Vec<_>, _>>()
            .map_err(OracleProviderError::Rlp)?;
        Ok(CeloBlock {
            header,
            body: BlockBody {
                transactions,
                ommers: Vec::new(),
                withdrawals: self
                    .rollup_config
                    .is_canyon_active(timestamp)
                    .then(|| alloy_eips::eip4895::Withdrawals::new(Vec::new())),
            },
        })
    }
}

#[async_trait]
impl<T: CommsClient + Send + Sync> BatchValidationProvider for CeloOracleL2ChainProvider<T> {
    type Error = OracleProviderError;
    type Tx = CeloTxEnvelope;

    async fn l2_block_info_by_number(
        &mut self,
        number: u64,
    ) -> Result<L2BlockInfo, OracleProviderError> {
        let block = self.celo_block_by_number(number).await?;
        L2BlockInfo::from_block_and_genesis(&block, &self.rollup_config.genesis)
            .map_err(OracleProviderError::BlockInfo)
    }

    async fn l2_block_info_by_hash(
        &mut self,
        hash: B256,
    ) -> Result<L2BlockInfo, OracleProviderError> {
        // A hash addresses the header directly, sparing the walk back from the safe head that a
        // lookup by number requires.
        let block = self.celo_block_from_header(self.header_by_hash(hash)?, hash).await?;
        L2BlockInfo::from_block_and_genesis(&block, &self.rollup_config.genesis)
            .map_err(OracleProviderError::BlockInfo)
    }

    async fn block_by_number(
        &mut self,
        number: u64,
    ) -> Result<Arc<CeloBlock>, OracleProviderError> {
        self.celo_block_by_number(number).await.map(Arc::new)
    }
}

#[async_trait]
impl<T: CommsClient + Send + Sync> L2ChainProvider for CeloOracleL2ChainProvider<T> {
    type Error = OracleProviderError;

    async fn system_config_by_l2_hash(
        &mut self,
        hash: B256,
        rollup_config: Arc<RollupConfig>,
    ) -> Result<SystemConfig, <Self as L2ChainProvider>::Error> {
        // A hash addresses the header directly, sparing the walk back from the safe head that a
        // lookup by number requires.
        let block = self.celo_block_from_header(self.header_by_hash(hash)?, hash).await?;
        // Construct the system config from the payload.
        // `CeloBlock` can be safely converted to `OpBlock` here with the lossy converter since
        // `to_system_config` reads only the block header and the L1-info deposit at
        // `transactions[0]`, which is never a CIP-64 tx.
        let activation = block.header.number != rollup_config.genesis.l2.number &&
            block.body.transactions.iter().any(CgtV2UpgradeGroup::is_activation_transaction);
        let mut config =
            to_system_config(&convert_celo_block_to_op_block(block), rollup_config.as_ref())
                .map_err(OracleProviderError::OpBlockConversion)?;
        if activation {
            let upgrade_gas = CgtV2UpgradeGroup::gas_limit(rollup_config.l2_chain_id.id())
                .map_err(|_| {
                    OracleProviderError::Rlp(alloy_rlp::Error::Custom(
                        "CGTv2 upgrade bundle is invalid or unconfigured",
                    ))
                })?;
            config.gas_limit = config.gas_limit.checked_sub(upgrade_gas).ok_or(
                OracleProviderError::OpBlockConversion(
                    kona_protocol::OpBlockConversionError::GasLimitBelowUpgradeGas {
                        gas_limit: config.gas_limit,
                        upgrade_gas,
                    },
                ),
            )?;
        }
        Ok(config)
    }
}

impl<T: CommsClient> TrieProvider for CeloOracleL2ChainProvider<T> {
    type Error = OracleProviderError;

    fn trie_node_by_hash(&self, key: B256) -> Result<TrieNode, OracleProviderError> {
        self.to_oracle_l2_chain_provider().trie_node_by_hash(key)
    }
}

impl<T: CommsClient> TrieDBProvider for CeloOracleL2ChainProvider<T> {
    fn bytecode_by_hash(&self, hash: B256) -> Result<Bytes, OracleProviderError> {
        self.to_oracle_l2_chain_provider().bytecode_by_hash(hash)
    }

    fn header_by_hash(&self, hash: B256) -> Result<Header, OracleProviderError> {
        self.to_oracle_l2_chain_provider().header_by_hash(hash)
    }
}

impl<T: CommsClient> TrieHinter for CeloOracleL2ChainProvider<T> {
    type Error = OracleProviderError;

    fn hint_trie_node(&self, hash: B256) -> Result<(), Self::Error> {
        self.to_oracle_l2_chain_provider().hint_trie_node(hash)
    }

    fn hint_account_proof(&self, address: Address, block_hash: B256) -> Result<(), Self::Error> {
        self.to_oracle_l2_chain_provider().hint_account_proof(address, block_hash)
    }

    fn hint_storage_proof(
        &self,
        address: alloy_primitives::Address,
        slot: alloy_primitives::U256,
        block_hash: B256,
    ) -> Result<(), Self::Error> {
        self.to_oracle_l2_chain_provider().hint_storage_proof(address, slot, block_hash)
    }

    fn hint_execution_witness(
        &self,
        parent_hash: B256,
        op_payload_attributes: &OpPayloadAttributes,
    ) -> Result<(), Self::Error> {
        self.to_oracle_l2_chain_provider()
            .hint_execution_witness(parent_hash, op_payload_attributes)
    }
}

impl<T: CommsClient + Send + Sync + core::fmt::Debug> CgtV2RecoveryState
    for CeloOracleL2ChainProvider<T>
{
    fn cgt_v2_attempt_failed(
        &self,
        parent: L2BlockInfo,
        attrs: &OpPayloadAttributes,
    ) -> Result<bool, String> {
        let header = self.cgt_v2_parent_header(parent).map_err(|err| err.to_string())?;
        let config = CeloRollupConfig::new(self.rollup_config.as_ref().clone());
        let mut probe = CeloStatelessL2Builder::new(
            &config,
            Default::default(),
            self.clone(),
            self.clone(),
            Sealed::new_unchecked(header, parent.hash()),
        );
        probe.cgt_v2_attempt_failed(attrs).map_err(|err| err.to_string())
    }
}

impl<T: CommsClient> CeloOracleL2ChainProvider<T> {
    fn cgt_v2_parent_header(&self, parent: L2BlockInfo) -> Result<Header, OracleProviderError> {
        let parent_hash = parent.hash();
        let header = self.header_by_hash(parent_hash)?;
        if header.hash_slow() != parent_hash ||
            header.number != parent.block_info.number ||
            header.timestamp != parent.block_info.timestamp
        {
            return Err(OracleProviderError::Rlp(alloy_rlp::Error::Custom(
                "invalid CGTv2 parent header",
            )));
        }
        Ok(header)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::new_celo_oracle_pipeline;
    use alloy_rlp::{Decodable, Encodable};
    use alloy_trie::{EMPTY_ROOT_HASH, HashBuilder, Nibbles, proof::ProofRetainer};
    use core::sync::atomic::{AtomicUsize, Ordering};
    use kona_derive::{
        BatchStreamProvider, ChannelReader, DataAvailabilityProvider, Pipeline, PipelineError,
        PipelineResult, StepResult,
        test_utils::{TestChainProvider, TestChannelReaderProvider},
    };
    use kona_driver::TipCursor;
    use kona_genesis::{ChainGenesis, HardForkConfig, L1ChainConfig};
    use kona_preimage::{
        HintWriterClient, PreimageKey, PreimageKeyType, PreimageOracleClient,
        errors::PreimageOracleResult,
    };
    use kona_proof::CachingOracle;
    use kona_protocol::{
        Batch, BatchDropReason, BatchValidity, BlockInfo, DERIVATION_VERSION_0, Frame, SpanBatch,
        SpanBatchElement,
    };

    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct GoCip64Span {
        channel: Bytes,
        transactions: Vec<Vec<Bytes>>,
        l1_header: Bytes,
        l2_parent_header: Bytes,
        l1_info: Bytes,
        deposit: Bytes,
        mismatched_cip64: Bytes,
        mismatched_l1_info: Bytes,
        wide_fee_channel: Bytes,
        wide_fee_transaction: Bytes,
    }

    fn go_cip64_span() -> GoCip64Span {
        // op-node's AppendSingularBatch, ToRawSpanBatch, and DeriveSpanBatch generated the
        // fixture and checked the signed transaction bytes against the Go envelopes.
        serde_json::from_str(include_str!("../testdata/go-cip64-span.json")).unwrap()
    }

    async fn decode_go_span(channel: Bytes) -> SpanBatch {
        let mut cfg =
            RollupConfig { block_time: 1, l2_chain_id: 42_220.into(), ..Default::default() };
        cfg.genesis.l2_time = 1_000;
        let channels = TestChannelReaderProvider::new(alloc::vec![Ok(Some(channel))]);
        let mut reader = ChannelReader::new(channels, Arc::new(cfg))
            .with_span_tx_decoder(celo_derive::CIP64_SPAN_TX_DECODER);
        let Batch::Span(span) = reader.next_batch().await.unwrap() else {
            panic!("expected a span batch");
        };
        span
    }

    #[tokio::test]
    async fn go_cip64_span_decodes_to_identical_signed_transactions() {
        let fixture = go_cip64_span();
        let channels =
            TestChannelReaderProvider::new(alloc::vec![Ok(Some(fixture.channel.clone()))]);
        let mut op_reader = ChannelReader::new(channels, Arc::new(RollupConfig::default()));
        assert!(op_reader.next_batch().await.is_err());

        let span = decode_go_span(fixture.channel).await;
        assert_eq!(span.batches.len(), fixture.transactions.len());
        for (i, (block, txs)) in span.batches.iter().zip(fixture.transactions).enumerate() {
            assert_eq!(block.timestamp, 1_001 + i as u64);
            assert_eq!(block.epoch_num, 10);
            assert_eq!(block.transactions, txs);
        }
        for (block, expected_parity) in span.batches.iter().zip([false, true]) {
            let CeloTxEnvelope::Cip64(tx) =
                CeloTxEnvelope::decode_2718_exact(&block.transactions[0]).unwrap()
            else {
                panic!("expected a CIP-64 transaction");
            };
            assert_eq!(tx.signature().v(), expected_parity);
        }

        // Go decodes the wire format before applying execution-level fee limits.
        let wide_fee = decode_go_span(fixture.wide_fee_channel).await;
        assert_eq!(wide_fee.batches[0].transactions[0], fixture.wide_fee_transaction);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn oracle_pipeline_derives_cip64_span_payload() {
        let fixture = go_cip64_span();
        let l1_header = Header::decode(&mut fixture.l1_header.as_ref()).unwrap();
        let parent_header =
            Sealed::new(Header::decode(&mut fixture.l2_parent_header.as_ref()).unwrap());
        let origin = BlockInfo::new(
            l1_header.hash_slow(),
            l1_header.number,
            l1_header.parent_hash,
            l1_header.timestamp,
        );
        let parent_block = BlockInfo::new(
            parent_header.seal(),
            parent_header.number,
            parent_header.parent_hash,
            parent_header.timestamp,
        );
        let parent = L2BlockInfo::new(parent_block, origin.id(), 0);
        let cfg = Arc::new(RollupConfig {
            genesis: ChainGenesis {
                l1: origin.id(),
                l2: parent_block.id(),
                l2_time: parent_block.timestamp,
                system_config: Some(SystemConfig {
                    gas_limit: parent_header.gas_limit,
                    ..Default::default()
                }),
            },
            block_time: 1,
            seq_window_size: 10,
            channel_timeout: 30,
            l2_chain_id: 42_220.into(),
            hardforks: HardForkConfig { holocene_time: Some(0), ..Default::default() },
            ..Default::default()
        });
        let mut cursor = PipelineCursor::new(cfg.channel_timeout, origin);
        cursor.advance(origin, TipCursor::new(parent, parent_header, B256::ZERO));
        let mock = MockOracle {
            preimages: Arc::new(BTreeMap::from([
                (PreimageKey::new_keccak256(*parent.hash()), fixture.l2_parent_header.to_vec()),
                (PreimageKey::new_keccak256(*EMPTY_ROOT_HASH), alloy_rlp::encode(TrieNode::Empty)),
            ])),
            ..Default::default()
        };
        let oracle = Arc::new(CachingOracle::new(8, mock.clone(), mock));
        let l2 = CeloOracleL2ChainProvider::new(parent.hash(), cfg.clone(), oracle.clone());

        let inclusion = BlockInfo::new(
            B256::repeat_byte(0x11),
            origin.number + 1,
            origin.hash,
            origin.timestamp + 12,
        );
        let mut l1 = TestChainProvider::default();
        l1.insert_block(origin.number, origin);
        l1.insert_header(origin.hash, l1_header);
        l1.insert_block(inclusion.number, inclusion);
        l1.insert_receipts(inclusion.hash, Vec::new());

        let mut data = alloc::vec![DERIVATION_VERSION_0];
        data.extend(Frame::new([0; 16], 0, fixture.channel.to_vec(), true).encode());
        let da = FixtureFrame { inclusion: inclusion.hash, data: data.into(), read: false };
        let mut pipeline = new_celo_oracle_pipeline(
            cfg,
            Arc::new(L1ChainConfig::default()),
            Arc::new(RwLock::new(cursor)),
            oracle,
            da,
            l1,
            l2,
            None,
        )
        .await
        .unwrap();

        assert_eq!(pipeline.step(parent).await, StepResult::AdvancedOrigin);
        assert_eq!(pipeline.step(parent).await, StepResult::PreparedAttributes);
        let output = pipeline.next().expect("expected attributes from the fixture channel");
        assert_eq!(output.parent, parent);
        assert_eq!(output.derived_from, Some(inclusion));
        assert_eq!(output.attributes.payload_attributes.timestamp, parent_block.timestamp + 1);
        let txs = output.attributes.transactions.unwrap();
        let (l1_info, batch_txs) = txs.split_first().unwrap();
        assert!(matches!(
            CeloTxEnvelope::decode_2718_exact(l1_info).unwrap(),
            CeloTxEnvelope::Deposit(_)
        ));
        assert_eq!(batch_txs, fixture.transactions[0]);
    }

    #[derive(Debug)]
    struct FixtureFrame {
        inclusion: B256,
        data: Bytes,
        read: bool,
    }

    #[async_trait]
    impl DataAvailabilityProvider for FixtureFrame {
        type Item = Bytes;

        async fn next(&mut self, block: &BlockInfo, _: Address) -> PipelineResult<Self::Item> {
            if block.hash != self.inclusion || core::mem::replace(&mut self.read, true) {
                return Err(PipelineError::Eof.temp());
            }
            Ok(self.data.clone())
        }

        fn clear(&mut self) {
            self.read = false;
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn go_cip64_span_checks_the_canonical_overlap() {
        let fixture = go_cip64_span();
        let mut span = SpanBatch {
            batches: fixture
                .transactions
                .iter()
                .map(|txs| SpanBatchElement {
                    epoch_num: 10,
                    transactions: txs.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let canonical_txs =
            [&[fixture.l1_info.clone(), fixture.deposit], fixture.transactions[0].as_slice()]
                .concat();
        let (mut provider, safe_head) = overlap_provider(&canonical_txs);
        let cfg = RollupConfig::default();
        let parent = L2BlockInfo::default();
        assert_eq!(
            span.check_batch_overlap(&cfg, parent, safe_head, &mut provider).await,
            BatchValidity::Accept,
        );

        let txs = &mut span.batches[0].transactions;
        txs[0] = fixture.mismatched_cip64;
        assert_eq!(
            span.check_batch_overlap(&cfg, parent, safe_head, &mut provider).await,
            BatchValidity::Drop(BatchDropReason::OverlappedTxMismatch),
        );
        let txs = &mut span.batches[0].transactions;
        txs[0] = fixture.transactions[0][0].clone();
        txs.swap(0, 1);
        assert_eq!(
            span.check_batch_overlap(&cfg, parent, safe_head, &mut provider).await,
            BatchValidity::Drop(BatchDropReason::OverlappedTxMismatch),
        );
        let txs = &mut span.batches[0].transactions;
        txs.swap(0, 1);
        let last = txs.pop().unwrap();
        assert_eq!(
            span.check_batch_overlap(&cfg, parent, safe_head, &mut provider).await,
            BatchValidity::Drop(BatchDropReason::OverlappedTxCountMismatch),
        );
        span.batches[0].transactions.push(last);

        let mut other_origin_txs = canonical_txs;
        other_origin_txs[0] = fixture.mismatched_l1_info;
        let (mut other_provider, other_head) = overlap_provider(&other_origin_txs);
        assert_eq!(
            span.check_batch_overlap(&cfg, parent, other_head, &mut other_provider).await,
            BatchValidity::Drop(BatchDropReason::OverlappedL1OriginMismatch),
        );
    }

    fn overlap_provider(
        transactions: &[Bytes],
    ) -> (CeloOracleL2ChainProvider<MockOracle>, L2BlockInfo) {
        let mut leaves: Vec<_> = transactions
            .iter()
            .enumerate()
            .map(|(i, tx)| (Nibbles::unpack(alloy_rlp::encode(i)), tx))
            .collect();
        leaves.sort_unstable_by_key(|(key, _)| *key);
        let retainer = ProofRetainer::from_iter(leaves.iter().map(|(key, _)| *key));
        let mut trie = HashBuilder::default().with_proof_retainer(retainer);
        for (key, tx) in leaves {
            trie.add_leaf(key, tx);
        }
        let header = Header {
            number: 1,
            timestamp: 1_001,
            transactions_root: trie.root(),
            ..Default::default()
        };
        let mut preimages: BTreeMap<_, _> = trie
            .take_proof_nodes()
            .into_nodes_sorted()
            .into_iter()
            .map(|(_, node)| {
                (
                    PreimageKey::new(
                        *alloy_primitives::keccak256(&node),
                        PreimageKeyType::Keccak256,
                    ),
                    node.to_vec(),
                )
            })
            .collect();
        let hash = header.hash_slow();
        preimages.insert(
            PreimageKey::new(*hash, PreimageKeyType::Keccak256),
            alloy_rlp::encode(&header),
        );
        let head = L2BlockInfo {
            block_info: BlockInfo::new(hash, 1, B256::ZERO, 1_001),
            ..Default::default()
        };
        (provider(&[header], preimages).0, head)
    }

    /// A minimal in-memory [`CommsClient`] used to drive [`CeloOracleL2ChainProvider`] in tests.
    #[derive(Debug, Clone, Default)]
    struct MockOracle {
        preimages: Arc<BTreeMap<PreimageKey, Vec<u8>>>,
        get_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl PreimageOracleClient for MockOracle {
        async fn get(&self, key: PreimageKey) -> PreimageOracleResult<Vec<u8>> {
            self.get_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.preimages.get(&key).expect("missing preimage in mock").clone())
        }

        async fn get_exact(&self, key: PreimageKey, buf: &mut [u8]) -> PreimageOracleResult<()> {
            let v = self.get(key).await?;
            buf.copy_from_slice(&v);
            Ok(())
        }
    }

    #[async_trait]
    impl HintWriterClient for MockOracle {
        async fn write(&self, _hint: &str) -> PreimageOracleResult<()> {
            Ok(())
        }
    }

    /// Build a linear chain of `n` headers and return the headers (oldest first) plus a
    /// preimage map keyed by `Keccak256(header_hash)`.
    fn build_chain(n: u64) -> (Vec<Header>, BTreeMap<PreimageKey, Vec<u8>>) {
        let mut headers = Vec::with_capacity(n as usize);
        let mut parent_hash = B256::ZERO;
        for i in 0..n {
            let header =
                Header { number: i, parent_hash, timestamp: 1_000 + i, ..Default::default() };
            parent_hash = header.hash_slow();
            headers.push(header);
        }
        let mut preimages = BTreeMap::new();
        for h in &headers {
            let mut rlp = Vec::new();
            h.encode(&mut rlp);
            preimages.insert(PreimageKey::new(*h.hash_slow(), PreimageKeyType::Keccak256), rlp);
        }
        (headers, preimages)
    }

    /// Provider anchored at the last header of `headers`, with a pre-Isthmus rollup config so
    /// the linear parent-hash walk is exercised.
    fn provider(
        headers: &[Header],
        preimages: BTreeMap<PreimageKey, Vec<u8>>,
    ) -> (CeloOracleL2ChainProvider<MockOracle>, Arc<AtomicUsize>) {
        let oracle =
            MockOracle { preimages: Arc::new(preimages), get_calls: Arc::new(AtomicUsize::new(0)) };
        let calls = oracle.get_calls.clone();
        let head = headers.last().unwrap().hash_slow();
        (
            CeloOracleL2ChainProvider::new(
                head,
                Arc::new(RollupConfig::default()),
                Arc::new(oracle),
            ),
            calls,
        )
    }

    // Note: tests run on a multi-threaded runtime because `header_by_hash` goes through
    // `kona_proof::block_on`, whose std implementation uses `tokio::task::block_in_place`.

    #[tokio::test(flavor = "multi_thread")]
    async fn header_by_number_returns_correct_header() {
        let (headers, preimages) = build_chain(10);
        let (mut p, _) = provider(&headers, preimages);

        for target in 0..10 {
            let header = p.header_by_number(target).await.unwrap();
            assert_eq!(header.number, target);
            assert_eq!(header.hash_slow(), headers[target as usize].hash_slow());
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn header_by_number_ascending_overlap_walk_is_linear() {
        // Pins the fault proof cost of span batch overlap validation, which looks up each
        // overlapped block in ascending order: without the by-number cache, each lookup
        // re-walks from the safe head, so five lookups against a five-deep overlap cost
        // 5 + 4 + 3 + 2 + 1 = 15 header preimage reads. With the cache, the first (lowest)
        // lookup walks the range once and the rest are hits: 5 reads total.
        let (headers, preimages) = build_chain(6);
        let (mut p, calls) = provider(&headers, preimages);

        for target in 1..=5 {
            let header = p.header_by_number(target).await.unwrap();
            assert_eq!(header.number, target);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 5);

        // Repeating the sweep is free.
        for target in 1..=5 {
            p.header_by_number(target).await.unwrap();
        }
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn header_by_number_resumes_from_closest_cached_ancestor() {
        let (headers, preimages) = build_chain(20);
        let (mut p, calls) = provider(&headers, preimages);

        // Walk head (19) down to 15: 5 reads.
        p.header_by_number(15).await.unwrap();
        let after_first = calls.load(Ordering::SeqCst);
        assert_eq!(after_first, 5);

        // Walk further back to 10: resumes from cached 15, not from the head, so only 5
        // additional reads (14, 13, 12, 11, 10).
        p.header_by_number(10).await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), after_first + 5);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn header_by_number_rejects_numbers_past_head() {
        let (headers, preimages) = build_chain(5);
        let (mut p, _) = provider(&headers, preimages);

        let err = p.header_by_number(99).await.unwrap_err();
        assert!(matches!(err, OracleProviderError::BlockNumberPastHead(99, 4)));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn cgt_v2_attempt_rejects_inconsistent_parent() {
        let (headers, preimages) = build_chain(2);
        let (p, _) = provider(&headers, preimages);
        let header = &headers[1];
        let parent = L2BlockInfo {
            block_info: kona_protocol::BlockInfo::new(
                header.hash_slow(),
                header.number,
                header.parent_hash,
                header.timestamp + 1,
            ),
            ..Default::default()
        };
        let error = p.cgt_v2_attempt_failed(parent, &OpPayloadAttributes::default()).unwrap_err();
        assert!(error.contains("invalid CGTv2 parent header"), "{error}");
    }
}
