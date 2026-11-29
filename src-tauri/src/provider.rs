//! The only RPC boundary in the app (docs/ARCHITECTURE.md §2).
//!
//! Read-only by design (docs/THREAT_MODEL.md §2): requests are built
//! through [`RpcRequest`], which refuses any method outside
//! [`ALLOWED_METHODS`]. There is deliberately no generic passthrough — a
//! future contributor cannot accidentally route `sendTransaction` through
//! here without hitting the whitelist and the unit test that guards it.
//!
//! The [`ChainProvider`] trait is the seam where a Helius-backed transport
//! (API key, webhooks) drops in later with zero changes to callers.

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;
use tokio::net::TcpStream;
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

/// Read-only JSON-RPC methods this app may call. Anything else is rejected
/// at request construction time, not at review time.
pub const ALLOWED_METHODS: &[&str] = &[
    "getAccountInfo",
    "getProgramAccounts",
    "getSignaturesForAddress",
    "getSlot",
    "getTokenAccountBalance",
    "getTokenLargestAccounts",
    "getTokenSupply",
    "getTransaction",
    "logsSubscribe",
    "logsUnsubscribe",
];

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("method '{0}' is not on the read-only whitelist")]
    MethodNotAllowed(String),
    #[error("transport error: {0}")]
    Transport(Box<tokio_tungstenite::tungstenite::Error>),
    #[error("endpoint returned an error: {0}")]
    Rpc(String),
    #[error("protocol violation: {0}")]
    Protocol(String),
}

impl From<tokio_tungstenite::tungstenite::Error> for ProviderError {
    fn from(error: tokio_tungstenite::tungstenite::Error) -> Self {
        ProviderError::Transport(Box::new(error))
    }
}

/// A JSON-RPC request whose method is guaranteed to be on the whitelist.
#[derive(Debug, Clone)]
pub struct RpcRequest {
    pub id: u64,
    pub method: &'static str,
    pub params: Value,
}

impl RpcRequest {
    pub fn new(id: u64, method: &str, params: Value) -> Result<Self, ProviderError> {
        let method = ALLOWED_METHODS
            .iter()
            .find(|allowed| **allowed == method)
            .copied()
            .ok_or_else(|| ProviderError::MethodNotAllowed(method.to_string()))?;
        Ok(Self { id, method, params })
    }

    fn to_json(&self) -> Value {
        json!({ "jsonrpc": "2.0", "id": self.id, "method": self.method, "params": self.params })
    }
}

/// A normalized pool-program log notification, transport-independent.
#[derive(Debug, Clone, Serialize)]
pub struct LogNotification {
    pub signature: String,
    pub slot: u64,
    pub program: String,
    pub logs: Vec<String>,
    /// Raw server-side subscription id (diagnostics).
    #[serde(skip)]
    pub subscription_id: u64,
}

/// An SPL-token mint account, decoded from raw account data.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MintAccount {
    pub supply_raw: u64,
    pub decimals: u8,
    /// `None` = authority revoked.
    pub mint_authority: Option<String>,
    /// `None` = authority revoked.
    pub freeze_authority: Option<String>,
}

#[derive(Debug, Error)]
pub enum MintParseError {
    #[error("mint account data is {0} bytes; expected at least 82 (SPL token layout)")]
    BadLength(usize),
    #[error("mint account is not initialized")]
    NotInitialized,
}

/// Length of the base SPL mint layout. Token-2022 mints (pump.fun's CreateV2
/// launches among them) keep this exact layout at the front of the account
/// and append extension TLVs after it, so a mint is `>= 82` bytes.
const SPL_MINT_BASE_LEN: usize = 82;
/// Length of the classic SPL *token account* layout. Callers pass addresses
/// taken from token-balance mint fields, but a stray account must never read
/// back as a mint, so the classic account length is refused outright.
const SPL_TOKEN_ACCOUNT_LEN: usize = 165;

