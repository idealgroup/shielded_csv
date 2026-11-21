//! Claim tools for the faucet page's direct claims. No wallet or browser storage bindings.

use glass_core::hash::Digest;
use glass_wallet::faucet_tokens::{self, DayKey};
use glass_wallet::request::{Chain, PaymentRequest};
use wasm_bindgen::prelude::*;

fn error(message: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&message.to_string())
}

/// The request a claim is paid to, from an address or request pasted for
/// the network on `chain` ("main", "test" or "local", network.json's).
#[wasm_bindgen]
pub fn destination(input: &str, courier: &str, chain: &str) -> Result<String, JsValue> {
    let chain = match chain {
        "main" => Chain::Main,
        "test" => Chain::Test,
        "local" => Chain::Local,
        _ => return Err(error("chain must be \"main\", \"test\" or \"local\"")),
    };
    let mut request = PaymentRequest::parse(input, chain).map_err(error)?;
    if request.amount.is_some() {
        return Err(error(
            "Use an address or payment request with no fixed amount.",
        ));
    }
    match request.courier.as_deref() {
        Some(request_courier) if request_courier == courier => return Ok(input.trim().to_owned()),
        Some(_) => {
            return Err(error(
                "This payment request uses a different courier. Use an address from this network's wallet.",
            ));
        }
        None if request.signature.is_some() => {
            return Err(error(
                "Use an unsigned address or a request that names this network's courier.",
            ));
        }
        None => request.courier = Some(courier.to_owned()),
    }
    request.encode().map_err(error)
}

#[wasm_bindgen]
pub fn token_requests(
    key: &[u8],
    issuer: &str,
    provider: &str,
    keys: JsValue,
) -> Result<String, JsValue> {
    let key: &Digest = key.try_into().map_err(|_| error("Invalid claim key."))?;
    let keys: Vec<DayKey> = serde_wasm_bindgen::from_value(keys).map_err(error)?;
    faucet_tokens::requests(key, issuer, provider, &keys)
        .map(hex::encode)
        .map_err(error)
}

#[wasm_bindgen]
pub fn finish_tokens(
    key: &[u8],
    issuer: &str,
    provider: &str,
    keys: JsValue,
    responses: &str,
) -> Result<JsValue, JsValue> {
    let key: &Digest = key.try_into().map_err(|_| error("Invalid claim key."))?;
    let keys: Vec<DayKey> = serde_wasm_bindgen::from_value(keys).map_err(error)?;
    let responses = hex::decode(responses).map_err(error)?;
    let tokens = faucet_tokens::tokens(key, issuer, provider, &keys, &responses).map_err(error)?;
    serde_wasm_bindgen::to_value(&tokens).map_err(error)
}
