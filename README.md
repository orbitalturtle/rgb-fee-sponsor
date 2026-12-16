# rgb-fee-sponsor

Pays the Bitcoin fee of zero-fee RGB sends and is paid back in the asset, inside the same
transaction. PoC of build-plan steps 1 and 2 (core loop on regtest, funding pool and
fee raises) of the Fee Sponsor design.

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
| `pool` | Confirmed BTC UTXOs that fund children, split from larger ones ahead of time |
| `child` | Builds and signs the v3 child |
| `rpc` | Client of a Bitcoin Core 29+ node with `-txindex`: `gettxout`, `submitpackage`, `scantxoutset` |
| `sponsor` | The loop: quote → check → fund and submit → confirmed → settled |
| `client` | The wallet side (what rgb-sdk-core and rgb-node-api will do) |

Not yet (later build-plan steps): HTTP API, persistence, market fee rate and asset price.

Still to do after submitting:

- If the package is submitted in time but confirms only after rgb-lib's deadline (at least 48 hours
  after the quote), the RGB wallet has already failed the transfer. The Fee Sponsor then paid the
  Bitcoin fee but its wallet doesn't show the asset, and the quote stays `Confirmed`.
- If nodes drop a package and it's too late to submit it again, the quote stays `Submitted` and its
  coin reserved until a restart.
- A transfer is done after one confirmation and not followed any more, so a reorg goes unnoticed.
- A fee is only raised as far as the coin in use can pay. The pool's `coin_value` should therefore
  cover the largest parent at `max_fee_rate`.

Parent size limit (`max_parent_vsize`, 1,000 vB in the tests), still to do:

- Step 6, testnet pilot: replace 1,000 vB, a starting guess, with a limit based on real transfer
  sizes.

## Tests

Needs Rust 1.94 and Docker. The stack uses ports 28443, 60001 and 3100.

```sh
./regtest.sh start
cargo test
./regtest.sh stop
```

`cargo test -- --ignored` runs the expiry test, which takes over 5 minutes: rgb-lib waits that long
after an invoice expires before it lets go of it.