/// Decode an SPL token mint. Hand-rolled (no spl-token dep) — the layout is
/// part of the teaching value, and one less dependency is one less
/// supply-chain surface. Accepts Token-2022 mints: their base fields sit at
/// the same offsets, with extensions trailing (their owner program,
/// `TokenzQdB…`, is what actually distinguishes them on-chain).
pub fn parse_mint_account(data: &[u8]) -> Result<MintAccount, MintParseError> {
    if data.len() < SPL_MINT_BASE_LEN || data.len() == SPL_TOKEN_ACCOUNT_LEN {
        return Err(MintParseError::BadLength(data.len()));
    }
    if data[45] == 0 {
        return Err(MintParseError::NotInitialized);
    }
    let base = &data[..SPL_MINT_BASE_LEN];
    let authority = |tag: u8, key: &[u8]| {
        if tag == 0 {
            None
        } else {
            // SPL pubkeys are displayed base58, not base64.
            Some(base58_encode(key))
        }
    };
    Ok(MintAccount {
        supply_raw: u64::from_le_bytes(base[36..44].try_into().map_err(
            |_| MintParseError::BadLength(data.len()),
        )?),
        decimals: base[44],
        mint_authority: authority(base[0], &base[4..36]),
        freeze_authority: authority(base[46], &base[47..79]),
    })
}

fn base58_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 58] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
    let mut digits = vec![0u8; bytes.len() * 138 / 100 + 1];
    let mut length = 0usize;
    for &byte in bytes {
        let mut carry = u32::from(byte);
        let mut index = 0;
        // Run the carry through the active digits; a byte that fits without
        // overflow still lands in digits[0], so `index` (not an overflow
        // counter) is what advances the significant length.
        while carry > 0 || index < length {
            carry += u32::from(digits[index]) << 8;
            digits[index] = (carry % 58) as u8;
            carry /= 58;
            index += 1;
        }
        length = index;
    }
    let mut zeros = 0usize;
    while zeros < bytes.len() && bytes[zeros] == 0 {
        zeros += 1;
    }
    let mut encoded = String::with_capacity(zeros + length);
    for _ in 0..zeros {
        encoded.push('1');
    }
    for digit in digits[..length].iter().rev() {
        encoded.push(ALPHABET[*digit as usize] as char);
    }
    encoded
}

/// A token account entry from `getTokenLargestAccounts`.
#[derive(Debug, Clone, Deserialize)]
pub struct HolderAmount {
    pub address: String,
    pub amount_raw: u64,
}

/// The seam for swapping transports (public websocket now, Helius later).
///
/// Read methods open no subscriptions: they send one request and wait for
/// the matching response, skipping anything else on the socket.
#[async_trait]
pub trait ChainProvider: Send {
    /// Next matching log notification, or an error (caller decides whether to
    /// reconnect based on it).
    async fn next_event(&mut self) -> Result<LogNotification, ProviderError>;

    /// (Re)subscribe to program-log mentions. Called after every connect.
    async fn subscribe_program_logs(
        &mut self,
        programs: &[&str],
        commitment: &str,
    ) -> Result<(), ProviderError>;

    /// Mint account decoded from raw data. `Ok(None)` = account missing.
    async fn get_mint(&mut self, mint: &str) -> Result<Option<MintAccount>, ProviderError>;

    /// Largest token accounts for a mint (may be fewer than 20).
    async fn get_holders(&mut self, mint: &str) -> Result<Vec<HolderAmount>, ProviderError>;

    /// Fully parsed transaction (encoding `jsonParsed`), `None` if pruned.
    async fn get_parsed_transaction(
        &mut self,
        signature: &str,
    ) -> Result<Option<serde_json::Value>, ProviderError>;
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Inactivity ceiling for the log stream. The watched programs (Raydium,
/// Orca, pump.fun, PumpSwap) are among the busiest on Solana, so confirmed
/// transactions touching them arrive many times per minute — a socket that
/// has produced no frame at all for this long is silently stalled (proxy or
/// NAT killed the flow without a Close frame), not quiet. The listener's
/// reconnect loop treats this as a transport error and resubscribes.
const STREAM_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Shared, reconnect-safe budget for paid Helius read calls.
///
/// Streaming stays on the free public websocket by design; the key is
/// spent only on the targeted read calls the analysis stage makes
/// (parsed transactions, mint accounts, largest holders). Every spend is
/// counted against `cap` per day; when the cap is reached the provider
/// falls back to the public endpoint so the app keeps working.
///
/// The key is never logged and never appears in `Debug` output.
pub struct HeliusMeter {
    /// Interior-mutable so the first-run wizard can install a key at runtime.
    /// Still never logged and never appears in `Debug` output.
    api_key: Mutex<String>,
    cap: u64,
    state: Mutex<MeterState>,
    /// True once per day when the cap-block has been logged.
    cap_logged: AtomicBool,
}

#[derive(Debug)]
struct MeterState {
    /// Days since the Unix epoch — compared, not displayed, so timezone
    /// and calendar math never enter the picture.
    day: u64,
    used: u64,
}

impl std::fmt::Debug for HeliusMeter {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("HeliusMeter")
            .field("api_key", &"[redacted]")
            .field("cap", &self.cap)
            .field("state", &self.state)
            .finish()
    }
}

impl HeliusMeter {
    pub fn new(api_key: &str, cap: u64) -> Self {
        Self {
            api_key: Mutex::new(api_key.trim().to_string()),
            cap,
            state: Mutex::new(MeterState {
                day: today(),
                used: 0,
            }),
            cap_logged: AtomicBool::new(false),
        }
    }

