//! Server side of `scruple-pool-v1` (scruple's docs/pool-protocol.md), so stock `scruple mine
//! --pool ws://host:port/ws` and the GUI can mine here. Every share is re-hashed with RandomX;
//! one that meets the network target is submitted as a block, and one that meets an aux chain's
//! target is turned into an `AuxProof` queued for that chain's hook.

use std::collections::{HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::ws::{Message, WebSocket};
use scruple::chain::now_unix_secs;
use scruple::crypto::{format_address_bech32m, parse_address_for_network};
use scruple::mergemine::AuxProof;
use scruple::pool::{sanitize_pool_display_str, PoolClientMsg, PoolServerMsg, PROTOCOL_VERSION};
use scruple::pow::{effective_share_target, hash_difficulty_approx, hash_meets_target, U256};

use crate::app::{bits_work, App, Job, WorkerInfo};
use crate::ledger::{AuxBlockRecord, BlockRecord, BlockStatus, OutputKind, Share};

const NONCE_SLICE_BITS: u32 = 40;
const HELLO_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SEEN_NONCES: usize = 100_000;

struct Session {
    id: u64,
    address: String,
    worker: String,
    difficulty: u64,
    /// The difficulty before the last retarget, still honored for shares already in flight.
    prev_difficulty: u64,
    seen: HashSet<(String, u64)>,
    share_times: VecDeque<Instant>,
    last_retarget: Instant,
    job: Option<Arc<Job>>,
    accepted: u64,
    rejected: u64,
}

impl Session {
    fn nonce_range(&self) -> (u64, u64) {
        let start = (self.id & ((1 << (64 - NONCE_SLICE_BITS)) - 1)) << NONCE_SLICE_BITS;
        (start, start + ((1u64 << NONCE_SLICE_BITS) - 1))
    }
}

async fn send(ws: &mut WebSocket, msg: &PoolServerMsg) -> bool {
    ws.send(Message::Text(serde_json::to_string(msg).unwrap().into()))
        .await
        .is_ok()
}

async fn send_error(ws: &mut WebSocket, code: &str, message: impl Into<String>) {
    let _ = send(
        ws,
        &PoolServerMsg::Error {
            code: code.into(),
            message: message.into(),
        },
    )
    .await;
}

fn network_name(app: &App) -> &'static str {
    match app.network {
        scruple::params::Network::Mainnet => "mainnet",
        scruple::params::Network::Testnet => "testnet",
        scruple::params::Network::Devnet => "devnet",
    }
}

/// Highest share difficulty allowed for `job`: the easiest aux target when clamping.
fn difficulty_cap(app: &App, job: Option<&Job>) -> u64 {
    let s = &app.config.read().unwrap().settings;
    let mut cap = s.max_difficulty;
    if s.clamp_to_aux {
        if let Some(d) = job.and_then(Job::min_aux_difficulty) {
            cap = cap.min(d);
        }
    }
    cap.max(s.min_difficulty)
}

fn job_msg(sess: &Session, job: &Job, clean: bool) -> PoolServerMsg {
    let (nonce_start, nonce_end) = sess.nonce_range();
    let bits = job.block.header.target_bits;
    let target = effective_share_target(sess.difficulty, bits).unwrap_or(U256::MAX);
    PoolServerMsg::Job {
        job_id: job.id.clone(),
        height: job.height,
        header_hex: job.header_hex(),
        seed_hash: hex::encode(job.seed),
        network_target_bits: Some(bits),
        share_target_hex: hex::encode(target.to_be_bytes()),
        share_difficulty: sess.difficulty,
        nonce_start,
        nonce_end,
        clean_jobs: clean,
    }
}

