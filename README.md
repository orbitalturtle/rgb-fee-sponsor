# rgb-fee-sponsor

Pays the Bitcoin fee of zero-fee RGB sends and is paid back in the asset, inside the same
transaction. This is a proof of concept that runs on regtest: it quotes fees over an API, pays for
the sends from a pool of BTC coins, and raises the fee when the market rises.

The sender's wallet adds the Fee Sponsor's invoice as a second recipient and sends with
`fee_rate = 0`: a version 3 parent with a P2A output (rgb-lib PR #8, for RGB-Tools/rgb-lib#136).
rgb-lib NACKs an underpaying transfer before the ACK. Once every recipient ACKs, the proxy
releases the parent; the Fee Sponsor checks it, then submits it with a child that spends the P2A
output and a pool UTXO and pays for both.

| Module | Role |
| --- | --- |
| `pricing` | Package price: (parent + child vsize) × fee rate, plus any top-up, in the asset |
| `validator` | Checks on the released parent before any BTC is spent (pure) |
| `fee_wallet` | The RGB wallet: per-quote AtLeast invoices, refresh, released parent |
| `pool` | Confirmed BTC UTXOs that fund children, split from larger ones ahead of time |
| `child` | Builds and signs the v3 child |
| `rpc` | Client of a Bitcoin Core 29+ node with `-txindex`: `gettxout`, `submitpackage`, `scantxoutset` |
| `sponsor` | The loop: quote → check → fund and submit → confirmed → settled |
| `service` | Runs the loop on its own thread and answers requests from what it last published |
| `api` | The JSON-RPC methods of the spec |
| `client` | The wallet side (what rgb-sdk-core and rgb-node-api will do) |

## Try it on regtest

Needs Rust 1.94 and Docker. The stack uses ports 28443, 60001 and 3100, and the API port 3200.

```sh
./regtest.sh start
cargo run --example regtest
```

This starts the Fee Sponsor and its API with a test asset, then does one sponsored send through it and
prints each state of the transfer, up to `settled`. It keeps serving until Ctrl-C, and prints a
ready-made `curl` command for each request below. Nothing is kept between runs. Afterwards, stop the
stack with `./regtest.sh stop`.

### Running the program

The example starts from scratch each time. The program keeps its wallets and open transfers, so it can
be stopped and started again at any time. It also only runs on regtest for now:

```sh
cp settings.example.toml settings.toml
cargo run -- settings.toml
```

The first start makes new keys, in a file called `mnemonic` in the data directory, and prints two
addresses. Send BTC to both and add the assets to accept to `settings.toml`, then start it again: it
makes the RGB wallet's UTXOs at each start, if some are missing. The other settings are explained in
the file.

The data directory holds the keys and the RGB wallet. They belong together: back up all of it, and
never start from an old copy. Open transfers aren't kept over a restart yet.

### Using the API

Requests are JSON-RPC 2.0 over HTTP `POST`, all to `/json-rpc`. Numbers are sent as strings.

```sh
curl -s http://127.0.0.1:3200/json-rpc -H 'Content-Type: application/json' \
  -d '{"jsonrpc": "2.0", "id": 1, "method": "server.info"}'
```

| Method | Params | Returns |
| --- | --- | --- |
| `server.info` | | Version, network, the times to plan with, the proof of work quotes need now, and whether new quotes are accepted |
| `asset.list` | | Assets accepted as payment, with their prices, what is needed to estimate a fee, and the top-up terms |
| `quote.create` | `asset_id`, `vsize`, `client_ref`, `pow_timestamp`, `pow_nonce`, optional `topup_sats` and `topup_address` | The fee in the asset and the invoice to pay it to; a repeated `client_ref` gets the same quote |
| `quote.cancel` | `quote_id` | Gives back a quote before it is paid, which frees its UTXO slot |
| `transfer.status` | `quote_id` | State, whether the signed parent was released, TXIDs (top-up included), fee rate and confirmations |
| `transfer.notify` | `quote_id` | `true`. Makes the Fee Sponsor check for the payment at once |

To pay for a quote, a wallet adds its invoice as one more recipient of the send and sends with fee
rate 0. That needs rgb-lib with zero-fee sends, so `curl` alone can't do it: the example shows each
step.

## Tests

With the stack running:

```sh
cargo test
```

`cargo test -- --ignored` runs the two expiry tests, which take over 5 minutes each: rgb-lib waits
that long before it lets go of an expired invoice, and allows no shorter expiry for a send.

## Next steps

Not yet: persistence, market fee rate and asset price.

Before the API can face the internet:

- It has no keys and no limits per wallet (an open question in the spec). Each quote takes a UTXO
  slot until it expires, so a few dozen requests can use them all up.
- A sender's proxy that accepts connections but never answers holds up each pass for up to 2 minutes,
  and all quotes with it: rgb-lib refreshes one transfer after another.
- The fees received stay on the RGB wallet's UTXOs and fill them up. Once no slot is left, quotes
  fail until the next start, which creates more UTXOs. The service will have to do that itself.
- It needs a reverse proxy for TLS, timeouts on slow connections and, for wallets in a browser, CORS
  headers.
- Listing the pool's coins reads the node's whole UTXO set, every 10 minutes and sometimes when the
  pool runs out of coins. On mainnet that can take minutes, and quote requests fail meanwhile.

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

- Replace 1,000 vB, a starting guess, with a limit based on real transfer sizes, from a testnet
  pilot.