    fn today() -> u64 {
        today()
    }

    fn endpoint(&self) -> String {
        let key = self
            .api_key
            .lock()
            .map(|key| key.clone())
            .unwrap_or_default();
        format!("https://mainnet.helius-rpc.com/?api-key={}", key)
    }

    /// Install or replace the key at runtime (first-run setup). An empty
    /// string disables paid enrichment; the public fallback keeps working.
    pub fn set_api_key(&self, api_key: &str) {
        if let Ok(mut key) = self.api_key.lock() {
            *key = api_key.trim().to_string();
        }
    }

    /// Spend one call if the daily budget allows. Rolls the counter over at
    /// each new day. `cap == 0` means unlimited (not recommended).
    pub fn try_spend(&self) -> bool {
        let Ok(mut state) = self.state.lock() else {
            return false; // poisoned meter must never block the public path
        };
        let today = Self::today();
        if state.day != today {
            state.day = today;
            state.used = 0;
            self.cap_logged.store(false, Ordering::Relaxed);
        }
        if self.cap != 0 && state.used >= self.cap {
            return false;
        }
        state.used += 1;
        true
    }

    pub fn used_today(&self) -> u64 {
        self.state.lock().map(|state| state.used).unwrap_or(0)
    }

    pub fn cap(&self) -> u64 {
        self.cap
    }

    pub fn enabled(&self) -> bool {
        self.api_key.lock().map(|key| !key.is_empty()).unwrap_or(false)
    }

    /// Log the cap-block at most once per day; returns true if this call
    /// performed the logging.
    pub fn log_cap_once(&self) -> bool {
        !self.cap_logged.swap(true, Ordering::Relaxed)
    }
}

fn today() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() / 86_400)
        .unwrap_or(0)
}

/// Websocket JSON-RPC provider for a standard Solana RPC endpoint.
///
/// Streaming (`logsSubscribe`/`next_event`) rides the websocket; the
/// one-shot read methods go over HTTP, because standard Solana websocket
/// endpoints do not serve generic JSON-RPC methods at all.
pub struct WsProvider {
    ws_url: String,
    http_url: String,
    http: reqwest::Client,
    stream: WsStream,
    /// Paid read budget; `None` = public endpoint for everything.
    helius: Option<Arc<HeliusMeter>>,
    /// subscription id (== request id we used) -> program id
    subscriptions: HashMap<u64, String>,
    next_id: u64,
}

impl WsProvider {
    pub async fn connect(ws_url: &str) -> Result<Self, ProviderError> {
        Self::connect_with_helius(ws_url, None).await
    }

    pub async fn connect_with_helius(
        ws_url: &str,
        helius: Option<Arc<HeliusMeter>>,
    ) -> Result<Self, ProviderError> {
        // rustls refuses to auto-pick a crypto provider when the crate
        // graph leaves the choice ambiguous; pin `ring` explicitly.
        // install_default is process-global and fails harmlessly if another
        // component already installed one.
        let _ = rustls::crypto::ring::default_provider().install_default();

        let (stream, _) = connect_async(ws_url).await?;
        let http_url = ws_url
            .replacen("wss://", "https://", 1)
            .replacen("ws://", "http://", 1);
        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .build()
            .map_err(|e| ProviderError::Protocol(format!("http client: {e}")))?;
        Ok(Self {
            ws_url: ws_url.to_string(),
            http_url,
            http,
            stream,
            helius,
            subscriptions: HashMap::new(),
            next_id: 1,
        })
    }