pub async fn handle_socket(app: Arc<App>, mut ws: WebSocket) {
    // Hello first.
    let hello = match tokio::time::timeout(HELLO_TIMEOUT, ws.recv()).await {
        Ok(Some(Ok(Message::Text(t)))) => serde_json::from_str::<PoolClientMsg>(&t).ok(),
        _ => None,
    };
    let Some(PoolClientMsg::Hello {
        protocol,
        address,
        worker,
        agent,
        reported_hps,
    }) = hello
    else {
        send_error(
            &mut ws,
            "bad_hello",
            "first message must be a scruple-pool-v1 hello",
        )
        .await;
        return;
    };
    if protocol != PROTOCOL_VERSION {
        send_error(
            &mut ws,
            "unsupported_protocol",
            format!("expected {PROTOCOL_VERSION}"),
        )
        .await;
        return;
    }
    let address = match parse_address_for_network(address.trim(), app.network) {
        Ok((v, h, _)) => format_address_bech32m(app.network, v, &h),
        Err(e) => {
            send_error(&mut ws, "invalid_address", e).await;
            return;
        }
    };
    let worker = sanitize_pool_display_str(&worker, 32);
    let agent = sanitize_pool_display_str(&agent, 32);

    let id = app.next_worker.fetch_add(1, Ordering::Relaxed);
    let job = app.current_job();
    let start = app.config.read().unwrap().settings.start_difficulty;
    let difficulty = start.clamp(1, difficulty_cap(&app, job.as_deref()));
    let mut sess = Session {
        id,
        address: address.clone(),
        worker: worker.clone(),
        difficulty,
        prev_difficulty: difficulty,
        seen: HashSet::new(),
        share_times: VecDeque::new(),
        last_retarget: Instant::now(),
        job: None,
        accepted: 0,
        rejected: 0,
    };
    app.workers.lock().unwrap().insert(
        id,
        WorkerInfo {
            id,
            address: address.clone(),
            worker: worker.clone(),
            agent,
            reported_hps,
            difficulty,
            best_difficulty: 0,
            accepted: 0,
            rejected: 0,
            connected_at: now_unix_secs(),
            last_share: 0,
        },
    );
    println!("[miner] worker {id} connected: {address} {worker}");

    let (fee_bps, min_payout) = {
        let s = &app.config.read().unwrap().settings;
        (s.fee_bps, s.min_payout_grains)
    };
    let pool_name = app.config.read().unwrap().settings.pool_name.clone();
    let welcome = PoolServerMsg::Welcome {
        protocol: PROTOCOL_VERSION.into(),
        pool_name,
        network: network_name(&app).into(),
        fee_bps,
        maturity: app.params.coinbase_maturity,
        min_payout_grains: min_payout,
        worker_id: format!("w-{id}"),
        share_difficulty: sess.difficulty,
    };
    if send(&mut ws, &welcome).await {
        run_session(&app, &mut ws, &mut sess).await;
    }
    app.workers.lock().unwrap().remove(&id);
    println!(
        "[miner] worker {id} disconnected ({} accepted, {} rejected)",
        sess.accepted, sess.rejected
    );
}

