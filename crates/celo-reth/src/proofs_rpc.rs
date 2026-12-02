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
use reth_storage_api::{BlockHashReader, BlockIdReader};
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

    /// Resolves `block_id` to the number of an existing canonical block, or `None` for `pending`,
    /// unknown blocks and non-canonical hashes.
    fn canonical_block_number(&self, block_id: BlockId) -> Option<u64> {
        if matches!(block_id, BlockId::Number(BlockNumberOrTag::Pending)) {
            return None;
        }
        let provider = self.eth_api.provider();
        let number = provider.block_number_for_id(block_id).ok()??;
        let canonical_hash = provider.block_hash(number).ok()??;
        match block_id {
            BlockId::Hash(hash) if hash.block_hash != canonical_hash => None,
            _ => Some(number),
        }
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
        if let Some(number) = self.canonical_block_number(block_id) {
            block_id = pin_block_id(block_id, number);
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

/// Replaces a tag with the number it resolved to; hashes and numbers are kept.
const fn pin_block_id(block_id: BlockId, number: u64) -> BlockId {
    match block_id {
        BlockId::Hash(_) => block_id,
        BlockId::Number(_) => BlockId::number(number),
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
    use alloy_primitives::B256;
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

    #[test]
    fn pins_tags_to_the_resolved_number() {
        assert_eq!(pin_block_id(BlockId::latest(), 7), BlockId::number(7));
        assert_eq!(pin_block_id(BlockId::safe(), 7), BlockId::number(7));
        assert_eq!(pin_block_id(BlockId::number(7), 7), BlockId::number(7));
        let hash = BlockId::hash(B256::repeat_byte(1));
        assert_eq!(pin_block_id(hash, 7), hash);
    }
}