    pub fn url(&self) -> &str {
        &self.ws_url
    }

    /// Send one whitelisted read-only request over HTTP and return the
    /// `result` field. When a Helius budget is configured and has headroom
    /// the call is routed (and metered) there; any Helius failure falls
    /// back to the public endpoint so a paid-service hiccup never stalls
    /// analysis. HTTP keeps no connection state, so this is safe to call
    /// concurrently with the streaming loop on the same provider.
    async fn call(&mut self, method: &str, params: Value) -> Result<Value, ProviderError> {
        let request = RpcRequest::new(self.next_id, method, params)?;
        self.next_id += 1;

        if let Some(meter) = &self.helius {
            if meter.enabled() && meter.try_spend() {
                let started = std::time::Instant::now();
                match self.post(&meter.endpoint(), &request).await {
                    Ok(response) => {
                        tracing::debug!(
                            method,
                            latency_ms = started.elapsed().as_millis() as u64,
                            "helius read"
                        );
                        return Ok(response);
                    }
                    Err(error) => {
                        // Spend is already counted; the fallback call rides
                        // the free endpoint so nothing is lost.
                        tracing::warn!(%error, method, "helius read failed; using public endpoint");
                    }
                }
            } else if meter.enabled() && meter.log_cap_once() {
                tracing::info!(
                    used = meter.used_today(),
                    cap = meter.cap(),
                    "helius daily cap reached; enrichment reads use the public endpoint until tomorrow"
                );
            }
        }

        self.post(&self.http_url.clone(), &request).await
    }

    /// One POST of a whitelisted request; returns the `result` field.
    async fn post(&self, url: &str, request: &RpcRequest) -> Result<Value, ProviderError> {
        let response: Value = self
            .http
            .post(url)
            .json(&request.to_json())
            .send()
            .await
            .map_err(|e| ProviderError::Protocol(format!("{}: http send: {e}", request.method)))?
            .json()
            .await
            .map_err(|e| {
                ProviderError::Protocol(format!("{}: http decode: {e}", request.method))
            })?;
        if let Some(error) = response.get("error") {
            return Err(ProviderError::Rpc(format!("{}: {error}", request.method)));
        }
        Ok(response.get("result").cloned().unwrap_or(Value::Null))
    }

    async fn send(&mut self, request: &RpcRequest) -> Result<(), ProviderError> {
        let text = serde_json::to_string(&request.to_json())
            .map_err(|e| ProviderError::Protocol(format!("serialize request: {e}")))?;
        self.stream.send(Message::Text(text)).await?;
        Ok(())
    }
}

