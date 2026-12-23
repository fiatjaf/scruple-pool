//! Pool configuration: everything the admin can change from the web interface, persisted as
//! `config.json` in the data directory.

use std::fs;
use std::path::{Path, PathBuf};

use scruple::drivechain::SLOTS;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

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
    /// Smallest payment of a sidechain's coins to a miner.
    pub min_sidechain_payout_grains: u64,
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
            min_sidechain_payout_grains: 1_000,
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

/// The hook of one drivechain slot: the sidechain node pegged to that slot pushes work over
/// `scruple-mm-hook-v1` (see HOOKS.md) with this token. A hook's id is its slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    /// Display name, optional.
    pub name: String,
    /// Bearer token identifying the hook on `/mm/v1/*`; generated when blank.
    pub token: String,
    pub enabled: bool,
    /// Commit this hook's block hashes in the coinbase.
    pub merge_mine: bool,
}

impl Default for HookConfig {
    fn default() -> Self {
        HookConfig {
            name: String::new(),
            token: String::new(),
            enabled: true,
            merge_mine: true,
        }
    }
}

impl HookConfig {
    pub fn label(&self, slot: usize) -> String {
        if self.name.is_empty() {
            format!("slot {slot}")
        } else {
            self.name.clone()
        }
    }
}

/// Reads the hooks, one per slot. Configs saved when hooks were a free-form list with
/// `vote_slots` get each hook placed in a slot it could vote on, or else in any free one, so
/// its token keeps working.
fn slot_hooks<'de, D: Deserializer<'de>>(d: D) -> Result<[HookConfig; SLOTS], D::Error> {
    #[derive(Deserialize)]
    struct Saved {
        vote_slots: Option<Vec<usize>>,
        #[serde(flatten)]
        hook: HookConfig,
    }
    let saved = Vec::<Saved>::deserialize(d)?;
    if saved.len() > SLOTS {
        return Err(D::Error::custom(format!(
            "{} hooks, but there is one per drivechain slot ({SLOTS}): remove some",
            saved.len()
        )));
    }
    let mut slots: [Option<HookConfig>; SLOTS] = Default::default();
    let mut homeless = Vec::new();
    for (i, s) in saved.into_iter().enumerate() {
        let wanted = s.vote_slots.unwrap_or_else(|| vec![i]);
        match wanted
            .into_iter()
            .find(|&w| slots.get(w).is_some_and(Option::is_none))
        {
            Some(w) => slots[w] = Some(s.hook),
            None => homeless.push(s.hook),
        }
    }
    for (free, h) in slots.iter_mut().filter(|s| s.is_none()).zip(homeless) {
        *free = Some(h);
    }
    Ok(slots.map(Option::unwrap_or_default))
}

/// How the pool votes on one drivechain slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SlotPolicy {
    /// Follow the slot's hook (abstain if it is disabled or says nothing).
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
    /// By slot.
    #[serde(deserialize_with = "slot_hooks")]
    pub hooks: [HookConfig; SLOTS],
    pub slots: [SlotPolicy; SLOTS],
}

impl PoolConfig {
    pub fn path(data_dir: &Path) -> PathBuf {
        data_dir.join("config.json")
    }

    /// Load the config, generating (and saving) the tokens of hooks that have none yet.
    pub fn load(data_dir: &Path) -> Result<Self, String> {
        let mut cfg: Self = match fs::read_to_string(Self::path(data_dir)) {
            Ok(s) => serde_json::from_str(&s).map_err(|e| format!("config.json: {e}"))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(format!("config.json: {e}")),
        };
        if cfg.fill_tokens() {
            cfg.save(data_dir)?;
        }
        Ok(cfg)
    }

    /// Generate a token for every hook without one. Returns whether there was any.
    pub fn fill_tokens(&mut self) -> bool {
        let mut any = false;
        for h in self.hooks.iter_mut().filter(|h| h.token.is_empty()) {
            h.token = hex::encode(rand::random::<[u8; 16]>());
            any = true;
        }
        any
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
                return Err(format!("slot {i}: token must be at least 16 characters"));
            }
            if let Some(o) = self.hooks[..i].iter().position(|o| o.token == h.token) {
                return Err(format!("slots {o} and {i} have the same token"));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hooks_are_one_per_slot() {
        let mut c: PoolConfig = serde_json::from_str("{}").unwrap();
        assert!(c.fill_tokens());
        assert!(!c.fill_tokens());
        c.validate().unwrap();
        c.hooks[3].name = "toychain".into();
        c.hooks[4].enabled = false;
        let back: PoolConfig = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back.hooks, c.hooks);
        c.hooks[0].token = c.hooks[5].token.clone();
        assert!(c.validate().is_err());
    }

    #[test]
    fn old_hook_lists_move_into_slots() {
        let hook = |id: u64, slots: &[u8]| {
            serde_json::json!({
                "id": id, "name": format!("h{id}"), "token": format!("token-token-token-{id}"),
                "enabled": id != 4, "merge_mine": true, "vote_slots": slots,
            })
        };
        let load = |hooks: Vec<serde_json::Value>| {
            serde_json::from_value::<PoolConfig>(
                serde_json::json!({ "hooks": hooks, "next_hook_id": 9 }),
            )
        };
        let c = load(vec![
            hook(3, &[2]),
            hook(4, &[1]),
            hook(5, &[]),
            hook(6, &[2, 5]),
        ])
        .unwrap();
        let names: Vec<_> = c.hooks.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(names, ["h5", "h4", "h3", "", "", "h6"]);
        assert_eq!(c.hooks[2].token, "token-token-token-3");
        assert!(!c.hooks[1].enabled);
        assert!(load((0..7).map(|i| hook(i, &[])).collect()).is_err());
    }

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
