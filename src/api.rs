//! The protocol's JSON-RPC 2.0 interface, see SPEC.md.

use std::time::{SystemTime, UNIX_EPOCH};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::{HeaderMap, StatusCode, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::{Map, Value, json};

use crate::{
    Error, MAX_RETENTION_GRACE_SECS, MIN_RETENTION_GRACE_SECS, Quote, QuoteRequest, Report,
    Service, TopupRequest,
    fee_wallet::SETTLE_CONFIRMATIONS,
    pow::{self, Proof},
    pricing::{CHILD_VSIZE, MIN_PARENT_VSIZE, TOPUP_VSIZE},
    service::QuoteError,
};

const PROTOCOL_VERSION: &str = "0.1";

/// The largest request, in bytes: ours need a few hundred.
const MAX_REQUEST: usize = 16 * 1024;

/// What a wallet should wait after `-1103`.
const RETRY_AFTER_SECS: u64 = 5;

/// The HTTP routes. TLS, rate limits per wallet and timeouts for slow connections are up to the
/// reverse proxy in front.
pub fn router(service: Service) -> Router {
    Router::new()
        .route("/json-rpc", post(handle))
        .layer(DefaultBodyLimit::max(MAX_REQUEST))
        .with_state(service)
}

async fn handle(State(service): State<Service>, headers: HeaderMap, body: Bytes) -> Response {
    // browsers let any web page send other types
    let content_type = headers.get(CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let media_type = content_type.and_then(|v| v.split(';').next());
    if !media_type.is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json")) {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    Json(reply(&service, &body).await).into_response()
}

async fn reply(service: &Service, body: &[u8]) -> Value {
    let (id, call) = parse(body);
    let result = match call {
        Ok(call) => dispatch(service, &call).await,
        Err(e) => Err(e),
    };
    match result {
        Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e.to_json()}),
    }
}

struct Call {
    method: String,
    params: Map<String, Value>,
}

/// An `error` object.
#[derive(Debug)]
struct Failure {
    code: i64,
    message: &'static str,
    data: Option<Value>,
}

impl Failure {
    fn new(code: i64, message: &'static str) -> Self {
        Self {
            code,
            message,
            data: None,
        }
    }

    fn with(code: i64, message: &'static str, data: Value) -> Self {
        Self {
            data: Some(data),
            ..Self::new(code, message)
        }
    }

    fn to_json(&self) -> Value {
        let mut error = json!({"code": self.code, "message": self.message});
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

fn not_accepting() -> Failure {
    Failure::new(-1100, "Not accepting quotes")
}

fn invalid(fields: &[&str]) -> Failure {
    Failure::with(-1200, "Invalid", json!({"fields": fields}))
}

fn quote_not_found() -> Failure {
    Failure::new(-1400, "Quote not found")
}

/// The ID to answer with, and the call if the envelope is right.
fn parse(body: &[u8]) -> (Value, Result<Call, Failure>) {
    let invalid_request = || Err(Failure::new(-32600, "Invalid Request"));
    let mut request = match serde_json::from_slice(body) {
        Ok(Value::Object(request)) => request,
        Ok(_) => return (Value::Null, invalid_request()),
        Err(_) => return (Value::Null, Err(Failure::new(-32700, "Parse error"))),
    };
    let id = match request.remove("id") {
        Some(id @ (Value::String(_) | Value::Number(_) | Value::Null)) => id,
        _ => return (Value::Null, invalid_request()),
    };
    if request.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
        return (id, invalid_request());
    }
    let Some(Value::String(method)) = request.remove("method") else {
        return (id, invalid_request());
    };
    let params = match request.remove("params") {
        None | Some(Value::Null) => Map::new(),
        Some(Value::Object(params)) => params,
        Some(_) => return (id, Err(Failure::new(-32602, "Invalid params"))),
    };
    (id, Ok(Call { method, params }))
}

/// The parameters `names`, which are all strings.
fn strings<'a, const N: usize>(
    params: &'a Map<String, Value>,
    names: [&str; N],
) -> Result<[&'a str; N], Failure> {
    let value = |name: &str| params.get(name).filter(|v| !v.is_null());
    let missing: Vec<&str> = names.into_iter().filter(|n| value(n).is_none()).collect();
    if !missing.is_empty() {
        let data = json!({"fields": missing});
        return Err(Failure::with(-1300, "Missing", data));
    }
    let string = |name: &str| value(name).and_then(Value::as_str);
    let others: Vec<&str> = names.into_iter().filter(|n| string(n).is_none()).collect();
    if !others.is_empty() {
        return Err(invalid(&others));
    }
    Ok(names.map(|n| string(n).expect("checked")))
}

