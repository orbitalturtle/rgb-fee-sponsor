# Fee Sponsor protocol

DRAFT. Protocol version `0.1`.

The Fee Sponsor pays the Bitcoin fee of an RGB transfer and is paid back in an
RGB asset, inside the same transaction. This document defines how a sender's wallet
and a Fee Sponsor talk to each other.

The goal is to make sending RGB assets as easy as possible. Every RGB transfer
needs a Bitcoin transaction, and normally the sender pays its fee in bitcoin.
Users who only want to hold and send an asset shouldn't have to obtain bitcoin
just to pay that fee.

The protocol uses a [JSON-RPC 2.0] interface over HTTPS and follows the
conventions of the [RGB proxy protocol], version 1.0.

**Versions.** `protocol_version` is `MAJOR.MINOR`. A minor version only adds
optional fields, methods or error codes, so wallets must ignore result fields
they don't know. A major version may break compatibility. While the major
version is `0`, any change may break it. A wallet calls
[`server.info`](#serverinfo) before quoting, and doesn't use a Fee Sponsor whose
`protocol_version` it doesn't support.

**Discovery.** This version has no way to discover Fee Sponsors. The wallet is
configured with the endpoint URL. It must check `network` in `server.info`
before quoting.

## Overview

The protocol has three parties:
- the **sender**, whose wallet sends an RGB asset without paying a Bitcoin fee.
  It pays in the asset instead, so the user doesn't need to obtain bitcoin for
  fees. It adds the Fee Sponsor as one more recipient of its transfer. One
  transaction pays both, so the Fee Sponsor is paid only if the recipient is
- the **Fee Sponsor**, which helps the user by paying the Bitcoin fee for them,
  in exchange for a small amount of an RGB asset that it accepts, which can be
  the one they are sending or another. It quotes that amount up front and checks
  that it is paid before paying the Bitcoin fee. It can also send the sender
  some sats, a [top-up](#top-up), priced into the same fee
- the **recipient**, which takes part in the transfer but never talks to the
  Fee Sponsor. Its wallet must not treat a failed broadcast of the released TX
  as a failed transfer (see [Recipient](#recipient))

### Transfer flow

"RGB proxy" stands for the proxies of all the parties. The calls to it
(`ack.prepare`, `consignment.post`, `consignment.get`, `ack.post` and `ack.get`)
are methods of the [RGB proxy protocol], used as it defines them: this protocol
doesn't add or change any. Only the calls to the Fee Sponsor (`quote.create`,
`transfer.notify` and `transfer.status`) are defined here.

```mermaid
sequenceDiagram
    participant S as Sender
    participant F as Fee Sponsor
    participant P as RGB proxy
    participant R as Recipient

    R->>S: invoice (out of band)

    rect rgba(66, 135, 245, 0.12)
        S->>F: quote.create
        F-->>S: fee, invoice, limits
        Note over S: check the quote
    end

    rect rgba(245, 166, 35, 0.12)
        Note over S: build and sign<br/>a TX paying the<br/>recipient and the<br/>Fee Sponsor
        S->>P: ack.prepare (the signed TX,<br/>held until every ACK is in)
        S->>P: consignment.post, one per recipient
        S->>F: transfer.notify (optional)
    end

    rect rgba(155, 89, 182, 0.12)
        F->>P: consignment.get
        R->>P: consignment.get
        Note over F: check the payment
        Note over R: check the transfer
        F->>P: ack.post
        R->>P: ack.post
    end

    rect rgba(46, 204, 113, 0.12)
        Note over P: every ACK in,<br/>signed TX<br/>released
        F->>P: ack.post again
        P-->>F: signed TX
        Note over F: check the TX
        Note over F: submit it with a child<br/>that pays the Bitcoin fee
        opt Fee Sponsor offline
            Note over S,R: wait for it, or anyone with<br/>bitcoin submits the TX with<br/>their own child, before the deadline
        end
    end

    S->>P: ack.get, to check the ACKs
    S->>F: transfer.status
    F-->>S: state, TXIDs

    Note over S,R: wait for confirmations
```

The colors mark the four phases: get a quote (blue), send the transfer (orange),
check and accept it (purple), pay the Bitcoin fee (green). The child and the
released TX are explained in [Paying the Bitcoin fee](#paying-the-bitcoin-fee).

### What can go wrong

| what happens | TX released? | Fee Sponsor's state | what the sender does |
|---|---|---|---|
| the quote is cancelled, or nobody pays before it expires | no | `expired` | nothing to undo |
| the Fee Sponsor refuses the payment | no | `nacked` | fail the transfer |
| another recipient refuses, or doesn't ACK before the operation expires | no | `expired` | fail the transfer |
| the released TX fails the Fee Sponsor's checks | yes | `unpaid` | see [After the release](#after-the-release) |
| the Fee Sponsor doesn't submit the TX | yes | `released` | wait: the Fee Sponsor, or anyone with bitcoin, can still submit it before the deadline |
| the package is dropped, and it is too late to submit it again | yes | `expired` | see [After the release](#after-the-release) |
| a TX that spends one of the inputs confirms instead | yes | `unpaid` | fail the transfer once that TX confirms |
| somebody else's child gets the TX mined | yes | `confirmed` | nothing: the top-up comes [separately](#top-up) |
| a reorg takes the TX out of the chain | yes | back to `submitted`, or `unpaid` | keep waiting |

## Paying the Bitcoin fee

The sender's TX pays no fee. The Fee Sponsor attaches a second TX, the child,
that spends one of its outputs and pays for both:

1. The sender builds the transfer with fee rate 0. Its TX is version 3, and its
   last output is a P2A (pay-to-anchor), which anyone can spend. It usually holds 0
   sats, or the rest of the inputs if that is too little for a change output.
   Whoever pays the fee collects those sats with the child.
2. Once the signed TX is released, the Fee Sponsor builds and signs the child.
   It spends the P2A output and a confirmed coin of the Fee Sponsor's, and pays
   any top-up.
3. The Fee Sponsor submits both TXs together, as a package. The fee rate is set at
   this point, not when quoting.

The limits come from the relay rules for version 3 (TRUC) transactions:
- the sender's TX is at most 10,000 vB, and all its inputs are confirmed:
  otherwise it couldn't be relayed together with its child
- the child is version 3 too and at most 1,000 vB, and spends no other
  unconfirmed output: a version 3 TX can have only one unconfirmed ancestor,
  and that is already the sender's TX. Nodes refuse a package whose child
  spends an unconfirmed coin
- each TX can have only one unconfirmed child. A new one replaces the last only
  if it pays both a higher fee rate and a higher total fee. So a large child of
  somebody else's can keep out a smaller one at a much higher fee rate, and the
  Fee Sponsor may have to outbid it on total fee
- nodes only take the sender's TX together with a child, since it pays no fee

Anyone with the released TX can build such a child, e.g. a recipient with
bitcoin, under the same rules.
If the Fee Sponsor goes offline after the release, the transfer waits for it to
come back, or for anyone with bitcoin to submit the TX with their own child
before the broadcast deadline.

The protocol requires:
- [rgb-lib PR #8](https://github.com/orbitalturtle/rgb-lib/pull/8) in the sender's
  wallet, and in the recipients' wallets: they must save the released TX instead
  of broadcasting it alone (see [Recipient](#recipient))
- rgb-lib to treat a zero-fee TX as applied only once it confirms, not when it
  is in the mempool. The package can leave the mempool, and until the TX
  confirms the sender must still be able to cancel the transfer (see [After the
  release](#after-the-release))
- Bitcoin Core 29 or later on every node on the way to a miner, for a P2A of 0
  sats (ephemeral dust). Core 28 refuses a package with a 0 sat output as
  `dust`, and by default takes a P2A only from 240 sats: it is enough only if
  the P2A holds at least that. Nodes relay packages to each other only from Core
  28 on, and only one parent with one child at a time (1P1C). So the package
  reaches miners only through recent nodes, and the Fee Sponsor may need several
  nodes or direct access to miners

### Top-up

The sender needs no bitcoin for the fee, but it still needs some sats on its
UTXOs. A witness invoice asks it to create an output for the recipient, of at
least the dust limit (330 sats for P2TR), and with no fee those sats can only
come from its own inputs. So every witness payment moves sats to the recipient,
and a sender that never buys bitcoin runs out. Wallets can't avoid this: the
recipient chooses the invoice type. Sending to a blinded invoice takes no sats.

That is why a quote can include a top-up: the child also pays `topup_sats` to
`topup_address`, and the sender pays for it in the asset, with the fee. The sats
arrive with this transfer and fund the next ones:
- the address must be one whose coins the wallet uses for RGB transfers, e.g. a
  new address of rgb-lib's colored wallet
- they can only be spent once the child confirms, since a transfer spends only
  confirmed inputs. So the wallet must ask before it runs out (see
  [Top-ups](#top-ups))
- if a TX is replaced to raise the fee, the new child pays the same top-up
- if somebody else's child gets the TX mined, the Fee Sponsor sends the top-up in
  a separate TX
- the sender trusts the Fee Sponsor to send it: see [Security
  notes](#security-notes)

## Transfer states

```mermaid
flowchart TD
    subgraph before [Before broadcast]
        quoted --> received
        received --> acked
        acked --> released
    end

    released --> submitted
    acked -->|submitted early,<br/>e.g. by the sender| submitted
    submitted --> confirmed
    confirmed --> settled

    received -->|payment refused| nacked
    before -.->|out of time, cancelled, or<br/>another recipient refused| expired
    released -->|TX failed a check| unpaid
    submitted -->|inputs spent elsewhere| unpaid
    submitted -->|dropped, too late<br/>to submit again| expired
    confirmed -->|reorg| submitted
    confirmed -->|reorg, inputs<br/>spent elsewhere| unpaid

    classDef quote fill:#4287f51f,stroke:#4287f5
    classDef send fill:#f5a6231f,stroke:#f5a623
    classDef check fill:#9b59b61f,stroke:#9b59b6
    classDef pay fill:#2ecc711f,stroke:#2ecc71
    classDef done fill:#2ecc711f,stroke:#2ecc71,stroke-width:4px
    classDef failed fill:#e74c3c1f,stroke:#e74c3c,stroke-width:4px

    class quoted quote
    class received send
    class acked check
    class released,submitted,confirmed pay
    class settled done
    class nacked,unpaid,expired failed
    style before fill:none,stroke:#999,stroke-dasharray:4
```

Each color is the phase of the [transfer flow](#transfer-flow) that leads to the
state. Thick borders mark final states: `settled` is the successful one, and the
red ones are failures. Any state in the dashed box can expire.

| state | meaning |
|-------|---------|
| `quoted` | waiting for the payment |
| `received` | consignment received, not yet checked |
| `acked` | payment accepted, waiting for the other recipients |
| `nacked` | payment refused, e.g. too low or of another asset. Final |
| `released` | signed TX received, not yet broadcast |
| `unpaid` | the signed TX failed a check, or its inputs were spent elsewhere, so its Bitcoin fee was not paid. Final |
| `submitted` | TX broadcast with a child that pays the Bitcoin fee. The fee is only paid once the TX confirms |
| `confirmed` | TX in a block. A reorg takes it back to `submitted`, or to `unpaid` if a TX that spends one of its inputs confirms instead |
| `settled` | `settle_confirmations` confirmations, enough for the Fee Sponsor's wallet. It doesn't follow deeper reorgs. Final |
| `expired` | nothing was broadcast in time, the quote was cancelled, another recipient refused, or the package was dropped and it was too late to submit it again. Final |

The states are the Fee Sponsor's view of the transfer. If another recipient
refuses, the transfer stays `acked` until the operation expires: the proxy doesn't
tell the Fee Sponsor earlier. The sender holds the signed TX from the start, so
it can submit it before the release, with a child of its own: the transfer then
goes from `acked` to `submitted`. After `expired` or `unpaid` the TX may still
be out there: see [After the release](#after-the-release).

## What each party does

### Sender

The sender:
1. builds the transfer without signing or saving it (a dry run) to find its
   size. It should include a payment of the fee asset to a placeholder
   recipient, since that can add an input, or an output with a witness invoice.
   The payment should be at least the fee it will be quoted, so that the dry run
   picks every input the real transfer needs: e.g. the asset's `max_fee_amount`
   from [`asset.list`](#assetlist), plus the cost of any top-up it will ask for.
   rgb-lib needs a real invoice there even in a dry run: a made-up recipient ID
   fails with `InvoiceNotReserved`, and a missing transport endpoint with
   `InvalidTransportEndpoints`. The wallet should use a witness invoice of its
   own, which gives an upper limit for either `invoice_type`. A blinded one
   would lock its UTXO, which rgb-lib then won't spend, so the dry run could
   pick other inputs than the real transfer. Creating the invoice leaves a
   pending receive in the wallet, so it should fail that invoice after the dry
   run. `vsize` must be an upper limit for the signed TX: for P2WPKH and P2TR
   key path inputs, the unsigned size plus 1, plus 28 per input
2. can estimate the fee with [`asset.list`](#assetlist), then calls
   [`quote.create`](#quotecreate) with a [proof of work](#proof-of-work), and
   with a [top-up](#top-ups) if it needs one, which is then required
3. checks the quote against its request: the same `asset_id` and
   `topup_sats`, and a `max_vsize` of at least the `vsize` it sent. A Fee
   Sponsor that ignores the top-up would otherwise pass unnoticed. Then it
   checks that the invoice matches the quote: same recipient ID as `quote_id`,
   same asset, amount and expiration, and of `invoice_type`. It must not pay an
   invoice or use a quote that differs
4. shows the user the fee and when the quote expires, and asks for approval. If
   the fee includes a top-up, it must say so and show roughly what the top-up
   costs (see [Top-ups](#top-ups)). It should say that once the recipient has
   accepted the transfer, cancelling it costs a second fee (see [After the
   release](#after-the-release)). If the user declines, it should call
   [`quote.cancel`](#quotecancel)
5. builds the transfer again, with the Fee Sponsor as an extra recipient. If the
   TX is now larger than `max_vsize` (e.g. the fee needed one more input), it
   cancels the quote and asks for a new one
6. sends it as usual, through a sender proxy whose `retention_grace_secs` is
   between the Fee Sponsor's `min_retention_grace_secs` and
   `max_retention_grace_secs`. The operation must expire
   before the quote, allowing for the clock skew between the wallet and the Fee
   Sponsor's `current_time` (see [Expiration](#expiration))
7. can call [`transfer.notify`](#transfernotify), then
   [`transfer.status`](#transferstatus) to follow the transfer
8. checks the ACKs with `ack.get`, and completes the transfer once the TX is on
   chain

The sender must use each quote for one transfer only, and only confirmed
inputs. It must rely on its own wallet and on `ack.get`, never on
`transfer.status`, to decide whether a transfer succeeded or can be failed.

#### Top-ups

The wallet must ask for top-ups. Without them, a user who doesn't buy bitcoin
eventually can't send their assets to witness invoices at all, and can't fix
that from within the wallet. The wallet:
- must include a top-up in its quote request whenever the sats left after the
  current transfer couldn't fund another witness payment (see below)
- must do this on its own, without a separate question to the user
- must show, with the fee, that it includes a top-up and roughly what that
  costs. Otherwise the fee looks far too high: with the prices in
  [`asset.list`](#assetlist), a 240 vB transfer goes from 0.80 to 10.89 USDT
  with a top-up of 10,000 sats, of which about 10.09 is the top-up:
  `(topup_vsize × fee_rate + topup_sats) × numerator / denominator`
- should ask for enough for several witness payments and one
  [cancel](#after-the-release) at a high fee rate, e.g. 10,000 sats, within
  `max_topup_sats`. The same sats pay for a cancel, which takes about 200 vB
- must not use a Fee Sponsor whose `max_topup_sats` is `0` while it needs a
  top-up, unless there is no other: then it must tell the user that the
  transfer leaves them unable to pay witness invoices

To decide whether it needs a top-up, the wallet takes the dry run of the current
transfer and checks whether the sats left could fund another witness payment of
the same asset:
- the sats left are those on one UTXO of the asset being sent, the one with the
  least of it once the current transfer is done (its change UTXO is one of the
  candidates), plus those on UTXOs with no allocations. rgb-lib picks the UTXO
  with the least of the asset first and stops once the amount is covered, so
  sats on the other UTXOs of that asset may not be used. UTXOs with an open
  blinded invoice don't count, since rgb-lib skips them, nor do UTXOs that hold
  other assets
- the next payment needs the dust limit for the recipient's output and for the
  change, and for the Fee Sponsor's output too if `invoice_type` is `witness`.
  With P2TR outputs that is 660 sats, or 990 with a witness invoice from the Fee
  Sponsor
- pending top-ups count, so that the wallet doesn't ask again for each transfer,
  but not forever, since one may never arrive. A top-up stops counting if its
  transfer fails, or if it is still unconfirmed at that transfer's [broadcast
  deadline](#expiration)

This check is easy to get wrong, so the client crate should offer it as a method,
e.g. `needs_topup()`, instead of each wallet writing its own.

#### After the release

Once every recipient has ACKed, the TX can confirm at any time, whoever
broadcasts it. Until it confirms, or another TX that spends one of its inputs
does, the sender:
- keeps the transfer pending. It must not fail it because time has passed
- must not use the TX's inputs for anything else, nor receive assets on them
- should not pay the recipient another way
- doesn't broadcast the TX alone: nodes refuse it, since it pays no fee. A
  refusal means waiting for the Fee Sponsor, not a failure

The sender may want to cancel if the TX stays unconfirmed, e.g. because the Fee
Sponsor didn't pay for it or the package was dropped. Until the transfer confirms
or is cancelled, the assets on its inputs are locked.

To cancel, it has to get another TX confirmed that spends one of the inputs and
moves all the assets on it to a UTXO of its own. It pays for that with bitcoin,
e.g. sats from earlier [top-ups](#top-ups), once rgb-lib supports cancelling
([rgb-lib#129](https://github.com/RGB-Tools/rgb-lib/issues/129)). Paying in an
asset instead is [future work](#future-work). The transfer is cancelled only
once that TX confirms: until then the first one can still win.

A missing ACK after the operation expiration means that the TX was never
released: the transfer can then be failed safely, unless the sender submitted
the TX itself.

If the Fee Sponsor goes offline after the release, e.g. its state stays
`released`, the transfer waits for it, or for anyone with bitcoin to submit the
TX with their own child before the broadcast deadline. A sender with enough sats
can do that itself, but only before the first expiration of its recipients'
invoices, the Fee Sponsor's `expires_at` included: a recipient that doesn't
have the TX may have failed the transfer by then. The proxy protocol requires
this, and rgb-lib checks it. With a one hour quote, that is more than 23 hours
before the broadcast deadline. The same applies if it submits the TX before the
release. In practice the sender can rarely step in, since the Fee Sponsor's
quote expires soon after the release; the recipients can, until the broadcast
deadline.

### Recipient

The recipient follows the proxy protocol as usual. Its wallet needs [rgb-lib
PR #8](https://github.com/orbitalturtle/rgb-lib/pull/8), and:
- saves the released TX instead of broadcasting it alone. Nodes refuse it on
  its own, since it pays no fee: a refusal means waiting for the Fee Sponsor,
  not a failure
- can get the TX mined with a child of its own, if it has bitcoin (see [Paying
  the Bitcoin fee](#paying-the-bitcoin-fee))
- must not submit it after the broadcast deadline, like the Fee Sponsor

### Fee Sponsor

The Fee Sponsor:
- uses a new invoice for each quote
- NACKs a payment that is below `fee_amount`, of another asset or invalid, and a
  transfer whose sender proxy has a `retention_grace_secs` below its
  `min_retention_grace_secs` or above its `max_retention_grace_secs`. Without
  the maximum, a sender could pick a proxy with a grace of years: if the TX is
  never released, the Fee Sponsor's wallet can't fail the transfer
  (`CannotFailBatchTransfer`) and the UTXO slot stays taken, so one such payment
  per slot stops the Fee Sponsor
- accepts no more payments than it can fund. Quotes reserve no coins, so
  several could be paid, ACKed and released while only one of them can be
  funded, leaving the other senders' assets locked. So every accepted transfer
  that hasn't ended needs a free confirmed coin of its own (see [Paying the
  Bitcoin fee](#paying-the-bitcoin-fee)), large enough to fund its child and
  any top-up at the current fee rate. A count of coins is not enough: a coin
  too small for any of them would count. Transfers that share an input need
  only one coin, since only one of them can confirm. Above that it refuses
  before the release: at `quote.create` with `-1100`, or with a NACK. It still
  reserves no coin until the release. How it sizes its coins is up to it. One
  way is to keep its funds split into coins of equal size, each large enough
  for the largest TX it quotes at its highest fee rate plus its largest top-up,
  and count only those
- reserves no coin and submits nothing before the signed TX is released, and
  then only if:
    - it is the TX of the transfer it accepted
    - its size is within `max_vsize`
    - its inputs are unspent and confirmed. It waits for an unconfirmed one, which
      takes a reorg, instead of refusing the TX
    - it is version 3, pays no fee, and its last output is P2A
- pays for every quote paid before `expires_at`, even if fees have risen since:
  the user has approved the fee and the TX is built. It covers that risk with
  its margin and by keeping quotes short
- broadcasts early enough for the TX to be expected to confirm by the
  [broadcast deadline](#expiration): at least 6 blocks (about 1 hour) before
  it, raising the fee while the TX is unconfirmed. That is stricter than the
  proxy protocol, which lets recipients wait a while longer, by a margin the
  Fee Sponsor doesn't know
- never broadcasts after the deadline: the recipient may have failed the
  transfer and spent its blinded UTXO, which would destroy the asset, and the
  Fee Sponsor's own wallet may no longer credit the fee
- pays the top-up in every child it submits, and sends it separately if the TX
  confirms with a child of somebody else's. It sends none for a transfer it
  wasn't paid for
- after a lost reply from its node, checks whether the node has the TX before
  trying again, so that it doesn't tie up a second coin
- if somebody else broadcasts the TX with a child of their own, follows that TX:
  it is paid all the same. It watches for the TX from `acked` on, not only once
  it is released, since the sender can submit it earlier

## Conventions

### Identifiers

- quote ID: the recipient ID of the Fee Sponsor's invoice. Each quote has its
  own invoice, so this ID identifies both the quote and its transfer. Anyone who
  knows it can follow the transfer, so the wallet should share it with no one but
  the Fee Sponsor and the proxies
- asset ID: the RGB contract ID

### Encoding

As in the RGB proxy protocol:
- amounts, sizes, fee rates and timestamps are decimal strings
- timestamps are UNIX timestamps, in seconds, UTC
- TXIDs are lowercase hex strings

Amounts of an asset are in its smallest unit. Sizes are in vbytes and fee rates
in whole sat/vB: a Fee Sponsor rounds a fractional market rate up.

### Expiration

Three times matter:

| time | set by | meaning |
|------|--------|---------|
| operation expiration | sender, in `ack.prepare` | after it, the proxy no longer releases the signed TX |
| quote expiration (`expires_at`) | Fee Sponsor | the same as its invoice's expiration: after it, the fee can no longer be paid |
| broadcast deadline | proxy protocol | operation expiration plus the sender proxy's `retention_grace_secs` |

- The operation must expire before the quote does, with some margin, as the
  proxy protocol already requires for every invoice.
- The broadcast deadline can come before or after the quote expiration. The quote
  expiration doesn't limit the broadcast.
- The Fee Sponsor learns the operation expiration from the `ack.post` response.
- Nobody may submit the TX after the broadcast deadline: see [Fee
  Sponsor](#fee-sponsor).

### Proof of work

[`quote.create`](#quotecreate) takes a proof of work, as `consignment.post` does
in the proxy protocol. It makes quote spam cost something, without identifying
the wallet. The difficulty `d` is 0 while the Fee Sponsor has plenty of free
UTXO slots, and rises as they run low. `server.info` gives the current one.

The wallet must find a `pow_nonce` (1 to 64 printable ASCII characters, bytes
0x20 to 0x7e) such that

```
SHA-256(client_ref || pow_timestamp || pow_nonce)
```

has at least `d` leading zero bits. The input is the three fields as UTF-8
bytes, with no separators, and the bits are counted from the most significant
bit of the digest's first byte. This is the proxy protocol's puzzle with
`client_ref` instead of the transfer ID:
- each proof is good for one quote, since a repeated `client_ref` gets the same
  quote back, and `client_ref` is bound to the request's params
- `pow_timestamp` must be within 300 seconds of the Fee Sponsor's clock (see
  `current_time` in [`server.info`](#serverinfo))
- `pow_timestamp` and `pow_nonce` are always required. When the difficulty is 0
  any value is accepted
- if the proof falls short of the current difficulty, or `pow_timestamp` is out
  of the window, the Fee Sponsor answers [`-1105`](#state) with the current
  difficulty. The wallet computes a new proof, with a fresh `pow_timestamp`,
  and tries again
- a repeat with a `client_ref` the Fee Sponsor already knows returns its quote
  without checking the proof again

`max_pow_difficulty` should be at most 24, as the proxy protocol recommends:
about 1 second with native code on a mid-range phone. Wallets can refuse to
compute proofs above their own limit.

## Protocol methods

| method | purpose |
|--------|---------|
| [`server.info`](#serverinfo) | version, and whether new quotes are accepted |
| [`asset.list`](#assetlist) | assets accepted as payment |
| [`quote.create`](#quotecreate) | get a quote and the invoice to pay |
| [`quote.cancel`](#quotecancel) | give a quote back before paying it |
| [`transfer.status`](#transferstatus) | follow a transfer |
| [`transfer.notify`](#transfernotify) | ask the Fee Sponsor to check for the payment now |

The sender's wallet, or a server acting for it, calls all of them. Each is an
HTTP `POST` with an `application/json` body to the Fee Sponsor's endpoint (e.g.
`https://sponsor.example.com/json-rpc`). Each request carries one call, with an
`id`: batches and notifications are refused. Errors are answered with HTTP
status 200, like results. Requests must include `"jsonrpc": "2.0"`; others are
answered with `-32600`.

### server.info

#### request

```json
{ "jsonrpc": "2.0", "id": 0, "method": "server.info" }
```

#### response

```json
{
  "jsonrpc": "2.0",
  "id": 0,
  "result": {
    "protocol_version": "0.1",
    "version": "0.1.0",
    "network": "bitcoin",
    "current_time": "1791367200",
    "accepting_quotes": true,
    "pow_difficulty": "0",
    "max_pow_difficulty": "24",
    "quote_ttl_secs": "3600",
    "min_retention_grace_secs": "86400",
    "max_retention_grace_secs": "172800",
    "status_retention_secs": "604800",
    "settle_confirmations": "1",
    "invoice_type": "blinded"
  }
}
```

Result:
- `protocol_version`: the supported protocol version
- `version`: the server version
- `network`: `bitcoin`, `testnet`, `testnet4`, `signet` or `regtest`. The wallet
  must be on the same one
- `current_time`: the Fee Sponsor's clock, to compute the clock skew when checking
  `expires_at`
- `accepting_quotes`: `false` if it can't sponsor new transfers right now, e.g.
  it is short of funds or its node is down
- `pow_difficulty`: the [proof of work](#proof-of-work) difficulty
  `quote.create` currently requires, in leading zero bits
- `max_pow_difficulty`: the highest it can require. `0` if it requires none
- `quote_ttl_secs`: how long a quote is valid. The operation has to expire earlier,
  so this can't be too short: wallets using rgb-lib need at least 15 minutes
- `min_retention_grace_secs`: the Fee Sponsor NACKs a transfer whose sender proxy
  has a shorter `retention_grace_secs`
- `max_retention_grace_secs`: and one whose sender proxy has a longer one
- `status_retention_secs`: how long [`transfer.status`](#transferstatus) still
  answers after a final state
- `settle_confirmations`: the confirmations after which a transfer is
  `settled`. It means nothing to the sender, whose wallet decides on its own
- `invoice_type`: `blinded` or `witness`, the kind of invoice its quotes use.
  The sender's dry run uses a witness placeholder for either (see
  [Sender](#sender))

### asset.list

#### request

```json
{ "jsonrpc": "2.0", "id": 1, "method": "asset.list" }
```

#### response

```json
{
  "jsonrpc": "2.0",
  "id": 1,
  "result": {
    "assets": [
      {
        "asset_id": "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd",
        "units_per_sat": { "numerator": "1000", "denominator": "1" },
        "min_fee_amount": "450000",
        "max_fee_amount": "2320000"
      }
    ],
    "fee_rate": "2",
    "child_vsize": "160",
    "topup_vsize": "43",
    "max_topup_sats": "10000",
    "min_vsize": "65",
    "max_vsize": "1000"
  }
}
```

Result:
- `assets`: the accepted assets, each with its price and the lowest and highest
  fee quoted at the current fee rate, without a top-up
- `units_per_sat`: the price of one sat in the asset's smallest unit, margin
  included, as a fraction
- `fee_rate`: the current fee rate for quotes
- `child_vsize`: what the Fee Sponsor adds to the sender's size for its own
  transaction
- `topup_vsize`: what a top-up adds to that transaction. Always given, even if
  `max_topup_sats` is `0`; it only counts toward a quote with a top-up
- `max_topup_sats`: the largest top-up it sends. `0` if it sends none
- `min_vsize`, `max_vsize`: the smallest and largest transaction it sponsors

With these a wallet can estimate the fee, and compare assets, without taking up a
quote:

```
fee = ceil((vsize + child_vsize) × fee_rate × numerator / denominator)
```

With a top-up of `topup_sats`:

```
fee = ceil(((vsize + child_vsize + topup_vsize) × fee_rate + topup_sats)
           × numerator / denominator)
```

It is an estimate: only a quote is binding.

### quote.create

Get a quote for one transfer. Every call creates a new quote, unless it repeats
the `client_ref` of an earlier one. Each call carries a [proof of
work](#proof-of-work).

#### request

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "quote.create",
  "params": {
    "asset_id": "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd",
    "vsize": "240",
    "topup_sats": "3000",
    "topup_address": "bc1p...",
    "client_ref": "5f0c2e9a41d87b36c0e4a9f1d2b7c683",
    "pow_timestamp": "1791367210",
    "pow_nonce": "0"
  }
}
```

Params:
- `asset_id`: the asset to pay the fee in, one of [`asset.list`](#assetlist). It
  can differ from the asset being sent
- `vsize`: the largest size the signed transaction can have (see
  [Sender](#sender)), at least 65: nodes don't relay anything smaller
- `topup_sats`: (optional) sats to send the sender, at most `max_topup_sats`
  and at least the dust limit of `topup_address`. See [Top-up](#top-up)
- `topup_address`: (required with `topup_sats`) the sender's address for them
- `client_ref`: a random string the wallet picks for this transfer, of 32 to 64
  characters from `[0-9a-zA-Z_-]`. If the reply is lost, the wallet
  repeats the call with the same `client_ref` and gets the same quote back,
  instead of taking up a second one. A repeat with other params is refused
  (`-1200` on `client_ref`). The Fee Sponsor remembers it until the quote
  expires. Like the quote ID, it should be kept secret
- `pow_timestamp`, `pow_nonce`: the [proof of work](#proof-of-work). A
  `pow_nonce` that isn't 1 to 64 printable ASCII characters is refused as
  invalid (`-1200`), not as a failed proof

#### response

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "quote_id": "bc:utxob:4vm1CX2Z-K8hMo59-e7dgGBS-Jka7mYn-Xe~yP85-yUiHHxr-aVlYa",
    "asset_id": "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd",
    "fee_amount": "3886000",
    "topup_sats": "3000",
    "invoice": "<RGB invoice>",
    "max_vsize": "240",
    "expires_at": "1791370800"
  }
}
```

Result:
- `quote_id`: the quote ID
- `asset_id`: the asset to pay in
- `fee_amount`: the amount to pay. It covers the Bitcoin fee, the top-up and any
  margin. The Fee Sponsor accepts more, and keeps it
- `topup_sats`: (only with a top-up) the sats the Fee Sponsor sends
- `invoice`: the Fee Sponsor's own invoice, for `fee_amount` of `asset_id`. It is
  not the recipient's invoice. It is of `invoice_type`. Blinded invoices should
  be the default. A witness invoice saves the Fee Sponsor a UTXO slot per quote,
  but takes the output's sats (at least the dust limit) from the sender on every
  transfer, and adds an output
- `max_vsize`: the `vsize` the quote is priced for, as requested. A larger
  transaction is not sponsored
- `expires_at`: the quote expiration

Errors: [`-1100`](#state), [`-1101`](#state), [`-1102`](#state),
[`-1103`](#state), [`-1105`](#state), [`-1200`](#request), [`-1300`](#request)

### quote.cancel

Give back a quote that won't be paid, e.g. because the user declined the fee or
the wallet needs a new quote (see [Sender](#sender)). The Fee Sponsor fails its
invoice and frees the UTXO slot. The transfer becomes `expired`, with `reason`
`cancelled`. A quote can only be cancelled while it is `quoted`: once a payment
has arrived, the transfer runs its course. Cancelling it again answers `true`.

#### request

```json
{
  "jsonrpc": "2.0",
  "id": 5,
  "method": "quote.cancel",
  "params": {
    "quote_id": "bc:utxob:4vm1CX2Z-K8hMo59-e7dgGBS-Jka7mYn-Xe~yP85-yUiHHxr-aVlYa"
  }
}
```

#### response

```json
{ "jsonrpc": "2.0", "id": 5, "result": true }
```

Errors: [`-1104`](#state), [`-1200`](#request), [`-1300`](#request),
[`-1400`](#request)

### transfer.status

#### request

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "method": "transfer.status",
  "params": {
    "quote_id": "bc:utxob:4vm1CX2Z-K8hMo59-e7dgGBS-Jka7mYn-Xe~yP85-yUiHHxr-aVlYa"
  }
}
```

#### response

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "result": {
    "state": "submitted",
    "released": true,
    "txid": "cbcc7a7e01884c0493372da517f21cf52d90bf9715868086a1bdbaea5ddde5f6",
    "child_txid": "0949f665e0563c0a769aee4dbea0f71f958b183985ab892e7745d3c67a0560a0",
    "fee_rate": "2",
    "confirmations": "0",
    "topup_txid": "0949f665e0563c0a769aee4dbea0f71f958b183985ab892e7745d3c67a0560a0"
  }
}
```

Result:
- `state`: see [Transfer states](#transfer-states)
- `released`: whether the Fee Sponsor has seen the signed TX released, so that
  others can have it too. `false` doesn't prove that it wasn't: only the sender's
  proxy can tell
- `txid`: the sender's transaction, once the Fee Sponsor knows it
- `child_txid`: (from `submitted` on) the Fee Sponsor's transaction, which pays
  the Bitcoin fee. It changes if the Fee Sponsor raises the fee
- `fee_rate`: (from `submitted` on) the fee rate paid. Missing, like
  `child_txid`, if somebody else paid for the transaction
- `confirmations`: (from `submitted` on) confirmations of `txid`, no longer
  counted once `settled`
- `topup_txid`: (only with a top-up, once sent) the transaction that pays it:
  `child_txid`, or a separate one if another child got the TX mined
- `reason`: (only for `nacked`, `unpaid` and `expired`) why, as text for people to
  read

Errors: [`-1200`](#request), [`-1300`](#request), [`-1400`](#request)

### transfer.notify

Tell the Fee Sponsor that the consignments have been posted, so that it checks
at once instead of at its next poll. It is only a hint: transfers work without
it, and it can be repeated.

#### request

```json
{
  "jsonrpc": "2.0",
  "id": 4,
  "method": "transfer.notify",
  "params": {
    "quote_id": "bc:utxob:4vm1CX2Z-K8hMo59-e7dgGBS-Jka7mYn-Xe~yP85-yUiHHxr-aVlYa"
  }
}
```

#### response

```json
{ "jsonrpc": "2.0", "id": 4, "result": true }
```

Errors: [`-1200`](#request), [`-1300`](#request), [`-1400`](#request)

## Protocol errors

Codes are in the -1000s, so they can't be confused with the proxy's. As in the
proxy protocol, `error.data.fields` lists the failing parameters.

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "error": {
    "code": -1102,
    "message": "Transaction too large",
    "data": { "max_vsize": "1000" }
  }
}
```

### State

| code | message | meaning |
|------|---------|---------|
| -1100 | Not accepting quotes | try later, or send with a normal fee |
| -1101 | Asset not accepted | see [`asset.list`](#assetlist) |
| -1102 | Transaction too large | `data.max_vsize` is the limit |
| -1103 | Too many requests | `data.retry_after_secs`, a decimal string, says when to try again |
| -1104 | Quote in use | a payment has arrived, so it can't be cancelled |
| -1105 | Invalid proof of work | `data.pow_difficulty`, a decimal string, is the current difficulty: compute a new proof and try again |

### Request

| code | message | meaning |
|------|---------|---------|
| -1200 | Invalid | a parameter has an invalid value |
| -1300 | Missing | a parameter is missing |
| -1400 | Quote not found | unknown quote ID, or it ended more than `status_retention_secs` ago |

The standard JSON-RPC errors apply to requests that aren't valid calls.

## Security notes

- **What the Fee Sponsor can't do.** It can't take more than the sender's TX pays
  it, change the transfer or redirect the asset. The fee is paid in the same TX as
  the transfer.
- **A top-up takes trust.** The sender pays for it in its own TX, but the sats come
  in the child, and nothing forces the Fee Sponsor to include them: it can be
  paid and send nothing. Wallets should keep top-ups small and use a Fee Sponsor
  they trust. See [Future work](#future-work).
- **What it can do.** It can refuse to pay for a released TX, or delay it without
  limit. The sender can't take the TX back: the recipient and the Fee Sponsor both
  hold a valid signed TX, which never expires. The proxy protocol's way out is to
  spend one of its inputs, which takes bitcoin that this sender may not have.
  Anyone with bitcoin can still get the TX mined with their own child, before
  the deadline.
- **A late broadcast can destroy assets.** If a wallet gives up on a released TX
  and it confirms later, the sender may have paid the recipient twice, assets
  received since then on its inputs are lost, and so is an asset sent to a blinded
  UTXO that its recipient has spent. A Fee Sponsor and a recipient working
  together can cause the first on purpose, by stalling until the sender pays
  another way. The rules in [After the release](#after-the-release) avoid the
  first two, and the Fee Sponsor never broadcasts after the deadline. Wallets
  should also keep the data of a released transfer, so that a late
  confirmation can still be credited, and rgb-lib needs a way to recover when
  the TX of a transfer it failed confirms anyway: today the wallet is left
  unable to go online or spend. Both are matters for rgb-lib and the proxy
  protocol, not this one.
- **Privacy.** The Fee Sponsor receives a consignment, so it sees the history of
  the coins it is paid with, and the whole TX with its inputs and outputs. With a
  witness invoice, one of those is the recipient's. A top-up also tells it one
  of the sender's future coins: the top-up output is spent in later RGB
  transfers, so the Fee Sponsor can recognize them.
- **No authentication.** Anyone can ask for quotes: wallets need no account or
  key, which also keeps them unlinkable. The [proof of work](#proof-of-work)
  only throttles requests: it identifies no one, and dedicated hardware solves
  it far faster than a phone. So Fee Sponsors still need the other limits
  below.
- **Quote spam.** Each quote takes up an invoice and a UTXO slot. Fee
  Sponsors should limit requests, e.g. per IP address, and keep quotes short,
  but long enough for a wallet to fit its operation in. `quote.cancel` and
  `client_ref` let honest wallets free or reuse their slots.

## Open questions

1. If fees rise between the quote and the broadcast, the Fee Sponsor still pays
   for any quote paid before `expires_at`, and covers the risk with its margin.
   Is there an upper limit, such as a published `max_fee_rate` above which it
   stops raising the fee?
2. When may the sender's wallet fail a released transfer? This document follows
   the proxy protocol: only once a TX that spends one of the inputs has
   confirmed (see [After the release](#after-the-release)). But [rgb-lib PR
   #8](https://github.com/orbitalturtle/rgb-lib/pull/8) fails it after the
   broadcast deadline, once its proxy has deleted the transfer's data, and frees
   its inputs. rgb-lib also has no way to cancel a released transfer yet
   ([rgb-lib#129](https://github.com/RGB-Tools/rgb-lib/issues/129) would add
   one). Until rgb-lib changes, wallets can't follow these rules, so this blocks
   use on mainnet. [Issue
   #5](https://github.com/orbitalturtle/rgb-fee-sponsor/issues/5) tracks the
   rgb-lib changes needed before then.
3. The Fee Sponsor should check the TX before its ACK, so that a refusal leaves
   no released TX behind. Before the ACK it can already check the version, the
   P2A output, that no fee is paid, that the inputs are confirmed and unspent,
   an upper bound on the signed size, and the sender proxy's
   `retention_grace_secs`. After the release, only "it is the TX I checked" and
   "its inputs are still unspent" are left. But rgb-lib checks a payment and
   ACKs it in one step, so it would have to offer a step in between.
4. Fee rates are in whole sat/vB, and the Fee Sponsor rounds a fractional
   market rate up (see [Encoding](#encoding)). Nodes from Bitcoin Core 29.1 on
   relay down to 0.1 sat/vB, so in quiet periods this charges several times the
   real fee: about 400 sats instead of 80 for a 400 vB package at 0.2 sat/vB.
   Should fee rates be in sat/kvB, as integers, or decimal strings, or is the
   overcharge small enough to keep whole sat/vB?

## Future work

A later version can make the top-up trustless. The fee goes on an output locked
to the sender's key instead of the Fee Sponsor's invoice, and the sender signs
its spend with `SIGHASH_SINGLE|ANYONECANPAY`, binding the top-up output. The Fee
Sponsor can then only take the fee in a child that pays the top-up. This needs
changes to rgb-lib on both sides.

A later version can also sponsor cancels, for a sender whose sats don't cover
the fee of one. The cancel would be a zero-fee TX like any sponsored transfer,
spending the released TX's reserved inputs back to the sender and paying the Fee
Sponsor in an asset. rgb-lib#129 only plans cancels paid in bitcoin, so this
needs more changes to rgb-lib.

A later version can add a pre-signed child. The Fee Sponsor would sign a child
once it has accepted the payment and hand it to the sender, who could then
submit the TX without the Fee Sponsor. The TXID of the sender's TX is in the
consignment, so the child can be signed before the release. It was left out of
this version because it only helps if an honest Fee Sponsor goes offline after
its ACK and before it submits the TX, and only if the sender was online to fetch
the child. In exchange, the Fee Sponsor would have to reserve a coin before the
release. Anyone could then lock its coins almost for free: pay a quote with
themselves as the other recipient, never ACK, and repeat with the same inputs.
Without it, the coin is reserved only once the TX is released, and the sender
can post everything and leave.

[JSON-RPC 2.0]: https://www.jsonrpc.org/specification
[RGB proxy protocol]: https://github.com/RGB-Tools/rgb-http-json-rpc
