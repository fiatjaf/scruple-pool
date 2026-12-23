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
const SIDE_PAYOUTS: TableDefinition<u64, &str> = TableDefinition::new("sidechain_payouts");

/// What the split recorded with each aux block adds up to.
const AUX_SPLIT_UNITS: u64 = 1_000_000_000;

/// A miner's coins on one sidechain.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SideAccount {
    /// Where to pay on the sidechain, once the miner registered it.
    pub account: Option<String>,
    /// Timestamp signed with the registration; only a later one replaces it.
    pub registered_at: u64,
    pub pending: u64,
    pub paid: u64,
}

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
    /// By chain id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub sidechains: BTreeMap<String, SideAccount>,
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
    /// How the PPLNS window stood when it was found.
    #[serde(default)]
    pub split: BTreeMap<String, u64>,
    /// Whether the split was already used to credit income.
    #[serde(default)]
    pub shared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidePayoutStatus {
    /// Being sent, or the script didn't say whether it was: stays debited until it is known.
    Unknown,
    Sent,
}

/// A payment of sidechain coins to one miner.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SidePayout {
    pub id: u64,
    pub chain_id: String,
    pub address: String,
    pub account: String,
    pub amount: u64,
    pub timestamp: u64,
    pub status: SidePayoutStatus,
    /// What the script printed.
    pub note: String,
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

