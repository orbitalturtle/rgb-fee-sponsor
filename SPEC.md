# Fee Sponsor protocol

DRAFT. Protocol version `0.1`.

The Fee Sponsor pays the Bitcoin fee of an RGB transfer and is paid back in the
asset, inside the same transaction. This document defines how a sender's wallet
and a Fee Sponsor talk to each other.

The goal is to make sending RGB assets as easy as possible. Every RGB transfer
needs a Bitcoin transaction, and normally the sender pays its fee in bitcoin.
Users who only want to hold and send an asset shouldn't have to obtain bitcoin
just to pay that fee.

The protocol uses a [JSON-RPC 2.0] interface over HTTPS and follows the
conventions of the [RGB proxy protocol].

## Overview

The protocol has two parties:
- the **sender**, whose wallet sends an RGB asset without paying a Bitcoin fee.
  It pays in the asset instead, so the user doesn't need to obtain bitcoin for
  fees
- the **Fee Sponsor**, which helps the user by paying the Bitcoin fee for them,
  in exchange for a small amount of the RGB asset they are sending. It quotes
  that amount up front and checks that it is paid before paying the Bitcoin fee

The **recipient** takes part in the transfer but never talks to the Fee Sponsor
and needs no changes.

The sender adds the Fee Sponsor as one more recipient of its transfer. One
transaction pays both, so the Fee Sponsor is paid only if the recipient is.

### Transfer flow

"Proxy" stands for the proxies of all the parties.

```mermaid
sequenceDiagram
    participant S as Sender
    participant F as Fee Sponsor
    participant P as Proxy
    participant R as Recipient

    R->>S: invoice (out of band)

    rect rgba(66, 135, 245, 0.12)
        S->>F: quote.create
        F-->>S: fee, invoice, limits
        Note over S: check the quote
    end

    rect rgba(245, 166, 35, 0.12)
        Note over S: build and sign<br/>a TX paying the<br/>recipient and the<br/>Fee Sponsor
        S->>P: post the signed TX and both consignments
        S->>F: transfer.notify (optional)
    end

    rect rgba(155, 89, 182, 0.12)
        F->>P: get consignment
        R->>P: get consignment
        Note over F: check the payment
        Note over R: check the transfer
        F->>P: ACK
        R->>P: ACK
    end

    rect rgba(46, 204, 113, 0.12)
        Note over P: both ACKs in,<br/>signed TX<br/>released
        F->>P: get signed TX
        Note over F: check the TX
        Note over F: pay the Bitcoin<br/>fee, broadcast
    end

    S->>F: transfer.status
    F-->>S: state, TXIDs

    Note over S,R: wait for confirmations
```

The colors mark the four phases: get a quote (blue), send the transfer (orange),
check and accept it (purple), pay the Bitcoin fee (green).

## Concepts

### Identifiers

- quote ID: the recipient ID of the Fee Sponsor's invoice. Each quote has its
  own invoice, so this ID identifies both the quote and its transfer
- asset ID: the RGB contract ID

### Encoding

As in the RGB proxy protocol:
- amounts, sizes, fee rates and timestamps are decimal strings
- timestamps are UNIX timestamps, in seconds, UTC
- TXIDs are lowercase hex strings

Amounts of an asset are in its smallest unit. Sizes are in vbytes and fee rates
in sat/vB.

### Expiration

Three times matter, in this order:

| time | set by | meaning |
|------|--------|---------|
| operation expiration | sender, in `ack.prepare` | after it, the proxy no longer releases the signed TX |
| quote expiration (`expires_at`) | Fee Sponsor | the same as its invoice's expiration |
| broadcast deadline | proxy protocol | operation expiration plus the sender proxy's `retention_grace_secs` |

- The operation must expire before the quote does, with some margin, as the
  proxy protocol already requires for every invoice.
- The Fee Sponsor learns the operation expiration from the `ack.post` response.
- The Fee Sponsor must broadcast early enough for the TX to be expected to
  confirm by the broadcast deadline, and must never broadcast after it: the
  other parties may already have failed the transfer.

The broadcast deadline normally comes after the quote expiration, but doesn't
have to: a proxy can have a short retention grace.

### Transfer states

