# rgb-fee-sponsor

Pays the Bitcoin fee of zero-fee RGB sends and is paid back in the asset, inside the same
transaction. This is a proof of concept that runs on regtest: it quotes fees over an API, pays for
the sends from a pool of BTC coins, and raises the fee when the market rises.

**Not ready to face the internet: regtest only.**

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

The example starts from scratch each time. The program only runs on regtest for now:

```sh
cp settings.example.toml settings.toml
cargo run -- settings.toml
```

The first start makes new keys, in a file called `mnemonic` in the data directory, and prints two
addresses. Send BTC to both and add the assets to accept to `settings.toml`, then start it again: it
makes the RGB wallet's UTXOs at each start, if some are missing. The other settings are explained in
the file.

The data directory holds the keys and the RGB wallet. They belong together: back up all of it, and
never start from an old copy.

### Using the API

Requests are JSON-RPC 2.0 over HTTP `POST`, all to `/json-rpc`. Numbers are sent as strings.

```sh
curl -s http://127.0.0.1:3200/json-rpc -H 'Content-Type: application/json' \
  -d '{"jsonrpc": "2.0", "id": 1, "method": "server.info"}'
```

| Method | Params | Returns |
| --- | --- | --- |
| `server.info` | | Version, network, the times to plan with, and whether new quotes are accepted |
| `asset.list` | | Assets accepted as payment, with their prices and what is needed to estimate a fee |
| `quote.create` | `asset_id`, `vsize` | The fee in the asset and the invoice to pay it to |
| `transfer.status` | `quote_id` | State, whether the signed parent was released, TXIDs, fee rate and confirmations |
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
