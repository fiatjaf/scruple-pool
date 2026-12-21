//! The scruple node the pool mines on, reached over its cookie-authenticated JSON-RPC.

use std::path::PathBuf;

use scruple::rpc::{call_rpc, read_rpc_cookie, SpendableUtxo};

#[derive(Clone)]
pub struct Node {
    pub rpc: String,
    pub data_dir: PathBuf,
}

impl Node {
    /// Blocking call; run it from `spawn_blocking` (or use [`Node::call_async`]).
    pub fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let cookie = read_rpc_cookie(&self.data_dir)?;
        call_rpc(&self.rpc, method, params, Some(&cookie))
    }

    pub async fn call_async(
        &self,
        method: &'static str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let node = self.clone();
        tokio::task::spawn_blocking(move || node.call(method, params))
            .await
            .map_err(|e| e.to_string())?
    }

    pub fn utxos(&self, addr_hashes: &[String]) -> Result<Vec<SpendableUtxo>, String> {
        let mut out = Vec::new();
        for chunk in addr_hashes.chunks(200) {
            let v = self.call("utxos", serde_json::json!({ "addr_hashes": chunk }))?;
            out.extend(serde_json::from_value::<Vec<SpendableUtxo>>(v).map_err(|e| e.to_string())?);
        }
        Ok(out)
    }

    /// Hash of the active-chain block at `height`, `None` past the tip.
    pub fn active_hash(&self, height: u64) -> Result<Option<String>, String> {
        let v = self.call(
            "get_headers",
            serde_json::json!({ "from_height": height, "count": 1 }),
        )?;
        Ok(v["headers"]
            .as_array()
            .and_then(|hs| hs.first())
            .filter(|h| h["height"].as_u64() == Some(height))
            .and_then(|h| h["hash"].as_str())
            .map(str::to_string))
    }

    pub fn is_addr_used(&self, hash_hex: &str) -> bool {
        if let Ok(v) = self.call(
            "seen_addresses",
            serde_json::json!({ "addr_hashes": [hash_hex] }),
        ) {
            return v.as_array().is_some_and(|a| !a.is_empty());
        }
        self.utxos(&[hash_hex.to_string()])
            .map(|l| !l.is_empty())
            .unwrap_or(true)
    }
}
