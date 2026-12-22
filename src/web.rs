//! HTTP: the `scruple-pool-v1` WebSocket at `/ws`, the public REST API scruple clients read
//! (`/api/v1/*`), the `scruple-mm-hook-v1` endpoints sidechain nodes call (`/mm/v1/*`, bearer
//! hook token), and the admin interface (`/admin`, API under `/admin/api/*`, bearer admin token).

use std::sync::Arc;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use scruple::chain::now_unix_secs;
use scruple::crypto::{format_address_bech32m, parse_address_for_network};
use scruple::drivechain::SLOTS;
use scruple::types::TxAuth;
use serde_json::{json, Value};

use crate::app::{bits_work, App};
use crate::config::{HookConfig, PoolConfig, Settings, SlotPolicy};
use crate::hooks::{ProofResult, WirePush};
use crate::ledger::{BlockStatus, OutputKind};
use crate::{miner, payouts};

type AppState = State<Arc<App>>;

const ADMIN_HTML: &str = include_str!("../web/admin.html");

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/ws", get(ws))
        .route("/ws/pool", get(ws))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/blocks", get(public_blocks))
        .route("/api/v1/payouts", get(public_payouts))
        .route("/api/v1/miner/{addr}", get(miner))
        .route("/mm/v1/work", post(mm_work))
        .route("/mm/v1/proofs", get(mm_proofs))
        .route("/mm/v1/proofs/{id}/result", post(mm_result))
        .route("/admin", get(|| async { Html(ADMIN_HTML) }))
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/template", get(template))
        .route("/admin/api/settings", get(get_settings).put(put_settings))
        .route("/admin/api/hooks", get(list_hooks).post(add_hook))
        .route(
            "/admin/api/hooks/{id}",
            put(update_hook).delete(delete_hook),
        )
        .route("/admin/api/votes", get(votes))
        .route("/admin/api/votes/{slot}", put(set_vote))
        .route("/admin/api/blocks", get(admin_blocks))
        .route("/admin/api/commitments", get(commitments))
        .route("/admin/api/sweep", post(sweep))
        .route("/admin/api/aux", get(aux_blocks))
        .route("/admin/api/accounts", get(accounts))
        .route("/admin/api/payouts", get(admin_payouts))
        .route("/admin/api/payouts/run", post(run_payouts))
        .route("/admin/api/workers", get(workers))
        .with_state(app)
}

fn err(code: StatusCode, msg: impl Into<String>) -> Response {
    (code, Json(json!({ "error": msg.into() }))).into_response()
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
}

fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

/// `Err` response unless the request carries the admin token.
#[allow(clippy::result_large_err)]
fn admin(app: &App, headers: &HeaderMap) -> Result<(), Response> {
    match bearer(headers) {
        Some(t) if ct_eq(t, &app.admin_token) => Ok(()),
        _ => Err(err(StatusCode::UNAUTHORIZED, "admin token required")),
    }
}

macro_rules! guard {
    ($app:expr, $headers:expr) => {
        if let Err(r) = admin(&$app, &$headers) {
            return r;
        }
    };
}

/// Apply `f` to a copy of the config, validate, persist, and swap it in.
#[allow(clippy::result_large_err)]
fn edit_config(
    app: &App,
    f: impl FnOnce(&mut PoolConfig) -> Result<(), String>,
) -> Result<PoolConfig, Response> {
    let mut cfg = app.config.read().unwrap().clone();
    f(&mut cfg).map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    cfg.validate()
        .map_err(|e| err(StatusCode::BAD_REQUEST, e))?;
    cfg.save(&app.data_dir)
        .map_err(|e| err(StatusCode::INTERNAL_SERVER_ERROR, e))?;
    *app.config.write().unwrap() = cfg.clone();
    app.rebuild.notify_one();
    Ok(cfg)
}

async fn root(
    State(app): AppState,
    upgrade: Result<WebSocketUpgrade, WebSocketUpgradeRejection>,
) -> Response {
    match upgrade {
        Ok(upgrade) => ws(State(app), upgrade).await,
        Err(_) => Redirect::temporary("/admin").into_response(),
    }
}

