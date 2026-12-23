# scruple-pool

a scruple mining pool that merge-mines sidechains and votes on their drivechain slots. 

## sharing merge-mining profits

What merge-mined blocks earn is shared with the miners in the sidechain's own coins:

1. The pool has an account on each slot's sidechain, which the slot's payout script makes from a seed derived from the one of `--wallet` (so the wallet's words recover them all). The "payouts" tab of the admin page shows them. The sidechain's node must credit its fees there: `--pool-account <pool account of the slot>`.
2. With each aux block the pool records how its PPLNS window was split. When the account's balance grows, the new coins are credited to miners by the splits of the blocks the sidechain accepted since the last time. The pool fee (`fee_bps`) is credited to the wallet's first address, as if it were a miner. Use these accounts for nothing else: any coin that shows up in them is shared.
3. Miners with a registered account who are owed at least `min_sidechain_payout_grains` are paid every `payout_interval_secs`. The others' coins wait for them.

### the payout script

Each sidechain has its own kind of keys and accounts and its own way to be talked to, and the pool knows nothing about any of it. A script per slot does: an executable at `<data-dir>/sidechain-payouts/<slot>`. A slot without one shares nothing. It is called as

- `<script> account`: print the pool's account. The sidechain's node may not be running yet;
- `<script> balance`: print how much the account can spend, leaving out what it is already sending, as an integer in the chain's smallest unit;
- `<script> check <account>`: exit with 0 if a miner can be paid at this account;
- `<script> pay <account> <amount>`: pay. Exit with 0 if it was sent, with 10 if it certainly wasn't (the miner is owed it again), and with anything else if it can't tell. Then the payment is left as "unknown" for the admin to settle by hand, as it also is after 60 seconds or if the pool dies meanwhile.

The environment has `SIDECHAIN_SEED` (32 bytes in hex, always the same for a slot, to make the pool's keys from in whatever way the chain needs), `SIDECHAIN_SLOT` and `SIDECHAIN_CHAIN_ID` (empty for `account`). What transfers cost comes out of the income shared next.

`scripts/payout-sidechain-core.sh` is the script for chains made with `sidechain-core`, and an example to write others from.

### registering an account

Miners, after their first share (chain ids are at `/api/v1/sidechains`):

```
scruple-pool sign-account --wallet wallet.json --address <address mined to> --chain-id <chain id> --account <sidechain account> \
  | curl --json @- http://pool:8334/api/v1/miner/<address mined to>/sidechain
```

The signature is by the address's key, so multisig addresses can't register. `/api/v1/miner/<address>` shows what is pending and paid on each sidechain.