async fn run_session(app: &Arc<App>, ws: &mut WebSocket, sess: &mut Session) {
    let mut jobs = app.job_tx.subscribe();
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut last_msg = Instant::now();
    // Send the current job right away.
    jobs.mark_changed();
    loop {
        tokio::select! {
            changed = jobs.changed() => {
                if changed.is_err() {
                    return;
                }
                let Some(job) = jobs.borrow_and_update().clone() else { continue };
                let clean = sess
                    .job
                    .as_ref()
                    .is_none_or(|j| j.block.header.prev_hash != job.block.header.prev_hash);
                let cap = difficulty_cap(app, Some(&job));
                if sess.difficulty > cap {
                    sess.prev_difficulty = sess.difficulty;
                    sess.difficulty = cap;
                }
                if clean {
                    sess.seen.clear();
                }
                let msg = job_msg(sess, &job, clean);
                sess.job = Some(job);
                if !send(ws, &msg).await {
                    return;
                }
            }
            msg = ws.recv() => {
                let text = match msg {
                    Some(Ok(Message::Text(t))) => t,
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => return,
                    Some(Ok(_)) => continue,
                };
                last_msg = Instant::now();
                match serde_json::from_str::<PoolClientMsg>(&text) {
                    Ok(PoolClientMsg::Submit { req_id, job_id, nonce, reported_hps, .. }) => {
                        set_hps(app, sess.id, reported_hps);
                        let ack = submit(app, sess, req_id, &job_id, nonce).await;
                        if !send(ws, &ack).await {
                            return;
                        }
                        if let Some(d) = retarget(app, sess) {
                            if !send(ws, &PoolServerMsg::SetDifficulty { share_difficulty: d }).await {
                                return;
                            }
                        }
                    }
                    Ok(PoolClientMsg::Ping { ts, reported_hps }) => {
                        set_hps(app, sess.id, reported_hps);
                        let pending = app.ledger.lock().unwrap().accounts.get(&sess.address).map(|a| a.pending);
                        let pong = PoolServerMsg::Pong {
                            ts,
                            pool_hps: Some(app.hashrate(600)),
                            workers: Some(app.workers.lock().unwrap().len()),
                            pending_grains: pending,
                        };
                        if !send(ws, &pong).await {
                            return;
                        }
                    }
                    Ok(PoolClientMsg::Hello { .. }) | Err(_) => {
                        send_error(ws, "bad_message", "expected submit or ping").await;
                    }
                }
            }
            _ = tick.tick() => {
                if last_msg.elapsed() > IDLE_TIMEOUT {
                    return;
                }
                // Ease off a worker that stopped finding shares at its difficulty.
                if let Some(d) = retarget(app, sess) {
                    if !send(ws, &PoolServerMsg::SetDifficulty { share_difficulty: d }).await {
                        return;
                    }
                }
            }
        }
    }
}

fn set_hps(app: &App, id: u64, hps: u64) {
    if let Some(w) = app.workers.lock().unwrap().get_mut(&id) {
        w.reported_hps = hps;
    }
}

/// VarDiff: aim at one share per `target_share_secs`, moving at most 4x per step.
fn retarget(app: &App, sess: &mut Session) -> Option<u64> {
    let (target_secs, min) = {
        let s = &app.config.read().unwrap().settings;
        (s.target_share_secs.max(1), s.min_difficulty)
    };
    let window = Duration::from_secs((target_secs * 6).max(30));
    let elapsed = sess.last_retarget.elapsed();
    if elapsed < window && sess.share_times.len() < 12 {
        return None;
    }
    let n = sess.share_times.len() as f64;
    let factor = if n == 0.0 {
        0.25
    } else {
        (n * target_secs as f64 / elapsed.as_secs_f64()).clamp(0.25, 4.0)
    };
    let cap = difficulty_cap(app, sess.job.as_deref());
    let new = ((sess.difficulty as f64 * factor) as u64).clamp(min.max(1), cap);
    sess.share_times.clear();
    sess.last_retarget = Instant::now();
    let change = new.abs_diff(sess.difficulty) as f64 / sess.difficulty as f64;
    if change < 0.1 {
        return None;
    }
    sess.prev_difficulty = sess.difficulty;
    sess.difficulty = new;
    if let Some(w) = app.workers.lock().unwrap().get_mut(&sess.id) {
        w.difficulty = new;
    }
    Some(new)
}

fn reject(app: &App, sess: &mut Session, req_id: u64, reason: &str) -> PoolServerMsg {
    sess.rejected += 1;
    let (pending, paid, rejected) = {
        let mut ledger = app.ledger.lock().unwrap();
        let a = ledger.account(&sess.address);
        a.rejected_shares += 1;
        (a.pending, a.paid, a.rejected_shares)
    };
    if let Some(w) = app.workers.lock().unwrap().get_mut(&sess.id) {
        w.rejected += 1;
    }
    PoolServerMsg::ShareAck {
        req_id,
        accepted: false,
        block_found: false,
        share_difficulty: Some(sess.difficulty),
        pending_grains: Some(pending),
        paid_grains: Some(paid),
        accepted_shares: None,
        rejected_shares: Some(rejected),
        reason: Some(reason.into()),
    }
}