async fn ws(State(app): AppState, upgrade: WebSocketUpgrade) -> Response {
    upgrade
        .max_message_size(256 * 1024)
        .on_upgrade(move |socket| miner::handle_socket(app, socket))
}

// ---------------------------------------------------------------------------------------------
// Public REST (shapes read by scruple's `fetch_pool_rest_overview`)
// ---------------------------------------------------------------------------------------------

fn short(addr: &str) -> String {
    if addr.len() <= 20 {
        addr.to_string()
    } else {
        format!("{}…{}", &addr[..12], &addr[addr.len() - 6..])
    }
}

fn worker_summaries(app: &App, filter: Option<&str>) -> Vec<Value> {
    let now = now_unix_secs();
    app.workers
        .lock()
        .unwrap()
        .values()
        .filter(|w| filter.is_none_or(|a| a == w.address))
        .take(128)
        .map(|w| {
            json!({
                "worker_id": format!("w-{}", w.id),
                "address_short": short(&w.address),
                "worker_name": w.worker,
                "agent": w.agent,
                "reported_hps": w.reported_hps,
                "share_difficulty": w.difficulty,
                "best_difficulty": w.best_difficulty,
                "connected_secs": now.saturating_sub(w.connected_at),
            })
        })
        .collect()
}

async fn stats(State(app): AppState) -> Json<Value> {
    let job = app.current_job();
    let bits = job
        .as_ref()
        .map(|j| j.block.header.target_bits)
        .unwrap_or(0);
    let net_work = bits_work(bits).max(1);
    let hps = app.hashrate(600);
    let workers = app.workers.lock().unwrap().clone();
    let unique: std::collections::HashSet<&String> = workers.values().map(|w| &w.address).collect();
    let mut agents: std::collections::BTreeMap<String, (usize, u64, u64)> = Default::default();
    for w in workers.values() {
        let e = agents.entry(w.agent.clone()).or_default();
        e.0 += 1;
        e.1 += w.reported_hps;
        e.2 = e.2.max(w.best_difficulty);
    }
    let ledger = app.ledger.lock().unwrap();
    let settings = app.config.read().unwrap().settings.clone();
    let mut highs: Vec<_> = workers.values().filter(|w| w.best_difficulty > 0).collect();
    highs.sort_by_key(|w| std::cmp::Reverse(w.best_difficulty));
    Json(json!({
        "pool_name": settings.pool_name,
        "network": format!("{:?}", app.network).to_lowercase(),
        "fee_bps": settings.fee_bps,
        "coinbase_maturity": app.params.coinbase_maturity,
        "min_payout_grains": settings.min_payout_grains,
        "height": job.as_ref().map(|j| j.height).unwrap_or(0),
        "network_target_bits": format!("0x{bits:08x}"),
        "active_workers": workers.len(),
        "unique_miners_connected": unique.len(),
        "pool_hashrate_hps": hps,
        "pool_hashrate_1h_hps": app.hashrate(3600),
        "uptime_secs": now_unix_secs().saturating_sub(app.started),
        "round_shares": ledger.pplns.round_shares,
        "pool_round_shares": ledger.pplns.round_shares,
        "pool_round_work": ledger.pplns.round_work.min(u64::MAX as u128) as u64,
        "current_effort_pct": ledger.pplns.round_work as f64 / net_work as f64 * 100.0,
        "expected_block_eta_secs": if hps > 0 { (net_work / hps as u128).min(u64::MAX as u128) as u64 } else { 0 },
        "pool_network_share_pct": 0.0,
        "blocks_found": ledger.blocks.iter().filter(|b| b.submit_ok).count(),
        "blocks_confirmed": ledger.blocks.iter().filter(|b| b.status == BlockStatus::Confirmed).count(),
        "total_paid_grains": ledger.accounts.values().map(|a| a.paid).sum::<u64>(),
        "active_worker_list": worker_summaries(&app, None),
        "client_agents": agents.into_iter().take(32).map(|(agent, (n, hps, best))| json!({
            "agent": agent, "workers": n, "hashrate_hps": hps, "best_difficulty": best,
        })).collect::<Vec<_>>(),
        "high_scores": highs.iter().take(25).enumerate().map(|(i, w)| json!({
            "rank": i + 1, "best_difficulty": w.best_difficulty, "agent": w.agent, "timestamp": w.last_share,
        })).collect::<Vec<_>>(),
        "hashrate_history": app.hashrate_history.lock().unwrap().iter().map(|(t, h, n)| json!({
            "timestamp": t, "hashrate_hps": h, "active_workers": n,
        })).collect::<Vec<_>>(),
    }))
}

