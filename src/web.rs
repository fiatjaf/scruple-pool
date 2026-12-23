//! HTTP: the `scruple-pool-v1` WebSocket at `/ws`, the public REST API scruple clients read
//! (`/api/v1/*`), the `scruple-mm-hook-v1` endpoints sidechain nodes call (`/mm/v1/*`, bearer
//! hook token), and the admin interface (`/admin`, see `admin.rs`).

use std::sync::Arc;

use axum::extract::ws::rejection::WebSocketUpgradeRejection;
use axum::extract::{Path, Query, State, WebSocketUpgrade};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use scruple::chain::now_unix_secs;
use scruple::crypto::{format_address_bech32m, parse_address_for_network};
use serde_json::{json, Value};

use crate::app::{bits_work, App};
use crate::config::HookConfig;
use crate::hooks::{ProofResult, WirePush};
use crate::ledger::{BlockStatus, OutputKind};
use crate::sidechains::{self, Registration};
use crate::{admin, miner};

type AppState = State<Arc<App>>;

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(root))
        .route("/ws", get(ws))
        .route("/ws/pool", get(ws))
        .route("/api/v1/stats", get(stats))
        .route("/api/v1/blocks", get(public_blocks))
        .route("/api/v1/payouts", get(public_payouts))
        .route("/api/v1/miner/{addr}", get(miner))
        .route("/api/v1/miner/{addr}/sidechain", post(register_sidechain))
        .route("/api/v1/sidechains", get(sidechain_list))
        .route("/mm/v1/work", post(mm_work))
        .route("/mm/v1/proofs", get(mm_proofs))
        .route("/mm/v1/proofs/{id}/result", post(mm_result))
        .merge(admin::router())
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

pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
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
            "sidechains": a.sidechains,
        },
        "active_workers": worker_summaries(&app, Some(&addr)),
        "estimated_pplns_share_pct": share * 100.0,
        "estimated_next_block_grains": next,
    }))
}

/// The sidechains being merge-mined, whose chain ids miners register accounts for.
async fn sidechain_list(State(app): AppState) -> Json<Value> {
    let states = app.hooks.lock().unwrap();
    Json(Value::Array(
        states
            .iter()
            .enumerate()
            .filter_map(|(slot, st)| {
                let w = st.work.as_ref()?;
                Some(json!({
                    "slot": slot,
                    "name": w.name,
                    "chain_id": hex::encode(w.chain_id),
                }))
            })
            .collect(),
    ))
}

/// A miner says, signed with its scruple key, which account gets its coins on a sidechain.
async fn register_sidechain(
    State(app): AppState,
    Path(addr): Path<String>,
    Json(r): Json<Registration>,
) -> Response {
    match sidechains::register(&app, &addr, r).await {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => err(StatusCode::BAD_REQUEST, e),
    }
}

// ---------------------------------------------------------------------------------------------
// scruple-mm-hook-v1: called by sidechain nodes
// ---------------------------------------------------------------------------------------------

/// The enabled hook whose token the request carries, and its slot.
#[allow(clippy::result_large_err)]
fn hook_auth(app: &App, headers: &HeaderMap) -> Result<(usize, HookConfig), Response> {
    let token =
        bearer(headers).ok_or_else(|| err(StatusCode::UNAUTHORIZED, "hook token required"))?;
    app.config
        .read()
        .unwrap()
        .hooks
        .iter()
        .enumerate()
        .find(|(_, h)| ct_eq(&h.token, token))
        .filter(|(_, h)| h.enabled)
        .map(|(slot, h)| (slot, h.clone()))
        .ok_or_else(|| err(StatusCode::UNAUTHORIZED, "unknown or disabled hook token"))
}

/// A hook tells the pool what to commit and how to vote. Pushing again unchanged is the
/// heartbeat that keeps the work from going stale.
async fn mm_work(State(app): AppState, headers: HeaderMap, body: axum::body::Bytes) -> Response {
    // Authenticate before looking at the body.
    let (slot, hook) = match hook_auth(&app, &headers) {
        Ok(h) => h,
        Err(r) => return r,
    };
    let res = serde_json::from_slice::<WirePush>(&body)
        .map_err(|e| format!("bad work: {e}"))
        .and_then(|w| w.validate(slot));
    let changed = {
        let mut states = app.hooks.lock().unwrap();
        let st = &mut states[slot];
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
                "hook": hook.label(slot),
                "stale_secs": stale,
                "merge_mine": hook.merge_mine,
                "slot": slot,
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
    let (slot, _) = match hook_auth(&app, &headers) {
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
            .filter(|a| a.hook_id == slot as u64 && a.id > q.after)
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
    let (slot, _) = match hook_auth(&app, &headers) {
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
        .find(|a| a.id == id && a.hook_id == slot as u64)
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
        app.hooks.lock().unwrap()[slot].aux_accepted += 1;
    }
    Json(json!({ "ok": true })).into_response()
}