#[async_trait]
impl ChainProvider for WsProvider {
    async fn subscribe_program_logs(
        &mut self,
        programs: &[&str],
        commitment: &str,
    ) -> Result<(), ProviderError> {
        // The server assigns each subscription its own id, returned as the
        // `result` of our subscribe request — NOT our request id. Wait for
        // every confirmation and map server subscription id -> program.
        let mut pending: HashMap<u64, String> = HashMap::new();
        for program in programs {
            let id = self.next_id;
            self.next_id += 1;
            let request = RpcRequest::new(
                id,
                "logsSubscribe",
                json!([{ "mentions": [program] }, { "commitment": commitment }]),
            )?;
            self.send(&request).await?;
            pending.insert(id, (*program).to_string());
        }

        let mut mapped: HashMap<u64, String> = HashMap::new();
        while !pending.is_empty() {
            let frame =
                tokio::time::timeout(std::time::Duration::from_secs(30), self.stream.next())
                    .await
                    .map_err(|_| {
                        ProviderError::Protocol(
                            "timed out waiting for subscription confirmation".into(),
                        )
                    })?;
            match frame {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|e| ProviderError::Protocol(format!("bad json: {e}")))?;
                    if let Some(request_id) = value.get("id").and_then(Value::as_u64) {
                        let Some(program) = pending.remove(&request_id) else {
                            continue;
                        };
                        if let Some(error) = value.get("error") {
                            return Err(ProviderError::Rpc(format!("{program}: {error}")));
                        }
                        let subscription_id =
                            value.get("result").and_then(Value::as_u64).ok_or_else(|| {
                                ProviderError::Protocol(
                                    "subscription confirmation without numeric result".into(),
                                )
                            })?;
                        mapped.insert(subscription_id, program);
                    }
                    // Notifications can interleave before the final
                    // confirmation; they are safe to skip here.
                }
                Some(Ok(Message::Ping(_))) => {
                    self.stream.send(Message::Pong(Vec::new())).await?;
                }
                Some(Err(error)) => return Err(error.into()),
                _ => {
                    return Err(ProviderError::Protocol(
                        "stream ended during subscribe".into(),
                    ))
                }
            }
        }
        self.subscriptions = mapped;
        Ok(())
    }

    async fn next_event(&mut self) -> Result<LogNotification, ProviderError> {
        loop {
            // Idle ceiling: a fully silent socket for STREAM_IDLE_TIMEOUT is
            // a stall, not a quiet chain — surface it so the caller
            // reconnects instead of waiting on a dead stream forever.
            let frame = tokio::time::timeout(STREAM_IDLE_TIMEOUT, self.stream.next())
                .await
                .map_err(|_| {
                    ProviderError::Protocol(format!(
                        "no stream frame in {}s; treating socket as stalled",
                        STREAM_IDLE_TIMEOUT.as_secs()
                    ))
                })?;
            match frame {
                Some(Ok(Message::Text(text))) => {
                    let value: Value = serde_json::from_str(&text)
                        .map_err(|e| ProviderError::Protocol(format!("bad json: {e}")))?;

                    if let Some(subscription) = value
                        .pointer("/params/subscription")
                        .and_then(Value::as_u64)
                    {
                        let signature = value
                            .pointer("/params/result/value/signature")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ProviderError::Protocol("notification without signature".into())
                            })?;
                        let slot = value
                            .pointer("/params/result/context/slot")
                            .and_then(Value::as_u64)
                            .ok_or_else(|| {
                                ProviderError::Protocol("notification without slot".into())
                            })?;
                        let logs: Vec<String> = value
                            .pointer("/params/result/value/logs")
                            .and_then(Value::as_array)
                            .map(|entries| {
                                entries
                                    .iter()
                                    .filter_map(|entry| entry.as_str().map(str::to_string))
                                    .collect()
                            })
                            .unwrap_or_default();
                        let program = self
                            .subscriptions
                            .get(&subscription)
                            .cloned()
                            .unwrap_or_else(|| format!("<unmapped sub={subscription}>"));
                        return Ok(LogNotification {
                            signature: signature.to_string(),
                            slot,
                            program,
                            logs,
                            subscription_id: subscription,
                        });
                    }

                    if let Some(error) = value.get("error") {
                        return Err(ProviderError::Rpc(error.to_string()));
                    }
                    // Subscription confirmations and stray messages: ignore.
                }
                Some(Ok(Message::Ping(_))) => {
                    self.stream.send(Message::Pong(Vec::new())).await?;
                }
                Some(Ok(Message::Close(frame))) => {
                    return Err(ProviderError::Protocol(format!(
                        "endpoint closed the socket: {frame:?}"
                    )));
                }
                Some(Err(error)) => return Err(error.into()),
                Some(Ok(_)) => {}
                None => return Err(ProviderError::Protocol("stream ended".into())),
            }
        }
    }

    async fn get_mint(&mut self, mint: &str) -> Result<Option<MintAccount>, ProviderError> {
        use base64::Engine;
        let result = self
            .call("getAccountInfo", json!([mint, { "encoding": "base64" }]))
            .await?;
        let Some(value) = result.get("value") else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let data = value
            .get("data")
            .and_then(Value::as_array)
            .and_then(|pair| pair.first())
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::Protocol("getAccountInfo without data".into()))?;
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|e| ProviderError::Protocol(format!("base64 mint data: {e}")))?;
        parse_mint_account(&bytes)
            .map(Some)
            .map_err(|e| ProviderError::Protocol(e.to_string()))
    }

    async fn get_holders(&mut self, mint: &str) -> Result<Vec<HolderAmount>, ProviderError> {
        let result = self
            .call(
                "getTokenLargestAccounts",
                json!([mint, { "commitment": "confirmed" }]),
            )
            .await?;
        let value = result
            .get("value")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let holders = value
            .iter()
            .filter_map(|entry| {
                let address = entry.get("address").and_then(Value::as_str)?.to_string();
                let amount_raw: u64 = entry.get("amount").and_then(Value::as_str)?.parse().ok()?;
                Some(HolderAmount {
                    address,
                    amount_raw,
                })
            })
            .collect();
        Ok(holders)
    }

    async fn get_parsed_transaction(
        &mut self,
        signature: &str,
    ) -> Result<Option<serde_json::Value>, ProviderError> {
        let result = self
            .call(
                "getTransaction",
                json!([
                    signature,
                    {
                        "encoding": "jsonParsed",
                        "commitment": "confirmed",
                        // launchpad txs are versioned; without this the
                        // endpoint refuses them outright (-32015)
                        "maxSupportedTransactionVersion": 1
                    }
                ]),
            )
            .await?;
        if result.is_null() {
            Ok(None)
        } else {
            Ok(Some(result))
        }
    }
}