async fn public_blocks(State(app): AppState) -> Json<Value> {
    let ledger = app.ledger.lock().unwrap();
    Json(Value::Array(
        ledger
            .blocks
            .iter()
            .rev()
            .filter(|b| b.submit_ok)
            .take(20)
            .map(|b| {
                json!({
                    "height": b.height,
                    "hash_hex": b.hash,
                    "reward_grains": b.reward_total,
                    "fee_grains": b.fee_grains,
                    "timestamp": b.found_at,
                    "status": b.status,
                    "settled": b.status != BlockStatus::Pending,
                    "effort_pct": b.effort_pct,
                })
            })
            .collect(),
    ))
}

async fn public_payouts(State(app): AppState) -> Json<Value> {
    let ledger = app.ledger.lock().unwrap();
    Json(Value::Array(
        ledger
            .payouts
            .iter()
            .rev()
            .filter(|p| p.kind != "sweep")
            .take(20)
            .map(|p| {
                json!({
                    "id": p.id,
                    "txid_hex": p.txid,
                    "total_grains": p.total,
                    "fee_paid_grains": p.fee,
                    "recipient_count": p.recipients.len(),
                    "timestamp": p.timestamp,
                })
            })
            .collect(),
    ))
}

async fn miner(State(app): AppState, Path(addr): Path<String>) -> Json<Value> {
    let Ok((v, h, _)) = parse_address_for_network(addr.trim(), app.network) else {
        return Json(json!({ "found": false }));
    };
    let addr = format_address_bech32m(app.network, v, &h);
    let ledger = app.ledger.lock().unwrap();
    let Some(a) = ledger.accounts.get(&addr).cloned() else {
        return Json(json!({ "found": false }));
    };
    let share = ledger.pplns.share_of(&addr);
    let next = app
        .current_job()
        .map(|j| {
            let reward: u64 = j
                .outputs
                .iter()
                .filter(|o| o.kind == OutputKind::Reward)
                .map(|o| o.amount)
                .sum();
            let fee_bps = app.config.read().unwrap().settings.fee_bps as f64;
            (reward as f64 * (1.0 - fee_bps / 10_000.0) * share) as u64
        })
        .unwrap_or(0);
    Json(json!({
        "found": true,
        "account": {
            "address": addr,
            "pending_grains": a.pending,
            "paid_grains": a.paid,
            "accepted_shares": a.accepted_shares,
            "rejected_shares": a.rejected_shares,
            "best_difficulty": a.best_difficulty,
            "blocks_found": a.blocks_found,
            "last_seen": a.last_seen,
        },
        "active_workers": worker_summaries(&app, Some(&addr)),
        "estimated_pplns_share_pct": share * 100.0,
        "estimated_next_block_grains": next,
    }))
}

// ---------------------------------------------------------------------------------------------
// scruple-mm-hook-v1: called by sidechain nodes
// ---------------------------------------------------------------------------------------------

/// The enabled hook whose token the request carries.
#[allow(clippy::result_large_err)]
fn hook_auth(app: &App, headers: &HeaderMap) -> Result<HookConfig, Response> {
    let token =
        bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "hook token required"))?;
    app.config
        .read()
        .unwrap()
        .hooks
        .iter()
        .find(|h| ct_eq(&h.token, token))
        .filter(|h| h.enabled)
        .cloned()
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown or disabled hook token"))
}

