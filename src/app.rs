//! Shared pool state and the job builder.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use scruple::chain::now_unix_secs;
use scruple::crypto::{format_address_bech32m, parse_address_for_network, Hash32, PK_LEN};
use scruple::drivechain::SLOTS;
use scruple::mergemine::{aux_leaf, commitment_address, commitment_key};
use scruple::params::{Network, NetworkParams, ADDR_VERSION_MULTISIG_SQISIGN_L1};
use scruple::pow::{bits_to_target, work_from_bits, SharedVerifier, U256};
use scruple::types::Block;
use serde::Serialize;
use tokio::sync::{watch, Notify};
use zeroize::Zeroizing;

use crate::config::{PoolConfig, SlotPolicy};
use crate::hooks::{HookVote, Work};
use crate::ledger::{AuxLeaf, CoinbaseOutput, Ledger, OutputKind};
use crate::node::Node;
use crate::sidechains::SideSeeds;

/// What the pool knows about a hook beyond its configuration.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HookState {
    pub work: Option<Work>,
    pub last_seen: u64,
    pub pushes: u64,
    pub last_error: Option<String>,
    pub aux_found: u64,
    pub aux_accepted: u64,
}

/// The vote a job's template casts on one slot, and who asked for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlotVote {
    pub vote: HookVote,
    /// `manual`, the hook's name, or `none`.
    pub source: String,
}

/// A block template handed to workers.
pub struct Job {
    pub id: String,
    pub height: u64,
    pub block: Block,
    pub seed: Hash32,
    pub aux: Vec<AuxLeaf>,
    pub aux_leaves: Vec<Hash32>,
    pub aux_root: Option<Hash32>,
    pub votes: Vec<SlotVote>,
    pub outputs: Vec<CoinbaseOutput>,
    pub reward_total: u64,
    pub created: Instant,
}

impl Job {
    pub fn header_hex(&self) -> String {
        hex::encode(self.block.header.to_bytes())
    }

    /// Easiest aux chain difficulty in this job, if it has any aux chains.
    pub fn min_aux_difficulty(&self) -> Option<u64> {
        self.aux
            .iter()
            .map(|a| bits_difficulty(a.target_bits))
            .min()
    }
}

#[derive(Default)]
pub struct JobBook {
    pub current: Option<Arc<Job>>,
    pub jobs: HashMap<String, Arc<Job>>,
    pub seq: u64,
}

/// A connected worker, for stats.
#[derive(Debug, Clone, Serialize)]
pub struct WorkerInfo {
    pub id: u64,
    pub address: String,
    pub worker: String,
    pub agent: String,
    pub reported_hps: u64,
    pub difficulty: u64,
    pub best_difficulty: u64,
    pub accepted: u64,
    pub rejected: u64,
    pub connected_at: u64,
    pub last_share: u64,
}

pub struct App {
    pub network: Network,
    pub params: NetworkParams,
    pub data_dir: PathBuf,
    pub node: Node,
    pub wallet_path: Option<PathBuf>,
    pub wallet_pass: Option<String>,
    pub wallet_address: Option<String>,
    pub admin_token: String,
    pub config: RwLock<PoolConfig>,
    pub ledger: Mutex<Ledger>,
    /// By slot.
    pub hooks: Mutex<[HookState; SLOTS]>,
    pub jobs: Mutex<JobBook>,
    pub job_tx: watch::Sender<Option<Arc<Job>>>,
    /// Rebuild the job now (hook work or settings changed).
    pub rebuild: Notify,
    /// Wakes hooks long-polling for proofs.
    pub proofs: Notify,
    /// Bumped by admin actions, so admin streams re-render right away.
    pub admin_changed: watch::Sender<()>,
    pub workers: Mutex<HashMap<u64, WorkerInfo>>,
    pub next_worker: AtomicU64,
    pub verifier: Arc<SharedVerifier>,
    pub mm_pk: [u8; PK_LEN],
    pub mm_sk: Zeroizing<Vec<u8>>,
    pub started: u64,
    /// `(unix secs, work)` of accepted shares over the last hour.
    pub share_log: Mutex<VecDeque<(u64, u64)>>,
    pub hashrate_history: Mutex<VecDeque<(u64, u64, usize)>>,
    /// Serializes wallet use (payouts) so two batches never pick the same coins.
    pub wallet_lock: tokio::sync::Mutex<()>,
    pub last_error: Mutex<Option<String>>,
    /// What the pool's keys on the sidechains come from, when the wallet has a seed.
    pub side_seeds: Option<SideSeeds>,
    /// By slot: the pool's account, as its payout script last said.
    pub side_accounts: Mutex<[Option<String>; SLOTS]>,
    /// By slot: how the last round of sidechain payouts went.
    pub side_status: Mutex<[String; SLOTS]>,
    /// Serializes sidechain payout rounds.
    pub side_lock: tokio::sync::Mutex<()>,
}

