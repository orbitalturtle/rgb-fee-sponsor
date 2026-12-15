# rgb-fee-sponsor

Pays the Bitcoin fee of zero-fee RGB sends and is paid back in the asset, inside the same
transaction. PoC of build-plan step 1 (core loop on regtest) of the Fee Sponsor design.

The sender's wallet adds the Fee Sponsor's invoice as a second recipient and sends with
`fee_rate = 0`: a version 3 parent with a P2A output (rgb-lib PR #8, for RGB-Tools/rgb-lib#136).
rgb-lib NACKs an underpaying transfer before the ACK. Once every recipient ACKs, the proxy
releases the parent; the Fee Sponsor checks it, then submits it with a child that spends the P2A
output and a pool UTXO and pays for both.

| Module | Role |
| --- | --- |
| `pricing` | Package price: (parent + child vsize) × fee rate, in the asset |
| `validator` | Checks on the released parent before any BTC is spent (pure) |
| `fee_wallet` | The RGB wallet: per-quote AtLeast invoices, refresh, released parent |
| `pool` | Confirmed BTC UTXOs that fund children |
| `child` | Builds and signs the v3 child |
| `rpc` | Client of a Bitcoin Core 29+ node with `-txindex`: `gettxout`, `submitpackage`, `scantxoutset` |
| `sponsor` | The loop: quote → check → fund and submit → confirmed → settled |
| `client` | The wallet side (what rgb-sdk-core and rgb-node-api will do) |

Not yet (later build-plan steps): fee bumping, the broadcast deadline, eviction resubmit, pool
fan-out, HTTP API, persistence, market fee rate and asset price.

Still to do for quotes nobody pays:

- Step 2, deadline handling: expire them (rgb-lib's `fail_transfers`), which also frees their UTXO
  slots. Until then they stay `Quoted`.

Still to do after submitting:

- Step 2, broadcast deadline: if the package confirms only after rgb-lib's deadline, the RGB wallet
  has already failed the transfer. The Fee Sponsor then paid the Bitcoin fee but its wallet doesn't
  show the asset, and the quote stays `Confirmed`.

Still to do for the checks on the parent:

- Step 2: an unconfirmed input makes the quote `Unpaid` for good, even if it confirms a moment later.
  Wait for it until the quote expires instead.
- Step 2: if somebody else broadcasts the parent with a child of their own, the quote also ends as
  `Unpaid`, although the Fee Sponsor gets its asset. Follow the parent instead.

Parent size limit (`max_parent_vsize`, 1,000 vB in the tests), still to do:

- Step 2, funding pool: derive the limit from the pool's UTXO sizes and the fee rate, and check
  that a large enough UTXO is free before quoting.
- Step 6, testnet pilot: replace 1,000 vB, a starting guess, with a limit based on real transfer
  sizes.

## Tests

Needs Rust 1.94 and Docker. The stack uses ports 28443, 60001 and 3100.

```sh
./regtest.sh start
cargo test
./regtest.sh stop
```
