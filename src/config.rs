//! Pool configuration: everything the admin can change from the web interface, persisted as
//! `config.json` in the data directory.

use std::fs;
use std::path::{Path, PathBuf};

use scruple::drivechain::SLOTS;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub pool_name: String,
    /// Pool fee in basis points, kept out of each block's PPLNS distribution.
    pub fee_bps: u16,
    pub min_payout_grains: u64,
    pub payout_interval_secs: u64,
    pub payout_fee_rate: u64,
    pub payouts_enabled: bool,
    /// PPLNS window, as a multiple of the network difficulty.
    pub pplns_factor: f64,
    pub start_difficulty: u64,
    pub min_difficulty: u64,
    pub max_difficulty: u64,
    /// VarDiff aims at one share per this many seconds per worker.
    pub target_share_secs: u64,
    /// Never raise a worker's share difficulty above the easiest aux chain's difficulty, so every
    /// hash meeting an aux target reaches the pool.
    pub clamp_to_aux: bool,
    /// Amount the commitment output `1-of-2 {P, DC_M(aux_root)}` gets from each coinbase; the rest
    /// goes to the reward address. 0 puts the whole reward in the commitment output.
    pub commitment_grains: u64,
    /// Where the coinbase pays the pool's reward. Empty means the payout wallet's first address.
    pub reward_address: String,
    /// Rebuild the template (picking up new mempool txs) at least this often.
    pub job_refresh_secs: u64,
    /// Forget a hook's work when it hasn't pushed for this long.
    pub hook_stale_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            pool_name: "scruple pool".into(),
            fee_bps: 100,
            min_payout_grains: 10_000_000,
            payout_interval_secs: 600,
            payout_fee_rate: 1,
            payouts_enabled: true,
            pplns_factor: 2.0,
            start_difficulty: 1_000,
            min_difficulty: 1,
            max_difficulty: 1 << 40,
            target_share_secs: 10,
            clamp_to_aux: true,
            commitment_grains: scruple::params::DUST_FLOOR,
            reward_address: String::new(),
            job_refresh_secs: 30,
            hook_stale_secs: 30,
        }
    }
}

/// A sidechain node allowed to push work over `scruple-mm-hook-v1` (see HOOKS.md).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    pub id: u64,
    pub name: String,
    /// Bearer token identifying the hook on `/mm/v1/*`; generated when added without one.
    pub token: String,
    pub enabled: bool,
    /// Commit this hook's block hashes in the coinbase.
    pub merge_mine: bool,
    /// Slots whose votes this hook may set (for slots whose policy is `hook`).
    pub vote_slots: Vec<u8>,
}

impl Default for HookConfig {
    fn default() -> Self {
        HookConfig {
            id: 0,
            name: String::new(),
            token: String::new(),
            enabled: true,
            merge_mine: true,
            vote_slots: Vec::new(),
        }
    }
}

/// How the pool votes on one drivechain slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SlotPolicy {
    /// Follow the first enabled hook allowed to vote on the slot (abstain if none says anything).
    #[default]
    Hook,
    Abstain,
    Down,
    /// Up on the candidate with this bundle id (hex), abstaining while it isn't live. Empty (as
    /// a policy saved when candidates were named by receiver and amount loads) abstains.
    Up {
        #[serde(default)]
        bundle: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PoolConfig {
    pub settings: Settings,
    pub hooks: Vec<HookConfig>,
    pub slots: [SlotPolicy; SLOTS],
    pub next_hook_id: u64,
}

impl PoolConfig {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    pub fn load(data_dir: &Path) -> Result<Self, String> {
        match fs::read_to_string(Self::path(data_dir)) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("config.json: {e}")),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(format!("config.json: {e}")),
        }
    }

    pub fn save(&self, data_dir: &Path) -> Result<(), String> {
        let path = Self::path(data_dir);
        let tmp = path.with_extension("json.tmp");
        let body = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        fs::write(&tmp, body).map_err(|e| e.to_string())?;
        fs::rename(&tmp, &path).map_err(|e| e.to_string())
    }

    pub fn validate(&self) -> Result<(), String> {
        let s = &self.settings;
        if s.fee_bps > 10_000 {
            return Err("fee_bps must be at most 10000".into());
        }
        if s.min_difficulty == 0 || s.min_difficulty > s.max_difficulty {
            return Err("need 1 <= min_difficulty <= max_difficulty".into());
        }
        if !(s.pplns_factor > 0.0 && s.pplns_factor.is_finite()) {
            return Err("pplns_factor must be positive".into());
        }
        if s.commitment_grains != 0 && s.commitment_grains < scruple::params::DUST_FLOOR {
            return Err(format!(
                "commitment_grains must be 0 or at least the dust floor ({})",
                scruple::params::DUST_FLOOR
            ));
        }
        for (i, h) in self.hooks.iter().enumerate() {
            if h.token.len() < 16 {
                return Err(format!(
                    "hook {:?}: token must be at least 16 characters",
                    h.name
                ));
            }
            if self.hooks[..i].iter().any(|o| o.token == h.token) {
                return Err(format!(
                    "hook {:?}: token already used by another hook",
                    h.name
                ));
            }
            if h.vote_slots.iter().any(|&s| s as usize >= SLOTS) {
                return Err(format!("hook {:?}: slots are 0..{}", h.name, SLOTS - 1));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_up_policy_saved_by_receiver_still_loads() {
        let old = r#"{"mode": "up", "receiver": "dxsl1qexample", "amount": 50000000}"#;
        let p: SlotPolicy = serde_json::from_str(old).unwrap();
        assert_eq!(
            p,
            SlotPolicy::Up {
                bundle: String::new()
            }
        );
        let new: SlotPolicy = serde_json::from_str(r#"{"mode": "up", "bundle": "ab"}"#).unwrap();
        assert_eq!(
            new,
            SlotPolicy::Up {
                bundle: "ab".into()
            }
        );
    }
}
