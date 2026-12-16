//! Zebra JSON-RPC client
//!
//! Used for live mode to get real-time block updates.
//! Falls back from RocksDB secondary mode when that doesn't work.

use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Zebra RPC client
pub struct ZebraRpc {
    client: Client,
    url: String,
    auth: Option<(String, String)>,
}

#[derive(Serialize)]
struct RpcRequest<'a> {
    jsonrpc: &'a str,
    id: &'a str,
    method: &'a str,
    params: Vec<serde_json::Value>,
}

#[derive(Deserialize, Debug)]
struct RpcResponse<T> {
    result: Option<T>,
    error: Option<RpcError>,
}

#[derive(Deserialize, Debug)]
struct RpcError {
    code: i32,
    message: String,
}

#[derive(Deserialize, Debug)]
struct BlockchainInfo {
    blocks: u64,
    bestblockhash: String,
}

#[derive(Deserialize, Debug)]
pub struct BlockInfo {
    pub hash: String,
    pub height: u64,
    pub time: u64,
    pub tx: Vec<String>,
    #[serde(default)]
    pub previousblockhash: Option<String>,
    // Header fields
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub difficulty: f64,
    #[serde(default)]
    pub bits: String,
    #[serde(default)]
    pub nonce: String,
    #[serde(default)]
    pub merkleroot: String,
    #[serde(default)]
    pub finalsaplingroot: Option<String>,
    #[serde(default)]
    pub size: u64,
}

impl ZebraRpc {
    /// Create new RPC client from environment
    pub fn from_env() -> Result<Self, String> {
        let url = std::env::var("ZEBRA_RPC_URL")
            .unwrap_or_else(|_| "http://127.0.0.1:8232".to_string());

        // Try cookie file first
        let auth = if let Ok(cookie_path) = std::env::var("ZEBRA_RPC_COOKIE_FILE") {
            let path = PathBuf::from(&cookie_path);
            if path.exists() {
                match std::fs::read_to_string(&path) {
                    Ok(cookie) => {
                        let parts: Vec<&str> = cookie.trim().split(':').collect();
                        if parts.len() == 2 {
                            Some((parts[0].to_string(), parts[1].to_string()))
                        } else {
                            None
                        }
                    }
                    Err(_) => None,
                }
            } else {
                None
            }
        } else if let (Ok(user), Ok(pass)) = (
            std::env::var("ZEBRA_RPC_USER"),
            std::env::var("ZEBRA_RPC_PASS"),
        ) {
            Some((user, pass))
        } else {
            None
        };

        let client = Client::new();

        Ok(Self { client, url, auth })
    }

    /// Make an RPC call
    async fn call<T: for<'de> Deserialize<'de>>(
        &self,
        method: &str,
        params: Vec<serde_json::Value>,
    ) -> Result<T, String> {
        let request = RpcRequest {
            jsonrpc: "1.0",
            id: "cipherscan",
            method,
            params,
        };

        let mut req = self.client.post(&self.url).json(&request);

        if let Some((user, pass)) = &self.auth {
            req = req.basic_auth(user, Some(pass));
        }

        let response = req
            .send()
            .await
            .map_err(|e| format!("RPC request failed: {}", e))?;

        let rpc_response: RpcResponse<T> = response
            .json()
            .await
            .map_err(|e| format!("RPC parse failed: {}", e))?;

        if let Some(err) = rpc_response.error {
            return Err(format!("RPC error {}: {}", err.code, err.message));
        }

        rpc_response
            .result
            .ok_or_else(|| "RPC returned no result".to_string())
    }

    /// Get current blockchain height
    pub async fn get_block_count(&self) -> Result<u64, String> {
        self.call("getblockcount", vec![]).await
    }

    /// Get block hash at height
    pub async fn get_block_hash(&self, height: u64) -> Result<String, String> {
        self.call("getblockhash", vec![serde_json::json!(height)])
            .await
    }

    /// Get block info by hash
    pub async fn get_block(&self, hash: &str) -> Result<BlockInfo, String> {
        self.call("getblock", vec![serde_json::json!(hash), serde_json::json!(1)])
            .await
    }