```mermaid
flowchart TD
    subgraph before [Before broadcast]
        quoted --> received
        received --> acked
        acked --> released
    end

    released --> submitted
    submitted --> confirmed
    confirmed --> settled

    received -->|payment refused| nacked
    before -.->|out of time, or another<br/>recipient refused| expired
    released -->|TX failed a check| unpaid
    submitted -->|inputs spent elsewhere| unpaid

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
| `unpaid` | the signed TX failed a check, or the sender spent its inputs elsewhere, so its Bitcoin fee was not paid. Final |
| `submitted` | Bitcoin fee paid, TX broadcast |
| `confirmed` | TX in a block |
| `settled` | enough confirmations for the Fee Sponsor's wallet. Final |
| `expired` | nothing was broadcast in time, or another recipient refused. Final |

## Protocol methods

| method | purpose |
|--------|---------|
| [`server.info`](#serverinfo) | version, and whether new quotes are accepted |
| [`asset.list`](#assetlist) | assets accepted as payment |
| [`quote.create`](#quotecreate) | get a quote and the invoice to pay |
| [`transfer.status`](#transferstatus) | follow a transfer |
| [`transfer.notify`](#transfernotify) | ask the Fee Sponsor to check for the payment now |

The sender's wallet, or a server acting for it, calls all of them. Each is an
HTTP `POST` with an `application/json` body to the Fee Sponsor's endpoint (e.g.
`https://sponsor.example.com/json-rpc`). Each request carries one call, with an
`id`: batches and notifications are refused. Errors are answered with HTTP
status 200, like results.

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
    "current_time": "1791367200",
    "accepting_quotes": true
  }
}
```

Result:
- `protocol_version`: the supported protocol version
- `version`: the server version
- `current_time`: the Fee Sponsor's clock
- `accepting_quotes`: `false` if it can't sponsor new transfers right now, e.g.
  it is short of funds or its node is down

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
        "min_fee_amount": "100000",
        "max_fee_amount": "50000000"
      }
    ],
    "max_vsize": "1000"
  }
}
```

Result:
- `assets`: the accepted assets, with the lowest and highest fee it quotes at the
  current fee rate
- `max_vsize`: the largest transaction it sponsors

### quote.create

Get a quote for one transfer. Every call creates a new quote.

#### request

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "method": "quote.create",
  "params": {
    "asset_id": "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd",
    "vsize": "240"
  }
}
```

Params:
- `asset_id`: the asset to pay the fee in. It must be the asset being sent
- `vsize`: the largest size the signed transaction can have (see
  [Sender](#sender)), at least 65: nodes don't relay anything smaller

#### response

```json
{
  "jsonrpc": "2.0",
  "id": 2,
  "result": {
    "quote_id": "bc:utxob:4vm1CX2Z-K8hMo59-e7dgGBS-Jka7mYn-Xe~yP85-yUiHHxr-aVlYa",
    "asset_id": "rgb:2dkSTbr-jFhznbPmo-TQafzswCN-av4gTsJjX-ttx6CNou5-M98k8Zd",
    "fee_amount": "800000",
    "invoice": "<RGB invoice>",
    "max_vsize": "240",
    "expires_at": "1791370800"
  }
}
```

Result:
- `quote_id`: the quote ID
- `asset_id`: the asset to pay in
- `fee_amount`: the amount to pay. It covers the Bitcoin fee and any margin
- `invoice`: the Fee Sponsor's own blinded invoice, for `fee_amount` of
  `asset_id`. It is not the recipient's invoice
- `max_vsize`: a larger transaction is not sponsored
- `expires_at`: the quote expiration

Errors: [`-1100`](#state), [`-1101`](#state), [`-1102`](#state),
[`-1103`](#state), [`-1200`](#request), [`-1300`](#request)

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
    "txid": "cbcc7a7e01884c0493372da517f21cf52d90bf9715868086a1bdbaea5ddde5f6",
    "child_txid": "0949f665e0563c0a769aee4dbea0f71f958b183985ab892e7745d3c67a0560a0",
    "fee_rate": "2",
    "confirmations": "0"
  }
}
```

