//! Everything the pool remembers: found blocks with their coinbase outputs (including the
//! commitment outputs paying `1-of-2 {P, DC_M(aux_root)}`, whose preimage has to be kept to ever
//! spend them), aux blocks handed to sidechains, miner accounts, payouts and the PPLNS window.
//!
//! The ledger lives in memory behind a mutex and is written to redb on every change that moves
//! money; share counters and the PPLNS window are flushed periodically.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;

use redb::{Database, ReadableTable, TableDefinition};
use serde::{Deserialize, Serialize};

const META: TableDefinition<&str, &str> = TableDefinition::new("meta");
const ACCOUNTS: TableDefinition<&str, &str> = TableDefinition::new("accounts");
const BLOCKS: TableDefinition<u64, &str> = TableDefinition::new("blocks");
const AUX: TableDefinition<u64, &str> = TableDefinition::new("aux_blocks");
const PAYOUTS: TableDefinition<u64, &str> = TableDefinition::new("payouts");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Account {
    /// Credited by matured blocks, not yet paid.
    pub pending: u64,
    /// Credited by blocks that haven't matured yet.
    pub immature: u64,
    pub paid: u64,
    pub accepted_shares: u64,
    pub rejected_shares: u64,
    pub best_difficulty: u64,
    pub blocks_found: u64,
    pub last_seen: u64,
}

/// What an output of one of our coinbases is.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputKind {
    /// `1-of-2 {P, DC_M(aux_root)}`: spendable by the pool's merge-mining key `P`, revealing the
    /// fake `DC_M` key.
    Commitment,
    /// The pool's reward address.
    Reward,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoinbaseOutput {
    pub index: u32,
    pub kind: OutputKind,
    pub address: String,
    pub addr_version: u8,
    pub addr_hash: String,
    pub amount: u64,
    /// For commitment outputs: the sorted pubkeys `[P, DC_M(aux_root)]` (hex) the spending auth
    /// must reveal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pubkeys: Vec<String>,
    /// Whether the output is still in the UTXO set (`None` until the block is confirmed).
    #[serde(default)]
    pub unspent: Option<bool>,
    #[serde(default)]
    pub mature: bool,
    /// Txid of the pool's sweep that spends it, once broadcast.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub swept_by: Option<String>,
}