/// A hook tells the pool what to commit and how to vote. Pushing again unchanged is the
/// heartbeat that keeps the work from going stale.
async fn mm_work(State(app): AppState, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    // Authenticate before looking at the body.
    let hook = match hook_auth(&app, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let res = serde_json::from_slice::<WirePush>(&body)
        .map_err(|e| format!("bad work: {e}"))
        .and_then(WirePush::validate);
    let changed = {
        let mut states = app.hooks.lock().unwrap();
        let st = states.entry(hook.id).or_default();
        st.last_seen = now_unix_secs();
        st.pushes += 1;
        match &res {
            Ok(work) => {
                let changed = st.work.as_ref() != Some(work);
                st.work = Some(work.clone());
                st.last_error = None;
                changed
            }
            Err(e) => {
                st.last_error = Some(e.clone());
                false
            }
        }
    };
    match res {
        Ok(_) => {
            if changed {
                app.rebuild.notify_one();
            }
            let stale = app.config.read().unwrap().settings.hook_stale_secs;
            let job = app.current_job();
            Json(json!({
                "ok": true,
                "hook": hook.name,
                "stale_secs": stale,
                "merge_mine": hook.merge_mine,
                "vote_slots": hook.vote_slots,
                "job_height": job.as_ref().map(|j| j.height),
            }))
            .into_response()
        }
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

#[derive(serde::Deserialize)]
struct ProofsQuery {
    #[serde(default)]
    after: u64,
    #[serde(default)]
    wait: u64,
}

/// Proofs for the calling hook with ids above `after`, waiting up to `wait` seconds (at most
/// 60) for one to show up.
async fn mm_proofs(
    State(app): AppState,
    headers: HeaderMap,
    Query(q): Query<ProofsQuery>,
) -> Response {
    let hook = match hook_auth(&app, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(q.wait.min(60));
    loop {
        // Register for wakeups before looking, so a proof found in between isn't missed.
        let notified = app.proofs.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        let proofs: Vec<Value> = app
            .ledger
            .lock()
            .unwrap()
            .aux_blocks
            .iter()
            .filter(|a| a.hook_id == hook.id && a.id > q.after)
            .map(|a| {
                json!({
                    "id": a.id,
                    "block_hash": a.aux_block_hash,
                    "aux_proof": a.proof_hex,
                    "scruple_height": a.scruple_height,
                    "also_scruple_block": a.also_scruple_block,
                    "found_at": a.found_at,
                })
            })
            .collect();
        if !proofs.is_empty() || tokio::time::Instant::now() >= deadline {
            return Json(json!({ "proofs": proofs })).into_response();
        }
        if tokio::time::timeout_at(deadline, notified).await.is_err() {
            return Json(json!({ "proofs": [] })).into_response();
        }
    }
}

/// The hook reports whether it took a proof, for the admin's records.
async fn mm_result(
    State(app): AppState,
    headers: HeaderMap,
    Path(id): Path<u64>,
    body: axum::body::Bytes,
) -> Response {
    let hook = match hook_auth(&app, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let r: ProofResult = match serde_json::from_slice(&body) {
        Ok(r) => r,
        Err(e) => return err(StatusCode::BAD_REQUEST, format!("bad result: {e}")),
    };
    let mut ledger = app.ledger.lock().unwrap();
    let Some(mut rec) = ledger
        .aux_blocks
        .iter()
        .find(|a| a.id == id && a.hook_id == hook.id)
        .cloned()
    else {
        return err(StatusCode::NOT_FOUND, "no such proof for this hook");
    };
    // The first answer stands (a restarted hook could otherwise re-judge old proofs).
    if rec.accepted.is_some() {
        return Json(json!({ "ok": true })).into_response();
    }
    rec.accepted = Some(r.accepted);
    rec.response = r.reason.unwrap_or_default().chars().take(200).collect();
    if let Err(e) = ledger.save_aux(rec) {
        return err(StatusCode::INTERNAL_SERVER_ERROR, e);
    }
    if r.accepted {
        if let Some(st) = app.hooks.lock().unwrap().get_mut(&hook.id) {
            st.aux_accepted += 1;
        }
    }
    Json(json!({ "ok": true })).into_response()
}

// ---------------------------------------------------------------------------------------------
// Admin API
// ---------------------------------------------------------------------------------------------

async fn overview(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let job = app.current_job();
    let ledger = app.ledger.lock().unwrap();
    let immature: u64 = ledger.accounts.values().map(|a| a.immature).sum();
    let pending: u64 = ledger.accounts.values().map(|a| a.pending).sum();
    let paid: u64 = ledger.accounts.values().map(|a| a.paid).sum();
    let commit_unspent: u64 = ledger
        .blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Orphaned)
        .flat_map(|b| b.outputs.iter())
        .filter(|o| {
            o.kind == OutputKind::Commitment && o.unspent != Some(false) && o.swept_by.is_none()
        })
        .map(|o| o.amount)
        .sum();
    let reward_address = app.reward_address().map(|(v, h)| app.address(v, &h)).ok();
    Json(json!({
        "pool_name": app.config.read().unwrap().settings.pool_name,
        "network": format!("{:?}", app.network).to_lowercase(),
        "node_rpc": app.node.rpc,
        "error": app.last_error.lock().unwrap().clone(),
        "uptime_secs": now_unix_secs().saturating_sub(app.started),
        "hashrate_10m": app.hashrate(600),
        "hashrate_1h": app.hashrate(3600),
        "workers": app.workers.lock().unwrap().len(),
        "mm_pubkey": hex::encode(app.mm_pk),
        "reward_address": reward_address,
        "wallet": app.wallet_path.as_ref().map(|p| p.display().to_string()),
        "job": job.as_ref().map(|j| json!({
            "id": j.id,
            "height": j.height,
            "prev_hash": hex::encode(j.block.header.prev_hash),
            "target_bits": format!("0x{:08x}", j.block.header.target_bits),
            "txs": j.block.transactions.len(),
            "reward_total": j.reward_total,
            "aux_root": j.aux_root.map(hex::encode),
            "aux": j.aux,
            "votes": j.votes,
            "outputs": j.outputs,
            "age_secs": j.created.elapsed().as_secs(),
        })),
        "round_work": ledger.pplns.round_work.min(u64::MAX as u128) as u64,
        "pplns_window_work": ledger.pplns.total.min(u64::MAX as u128) as u64,
        "pplns_shares": ledger.pplns.shares.len(),
        "balances": { "immature": immature, "pending": pending, "paid": paid },
        "commitment_unspent_grains": commit_unspent,
        "blocks": ledger.blocks.len(),
        "aux_blocks": ledger.aux_blocks.len(),
    }))
    .into_response()
}

/// The block template of the current job, with every transaction in it.
async fn template(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let Some(job) = app.current_job() else {
        return Json(Value::Null).into_response();
    };
    let hdr = &job.block.header;
    let txs: Vec<Value> = job
        .block
        .transactions
        .iter()
        .enumerate()
        .map(|(i, tx)| {
            json!({
                "index": i,
                "txid": hex::encode(tx.txid()),
                "wtxid": hex::encode(tx.wtxid()),
                "size": tx.to_bytes().len(),
                "coinbase_height": tx.coinbase_height,
                "inputs": tx.inputs.iter().map(|o| format!("{}:{}:{}", o.height, o.tx_index, o.out_index)).collect::<Vec<_>>(),
                "outputs": tx.outputs.iter().map(|o| json!({
                    "address": app.address(o.addr_version, &o.addr_hash),
                    "amount": o.amount,
                })).collect::<Vec<_>>(),
                "auth": tx.auth.iter().map(|a| match a {
                    TxAuth::SingleSig { .. } => "single-sig".to_string(),
                    TxAuth::Multisig { threshold, pubkeys, .. } => format!("{threshold}-of-{} multisig", pubkeys.len()),
                }).collect::<Vec<_>>(),
            })
        })
        .collect();
    Json(json!({
        "job_id": job.id,
        "height": job.height,
        "age_secs": job.created.elapsed().as_secs(),
        "header": {
            "version": hdr.version,
            "prev_hash": hex::encode(hdr.prev_hash),
            "merkle_root": hex::encode(hdr.merkle_root),
            "timestamp": hdr.timestamp,
            "target_bits": format!("0x{:08x}", hdr.target_bits),
        },
        "seed_hash": hex::encode(job.seed),
        "size": job.block.to_bytes().len(),
        "transactions": txs,
    }))
    .into_response()
}

async fn get_settings(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    Json(app.config.read().unwrap().settings.clone()).into_response()
}

async fn put_settings(
    State(app): AppState,
    headers: HeaderMap,
    Json(s): Json<Settings>,
) -> Response {
    guard!(app, headers);
    if !s.reward_address.trim().is_empty() {
        if let Err(e) = parse_address_for_network(s.reward_address.trim(), app.network) {
            return err(StatusCode::BAD_REQUEST, format!("reward_address: {e}"));
        }
    }
    match edit_config(&app, |c| {
        c.settings = s;
        Ok(())
    }) {
        Ok(c) => Json(c.settings).into_response(),
        Err(r) => r,
    }
}

fn hook_view(app: &App, h: &HookConfig) -> Value {
    let st = app
        .hooks
        .lock()
        .unwrap()
        .get(&h.id)
        .cloned()
        .unwrap_or_default();
    json!({ "config": h, "state": st })
}

async fn list_hooks(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let hooks = app.config.read().unwrap().hooks.clone();
    Json(hooks.iter().map(|h| hook_view(&app, h)).collect::<Vec<_>>()).into_response()
}

async fn add_hook(
    State(app): AppState,
    headers: HeaderMap,
    Json(mut h): Json<HookConfig>,
) -> Response {
    guard!(app, headers);
    if h.token.is_empty() {
        h.token = hex::encode(rand::random::<[u8; 16]>());
    }
    let res = edit_config(&app, |c| {
        c.next_hook_id = c
            .next_hook_id
            .max(c.hooks.iter().map(|h| h.id).max().unwrap_or(0))
            + 1;
        h.id = c.next_hook_id;
        c.hooks.push(h.clone());
        Ok(())
    });
    match res {
        Ok(_) => Json(hook_view(&app, &h)).into_response(),
        Err(r) => r,
    }
}

async fn update_hook(
    State(app): AppState,
    headers: HeaderMap,
    Path(id): Path<u64>,
    Json(mut h): Json<HookConfig>,
) -> Response {
    guard!(app, headers);
    h.id = id;
    let res = edit_config(&app, |c| {
        let slot = c
            .hooks
            .iter_mut()
            .find(|x| x.id == id)
            .ok_or("no such hook")?;
        if h.token.is_empty() {
            h.token = slot.token.clone();
        }
        *slot = h.clone();
        Ok(())
    });
    match res {
        Ok(_) => Json(hook_view(&app, &h)).into_response(),
        Err(r) => r,
    }
}

async fn delete_hook(State(app): AppState, headers: HeaderMap, Path(id): Path<u64>) -> Response {
    guard!(app, headers);
    match edit_config(&app, |c| {
        let before = c.hooks.len();
        c.hooks.retain(|h| h.id != id);
        if c.hooks.len() == before {
            return Err("no such hook".into());
        }
        Ok(())
    }) {
        Ok(_) => Json(json!({ "ok": true })).into_response(),
        Err(r) => r,
    }
}

/// Each slot's policy, the vote the current job casts (and who asked for it), and the live
/// candidates from the node.
async fn votes(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let info = app.node.call_async("drivechain_info", json!({})).await;
    let policies = app.config.read().unwrap().slots.clone();
    let job = app.current_job();
    Json(
        (0..SLOTS)
            .map(|i| {
                let slot = info.as_ref().ok().map(|v| &v["slots"][i]);
                json!({
                    "slot": i,
                    "policy": policies[i],
                    "job_vote": job.as_ref().and_then(|j| j.votes.get(i)),
                    "balance": slot.map(|s| s["balance"].clone()),
                    "candidates": slot.map(|s| s["candidates"].clone()),
                    "error": info.as_ref().err(),
                })
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

async fn set_vote(
    State(app): AppState,
    headers: HeaderMap,
    Path(slot): Path<usize>,
    Json(policy): Json<SlotPolicy>,
) -> Response {
    guard!(app, headers);
    if slot >= SLOTS {
        return err(
            StatusCode::BAD_REQUEST,
            format!("slots are 0..{}", SLOTS - 1),
        );
    }
    let policy = match policy {
        SlotPolicy::Up { bundle } => {
            let bundle = bundle.trim().to_lowercase();
            if bundle.len() != 64 || hex::decode(&bundle).is_err() {
                return err(StatusCode::BAD_REQUEST, "bundle must be 64 hex chars");
            }
            SlotPolicy::Up { bundle }
        }
        p => p,
    };
    match edit_config(&app, |c| {
        c.slots[slot] = policy.clone();
        Ok(())
    }) {
        Ok(_) => Json(json!({ "slot": slot, "policy": policy })).into_response(),
        Err(r) => r,
    }
}

async fn admin_blocks(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let ledger = app.ledger.lock().unwrap();
    Json(
        ledger
            .blocks
            .iter()
            .rev()
            .take(200)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .into_response()
}

/// Every commitment output the pool ever created, with the preimage needed to spend it.
async fn commitments(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let ledger = app.ledger.lock().unwrap();
    let rows: Vec<Value> = ledger
        .blocks
        .iter()
        .rev()
        .flat_map(|b| {
            b.outputs
                .iter()
                .filter(|o| o.kind == OutputKind::Commitment)
                .map(move |o| {
                    json!({
                        "height": b.height,
                        "block_hash": b.hash,
                        "block_status": b.status,
                        "outpoint": format!("{}:0:{}", b.height, o.index),
                        "address": o.address,
                        "amount": o.amount,
                        "aux_root": b.aux_root,
                        "miner_pk": b.miner_pk,
                        "pubkeys": o.pubkeys,
                        "aux": b.aux,
                        "unspent": o.unspent,
                        "mature": o.mature,
                        "swept_by": o.swept_by,
                    })
                })
        })
        .collect();
    Json(rows).into_response()
}

async fn sweep(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let fee_rate = app.config.read().unwrap().settings.payout_fee_rate;
    let a = app.clone();
    match tokio::task::spawn_blocking(move || payouts::sweep_commitments(&a, fee_rate)).await {
        Ok(Ok(txid)) => Json(json!({ "txid": txid })).into_response(),
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn aux_blocks(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let ledger = app.ledger.lock().unwrap();
    Json(
        ledger
            .aux_blocks
            .iter()
            .rev()
            .take(200)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .into_response()
}

async fn accounts(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let ledger = app.ledger.lock().unwrap();
    Json(
        ledger
            .accounts
            .iter()
            .map(|(addr, a)| {
                let mut v = serde_json::to_value(a).unwrap();
                v["address"] = json!(addr);
                v["pplns_share"] = json!(ledger.pplns.share_of(addr));
                v
            })
            .collect::<Vec<_>>(),
    )
    .into_response()
}

async fn admin_payouts(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let ledger = app.ledger.lock().unwrap();
    Json(
        ledger
            .payouts
            .iter()
            .rev()
            .take(200)
            .cloned()
            .collect::<Vec<_>>(),
    )
    .into_response()
}

async fn run_payouts(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    let _guard = app.wallet_lock.lock().await;
    let a = app.clone();
    match tokio::task::spawn_blocking(move || payouts::run_payouts(&a)).await {
        Ok(Ok(id)) => Json(json!({ "payout_id": id })).into_response(),
        Ok(Err(e)) => err(StatusCode::BAD_REQUEST, e),
        Err(e) => err(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

async fn workers(State(app): AppState, headers: HeaderMap) -> Response {
    guard!(app, headers);
    Json(
        app.workers
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>(),
    )
    .into_response()
}
