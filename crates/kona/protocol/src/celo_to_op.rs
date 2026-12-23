use alloc::vec::Vec;
use alloy_consensus::BlockBody;
use celo_alloy_consensus::{CeloBlock, CeloTxEnvelope};
use op_alloy_consensus::{OpBlock, OpTxEnvelope};
use tracing::debug;

/// Converts a [`CeloBlock`] to an [`OpBlock`], dropping CIP-64 transactions.
///
/// System-config derivation can use this conversion because it reads only the header and
/// the L1-info deposit at `transactions[0]`. Use the original [`CeloBlock`] for checks that
/// need the full transaction list, such as span-batch overlap validation.
pub fn convert_celo_block_to_op_block(celo_block: CeloBlock) -> OpBlock {
    OpBlock {
        header: celo_block.header,
        body: BlockBody {
            transactions: convert_celo_txs_to_op_txs(celo_block.body.transactions),
            ommers: celo_block.body.ommers,
            withdrawals: celo_block.body.withdrawals,
        },
    }
}

/// Converts a vector of CeloTxEnvelope to a vector of OpTxEnvelope.
///
/// This function processes a collection of Celo transactions and converts them
/// to Optimism transactions.
/// NOTE: TxCip64 transactions are filtered out as they are not supported in Optimism
pub fn convert_celo_txs_to_op_txs(celo_txs: Vec<CeloTxEnvelope>) -> Vec<OpTxEnvelope> {
    celo_txs
        .into_iter()
        .enumerate()
        .filter_map(|(index, celo_tx)| match celo_tx {
            CeloTxEnvelope::Legacy(tx) => Some(OpTxEnvelope::Legacy(tx)),
            CeloTxEnvelope::Eip2930(tx) => Some(OpTxEnvelope::Eip2930(tx)),
            CeloTxEnvelope::Eip1559(tx) => Some(OpTxEnvelope::Eip1559(tx)),
            CeloTxEnvelope::Eip7702(tx) => Some(OpTxEnvelope::Eip7702(tx)),
            CeloTxEnvelope::Deposit(tx) => Some(OpTxEnvelope::Deposit(tx)),
            // TxCip64 is Celo-specific and not supported in OpTxEnvelope, so ignore it
            CeloTxEnvelope::Cip64(_) => {
                debug!(
                    target: "convert_celo_txs_to_op_txs",
                    "Dropping CIP-64 transaction at index {} (not supported in OpTxEnvelope)",
                    index
                );
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_consensus::{Signed, TxLegacy};
    use alloy_primitives::{B256, Signature, U256};
    use celo_alloy_consensus::TxCip64;

    fn dummy_sig() -> Signature {
        Signature::new(U256::ONE, U256::ONE, false)
    }

    fn cip64_envelope() -> CeloTxEnvelope {
        CeloTxEnvelope::Cip64(Signed::new_unchecked(TxCip64::default(), dummy_sig(), B256::ZERO))
    }

    #[test]
    fn block_conversion_keeps_non_cip64_txs() {
        let legacy = Signed::new_unchecked(TxLegacy::default(), dummy_sig(), B256::ZERO);
        let mut block = CeloBlock::default();
        block.body.transactions.extend([cip64_envelope(), CeloTxEnvelope::Legacy(legacy.clone())]);
        let op_block = convert_celo_block_to_op_block(block);
        assert_eq!(op_block.body.transactions, [OpTxEnvelope::Legacy(legacy)]);
    }
}