/// 1-in-N difficulty of a compact target.
pub fn bits_difficulty(bits: u32) -> u64 {
    match bits_to_target(bits) {
        Ok(t) if !t.is_zero() => {
            let d = U256::MAX.div_u256(t);
            if d.0[1..].iter().any(|&l| l != 0) {
                u64::MAX
            } else {
                d.0[0].max(1)
            }
        }
        _ => u64::MAX,
    }
}

/// Expected hashes for a block at `bits`, saturated to `u128`.
pub fn bits_work(bits: u32) -> u128 {
    let w = work_from_bits(bits).unwrap_or(U256::ONE);
    if w.0[2] != 0 || w.0[3] != 0 {
        u128::MAX
    } else {
        ((w.0[1] as u128) << 64) | w.0[0] as u128
    }
}

/// What the next template should carry: the aux leaves and the votes.
#[derive(PartialEq)]
pub struct TemplateRequest {
    pub aux: Vec<AuxLeaf>,
    pub votes: Vec<SlotVote>,
}

impl App {
    pub fn address(&self, version: u8, hash: &Hash32) -> String {
        format_address_bech32m(self.network, version, hash)
    }

    pub fn reward_address(&self) -> Result<(u8, Hash32), String> {
        let configured = self.config.read().unwrap().settings.reward_address.clone();
        let addr = if configured.trim().is_empty() {
            self.wallet_address
                .clone()
                .ok_or("no reward address: set one in the settings or pass --wallet")?
        } else {
            configured
        };
        let (v, h, _) = parse_address_for_network(addr.trim(), self.network)?;
        Ok((v, h))
    }

    pub fn set_error(&self, e: Option<String>) {
        *self.last_error.lock().unwrap() = e;
    }

    /// The aux leaves (enabled merge-mining hooks with a fresh block worth mining, one per chain id) and
    /// the vote on each slot (its policy, or what its hook last pushed).
    pub fn template_request(&self) -> TemplateRequest {
        let cfg = self.config.read().unwrap();
        let stale = cfg.settings.hook_stale_secs;
        let states = self.hooks.lock().unwrap();
        let now = now_unix_secs();
        let fresh = |slot: usize| {
            Some(&states[slot])
                .filter(|st| now.saturating_sub(st.last_seen) <= stale)
                .and_then(|st| st.work.as_ref())
        };

        let mut aux: Vec<AuxLeaf> = Vec::new();
        for (slot, h) in cfg.hooks.iter().enumerate() {
            if !h.enabled || !h.merge_mine {
                continue;
            }
            let Some(work) = fresh(slot) else { continue };
            let Some(hash) = work.block_to_mine() else {
                continue;
            };
            let chain_id = hex::encode(work.chain_id);
            if aux.iter().any(|a| a.chain_id == chain_id) {
                continue;
            }
            aux.push(AuxLeaf {
                hook_id: slot as u64,
                hook_name: h.label(slot),
                chain_id,
                block_hash: hex::encode(hash),
                target_bits: work.target_bits,
                leaf: hex::encode(aux_leaf(&work.chain_id, &hash)),
            });
        }

        let votes = (0..SLOTS as u8)
            .map(|slot| {
                let manual = |vote: &str, bundle: Option<String>| SlotVote {
                    vote: HookVote {
                        slot,
                        vote: vote.into(),
                        bundle,
                    },
                    source: "manual".into(),
                };
                match &cfg.slots[slot as usize] {
                    SlotPolicy::Abstain => manual("abstain", None),
                    SlotPolicy::Down => manual("down", None),
                    SlotPolicy::Up { bundle } if bundle.is_empty() => manual("abstain", None),
                    SlotPolicy::Up { bundle } => manual("up", Some(bundle.clone())),
                    SlotPolicy::Hook => {
                        let i = slot as usize;
                        let h = &cfg.hooks[i];
                        let pushed = fresh(i)
                            .filter(|_| h.enabled)
                            .and_then(|w| w.votes.iter().find(|v| v.slot == slot));
                        match pushed {
                            Some(v) => SlotVote {
                                vote: v.clone(),
                                source: h.label(i),
                            },
                            None => SlotVote {
                                source: "none".into(),
                                ..manual("abstain", None)
                            },
                        }
                    }
                }
            })
            .collect();
        TemplateRequest { aux, votes }
    }