async fn submit(
    app: &Arc<App>,
    sess: &mut Session,
    req_id: u64,
    job_id: &str,
    nonce: u64,
) -> PoolServerMsg {
    let (job, current) = {
        let book = app.jobs.lock().unwrap();
        (book.jobs.get(job_id).cloned(), book.current.clone())
    };
    let Some(job) = job else {
        return reject(app, sess, req_id, "unknown or stale job");
    };
    if current.is_some_and(|c| c.block.header.prev_hash != job.block.header.prev_hash) {
        return reject(app, sess, req_id, "stale job");
    }
    let (lo, hi) = sess.nonce_range();
    if nonce < lo || nonce > hi {
        return reject(app, sess, req_id, "nonce outside the assigned range");
    }
    if !sess.seen.insert((job_id.to_string(), nonce)) {
        return reject(app, sess, req_id, "duplicate share");
    }
    if sess.seen.len() > MAX_SEEN_NONCES {
        sess.seen.clear();
    }

    let mut header = job.block.header.clone();
    header.nonce = nonce;
    let verifier = app.verifier.clone();
    let seed = job.seed;
    let h = header.clone();
    let hash = match tokio::task::spawn_blocking(move || verifier.hash_header(seed, &h)).await {
        Ok(Ok(hash)) => hash,
        _ => return reject(app, sess, req_id, "hashing failed"),
    };
    let bits = header.target_bits;
    let credited = sess.difficulty.min(sess.prev_difficulty);
    let share_target = effective_share_target(credited, bits).unwrap_or(U256::ZERO);
    if U256::from_be_bytes(&hash) > share_target {
        return reject(app, sess, req_id, "low difficulty share");
    }

    // Accepted.
    let now = now_unix_secs();
    let achieved = hash_difficulty_approx(&hash);
    sess.accepted += 1;
    sess.share_times.push_back(Instant::now());
    if let Some(w) = app.workers.lock().unwrap().get_mut(&sess.id) {
        w.accepted += 1;
        w.best_difficulty = w.best_difficulty.max(achieved);
        w.last_share = now;
    }
    app.share_log.lock().unwrap().push_back((now, credited));
    let window = {
        let f = app.config.read().unwrap().settings.pplns_factor;
        (bits_work(bits) as f64 * f) as u128
    };
    {
        let mut ledger = app.ledger.lock().unwrap();
        let a = ledger.account(&sess.address);
        a.accepted_shares += 1;
        a.best_difficulty = a.best_difficulty.max(achieved);
        a.last_seen = now;
        ledger.pplns.add(
            Share {
                address: sess.address.clone(),
                work: credited,
                ts: now,
            },
            window,
        );
    }

    let is_block = hash_meets_target(&hash, bits).unwrap_or(false);
    let mut block = job.block.clone();
    block.header = header;
    if is_block {
        found_block(app, sess, &job, block.clone()).await;
    }
    for (i, leaf) in job.aux.iter().enumerate() {
        if hash_meets_target(&hash, leaf.target_bits).unwrap_or(false) {
            found_aux(app, sess, &job, &block, i, hash, is_block);
        }
    }

    let ledger = app.ledger.lock().unwrap();
    let a = ledger
        .accounts
        .get(&sess.address)
        .cloned()
        .unwrap_or_default();
    PoolServerMsg::ShareAck {
        req_id,
        accepted: true,
        block_found: is_block,
        share_difficulty: Some(sess.difficulty),
        pending_grains: Some(a.pending),
        paid_grains: Some(a.paid),
        accepted_shares: Some(a.accepted_shares),
        rejected_shares: Some(a.rejected_shares),
        reason: None,
    }
}