/// Real Token-2022 mint account (mainnet, pump.fun CreateV2 launch,
/// 395 bytes with metadata extensions). Used as a parser fixture.
#[cfg(test)]
const TOKEN2022_MINT_B64: &str = concat!(
    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACNSf0aBwAGAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    "AAAAAAAAAAAAAAAAAAAAAAAAAAAAARIAQAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAPY78aymVACSg9YK7Zze",
    "dnLZdOmfKthRS0V1/Y7DFkd/EwCdAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA9jvxrKZUAJKD1grtnN52ctl0",
    "6Z8q2FFLRXX9jsMWR38GAAAAbGFwdG9wBAAAAGxwdHBDAAAAaHR0cHM6Ly9pcGZzLmlvL2lwZnMvUW1kRG5XZlN1cmF1NzI0",
    "bnF5OTZ0VU5ORWFFWmNYSDhTYUdkREQzZnQ1R3NHcQAAAAA=",
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base58_matches_reference_vectors() {
        // Vectors cross-checked against the reference base58 implementation.
        assert_eq!(base58_encode(&[]), "");
        assert_eq!(base58_encode(&[0x00]), "1");
        assert_eq!(base58_encode(&[0x00, 0x00]), "11");
        assert_eq!(base58_encode(&[0x01]), "2");
        assert_eq!(base58_encode(&[0x3d]), "24"); // 61 = 1*58 + 3
        let seq: Vec<u8> = (0..32).collect();
        assert_eq!(
            base58_encode(&seq),
            "1thX6LZfHDZZKUs92febYZhYRcXddmzfzF2NvTkPNE"
        );
        assert_eq!(
            base58_encode(&[0xff; 32]),
            "JEKNVnkbo3jma5nREBBJCDoXFVeKkD56V3xKrvRmWxFG"
        );
    }

    #[test]
    fn parse_mint_decodes_authority_base58() {
        // Real layout: supply 1_000_000 at [36..44], decimals 6, mint
        // authority COption(1) + a key of all-0x01 bytes, freeze revoked.
        let mut data = [0u8; 82];
        data[0] = 1;
        data[4..36].fill(0x01);
        data[36..44].copy_from_slice(&1_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1; // initialized
        let mint = parse_mint_account(&data).expect("parses");
        assert_eq!(
            mint.mint_authority.as_deref(),
            Some("4vJ9JU1bJJE96FWSJKvHsmmFADCg4gpZQff4P3bkLKi")
        );
        assert_eq!(mint.freeze_authority, None);
        assert_eq!(mint.supply_raw, 1_000_000);
        assert_eq!(mint.decimals, 6);
    }

    #[test]
    fn whitelist_rejects_everything_not_readonly() {
        assert!(RpcRequest::new(1, "sendTransaction", json!([])).is_err());
        assert!(RpcRequest::new(1, "simulateTransaction", json!([])).is_err());
        assert!(RpcRequest::new(1, "signAndSendTransaction", json!([])).is_err());
        assert!(RpcRequest::new(1, "requestAirdrop", json!([])).is_err());
        assert!(RpcRequest::new(1, "getBalance", json!([])).is_err()); // not needed either
    }

    #[test]
    fn whitelist_accepts_readonly_methods() {
        for method in ALLOWED_METHODS {
            assert!(
                RpcRequest::new(1, method, json!([])).is_ok(),
                "{method} should be allowed"
            );
        }
    }

    #[test]
    fn meter_counts_spend_until_cap() {
        let meter = HeliusMeter::new("test-key", 2);
        assert!(meter.enabled());
        assert!(meter.try_spend());
        assert!(meter.try_spend());
        assert_eq!(meter.used_today(), 2);
        // cap reached: further spends denied, public fallback takes over
        assert!(!meter.try_spend());
        assert_eq!(meter.used_today(), 2);
    }

    #[test]
    fn meter_cap_of_zero_is_unlimited() {
        let meter = HeliusMeter::new("test-key", 0);
        for _ in 0..10 {
            assert!(meter.try_spend());
        }
        assert_eq!(meter.used_today(), 10);
    }

    #[test]
    fn meter_debug_never_prints_the_key() {
        let meter = HeliusMeter::new("super-secret-key", 5);
        let text = format!("{meter:?}");
        assert!(!text.contains("super-secret-key"));
        assert!(text.contains("[redacted]"));
    }

    #[test]
    fn meter_set_api_key_applies_at_runtime() {
        let meter = HeliusMeter::new("", 5);
        assert!(!meter.enabled());
        meter.set_api_key("  live-key  "); // trims like fresh installs do
        assert!(meter.enabled());
        assert_eq!(
            meter.endpoint(),
            "https://mainnet.helius-rpc.com/?api-key=live-key"
        );
        meter.set_api_key("");
        assert!(!meter.enabled());
    }

    #[test]
    fn meter_endpoint_carries_the_key_as_a_query_param() {
        let meter = HeliusMeter::new("abc123", 5);
        assert_eq!(
            meter.endpoint(),
            "https://mainnet.helius-rpc.com/?api-key=abc123"
        );
    }

    #[test]
    fn cap_block_logs_at_most_once() {
        let meter = HeliusMeter::new("test-key", 1);
        assert!(meter.try_spend());
        assert!(!meter.try_spend());
        assert!(meter.log_cap_once());
        assert!(!meter.log_cap_once());
    }

    #[test]
    fn token_2022_mint_with_extensions_parses_base_layout() {
        use base64::Engine;
        // Real mainnet pump.fun CreateV2 mint (395 bytes, Token-2022 with
        // metadata extensions; authorities revoked, supply 2e15, decimals 6).
        // The base SPL layout sits at the front of the account data; the
        // extensions after byte 82 must not disqualify the parse.
        let data = base64::engine::general_purpose::STANDARD
            .decode(TOKEN2022_MINT_B64)
            .expect("fixture decodes");
        assert_eq!(data.len(), 395);
        let mint = parse_mint_account(&data).expect("token-2022 mint parses");
        assert_eq!(mint.supply_raw, 2_000_000_000_000_000);
        assert_eq!(mint.decimals, 6);
        assert_eq!(mint.mint_authority, None);
        assert_eq!(mint.freeze_authority, None);
    }

    #[test]
    fn token_2022_mint_with_freeze_authority_reads_it() {
        // Same layout, but the freeze COption tag is set — the authority key
        // must decode from the classic offset regardless of trailing data.
        let mut data = vec![0u8; 395];
        data[36..44].copy_from_slice(&1_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1; // initialized
        data[46] = 1; // freeze authority present
        data[47..79].fill(0x01);
        let mint = parse_mint_account(&data).expect("parses");
        assert_eq!(mint.freeze_authority.as_deref(), Some("4vJ9JU1bJJE96FWSJKvHsmmFADCg4gpZQff4P3bkLKi"));
    }

    #[test]
    fn classic_token_account_layout_is_not_a_mint() {
        // A classic SPL token account is 165 bytes; its first 82 bytes can
        // look superficially mint-like. It must never parse as a mint.
        let mut data = vec![0u8; 165];
        data[0] = 1;
        data[36..44].copy_from_slice(&1_000_000u64.to_le_bytes());
        data[44] = 6;
        data[45] = 1;
        assert!(parse_mint_account(&data).is_err());
    }
}

