#!/bin/bash
set -eo pipefail

source shared.sh

# eth_getProof at `latest` on a proofs-history node (celo-kona#346). The store trails the head
# until it flushes (every 5 blocks, or after 10 s idle), so the request must wait for it rather
# than fail with "no state found". The dev node mines on demand, so after this tx the store
# reaches the new head only through the idle flush.
cast send --private-key "$ACC_PRIVKEY" "$ZERO_ADDRESS" --value 1 >/dev/null
head=$(cast block-number)
store_latest=$(cast rpc debug_proofsSyncStatus | jq -r '.latest')
echo "head=$head proofs store latest=$store_latest"
if [ "$store_latest" -ge "$head" ]; then
    echo "WARN: store already at head; this run does not exercise the wait"
fi

proof=$(cast rpc eth_getProof "$ACC_ADDR" '[]' latest)
balance=$(echo "$proof" | jq -r '.balance')
if [ "$(cast to-dec "$balance")" != "$(cast balance "$ACC_ADDR" --block "$head")" ]; then
    echo "FAIL: eth_getProof balance $balance does not match block $head: $proof"
    exit 1
fi

echo "PASS: eth_getProof at latest waits for the proofs store"
