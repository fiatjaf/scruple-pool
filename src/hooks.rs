//! `scruple-mm-hook-v1` (HOOKS.md): sidechain nodes push what the pool should commit in its
//! coinbases and how it should vote on their drivechain slots, and long-poll the pool for the
//! `AuxProof`s of shares that met their target.

use scruple::crypto::Hash32;
use scruple::drivechain::SLOTS;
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
    pub votes: Vec<HookVote>,
}

/// A vote, in the shape `get_block_template` takes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookVote {
    pub slot: u8,
    /// `up`, `down` or `abstain`.
    pub vote: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receiver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount: Option<u64>,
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
    pub votes: Vec<HookVote>,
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
    pub fn validate(self) -> Result<Work, String> {
        if self.protocol != PROTOCOL {
            return Err(format!(
                "protocol {:?}, expected {PROTOCOL:?}",
                self.protocol
            ));
        }
        bits_to_target(self.target_bits).map_err(|e| format!("target_bits: {e}"))?;
        let mut seen = [false; SLOTS];
        for v in &self.votes {
            if v.slot as usize >= SLOTS {
                return Err(format!(
                    "vote on slot {}, slots are 0..{}",
                    v.slot,
                    SLOTS - 1
                ));
            }
            if std::mem::replace(&mut seen[v.slot as usize], true) {
                return Err(format!("slot {} voted twice", v.slot));
            }
            match v.vote.as_str() {
                "down" | "abstain" => {}
                "up" if v.receiver.is_some() && v.amount.is_some() => {}
                "up" => return Err("an 'up' vote needs 'receiver' and 'amount'".into()),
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