Result:
- `state`: see [Transfer states](#transfer-states)
- `txid`: the sender's transaction, once the Fee Sponsor knows it
- `child_txid`: (from `submitted` on) the Fee Sponsor's transaction, which pays
  the Bitcoin fee. It changes if the Fee Sponsor raises the fee
- `fee_rate`: (from `submitted` on) the fee rate paid. Missing, like
  `child_txid`, if somebody else paid for the transaction
- `confirmations`: (from `submitted` on) confirmations of `txid`, no longer
  counted once `settled`
- `reason`: (only for `nacked` and `unpaid`) why, as text for people to read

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

## Paying the Bitcoin fee

The sender's TX pays no fee. The Fee Sponsor attaches a second TX, the child,
that spends one of its outputs and pays for both:

1. The sender builds the transfer with fee rate 0. Its TX is version 3, and its
   last output is a P2A (pay-to-anchor), which anyone can spend.
2. Once the signed TX is released, the Fee Sponsor builds and signs the child. It
   spends the P2A output and a coin of the Fee Sponsor's.
3. The Fee Sponsor submits both TXs together, as a package. The fee rate is set at
   this point, not when quoting.

The sender still provides the sats for the outputs of witness invoices.

This requires [rgb-lib PR #8](https://github.com/orbitalturtle/rgb-lib/pull/8) in
the sender's wallet, and nodes with the relay policy of Bitcoin Core 29 or later.

## Client behavior

### Sender

The sender:
1. builds the transfer without signing or saving it (a dry run) to find its
   size. `vsize` must be an upper limit for the signed TX: for P2WPKH and P2TR
   key path inputs, the unsigned size plus 1, plus 28 per input
2. calls [`quote.create`](#quotecreate)
3. checks that the invoice matches the quote: same recipient ID as `quote_id`,
   same asset, amount and expiration. It must not pay an invoice that differs
4. shows the user the fee and asks for approval
5. builds the transfer again, with the Fee Sponsor as an extra recipient. If the
   TX is now larger than `max_vsize` (e.g. the fee needed one more input), it
   asks for a new quote
6. sends it as usual, with the operation expiring before the quote (see
   [Expiration](#expiration))
7. can call [`transfer.notify`](#transfernotify), then
   [`transfer.status`](#transferstatus) to follow the transfer

The sender must use each quote for one transfer only, and only confirmed
inputs. It relies on its own wallet, not on `transfer.status`, to decide whether
a transfer succeeded or can be failed.

Wallets that try to broadcast the TX themselves, the recipient's included, will
see it refused, because on its own it pays no fee. They must treat this as
waiting for the Fee Sponsor, not as a failure.

### Fee Sponsor

The Fee Sponsor:
- uses a new invoice for each quote
- NACKs a payment that is below `fee_amount`, of another asset or invalid
- spends no bitcoin before the signed TX is released, and then only if:
    - it is the TX of the transfer it accepted
    - its size is within `max_vsize`
    - its inputs are confirmed and unspent
    - it is version 3, pays no fee, and its last output is P2A
- broadcasts before the deadline (see [Expiration](#expiration))
- after a lost reply from its node, checks whether the node has the TX before
  trying again, so that it never pays twice
- if somebody else broadcasts the TX with a child of their own, follows that TX:
  it is paid all the same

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

### Request

| code | message | meaning |
|------|---------|---------|
| -1200 | Invalid | a parameter has an invalid value |
| -1300 | Missing | a parameter is missing |
| -1400 | Quote not found | unknown quote ID, or its data was deleted |

The standard JSON-RPC errors apply to requests that aren't valid calls.

## Security notes

- **The sender risks no funds.** The fee is paid in the same TX as the transfer.
  If the Fee Sponsor disappears, the TX normally isn't broadcast. The sender then
  follows the proxy protocol's rules for failing a transfer: once every recipient
  has ACKed, it must first spend one of the TX's inputs.
- **The Fee Sponsor can refuse or delay.** It can't change the transfer or take
  more than the quoted fee.
- **Privacy.** The Fee Sponsor receives a consignment, so it sees the history of
  the coins it is paid with, and which TX made the payment.
- **Quote spam.** Each quote takes up an invoice and a UTXO slot. Fee
  Sponsors should limit requests and keep quotes short.

## Open questions

1. Who can ask for quotes: anyone, or only wallets with a key? The protocol has
   no authentication yet.
2. If fees rise between the quote and the broadcast, must the Fee Sponsor still
   pay? Suggested: yes, until the quote expires, since the user has already
   approved it.
3. What happens if the TX confirms only after the broadcast deadline? The Fee
   Sponsor has then paid, but its wallet may already have failed the transfer.

[JSON-RPC 2.0]: https://www.jsonrpc.org/specification
[RGB proxy protocol]: https://github.com/RGB-Tools/rgb-http-json-rpc