    /// Build a job from a node template carrying the hooks' aux hashes and the slot votes.
    pub fn build_job(&self, req: TemplateRequest) -> Result<Job, String> {
        let (reward_v, reward_h) = self.reward_address()?;
        let commitment_grains = self.config.read().unwrap().settings.commitment_grains;
        let mut params = serde_json::json!({
            "address": self.address(reward_v, &reward_h),
            "votes": req
                .votes
                .iter()
                .filter(|v| v.vote.vote != "abstain")
                .map(|v| &v.vote)
                .collect::<Vec<_>>(),
        });
        if !req.aux.is_empty() {
            params["merge_mine"] = serde_json::json!({
                "miner_pk": hex::encode(self.mm_pk),
                "aux": req.aux.iter().map(|a| serde_json::json!({
                    "chain_id": a.chain_id, "block_hash": a.block_hash,
                })).collect::<Vec<_>>(),
                "amount": (commitment_grains > 0).then_some(commitment_grains),
            });
        }
        let tpl = self.node.call("get_block_template", params)?;
        let raw = hex::decode(tpl["block_hex"].as_str().unwrap_or_default())
            .map_err(|e| format!("template block_hex: {e}"))?;
        let mut block = Block::from_bytes(&raw).map_err(|e| format!("template block: {e}"))?;
        let height = tpl["height"].as_u64().ok_or("template without height")?;
        let seed: Hash32 = hex::decode(tpl["seed_hash"].as_str().unwrap_or_default())
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or("template without seed_hash")?;
        block.header.nonce = 0;

        let leaves: Vec<Hash32> = req
            .aux
            .iter()
            .map(|a| hex::decode(&a.leaf).unwrap().try_into().unwrap())
            .collect();
        let root = (!leaves.is_empty()).then(|| scruple::mergemine::aux_root(&leaves));
        if tpl["aux_root"].as_str() != root.map(hex::encode).as_deref() {
            return Err("the node committed to a different aux root".into());
        }
        let commit = root.map(|r| commitment_address(&self.mm_pk, &r));
        let pubkeys = root
            .map(|r| {
                let mut ks = [self.mm_pk, commitment_key(&r)];
                ks.sort();
                ks.iter().map(hex::encode).collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let coinbase = &block.transactions[0];
        let outputs = coinbase
            .outputs
            .iter()
            .enumerate()
            .map(|(i, o)| {
                let kind = if Some(o.addr_hash) == commit
                    && o.addr_version == ADDR_VERSION_MULTISIG_SQISIGN_L1
                {
                    OutputKind::Commitment
                } else if o.addr_hash == reward_h && o.addr_version == reward_v {
                    OutputKind::Reward
                } else {
                    OutputKind::Other
                };
                CoinbaseOutput {
                    index: i as u32,
                    pubkeys: if kind == OutputKind::Commitment {
                        pubkeys.clone()
                    } else {
                        Vec::new()
                    },
                    kind,
                    address: self.address(o.addr_version, &o.addr_hash),
                    addr_version: o.addr_version,
                    addr_hash: hex::encode(o.addr_hash),
                    amount: o.amount,
                    unspent: None,
                    mature: false,
                    swept_by: None,
                }
            })
            .collect();
        let reward_total = coinbase.outputs.iter().map(|o| o.amount).sum();

        let seq = {
            let mut book = self.jobs.lock().unwrap();
            book.seq += 1;
            book.seq
        };
        Ok(Job {
            id: format!("{height:x}-{seq:x}"),
            height,
            block,
            seed,
            aux: req.aux,
            aux_leaves: leaves,
            aux_root: root,
            votes: req.votes,
            outputs,
            reward_total,
            created: Instant::now(),
        })
    }

    /// Make `job` current. Jobs on another parent are dropped, so their shares become stale.
    pub fn publish_job(&self, job: Job) {
        let job = Arc::new(job);
        {
            let mut book = self.jobs.lock().unwrap();
            let prev = job.block.header.prev_hash;
            book.jobs.retain(|_, j| {
                j.block.header.prev_hash == prev && j.created.elapsed() < Duration::from_secs(600)
            });
            book.jobs.insert(job.id.clone(), job.clone());
            book.current = Some(job.clone());
        }
        self.job_tx.send_replace(Some(job));
    }

    pub fn current_job(&self) -> Option<Arc<Job>> {
        self.jobs.lock().unwrap().current.clone()
    }

    /// Pool hashrate from accepted share work over the last `secs`.
    pub fn hashrate(&self, secs: u64) -> u64 {
        let now = now_unix_secs();
        let log = self.share_log.lock().unwrap();
        let work: u128 = log
            .iter()
            .filter(|(t, _)| now.saturating_sub(*t) < secs)
            .map(|(_, w)| *w as u128)
            .sum();
        let span = secs.min(now.saturating_sub(self.started).max(1));
        (work / span as u128).min(u64::MAX as u128) as u64
    }
}

/// Keep the current job fresh: rebuild on a new tip (clean), when what hooks or the admin ask
/// for changes, and every `job_refresh_secs` for new mempool txs.
pub async fn job_loop(app: Arc<App>) {
    let mut last_tip = String::new();
    let mut last_build = Instant::now() - Duration::from_secs(3600);
    let mut last_req: Option<TemplateRequest> = None;
    loop {
        let refresh = app.config.read().unwrap().settings.job_refresh_secs.max(1);
        tokio::select! {
            _ = app.rebuild.notified() => {}
            _ = tokio::time::sleep(Duration::from_millis(500)) => {}
        }
        let tip = match app.node.call_async("info", serde_json::json!({})).await {
            Ok(v) => v["tip_hash"].as_str().unwrap_or_default().to_string(),
            Err(e) => {
                app.set_error(Some(format!("node: {e}")));
                tokio::time::sleep(Duration::from_secs(2)).await;
                continue;
            }
        };
        // Also catches hooks going stale, which no notify announces.
        let req = app.template_request();
        if tip == last_tip
            && last_req.as_ref() == Some(&req)
            && last_build.elapsed() < Duration::from_secs(refresh)
        {
            continue;
        }
        let a = app.clone();
        let snapshot = TemplateRequest {
            aux: req.aux.clone(),
            votes: req.votes.clone(),
        };
        match tokio::task::spawn_blocking(move || a.build_job(snapshot)).await {
            Ok(Ok(job)) => {
                if tip != last_tip {
                    println!("[job] height {} ({} aux chains)", job.height, job.aux.len());
                }
                last_tip = tip;
                last_req = Some(req);
                last_build = Instant::now();
                app.set_error(None);
                app.publish_job(job);
            }
            Ok(Err(e)) => {
                app.set_error(Some(format!("template: {e}")));
                eprintln!("[job] {e}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => eprintln!("[job] {e}"),
        }
    }
}