async fn found_block(app: &Arc<App>, sess: &Session, job: &Job, block: scruple::types::Block) {
    let block_hash = hex::encode(block.header.block_hash());
    println!(
        "[block] height {} {block_hash} found by {} ({})",
        job.height, sess.address, sess.worker
    );
    let res = app
        .node
        .call_async(
            "submit_block",
            serde_json::json!({ "block_hex": hex::encode(block.to_bytes()) }),
        )
        .await;
    if let Err(e) = &res {
        eprintln!("[block] submit_block failed: {e}");
    }
    let fee_bps = app.config.read().unwrap().settings.fee_bps as u128;
    // Miners share what the pool wallet receives; the commitment output stays with the pool key.
    let distributable: u64 = if res.is_ok() {
        job.outputs
            .iter()
            .filter(|o| o.kind == OutputKind::Reward)
            .map(|o| o.amount)
            .sum()
    } else {
        0
    };
    let fee = (distributable as u128 * fee_bps / 10_000) as u64;
    let mut ledger = app.ledger.lock().unwrap();
    let credits = ledger.pplns.distribute(distributable - fee);
    for (addr, v) in &credits {
        ledger.account(addr).immature += v;
    }
    ledger.account(&sess.address).blocks_found += 1;
    let effort =
        ledger.pplns.round_work as f64 / bits_work(block.header.target_bits).max(1) as f64 * 100.0;
    ledger.pplns.round_work = 0;
    ledger.pplns.round_shares = 0;
    let record = BlockRecord {
        id: ledger.next_block_id(),
        height: job.height,
        hash: block_hash,
        prev_hash: hex::encode(block.header.prev_hash),
        found_at: now_unix_secs(),
        finder: sess.address.clone(),
        worker: sess.worker.clone(),
        job_id: job.id.clone(),
        coinbase_txid: hex::encode(block.transactions[0].txid()),
        reward_total: job.reward_total,
        outputs: job.outputs.clone(),
        miner_pk: job.aux_root.map(|_| hex::encode(app.mm_pk)),
        aux_root: job.aux_root.map(hex::encode),
        aux: job.aux.clone(),
        distributed: distributable - fee,
        fee_grains: fee,
        credits,
        effort_pct: effort,
        status: if res.is_ok() {
            BlockStatus::Pending
        } else {
            BlockStatus::Orphaned
        },
        confirmations: 0,
        submit_ok: res.is_ok(),
        submit_error: res.err(),
    };
    if let Err(e) = ledger.save_block(record) {
        eprintln!("[block] saving record: {e}");
    }
}

/// Build the `AuxProof` for leaf `i` of `job` and queue it for that chain's hook, waking its
/// long-poll on `/mm/v1/proofs`.
fn found_aux(
    app: &Arc<App>,
    sess: &Session,
    job: &Job,
    block: &scruple::types::Block,
    i: usize,
    pow: [u8; 32],
    is_block: bool,
) {
    let leaf = &job.aux[i];
    let proof = AuxProof::build(block, job.height, app.mm_pk, &job.aux_leaves, i);
    let aux_hash: [u8; 32] = hex::decode(&leaf.block_hash).unwrap().try_into().unwrap();
    let chain_id: [u8; 32] = hex::decode(&leaf.chain_id).unwrap().try_into().unwrap();
    if let Err(e) = proof.verify_commitment(&chain_id, &aux_hash) {
        eprintln!("[aux] built a bad proof for {}: {e}", leaf.hook_name);
        return;
    }
    println!(
        "[aux] {} block {} on scruple header {}",
        leaf.hook_name, leaf.block_hash, job.height
    );
    let mut ledger = app.ledger.lock().unwrap();
    let record = AuxBlockRecord {
        id: 0,
        found_at: now_unix_secs(),
        hook_id: leaf.hook_id,
        hook_name: leaf.hook_name.clone(),
        chain_id: leaf.chain_id.clone(),
        aux_block_hash: leaf.block_hash.clone(),
        scruple_height: job.height,
        header_hash: hex::encode(block.header.block_hash()),
        pow_hash: hex::encode(pow),
        also_scruple_block: is_block,
        finder: sess.address.clone(),
        accepted: None,
        response: String::new(),
        proof_hex: hex::encode(proof.to_bytes()),
        split: ledger.pplns.snapshot(),
        shared: false,
    };
    if let Err(e) = ledger.save_aux(record) {
        eprintln!("[aux] {e}");
        return;
    }
    drop(ledger);
    app.hooks.lock().unwrap()[leaf.hook_id as usize].aux_found += 1;
    app.proofs.notify_waiters();
}
