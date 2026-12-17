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

### Initial setup

The program only runs on regtest for now. It needs a Bitcoin Core 29+ node with `-txindex`, an
Electrum indexer and an RGB proxy: `./regtest.sh start` runs all three, at the addresses
`settings.example.toml` uses.

It has two wallets:
- the **pool**, whose BTC pays each package's fee;
- the **RGB wallet**, where the asset payments arrive. It needs a little BTC too, for the UTXOs that
  receive them.

Both are hot wallets: the program keeps their keys in the data directory, since it signs TXs on its
own, without asking you. Send them only the BTC they need.

1. Copy the settings with `cp settings.example.toml settings.toml`, and adjust them as desired.
2. Start it once: `cargo run -- settings.toml`. The first start makes new keys, in a file called
   `mnemonic` in the data directory: back it up. It then prints the address of each wallet. It
   keeps running after that: stop it once you have the addresses.
3. Fund both wallets:
    - Pool: about `coins` × `coin_sats`, both set in the `[pool]` section of `settings.toml`
      (100,000 sats with the example settings), plus a little for the TX that splits it, in one
      amount. The program splits it into coins of `coin_sats`, but only while fewer than half of
      `coins` are that large: two large deposits with `coins = 4` would never be split.
    - RGB wallet: about `rgb_utxos` × 1,000 sats, plus a fee (`rgb_utxos` is set in
      `settings.toml`, 5 in the example). At each start the program makes the UTXOs its invoices
      need, if some are missing, and warns if it can't.

   On the regtest stack, `./regtest.sh fund <address> <btc>` sends BTC to an address and mines a
   block, e.g. `./regtest.sh fund <pool address> 0.0011` and `./regtest.sh fund <RGB wallet address>
   0.0001`.
4. Add the assets to accept to `settings.toml`, each with its `asset_id` and a file holding its
   contract. A wallet that has the asset can export that file (rgb-lib's `export_contract`). Only
   NIA assets are supported.

### Running the program

```sh
cargo run -- settings.toml
```

It loads the assets and makes the RGB wallet's UTXOs only when it starts: start it again after
funding it or changing `settings.toml`. It serves the API at the `listen` address. Until the pool
has a confirmed coin large enough, each pass logs `accepting no quotes:` with the reason,
`server.info` shows `accepting_quotes: false`, and `quote.create` fails with `-1100`.

After funding, quotes need two blocks: one for the deposit, then one for the TX that splits it,
since only coins from a confirmed split are used. On regtest nothing mines on its own: once the
program has started and logged `splitting the pool's coins`, run `./regtest.sh mine`. That block
also confirms the RGB wallet's new UTXOs.

The assets it earns stay in the RGB wallet: there is no command to send them out yet.

The data directory holds the keys and the RGB wallet. They belong together: back up all of it, and
never start from an old copy. The other settings are explained in `settings.example.toml`.

### The pool's coins

Each child spends a confirmed coin of its own. A version 3 child may have only one unconfirmed
parent, the sender's TX, so it can't spend the change of another child before that confirms. One
coin therefore funds one transfer per block, and `coins` is how many transfers can be funded in the
same block.

The program looks after the coins:
- Every 10 minutes, or sooner once it runs out, it counts the free coins of at least `coin_sats`.
  If fewer than half of `coins` are, it splits its largest coin into the missing ones, in one TX of
  about 80 vB plus 31 vB per coin. Every other free coin below `coin_sats` goes into that TX too,
  and can't fund a transfer until it confirms.
- A child sends its change back to the pool. Once that confirms, it can fund another transfer if
  it is large enough. But it is always below `coin_sats`, so it doesn't count towards `coins`, and
  after about half of `coins` transfers the next split takes it in.

To choose the settings in `[pool]`:
- `coin_sats` must fund the largest TX (`max_parent_vsize`) at `max_fee_rate`. The program refuses
  less, and says how much is needed. Larger coins leave change that can fund more transfers, but
  more BTC sits idle.
- More coins serve more transfers at the same time, and take more BTC: about `coins` × `coin_sats`,
  plus some to split from later.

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
