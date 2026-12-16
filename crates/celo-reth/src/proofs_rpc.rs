//! Proofs-history `eth_getProof` that waits for the proofs store to reach the requested block.

use alloy_eips::{BlockId, BlockNumberOrTag};
use alloy_primitives::Address;
use alloy_rpc_types_eth::EIP1186AccountProofResponse;
use alloy_serde::JsonStorageKey;
use jsonrpsee::core::{RpcResult, async_trait};
use jsonrpsee_types::error::ErrorObject;
use reth_optimism_rpc::eth::proofs::{EthApiExt, EthApiOverrideServer};
use reth_optimism_trie::{OpProofsStorage, OpProofsStore, api::OpProofsProviderRO};
use reth_rpc_eth_api::helpers::FullEthApi;
use reth_storage_api::BlockIdReader;
use std::time::Duration;
use tokio::time::Instant;
use tracing::debug;

/// Longest a request waits for the proofs store. The store flushes once 5 blocks are buffered,
/// or after 10 s without a new block, so `latest` waits up to about 4 block times (~4 s on Celo),
/// or 10 s on a paused chain. Chains with blocks slower than ~3.5 s can exceed this.
const MAX_WAIT: Duration = Duration::from_secs(15);

/// Largest gap between the requested block and the store's latest that a request waits for. The
/// proofs engine starts flushing at 5 buffered blocks and stops accepting blocks at 10; a larger
/// gap means the store has fallen behind, so the request fails at once.
const MAX_GAP: u64 = 16;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `eth_getProof` served from the proofs-history store, waiting for blocks the store has not
/// flushed yet.
///
/// The store trails the head by a few blocks, and upstream's [`EthApiExt`] rejects any block
/// above its latest, which includes `latest` most of the time (celo-org/celo-kona#346). This waits
/// for the store to reach an existing canonical block, then delegates to [`EthApiExt`] with the
/// block pinned by number, so `latest` cannot move past the store again. Requests the wait cannot
/// help are delegated at once and get upstream's error.
///
/// Celo divergence from op-reth, which fails these requests; re-check against upstream's
/// `EthApiExt` on each bump.
#[derive(Debug)]
pub struct CeloEthApiProofs<Eth, P> {
    inner: EthApiExt<Eth, P>,
    eth_api: Eth,
    store: OpProofsStorage<P>,
}

impl<Eth, P> CeloEthApiProofs<Eth, P>
where
    Eth: FullEthApi + Clone + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: OpProofsStore + Clone + 'static,
{
    /// Creates a new instance of the `CeloEthApiProofs`.
    pub fn new(eth_api: Eth, store: OpProofsStorage<P>) -> Self {
        Self { inner: EthApiExt::new(eth_api.clone(), store.clone()), eth_api, store }
    }

    /// The store's latest block, or `None` if it is empty or unreadable.
    fn store_latest(&self) -> Option<u64> {
        Some(self.store.provider_ro().ok()?.get_proof_window().ok()?.latest.number)
    }
}

#[async_trait]
impl<Eth, P> EthApiOverrideServer for CeloEthApiProofs<Eth, P>
where
    Eth: FullEthApi + Clone + Send + Sync + 'static,
    ErrorObject<'static>: From<Eth::Error>,
    P: OpProofsStore + Clone + 'static,
{
    async fn get_proof(
        &self,
        address: Address,
        keys: Vec<JsonStorageKey>,
        block_number: Option<BlockId>,
    ) -> RpcResult<EIP1186AccountProofResponse> {
        let mut block_id = block_number.unwrap_or_default();
        if let Some((pinned, number)) = canonical_block(self.eth_api.provider(), block_id) {
            block_id = pinned;
            if !wait_for_store(number, || self.store_latest()).await {
                debug!(
                    target: "rpc::eth",
                    block = number,
                    store_latest = ?self.store_latest(),
                    "Proofs store did not reach the requested block"
                );
            }
        }
        self.inner.get_proof(address, keys, Some(block_id)).await
    }
}

/// Resolves `block_id` to an existing canonical block: the id with any tag replaced by the number
/// it resolved to, and that number. `None` for `pending`, unknown blocks and non-canonical hashes.
fn canonical_block(provider: &impl BlockIdReader, block_id: BlockId) -> Option<(BlockId, u64)> {
    if matches!(block_id, BlockId::Number(BlockNumberOrTag::Pending)) {
        return None;
    }
    let number = provider.block_number_for_id(block_id).ok()??;
    let canonical_hash = provider.block_hash(number).ok()??;
    match block_id {
        BlockId::Hash(hash) if hash.block_hash != canonical_hash => None,
        BlockId::Hash(_) => Some((block_id, number)),
        BlockId::Number(_) => Some((BlockId::number(number), number)),
    }
}