/// One aux chain's leaf in a block's aux tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuxLeaf {
    pub hook_id: u64,
    pub hook_name: String,
    pub chain_id: String,
    pub block_hash: String,
    pub target_bits: u32,
    pub leaf: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockStatus {
    /// On the active chain (or waiting to be seen there), not yet mature.
    Pending,
    /// Mature on the active chain; credits moved to `pending` balances.
    Confirmed,
    /// Left the active chain; credits dropped.
    Orphaned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BlockRecord {
    pub id: u64,
    pub height: u64,
    pub hash: String,
    pub prev_hash: String,
    pub found_at: u64,
    pub finder: String,
    pub worker: String,
    pub job_id: String,
    pub coinbase_txid: String,
    /// Total paid by the coinbase (subsidy plus fees).
    pub reward_total: u64,
    pub outputs: Vec<CoinbaseOutput>,
    /// Merge-mining commitment, when the coinbase carried one.
    pub miner_pk: Option<String>,
    pub aux_root: Option<String>,
    pub aux: Vec<AuxLeaf>,
    /// The part of the reward distributed to miners, and the fee kept.
    pub distributed: u64,
    pub fee_grains: u64,
    pub credits: BTreeMap<String, u64>,
    pub effort_pct: f64,
    pub status: BlockStatus,
    pub confirmations: u64,
    /// Whether the node accepted it from `submit_block`.
    pub submit_ok: bool,
    pub submit_error: Option<String>,
}

/// A share that met an aux chain's target, and what the hook said about it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuxBlockRecord {
    pub id: u64,
    pub found_at: u64,
    pub hook_id: u64,
    pub hook_name: String,
    pub chain_id: String,
    pub aux_block_hash: String,
    pub scruple_height: u64,
    pub header_hash: String,
    pub pow_hash: String,
    pub also_scruple_block: bool,
    pub finder: String,
    pub accepted: Option<bool>,
    pub response: String,
    pub proof_hex: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PayoutRecord {
    pub id: u64,
    pub txid: String,
    pub total: u64,
    pub fee: u64,
    pub recipients: Vec<(String, u64)>,
    pub timestamp: u64,
    /// `payout` for miner payouts, `sweep` for commitment sweeps.
    #[serde(default)]
    pub kind: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Share {
    pub address: String,
    pub work: u64,
    pub ts: u64,
}

/// Last-N-shares window, weighted by share difficulty.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Pplns {
    pub shares: VecDeque<Share>,
    pub total: u128,
    /// Work since the last block found (for effort).
    pub round_work: u128,
    pub round_shares: u64,
}

impl Pplns {
    pub fn add(&mut self, share: Share, window: u128) {
        self.total += share.work as u128;
        self.round_work += share.work as u128;
        self.round_shares += 1;
        self.shares.push_back(share);
        while let Some(front) = self.shares.front() {
            if self.total - front.work as u128 >= window.max(1) {
                self.total -= front.work as u128;
                self.shares.pop_front();
            } else {
                break;
            }
        }
    }

    /// Split `amount` over the window by work. Rounding dust goes to the largest contributor.
    pub fn distribute(&self, amount: u64) -> BTreeMap<String, u64> {
        let mut work: BTreeMap<String, u128> = BTreeMap::new();
        for s in &self.shares {
            *work.entry(s.address.clone()).or_default() += s.work as u128;
        }
        let mut out = BTreeMap::new();
        if self.total == 0 {
            return out;
        }
        let mut given = 0u64;
        for (addr, w) in &work {
            let v = (amount as u128 * w / self.total) as u64;
            given += v;
            out.insert(addr.clone(), v);
        }
        if let Some((top, _)) = work.iter().max_by_key(|(_, w)| **w) {
            *out.get_mut(top).unwrap() += amount - given;
        }
        out.retain(|_, v| *v > 0);
        out
    }

    pub fn share_of(&self, address: &str) -> f64 {
        if self.total == 0 {
            return 0.0;
        }
        let w: u128 = self
            .shares
            .iter()
            .filter(|s| s.address == address)
            .map(|s| s.work as u128)
            .sum();
        w as f64 / self.total as f64
    }
}

pub struct Ledger {
    db: Database,
    pub accounts: BTreeMap<String, Account>,
    pub blocks: Vec<BlockRecord>,
    pub aux_blocks: Vec<AuxBlockRecord>,
    pub payouts: Vec<PayoutRecord>,
    pub pplns: Pplns,
    dirty: HashSet<String>,
}

fn db_err(e: impl std::fmt::Display) -> String {
    format!("ledger db: {e}")
}

fn load_all<K: redb::Key + 'static, T: for<'a> Deserialize<'a>>(
    db: &Database,
    def: TableDefinition<K, &str>,
) -> Result<Vec<T>, String> {
    let rtx = db.begin_read().map_err(db_err)?;
    let table = match rtx.open_table(def) {
        Ok(t) => t,
        Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
        Err(e) => return Err(db_err(e)),
    };
    let mut out = Vec::new();
    for item in table.iter().map_err(db_err)? {
        let (_, v) = item.map_err(db_err)?;
        out.push(serde_json::from_str(v.value()).map_err(db_err)?);
    }
    Ok(out)
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Self, String> {
        let db = Database::create(path).map_err(db_err)?;
        let mut accounts = BTreeMap::new();
        let mut pplns = Pplns::default();
        {
            let rtx = db.begin_read().map_err(db_err)?;
            if let Ok(t) = rtx.open_table(ACCOUNTS) {
                for item in t.iter().map_err(db_err)? {
                    let (k, v) = item.map_err(db_err)?;
                    accounts.insert(
                        k.value().to_string(),
                        serde_json::from_str(v.value()).map_err(db_err)?,
                    );
                }
            }
            if let Ok(t) = rtx.open_table(META) {
                if let Some(v) = t.get("pplns").map_err(db_err)? {
                    pplns = serde_json::from_str(v.value()).map_err(db_err)?;
                }
            }
        }
        Ok(Ledger {
            blocks: load_all(&db, BLOCKS)?,
            aux_blocks: load_all(&db, AUX)?,
            payouts: load_all(&db, PAYOUTS)?,
            db,
            accounts,
            pplns,
            dirty: HashSet::new(),
        })
    }

    pub fn account(&mut self, address: &str) -> &mut Account {
        self.dirty.insert(address.to_string());
        self.accounts.entry(address.to_string()).or_default()
    }

    /// Write dirty accounts and the PPLNS window.
    pub fn flush(&mut self) -> Result<(), String> {
        let wtx = self.db.begin_write().map_err(db_err)?;
        {
            let mut t = wtx.open_table(ACCOUNTS).map_err(db_err)?;
            for addr in self.dirty.drain() {
                if let Some(a) = self.accounts.get(&addr) {
                    t.insert(addr.as_str(), serde_json::to_string(a).unwrap().as_str())
                        .map_err(db_err)?;
                }
            }
            let mut m = wtx.open_table(META).map_err(db_err)?;
            m.insert(
                "pplns",
                serde_json::to_string(&self.pplns).unwrap().as_str(),
            )
            .map_err(db_err)?;
        }
        wtx.commit().map_err(db_err)
    }

    fn put<K: redb::Key + 'static>(
        &self,
        def: TableDefinition<K, &str>,
        key: K::SelfType<'_>,
        value: &impl Serialize,
    ) -> Result<(), String> {
        let wtx = self.db.begin_write().map_err(db_err)?;
        {
            let mut t = wtx.open_table(def).map_err(db_err)?;
            t.insert(key, serde_json::to_string(value).unwrap().as_str())
                .map_err(db_err)?;
        }
        wtx.commit().map_err(db_err)
    }

    pub fn save_block(&mut self, b: BlockRecord) -> Result<(), String> {
        self.put(BLOCKS, b.id, &b)?;
        match self.blocks.iter_mut().find(|x| x.id == b.id) {
            Some(slot) => *slot = b,
            None => self.blocks.push(b),
        }
        self.flush()
    }

    pub fn next_block_id(&self) -> u64 {
        self.blocks.iter().map(|b| b.id + 1).max().unwrap_or(1)
    }

    pub fn save_aux(&mut self, mut a: AuxBlockRecord) -> Result<u64, String> {
        if a.id == 0 {
            a.id = self.aux_blocks.iter().map(|x| x.id + 1).max().unwrap_or(1);
        }
        self.put(AUX, a.id, &a)?;
        let id = a.id;
        match self.aux_blocks.iter_mut().find(|x| x.id == id) {
            Some(slot) => *slot = a,
            None => self.aux_blocks.push(a),
        }
        Ok(id)
    }

    pub fn delete_payout(&mut self, id: u64) -> Result<(), String> {
        let wtx = self.db.begin_write().map_err(db_err)?;
        wtx.open_table(PAYOUTS)
            .map_err(db_err)?
            .remove(id)
            .map_err(db_err)?;
        wtx.commit().map_err(db_err)
    }

    pub fn save_payout(&mut self, mut p: PayoutRecord) -> Result<u64, String> {
        p.id = self.payouts.iter().map(|x| x.id + 1).max().unwrap_or(1);
        self.put(PAYOUTS, p.id, &p)?;
        let id = p.id;
        self.payouts.push(p);
        self.flush()?;
        Ok(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn share(a: &str, work: u64) -> Share {
        Share {
            address: a.into(),
            work,
            ts: 0,
        }
    }

    #[test]
    fn pplns_window_drops_oldest_and_splits_by_work() {
        let mut p = Pplns::default();
        p.add(share("a", 100), 300);
        p.add(share("b", 100), 300);
        p.add(share("b", 100), 300);
        p.add(share("c", 100), 300);
        // "a" fell out of the 300-work window.
        assert_eq!(p.total, 300);
        let d = p.distribute(1_000);
        assert_eq!(d.get("a"), None);
        assert_eq!(d["b"], 667);
        assert_eq!(d["c"], 333);
        assert_eq!(d.values().sum::<u64>(), 1_000);
    }
}
