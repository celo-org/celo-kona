//! CIP-64 transactions in span batches.

use alloc::vec::Vec;
use alloy_eips::eip2930::AccessList;
use alloy_primitives::TxKind;
use alloy_rlp::{Decodable, Encodable, Header};
use celo_alloy_consensus::CeloTxType;
use kona_protocol::{SpanBatchError, SpanBatchTxDecoder, SpanBatchTxFields, SpanDecodingError};

/// CIP-64 transaction decoder for Kona's channel reader.
pub const CIP64_SPAN_TX_DECODER: SpanBatchTxDecoder =
    SpanBatchTxDecoder { tx_type: CeloTxType::Cip64 as u8, decode: decode_cip64 };

const INVALID_DATA: SpanBatchError =
    SpanBatchError::Decoding(SpanDecodingError::InvalidTransactionData);

fn decode_cip64(mut data: &[u8], fields: SpanBatchTxFields) -> Result<Vec<u8>, SpanBatchError> {
    // Match op-node's spanBatchCeloDynamicFeeTxV2Data field order.
    let mut list = Header::decode_bytes(&mut data, true).map_err(|_| INVALID_DATA)?;
    let value = decode_integer(&mut list)?;
    let tip_cap = decode_integer(&mut list)?;
    let fee_cap = decode_integer(&mut list)?;
    let input = Header::decode_bytes(&mut list, false).map_err(|_| INVALID_DATA)?;
    let access_list = AccessList::decode(&mut list).map_err(|_| INVALID_DATA)?;
    let fee_currency = Header::decode_bytes(&mut list, false).map_err(|_| INVALID_DATA)?;
    if !data.is_empty() || !list.is_empty() || !matches!(fee_currency.len(), 0 | 20) {
        return Err(INVALID_DATA);
    }

    // The span omits these shared fields from the CIP-64 list. Restore the signed wire envelope.
    let mut payload = Vec::new();
    fields.chain_id.encode(&mut payload);
    fields.nonce.encode(&mut payload);
    tip_cap.encode(&mut payload);
    fee_cap.encode(&mut payload);
    fields.gas.encode(&mut payload);
    TxKind::from(fields.to).encode(&mut payload);
    value.encode(&mut payload);
    input.encode(&mut payload);
    access_list.encode(&mut payload);
    fee_currency.encode(&mut payload);
    fields.signature.write_rlp_vrs(&mut payload, fields.signature.v());

    let header = Header { list: true, payload_length: payload.len() };
    let mut tx = Vec::with_capacity(1 + header.length() + payload.len());
    tx.push(CeloTxType::Cip64 as u8);
    header.encode(&mut tx);
    tx.extend_from_slice(&payload);
    Ok(tx)
}

fn decode_integer<'a>(data: &mut &'a [u8]) -> Result<&'a [u8], SpanBatchError> {
    // Go uses big.Int for these fields. Preserve their width through derivation and leave
    // the execution-level bounds to the same path used for singular batches.
    let value = Header::decode_bytes(data, false).map_err(|_| INVALID_DATA)?;
    if value.first() == Some(&0) {
        return Err(INVALID_DATA);
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::{Signature, U256, hex};

    #[test]
    fn rejects_malformed_cip64_span_data() {
        let fields = SpanBatchTxFields {
            chain_id: 42_220,
            nonce: 0,
            gas: 21_000,
            to: None,
            signature: Signature::new(U256::ONE, U256::ONE, false),
        };
        assert!(decode_cip64(&hex!("c680010280c080"), fields).is_ok());

        let cases: [(&str, &[u8]); 4] = [
            ("leading zero in an integer", &hex!("c8820001010280c080")),
            ("invalid fee currency length", &hex!("c680010280c001")),
            ("extra item inside the list", &hex!("c780010280c08080")),
            ("trailing data after the list", &hex!("c680010280c08080")),
        ];
        for (case, data) in cases {
            assert_eq!(decode_cip64(data, fields), Err(INVALID_DATA), "{case}");
        }
    }
}