    /// Get block info by height
    pub async fn get_block_by_height(&self, height: u64) -> Result<BlockInfo, String> {
        let hash = self.get_block_hash(height).await?;
        self.get_block(&hash).await
    }

    /// Get raw transaction hex
    pub async fn get_raw_transaction_hex(&self, txid: &str) -> Result<String, String> {
        self.call(
            "getrawtransaction",
            vec![serde_json::json!(txid), serde_json::json!(0)],
        )
        .await
    }

    /// Get raw transaction verbose (JSON)
    pub async fn get_raw_transaction(&self, txid: &str) -> Result<serde_json::Value, String> {
        self.call(
            "getrawtransaction",
            vec![serde_json::json!(txid), serde_json::json!(1)],
        )
        .await
    }

    /// Get raw block hex
    pub async fn get_block_hex(&self, height: u64) -> Result<String, String> {
        let hash = self.get_block_hash(height).await?;
        self.call("getblock", vec![serde_json::json!(hash), serde_json::json!(0)])
            .await
    }

    /// Get finalized block height from Crosslink TFL.
    /// Returns None if the RPC is not available (non-crosslink networks).
    pub async fn get_finalized_height(&self) -> Option<u32> {
        let result: Result<serde_json::Value, _> =
            self.call("get_tfl_final_block_height_and_hash", vec![]).await;
        match result {
            Ok(val) => {
                val.get("height")
                    .and_then(|h| h.as_u64())
                    .or_else(|| val.as_array().and_then(|a| a.first()?.as_u64()))
                    .map(|h| h as u32)
            }
            Err(_) => None,
        }
    }

    /// Get the current Crosslink finalizer roster (raw pub_key hex + voting power in zats).
    ///
    /// From v20 the roster RPCs print finalizer keys byte-reversed, like every
    /// other RPC. The database stores keys in raw byte order (as header
    /// signers and staking delegatees are decoded), so each key is reversed
    /// back once here. A malformed key rejects the whole roster: a partial
    /// roster would deactivate the finalizers it is missing.
    /// Returns empty vec if the RPC fails.
    pub async fn get_roster(&self) -> Vec<(String, u64)> {
        let result: Result<serde_json::Value, _> =
            self.call("get_tfl_roster_zats", vec![]).await;
        let Ok(val) = result else { return Vec::new(); };
        parse_roster(&val).unwrap_or_default()
    }
}

/// Parse a `get_tfl_roster_zats` result (v20+ display-order keys) into raw keys.
pub fn parse_roster(val: &serde_json::Value) -> Option<Vec<(String, u64)>> {
    let arr = val.as_array()?;
    arr.iter()
        .map(|m| {
            let display = m
                .get("identity")
                .or_else(|| m.get("pub_key"))
                .or_else(|| m.get("public_key"))
                .and_then(|v| v.as_str())?;
            let mut bytes = hex::decode(display).ok()?;
            if bytes.len() != 32 { return None; }
            bytes.reverse();
            let identity = hex::encode(bytes);
            let stake = m
                .get("stake_zats")
                .or_else(|| m.get("stake"))
                .or_else(|| m.get("voting_power"))
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            Some((identity, stake))
        })
        .collect()
}

#[cfg(test)]
mod roster_tests {
    use super::parse_roster;

    #[test]
    fn v21_roster_keys_are_reversed_to_raw_order() {
        let display = format!("{}{}", "01".repeat(1), "ab".repeat(30)) + "ff";
        let val = serde_json::json!([{ "pub_key": display, "voting_power": 1_234_567_890_123u64 }]);
        let roster = parse_roster(&val).unwrap();
        assert_eq!(roster, vec![(format!("ff{}01", "ab".repeat(30)), 1_234_567_890_123)]);
    }

    #[test]
    fn malformed_key_rejects_the_whole_roster() {
        let val = serde_json::json!([
            { "pub_key": "11".repeat(32), "voting_power": 1 },
            { "pub_key": "zz", "voting_power": 2 }
        ]);
        assert!(parse_roster(&val).is_none());
    }
}