/// The optional top-up of a quote request: `topup_sats` and `topup_address`, both or neither.
fn topup(params: &Map<String, Value>) -> Result<Option<TopupRequest>, Failure> {
    let given = |name: &str| params.get(name).is_some_and(|v| !v.is_null());
    match (given("topup_sats"), given("topup_address")) {
        (false, false) => Ok(None),
        (true, false) => Err(Failure::with(
            -1300,
            "Missing",
            json!({"fields": ["topup_address"]}),
        )),
        (false, true) => Err(invalid(&["topup_address"])),
        (true, true) => {
            let [sats, address] = strings(params, ["topup_sats", "topup_address"])?;
            let sats = decimal(sats).ok_or_else(|| invalid(&["topup_sats"]))?;
            Ok(Some(TopupRequest {
                sats,
                address: address.to_string(),
            }))
        }
    }
}

/// Whether `client_ref` is 32 to 64 characters of `[0-9a-zA-Z_-]`.
fn is_valid_client_ref(client_ref: &str) -> bool {
    (32..=64).contains(&client_ref.len())
        && client_ref
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// A decimal string. `parse` alone would also take a plus sign.
fn decimal(text: &str) -> Option<u64> {
    let digits = text.bytes().all(|b| b.is_ascii_digit());
    digits.then(|| text.parse().ok()).flatten()
}

async fn dispatch(service: &Service, call: &Call) -> Result<Value, Failure> {
    match call.method.as_str() {
        "server.info" => {
            let terms = service.terms();
            Ok(json!({
                "protocol_version": PROTOCOL_VERSION,
                "version": env!("CARGO_PKG_VERSION"),
                "network": terms.network.to_string(),
                "current_time": now().to_string(),
                "accepting_quotes": service.accepting_quotes(),
                "quote_ttl_secs": terms.quote_ttl_secs.to_string(),
                "min_retention_grace_secs": MIN_RETENTION_GRACE_SECS.to_string(),
                "max_retention_grace_secs": MAX_RETENTION_GRACE_SECS.to_string(),
                "status_retention_secs": terms.keep_secs.to_string(),
                "pow_difficulty": service.pow_difficulty().to_string(),
                "max_pow_difficulty": terms.max_pow_difficulty.to_string(),
                "settle_confirmations": SETTLE_CONFIRMATIONS.to_string(),
                // the type of our own invoices, for the fee. The spec allows witness ones too, which
                // save us a UTXO slot but cost the sender sats, and aren't supported yet
                "invoice_type": "blinded",
            }))
        }
        "asset.list" => {
            let (assets, terms) = service.assets();
            let pricing = terms.pricing;
            let (numerator, denominator) = pricing.units_per_sat;
            let assets: Vec<Value> = assets
                .iter()
                .map(|a| {
                    json!({
                        "asset_id": a.asset_id,
                        "units_per_sat": {
                            "numerator": numerator.to_string(),
                            "denominator": denominator.to_string(),
                        },
                        "min_fee_amount": a.min_fee_amount.to_string(),
                        "max_fee_amount": a.max_fee_amount.to_string(),
                    })
                })
                .collect();
            Ok(json!({
                "assets": assets,
                "fee_rate": pricing.fee_rate.to_string(),
                "child_vsize": CHILD_VSIZE.to_string(),
                "topup_vsize": TOPUP_VSIZE.to_string(),
                "max_topup_sats": pricing.max_topup_sats.to_string(),
                "min_vsize": MIN_PARENT_VSIZE.to_string(),
                "max_vsize": pricing.max_vsize().to_string(),
            }))
        }
        "quote.create" => {
            let names = [
                "asset_id",
                "vsize",
                "client_ref",
                "pow_timestamp",
                "pow_nonce",
            ];
            let [asset_id, vsize, client_ref, timestamp, nonce] = strings(&call.params, names)?;
            let vsize = decimal(vsize)
                .filter(|v| *v >= MIN_PARENT_VSIZE)
                .ok_or_else(|| invalid(&["vsize"]))?;
            if !is_valid_client_ref(client_ref) {
                return Err(invalid(&["client_ref"]));
            }
            let timestamp = decimal(timestamp).ok_or_else(|| invalid(&["pow_timestamp"]))?;
            if !pow::is_valid_nonce(nonce) {
                return Err(invalid(&["pow_nonce"]));
            }
            let request = QuoteRequest {
                asset_id: asset_id.to_string(),
                vsize,
                topup: topup(&call.params)?,
                client_ref: Some(client_ref.to_string()),
            };
            let proof = Proof {
                timestamp,
                nonce: nonce.to_string(),
            };
            let quote = service.quote(request, proof).await;
            quote.map(|q| quote_json(&q)).map_err(quote_failure)
        }
        "quote.cancel" => {
            let [quote_id] = strings(&call.params, ["quote_id"])?;
            match service.cancel(quote_id).await {
                Ok(()) => Ok(Value::Bool(true)),
                Err(QuoteError::Refused(Error::UnknownQuote(_))) => Err(quote_not_found()),
                Err(QuoteError::Refused(Error::QuoteInUse(_))) => {
                    Err(Failure::new(-1104, "Quote in use"))
                }
                Err(e) => Err(quote_failure(e)),
            }
        }
        "transfer.status" => {
            let [quote_id] = strings(&call.params, ["quote_id"])?;
            let report = service.report(quote_id).ok_or_else(quote_not_found)?;
            Ok(report_json(&report))
        }
        "transfer.notify" => {
            let [quote_id] = strings(&call.params, ["quote_id"])?;
            service
                .notify(quote_id)
                .then_some(Value::Bool(true))
                .ok_or_else(quote_not_found)
        }
        _ => Err(Failure::new(-32601, "Method not found")),
    }
}

fn quote_json(quote: &Quote) -> Value {
    let mut json = json!({
        "quote_id": quote.quote_id,
        "asset_id": quote.asset_id,
        "fee_amount": quote.fee_amount.to_string(),
        "invoice": quote.invoice.invoice_string(),
        "max_vsize": quote.max_vsize.to_string(),
        "expires_at": quote.expires_at.to_string(),
    });
    if let Some(topup) = &quote.topup {
        json["topup_sats"] = Value::String(topup.sats.to_string());
    }
    json
}

fn quote_failure(error: QuoteError) -> Failure {
    match error {
        QuoteError::Refused(Error::AssetNotAccepted(_)) => {
            Failure::new(-1101, "Asset not accepted")
        }
        QuoteError::Refused(Error::ParentTooLarge { max, .. }) => Failure::with(
            -1102,
            "Transaction too large",
            json!({"max_vsize": max.to_string()}),
        ),
        QuoteError::Refused(Error::InvalidTopup { field, .. }) => invalid(&[field]),
        QuoteError::Refused(Error::ClientRefMismatch) => invalid(&["client_ref"]),
        QuoteError::Refused(Error::InvalidPow { difficulty }) => Failure::with(
            -1105,
            "Invalid proof of work",
            json!({"pow_difficulty": difficulty.to_string()}),
        ),
        QuoteError::Busy => Failure::with(
            -1103,
            "Too many requests",
            json!({"retry_after_secs": RETRY_AFTER_SECS.to_string()}),
        ),
        // our own trouble: logged by the service, and none of the wallet's business
        QuoteError::Refused(_) | QuoteError::Unavailable => not_accepting(),
    }
}

/// Leaves out what isn't known or doesn't apply.
fn report_json(report: &Report) -> Value {
    let fields = [
        ("txid", report.txid.map(|t| t.to_string())),
        ("child_txid", report.child_txid.map(|t| t.to_string())),
        ("fee_rate", report.fee_rate.map(|r| r.to_string())),
        ("confirmations", report.confirmations.map(|c| c.to_string())),
        ("reason", report.reason.clone()),
        ("topup_txid", report.topup_txid.map(|t| t.to_string())),
    ];
    let mut json = json!({"state": report.state, "released": report.released});
    for (name, value) in fields {
        if let Some(value) = value {
            json[name] = Value::String(value);
        }
    }
    json
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970")
        .as_secs()
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::service::tests::{FAKE_POW_DIFFICULTY, fake};

    /// The sponsor refuses any asset but one, and is out of funds for that one.
    fn service() -> Service {
        let submitted = Report {
            state: "submitted",
            released: true,
            txid: Some(
                "cbcc7a7e01884c0493372da517f21cf52d90bf9715868086a1bdbaea5ddde5f6"
                    .parse()
                    .unwrap(),
            ),
            child_txid: Some(
                "0949f665e0563c0a769aee4dbea0f71f958b183985ab892e7745d3c67a0560a0"
                    .parse()
                    .unwrap(),
            ),
            fee_rate: Some(2),
            confirmations: Some(0),
            reason: None,
            topup_txid: None,
        };
        let reports = HashMap::from([("known".to_string(), submitted)]);
        fake(reports, |request| {
            match (request.asset_id.as_str(), request.vsize) {
                _ if request.client_ref.as_deref() == Some(USED_REF) => {
                    Err(Error::ClientRefMismatch)
                }
                _ if request.topup.as_ref().is_some_and(|t| t.sats > 10_000) => {
                    Err(Error::InvalidTopup {
                        field: "topup_sats",
                        reason: "too many".to_string(),
                    })
                }
                ("rgb:usdt", vsize @ 1_001..) => Err(Error::ParentTooLarge { vsize, max: 1_000 }),
                ("rgb:usdt", _) => Err(Error::NoFunds(5_000)),
                (asset_id, _) => Err(Error::AssetNotAccepted(asset_id.to_string())),
            }
        })
    }

    /// A `client_ref` the fake treats as already used by an earlier quote with other params, so it
    /// refuses it as the real Fee Sponsor would. It is well formed, to get past the API's own checks.
    const USED_REF: &str = "used-used-used-used-used-used-used";

    fn ask(body: &str) -> Value {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(reply(&service(), body.as_bytes()))
    }

    fn call(method: &str, params: Value) -> Value {
        ask(&json!({"jsonrpc": "2.0", "id": 7, "method": method, "params": params}).to_string())
    }

    /// `params` with a `client_ref` and a proof of work for the fake, where not given.
    fn proved(mut params: Value) -> Value {
        let map = params.as_object_mut().unwrap();
        let client_ref = map
            .entry("client_ref")
            .or_insert(json!("5f0c2e9a41d87b36c0e4a9f1d2b7c683"));
        let client_ref = client_ref.as_str().unwrap_or_default().to_string();
        if !map.contains_key("pow_nonce") {
            let timestamp = map.get("pow_timestamp").and_then(Value::as_str);
            let timestamp = timestamp.and_then(|t| t.parse().ok()).unwrap_or_else(now);
            let proof = Proof::solve(&client_ref, timestamp, FAKE_POW_DIFFICULTY);
            map.entry("pow_timestamp")
                .or_insert(json!(proof.timestamp.to_string()));
            map.insert("pow_nonce".to_string(), json!(proof.nonce));
        }
        params
    }

    fn error(reply: &Value) -> (i64, Value) {
        assert!(reply.get("result").is_none(), "{reply}");
        let error = &reply["error"];
        assert!(error["message"].is_string());
        (error["code"].as_i64().unwrap(), error["data"].clone())
    }

    #[test]
    fn malformed_requests_are_refused() {
        for (body, code, id) in [
            ("{", -32700, json!(null)),
            ("", -32700, json!(null)),
            ("3", -32600, json!(null)),
            // batches
            (
                r#"[{"jsonrpc":"2.0","id":1,"method":"server.info"}]"#,
                -32600,
                json!(null),
            ),
            // notifications
            (
                r#"{"jsonrpc":"2.0","method":"server.info"}"#,
                -32600,
                json!(null),
            ),
            (
                r#"{"jsonrpc":"2.0","id":{},"method":"server.info"}"#,
                -32600,
                json!(null),
            ),
            (
                r#"{"jsonrpc":"1.0","id":1,"method":"server.info"}"#,
                -32600,
                json!(1),
            ),
            (
                r#"{"jsonrpc":"2.0","id":"a","method":5}"#,
                -32600,
                json!("a"),
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"server.info","params":[]}"#,
                -32602,
                json!(1),
            ),
            (
                r#"{"jsonrpc":"2.0","id":1,"method":"nope"}"#,
                -32601,
                json!(1),
            ),
        ] {
            let reply = ask(body);
            assert_eq!(error(&reply).0, code, "{body}");
            assert_eq!(reply["id"], id, "{body}");
            assert_eq!(reply["jsonrpc"], "2.0");
        }
    }

    #[test]
    fn info_and_assets_are_served() {
        let reply = ask(r#"{"jsonrpc":"2.0","id":"x","method":"server.info","params":null}"#);
        assert_eq!(reply["id"], "x");
        let info = &reply["result"];
        assert_eq!(info["protocol_version"], "0.1");
        assert_eq!(info["accepting_quotes"], true);
        assert_eq!(info["network"], "regtest");
        assert_eq!(info["quote_ttl_secs"], "3600");
        assert_eq!(info["min_retention_grace_secs"], "86400");
        assert_eq!(info["max_retention_grace_secs"], "172800");
        assert_eq!(info["status_retention_secs"], "604800");
        assert_eq!(info["pow_difficulty"], "8");
        assert_eq!(info["max_pow_difficulty"], "24");
        assert_eq!(info["settle_confirmations"], "1");
        assert_eq!(info["invoice_type"], "blinded");
        assert!(decimal(info["current_time"].as_str().unwrap()).unwrap() > 1_700_000_000);

        let asset = json!({
            "asset_id": "rgb:usdt",
            "units_per_sat": {"numerator": "1", "denominator": "1"},
            "min_fee_amount": "450",
            "max_fee_amount": "2320",
        });
        assert_eq!(
            call("asset.list", json!({}))["result"],
            json!({
                "assets": [asset],
                "fee_rate": "2",
                "child_vsize": "160",
                "topup_vsize": "43",
                "max_topup_sats": "10000",
                "min_vsize": "65",
                "max_vsize": "1000",
            })
        );
    }

    #[test]
    fn quote_requests_are_checked() {
        let quote = |params| error(&call("quote.create", proved(params)));
        let fields = |names: &[&str]| json!({"fields": names});
        assert_eq!(quote(json!({})), (-1300, fields(&["asset_id", "vsize"])));
        assert_eq!(
            quote(json!({"asset_id": "rgb:usdt", "vsize": null})),
            (-1300, fields(&["vsize"]))
        );
        assert_eq!(
            quote(json!({"asset_id": 1, "vsize": 300})),
            (-1200, fields(&["asset_id", "vsize"]))
        );
        for vsize in [
            "",
            "+300",
            "-1",
            "3e2",
            "300.0",
            " 300",
            "0",
            "64",
            "99999999999999999999",
        ] {
            assert_eq!(
                quote(json!({"asset_id": "rgb:usdt", "vsize": vsize})),
                (-1200, fields(&["vsize"])),
                "{vsize}"
            );
        }
        let sized = |asset_id, vsize| quote(json!({"asset_id": asset_id, "vsize": vsize}));
        assert_eq!(sized("rgb:other", "300"), (-1101, Value::Null));
        assert_eq!(
            sized("rgb:usdt", "1001"),
            (-1102, json!({"max_vsize": "1000"}))
        );
        assert_eq!(sized("rgb:usdt", "300"), (-1100, Value::Null));

        let topped_up = |extra: Value| {
            let mut params = json!({"asset_id": "rgb:usdt", "vsize": "300"});
            params
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            quote(params)
        };
        assert_eq!(
            topped_up(json!({"topup_sats": "3000"})),
            (-1300, fields(&["topup_address"]))
        );
        assert_eq!(
            topped_up(json!({"topup_address": "bcrt1p..."})),
            (-1200, fields(&["topup_address"]))
        );
        for sats in [json!(3000), json!("3e3"), json!("-1")] {
            assert_eq!(
                topped_up(json!({"topup_sats": sats, "topup_address": "bcrt1p..."})),
                (-1200, fields(&["topup_sats"])),
                "{sats}"
            );
        }
        assert_eq!(
            topped_up(json!({"topup_sats": "10001", "topup_address": "bcrt1p..."})),
            (-1200, fields(&["topup_sats"]))
        );
        // past the checks, to the sponsor
        assert_eq!(
            topped_up(json!({"topup_sats": "3000", "topup_address": "bcrt1p..."})),
            (-1100, Value::Null)
        );

        let short = "a".repeat(31);
        let long = "a".repeat(65);
        for client_ref in [
            json!(1),
            json!(short),
            json!(long),
            json!("a".repeat(31) + "!"),
        ] {
            assert_eq!(
                topped_up(json!({"client_ref": client_ref})),
                (-1200, fields(&["client_ref"])),
                "{client_ref}"
            );
        }
        // a valid one goes on to the sponsor, which knows this one with other params
        let fine = "0123456789abcdefABCDEF_-01234567";
        assert_eq!(topped_up(json!({"client_ref": fine})), (-1100, Value::Null));
        assert_eq!(
            topped_up(json!({"client_ref": USED_REF})),
            (-1200, fields(&["client_ref"]))
        );
    }

    #[test]
    fn quotes_need_a_proof_of_work() {
        let quote = |params| error(&call("quote.create", params));
        let fields = |names: &[&str]| json!({"fields": names});
        let request = json!({"asset_id": "rgb:usdt", "vsize": "300"});
        assert_eq!(
            quote(request.clone()),
            (-1300, fields(&["client_ref", "pow_timestamp", "pow_nonce"]))
        );
        let with = |extra: Value| {
            let mut params = proved(request.clone());
            let extra = extra.as_object().unwrap().clone();
            params.as_object_mut().unwrap().extend(extra);
            quote(params)
        };
        for nonce in ["", "é", "\n"] {
            assert_eq!(
                with(json!({"pow_nonce": nonce})),
                (-1200, fields(&["pow_nonce"]))
            );
        }
        assert_eq!(
            with(json!({"pow_nonce": "a".repeat(65)})),
            (-1200, fields(&["pow_nonce"]))
        );
        assert_eq!(
            with(json!({"pow_timestamp": "soon"})),
            (-1200, fields(&["pow_timestamp"]))
        );
        let refused = (-1105, json!({"pow_difficulty": "8"}));
        // 0007eeb3...: 13 zero bits, but long ago
        let old = json!({"pow_timestamp": "1791367210", "pow_nonce": "631"});
        assert_eq!(with(old), refused);
        // too few zero bits now
        let client_ref = "5f0c2e9a41d87b36c0e4a9f1d2b7c683";
        let weak = (0..)
            .map(|n| Proof {
                timestamp: now(),
                nonce: n.to_string(),
            })
            .find(|p| p.zero_bits(client_ref) < FAKE_POW_DIFFICULTY)
            .unwrap();
        let weak = json!({"pow_timestamp": weak.timestamp.to_string(), "pow_nonce": weak.nonce});
        assert_eq!(with(weak), refused);
        // a good one goes on to the sponsor
        assert_eq!(with(json!({})), (-1100, Value::Null));
    }

    #[test]
    fn quotes_are_cancelled_only_before_a_payment() {
        let cancel = |params| error(&call("quote.cancel", params));
        assert_eq!(cancel(json!({})).0, -1300);
        assert_eq!(cancel(json!({"quote_id": "other"})).0, -1400);
        assert_eq!(cancel(json!({"quote_id": "known"})).0, -1104);
    }

    #[test]
    fn transfers_are_reported() {
        let known = json!({"quote_id": "known"});
        assert_eq!(
            call("transfer.status", known.clone())["result"],
            json!({
                "state": "submitted",
                "released": true,
                "txid": "cbcc7a7e01884c0493372da517f21cf52d90bf9715868086a1bdbaea5ddde5f6",
                "child_txid": "0949f665e0563c0a769aee4dbea0f71f958b183985ab892e7745d3c67a0560a0",
                "fee_rate": "2",
                "confirmations": "0",
            })
        );
        assert_eq!(call("transfer.notify", known)["result"], true);
        for method in ["transfer.status", "transfer.notify"] {
            assert_eq!(error(&call(method, json!({"quote_id": "other"}))).0, -1400);
            assert_eq!(error(&call(method, json!({}))).0, -1300);
        }
    }
}