/// Split `amount` in proportion to `work`. Rounding dust goes to the largest contributor.
fn split(work: &BTreeMap<String, u128>, amount: u64) -> BTreeMap<String, u64> {
    let total: u128 = work.values().sum();
    let mut out = BTreeMap::new();
    if total == 0 {
        return out;
    }
    let mut given = 0u64;
    for (addr, w) in work {
        let v = (amount as u128 * w / total) as u64;
        given += v;
        out.insert(addr.clone(), v);
    }
    if let Some((top, _)) = work.iter().max_by_key(|(_, w)| **w) {
        *out.get_mut(top).unwrap() += amount - given;
    }
    out.retain(|_, v| *v > 0);
    out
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
        split(&work, amount)
    }

    /// The window as the split to record with an aux block.
    pub fn snapshot(&self) -> BTreeMap<String, u64> {
        self.distribute(AUX_SPLIT_UNITS)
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
    pub side_payouts: Vec<SidePayout>,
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
            side_payouts: load_all(&db, SIDE_PAYOUTS)?,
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
        self.flush_with(|_| Ok(()))
    }

    /// Flush, along with whatever `f` writes in the same transaction.
    fn flush_with(
        &mut self,
        f: impl FnOnce(&redb::WriteTransaction) -> Result<(), String>,
    ) -> Result<(), String> {
        let wtx = self.db.begin_write().map_err(db_err)?;
        f(&wtx)?;
        {
            let mut t = wtx.open_table(ACCOUNTS).map_err(db_err)?;
            for addr in &self.dirty {
                if let Some(a) = self.accounts.get(addr) {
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
        wtx.commit().map_err(db_err)?;
        self.dirty.clear();
        Ok(())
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

    /// Credit whatever `balance` (the pool's, on the sidechain) holds beyond what miners are
    /// already owed, split by the PPLNS windows of the accepted aux blocks not shared yet. The
    /// pool's fee goes to `pool_address`, as if it were a miner. Returns the amount credited.
    pub fn share_side_income(
        &mut self,
        chain_id: &str,
        balance: u64,
        fee_bps: u16,
        pool_address: &str,
    ) -> Result<u64, String> {
        let owed: u64 = self
            .accounts
            .values()
            .filter_map(|a| a.sidechains.get(chain_id))
            .map(|s| s.pending)
            .sum();
        // Payments that may not have left the balance.
        let unknown: u64 = self
            .side_payouts
            .iter()
            .filter(|p| p.chain_id == chain_id && p.status == SidePayoutStatus::Unknown)
            .map(|p| p.amount)
            .sum();
        let income = balance.saturating_sub(owed.saturating_add(unknown));
        let mut work: BTreeMap<String, u128> = BTreeMap::new();
        let mut blocks = Vec::new();
        for (i, b) in self.aux_blocks.iter().enumerate() {
            if b.chain_id == chain_id && b.accepted == Some(true) && !b.shared {
                for (addr, w) in &b.split {
                    *work.entry(addr.clone()).or_default() += *w as u128;
                }
                blocks.push(i);
            }
        }
        if income == 0 || work.is_empty() {
            return Ok(0);
        }
        let fee = (income as u128 * fee_bps.min(10_000) as u128 / 10_000) as u64;
        let mut credits = split(&work, income - fee);
        if fee > 0 {
            *credits.entry(pool_address.to_string()).or_default() += fee;
        }
        for (addr, v) in credits {
            self.side_account(&addr, chain_id).pending += v;
        }
        let mut records = Vec::new();
        for i in blocks {
            self.aux_blocks[i].shared = true;
            records.push(self.aux_blocks[i].clone());
        }
        self.flush_with(|wtx| {
            let mut t = wtx.open_table(AUX).map_err(db_err)?;
            for r in &records {
                t.insert(r.id, serde_json::to_string(r).unwrap().as_str())
                    .map_err(db_err)?;
            }
            Ok(())
        })?;
        Ok(income)
    }

    pub fn side_account(&mut self, address: &str, chain_id: &str) -> &mut SideAccount {
        self.account(address)
            .sidechains
            .entry(chain_id.to_string())
            .or_default()
    }

    /// Debit everything `address` is owed on the sidechain and record it as a payment about to
    /// be sent. Both are on disk when this returns, so a crash can't pay twice.
    pub fn begin_side_payout(
        &mut self,
        chain_id: &str,
        address: &str,
        now: u64,
    ) -> Result<SidePayout, String> {
        let id = self
            .side_payouts
            .iter()
            .map(|p| p.id + 1)
            .max()
            .unwrap_or(1);
        let s = self.side_account(address, chain_id);
        let account = s.account.clone().ok_or("no sidechain account registered")?;
        let amount = std::mem::take(&mut s.pending);
        s.paid += amount;
        let p = SidePayout {
            id,
            chain_id: chain_id.into(),
            address: address.into(),
            account,
            amount,
            timestamp: now,
            status: SidePayoutStatus::Unknown,
            note: String::new(),
        };
        self.side_payouts.push(p.clone());
        self.write_side_payout(&p)?;
        Ok(p)
    }

    /// Settle a payment: `Some(true)` it was sent, `Some(false)` it wasn't (the miner is owed it
    /// again and the record goes away), `None` nobody knows, so it only gets the note.
    pub fn end_side_payout(
        &mut self,
        id: u64,
        sent: Option<bool>,
        note: Option<String>,
    ) -> Result<(), String> {
        let i = self
            .side_payouts
            .iter()
            .position(|p| p.id == id && p.status == SidePayoutStatus::Unknown)
            .ok_or("no such unsettled sidechain payout")?;
        if sent == Some(false) {
            let p = self.side_payouts.remove(i);
            let s = self.side_account(&p.address, &p.chain_id);
            s.pending += p.amount;
            s.paid -= p.amount;
            return self.flush_with(|wtx| {
                let mut t = wtx.open_table(SIDE_PAYOUTS).map_err(db_err)?;
                t.remove(id).map_err(db_err)?;
                Ok(())
            });
        }
        if sent == Some(true) {
            self.side_payouts[i].status = SidePayoutStatus::Sent;
        }
        if let Some(n) = note {
            self.side_payouts[i].note = n;
        }
        let p = self.side_payouts[i].clone();
        self.write_side_payout(&p)
    }

    fn write_side_payout(&mut self, p: &SidePayout) -> Result<(), String> {
        self.flush_with(|wtx| {
            let mut t = wtx.open_table(SIDE_PAYOUTS).map_err(db_err)?;
            t.insert(p.id, serde_json::to_string(p).unwrap().as_str())
                .map_err(db_err)?;
            Ok(())
        })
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

    fn aux(chain: &str, accepted: Option<bool>, split: &[(&str, u64)]) -> AuxBlockRecord {
        AuxBlockRecord {
            id: 0,
            found_at: 0,
            hook_id: 1,
            hook_name: String::new(),
            chain_id: chain.into(),
            aux_block_hash: String::new(),
            scruple_height: 0,
            header_hash: String::new(),
            pow_hash: String::new(),
            also_scruple_block: false,
            finder: String::new(),
            accepted,
            response: String::new(),
            proof_hex: String::new(),
            split: split.iter().map(|(a, w)| (a.to_string(), *w)).collect(),
            shared: false,
        }
    }

    #[test]
    fn side_income_is_shared_once_and_survives_failed_payments_and_restarts() {
        let path =
            std::env::temp_dir().join(format!("scruple-pool-{}.redb", rand::random::<u64>()));
        let mut l = Ledger::open(&path).unwrap();
        let owed = |l: &Ledger, a: &str| {
            l.accounts
                .get(a)
                .and_then(|a| a.sidechains.get("c"))
                .map_or(0, |s| s.pending)
        };
        l.save_aux(aux("c", Some(true), &[("a", 3), ("b", 1)]))
            .unwrap();
        l.save_aux(aux("c", Some(false), &[("x", 9)])).unwrap();
        l.save_aux(aux("c", None, &[("x", 9)])).unwrap();
        l.save_aux(aux("other", Some(true), &[("x", 9)])).unwrap();
        assert_eq!(l.share_side_income("c", 1_000, 1_000, "pool"), Ok(1_000));
        assert_eq!((owed(&l, "a"), owed(&l, "b")), (675, 225));
        assert_eq!((owed(&l, "pool"), owed(&l, "x")), (100, 0));
        // Same balance, all of it owed; and new coins wait for an accepted block.
        assert_eq!(l.share_side_income("c", 1_000, 1_000, "pool"), Ok(0));
        assert_eq!(l.share_side_income("c", 1_500, 1_000, "pool"), Ok(0));

        assert!(l.begin_side_payout("c", "a", 7).is_err());
        l.side_account("a", "c").account = Some("acc".into());
        let p = l.begin_side_payout("c", "a", 7).unwrap();
        assert_eq!((p.amount, owed(&l, "a")), (675, 0));
        // It may still be in the balance, so it isn't income, even after a restart.
        drop(l);
        let mut l = Ledger::open(&path).unwrap();
        l.save_aux(aux("c", Some(true), &[("b", 1)])).unwrap();
        assert_eq!(l.share_side_income("c", 1_000, 0, "pool"), Ok(0));
        // Not sent: owed again.
        l.end_side_payout(p.id, Some(false), None).unwrap();
        assert_eq!(owed(&l, "a"), 675);
        assert!(l.end_side_payout(p.id, Some(true), None).is_err());
        // Sent: gone from the balance, and what comes in next is shared.
        let p = l.begin_side_payout("c", "a", 8).unwrap();
        l.end_side_payout(p.id, Some(true), Some("ok".into()))
            .unwrap();
        assert_eq!(
            l.share_side_income("c", 1_000 - 675 + 50, 0, "pool"),
            Ok(50)
        );
        drop(l);
        let l = Ledger::open(&path).unwrap();
        assert_eq!((owed(&l, "a"), owed(&l, "b")), (0, 275));
        assert_eq!(l.accounts["a"].sidechains["c"].paid, 675);
        assert_eq!(l.side_payouts[0].status, SidePayoutStatus::Sent);
        let _ = std::fs::remove_file(path);
    }
}