/// Waits until `store_latest` reaches `target`. Gives up at once if the store is unreadable or
/// more than [`MAX_GAP`] blocks behind, and after [`MAX_WAIT`]. Returns whether `target` was
/// reached.
async fn wait_for_store(target: u64, mut store_latest: impl FnMut() -> Option<u64>) -> bool {
    let deadline = Instant::now() + MAX_WAIT;
    loop {
        let Some(latest) = store_latest() else { return false };
        if latest >= target {
            return true;
        }
        if target - latest > MAX_GAP || Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::Header;
    use alloy_eips::BlockNumHash;
    use alloy_primitives::B256;
    use reth_provider::test_utils::MockEthProvider;
    use reth_storage_api::BlockHashReader;
    use std::cell::Cell;

    #[tokio::test(start_paused = true)]
    async fn returns_at_once_when_indexed() {
        let start = Instant::now();
        assert!(wait_for_store(10, || Some(10)).await);
        assert!(wait_for_store(10, || Some(11)).await);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_the_store_to_flush() {
        let start = Instant::now();
        let polls = Cell::new(0);
        let latest = || {
            polls.set(polls.get() + 1);
            Some(if polls.get() <= 50 { 5 } else { 10 })
        };
        assert!(wait_for_store(10, latest).await);
        assert_eq!(start.elapsed(), POLL_INTERVAL * 50);
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_a_gap_of_max_gap() {
        let polls = Cell::new(0);
        let latest = || {
            polls.set(polls.get() + 1);
            Some(if polls.get() == 1 { 0 } else { MAX_GAP })
        };
        assert!(wait_for_store(MAX_GAP, latest).await);
    }

    #[tokio::test(start_paused = true)]
    async fn accepts_the_store_on_the_last_poll() {
        let start = Instant::now();
        let latest = || Some(if start.elapsed() < MAX_WAIT { 5 } else { 10 });
        assert!(wait_for_store(10, latest).await);
        assert_eq!(start.elapsed(), MAX_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn gives_up_after_max_wait() {
        let start = Instant::now();
        assert!(!wait_for_store(10, || Some(5)).await);
        let elapsed = start.elapsed();
        assert!(elapsed >= MAX_WAIT && elapsed < MAX_WAIT + POLL_INTERVAL, "{elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn does_not_wait_when_far_behind_or_unreadable() {
        let start = Instant::now();
        assert!(!wait_for_store(MAX_GAP + 1, || Some(0)).await);
        assert!(!wait_for_store(10, || None).await);
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    /// Canonical headers `0..=5`, plus a second header at height 3. Returns the provider and the
    /// hash of the height-3 header it does not treat as canonical.
    fn chain() -> (MockEthProvider, B256) {
        let provider = MockEthProvider::default();
        for number in 0..=5 {
            let header = Header { number, ..Default::default() };
            provider.add_header(B256::with_last_byte(number as u8), header);
        }
        provider.add_header(B256::repeat_byte(0xff), Header { number: 3, ..Default::default() });
        let canonical = provider.block_hash(3).unwrap().unwrap();
        let side = if canonical == B256::repeat_byte(0xff) {
            B256::with_last_byte(3)
        } else {
            B256::repeat_byte(0xff)
        };
        (provider, side)
    }

    #[test]
    fn pins_tags_to_the_resolved_number() {
        let (provider, _) = chain();
        assert_eq!(canonical_block(&provider, BlockId::latest()), Some((BlockId::number(5), 5)));
        assert_eq!(canonical_block(&provider, BlockId::earliest()), Some((BlockId::number(0), 0)));
        assert_eq!(canonical_block(&provider, BlockId::number(2)), Some((BlockId::number(2), 2)));
    }

    #[test]
    fn keeps_canonical_hashes() {
        let (provider, _) = chain();
        let hash = BlockId::hash(provider.block_hash(4).unwrap().unwrap());
        assert_eq!(canonical_block(&provider, hash), Some((hash, 4)));
    }

    #[test]
    fn rejects_pending_unknown_and_non_canonical_blocks() {
        let (provider, side) = chain();
        provider.set_pending_block_num_hash(Some(BlockNumHash::new(5, B256::with_last_byte(5))));
        assert_eq!(canonical_block(&provider, BlockId::pending()), None);
        assert_eq!(canonical_block(&provider, BlockId::number(6)), None);
        assert_eq!(canonical_block(&provider, BlockId::hash(B256::repeat_byte(0xee))), None);
        assert_eq!(canonical_block(&provider, BlockId::hash(side)), None);
    }
}
