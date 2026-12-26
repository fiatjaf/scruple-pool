//! `scruple-mm-hook-v1` (HOOKS.md): sidechain nodes push what the pool should commit in its
//! coinbases and how it should vote on their drivechain slots, and long-poll the pool for the
//! `AuxProof`s of shares that met their target.

use scruple::crypto::Hash32;
use scruple::pow::bits_to_target;
use serde::{Deserialize, Serialize};

pub const PROTOCOL: &str = "scruple-mm-hook-v1";

/// `POST /mm/v1/work` body.
#[derive(Debug, Clone, Deserialize)]
pub struct WirePush {
    pub protocol: String,
    pub chain_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub block_hash: Option<String>,
    pub target_bits: u32,
    #[serde(default)]
    pub reward: u64,
    #[serde(default)]
    pub deposits: u64,
    #[serde(default)]
    pub votes: Vec<HookVote>,
}

/// A vote, in the shape `get_block_template` takes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookVote {
    pub slot: u8,
    /// `up`, `down` or `abstain`.
    pub vote: String,
    /// For `up`: the id of the peg-out bundle voted for (hex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<String>,
}

/// Validated work from a hook.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Work {
    #[serde(with = "hex_hash")]
    pub chain_id: Hash32,
    pub name: String,
    #[serde(with = "opt_hex_hash")]
    pub block_hash: Option<Hash32>,
    pub target_bits: u32,
    /// What the block pays its miner, in the sidechain's coins.
    pub reward: u64,
    /// How many deposits the block credits.
    pub deposits: u64,
    pub votes: Vec<HookVote>,
}

impl Work {
    /// The block to commit: only one that pays its miner or credits deposits is worth mining.
    pub fn block_to_mine(&self) -> Option<Hash32> {
        self.block_hash
            .filter(|_| self.reward > 0 || self.deposits > 0)
    }
}

/// `POST /mm/v1/proofs/{id}/result` body: what the sidechain node made of a proof.
#[derive(Debug, Clone, Deserialize)]
pub struct ProofResult {
    pub accepted: bool,
    #[serde(default)]
    pub reason: Option<String>,
}

fn parse_hash(s: &str, what: &str) -> Result<Hash32, String> {
    hex::decode(s)
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| format!("{what} must be 64 hex chars"))
}

impl WirePush {
    /// Check a push from the hook of `slot`, which may only vote on that slot.
    pub fn validate(self, slot: usize) -> Result<Work, String> {
        if self.protocol != PROTOCOL {
            return Err(format!(
                "protocol {:?}, expected {PROTOCOL:?}",
                self.protocol
            ));
        }
        bits_to_target(self.target_bits).map_err(|e| format!("target_bits: {e}"))?;
        if self.votes.len() > 1 {
            return Err("at most one vote, on the hook's own slot".into());
        }
        for v in &self.votes {
            if v.slot as usize != slot {
                return Err(format!(
                    "the sidechain votes on slot {}, but this is the token of slot {slot}: \
                     use the token of slot {}",
                    v.slot, v.slot
                ));
            }
            match v.vote.as_str() {
                "down" | "abstain" => {}
                "up" => {
                    let id = v
                        .bundle
                        .as_deref()
                        .ok_or("an 'up' vote needs a 'bundle' id")?;
                    parse_hash(id, "bundle")?;
                }
                other => return Err(format!("vote {other:?} is not up, down or abstain")),
            }
        }
        Ok(Work {
            chain_id: parse_hash(&self.chain_id, "chain_id")?,
            name: self.name.chars().take(64).collect(),
            block_hash: self
                .block_hash
                .as_deref()
                .map(|h| parse_hash(h, "block_hash"))
                .transpose()?,
            target_bits: self.target_bits,
            reward: self.reward,
            deposits: self.deposits,
            votes: self.votes,
        })
    }
}

mod hex_hash {
    pub fn serialize<S: serde::Serializer>(h: &[u8; 32], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex::encode(h))
    }
}

mod opt_hex_hash {
    pub fn serialize<S: serde::Serializer>(h: &Option<[u8; 32]>, s: S) -> Result<S::Ok, S::Error> {
        match h {
            Some(h) => s.serialize_str(&hex::encode(h)),
            None => s.serialize_none(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push(votes: serde_json::Value) -> Result<Work, String> {
        let w: WirePush = serde_json::from_value(serde_json::json!({
            "protocol": PROTOCOL,
            "chain_id": hex::encode([1u8; 32]),
            "target_bits": 0x2003_ffff,
            "votes": votes,
        }))
        .unwrap();
        w.validate(1)
    }

    #[test]
    fn up_votes_name_a_bundle() {
        let id = hex::encode([7u8; 32]);
        let w = push(serde_json::json!([{ "slot": 1, "vote": "up", "bundle": id }])).unwrap();
        assert_eq!(w.votes[0].bundle.as_deref(), Some(id.as_str()));
        // The old shape, by receiver and amount, no longer names a candidate.
        let old = serde_json::json!([{ "slot": 1, "vote": "up", "receiver": "x", "amount": 5 }]);
        assert!(push(old).is_err());
        assert!(push(serde_json::json!([{ "slot": 1, "vote": "up", "bundle": "abcd" }])).is_err());
        assert!(push(serde_json::json!([{ "slot": 1, "vote": "down" }])).is_ok());
    }

    #[test]
    fn only_blocks_with_a_reward_or_deposits_are_mined() {
        let mined = |extra: serde_json::Value| {
            let mut w = serde_json::json!({
                "protocol": PROTOCOL,
                "chain_id": hex::encode([1u8; 32]),
                "block_hash": hex::encode([2u8; 32]),
                "target_bits": 0x2003_ffff,
            });
            w.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let w: WirePush = serde_json::from_value(w).unwrap();
            w.validate(1).unwrap().block_to_mine().is_some()
        };
        assert!(!mined(serde_json::json!({})));
        assert!(!mined(serde_json::json!({ "reward": 0, "deposits": 0 })));
        assert!(mined(serde_json::json!({ "reward": 1 })));
        assert!(mined(serde_json::json!({ "deposits": 1 })));
        assert!(!mined(
            serde_json::json!({ "reward": 1, "block_hash": null })
        ));
    }

    #[test]
    fn a_hook_only_votes_on_its_own_slot() {
        assert!(push(serde_json::json!([])).is_ok());
        let e = push(serde_json::json!([{ "slot": 3, "vote": "abstain" }])).unwrap_err();
        assert!(e.contains("slot 3") && e.contains("slot 1"), "{e}");
        let v = serde_json::json!({ "slot": 1, "vote": "down" });
        assert!(push(serde_json::json!([v, v])).is_err());
    }
}
