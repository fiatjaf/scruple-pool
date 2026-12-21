//! Paying miners from the pool wallet, and sweeping commitment outputs back into it.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use scruple::chain::now_unix_secs;
use scruple::crypto::{parse_address_for_network, sign_message, Hash32, PK_LEN};
use scruple::params::{DUST_FLOOR, MAX_STANDARD_TX_OUTPUTS};
use scruple::rpc::{call_rpc_classified, read_rpc_cookie, RpcCallError};
use scruple::types::{OutPoint, Output, Transaction, TxAuth, Utxo};
use scruple::wallet::{Wallet, WalletFileLock};

use crate::app::App;
use crate::ledger::PayoutRecord;
use crate::tasks::sweepable;

/// Send `tx`; `Ok(txid)`, or `Err((reason, definitely_not_sent))`.
fn broadcast(app: &App, tx: &Transaction) -> Result<String, (String, bool)> {
    let cookie = read_rpc_cookie(&app.node.data_dir).map_err(|e| (e, true))?;
    match call_rpc_classified(
        &app.node.rpc,
        "submit_tx",
        serde_json::json!({ "tx_hex": hex::encode(tx.to_bytes()) }),
        Some(&cookie),
    ) {
        Ok(v) => Ok(v["txid"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| hex::encode(tx.txid()))),
        Err(RpcCallError::PreTransmit(e)) | Err(RpcCallError::ServerRejected(e)) => Err((e, true)),
        Err(RpcCallError::AmbiguousPostTransmit(e)) => Err((e, false)),
    }
}

/// Pay every account holding at least the minimum payout, in one batch transaction (the
/// largest balances first, up to the output limit). Returns the payout id, if anything was paid.
pub fn run_payouts(app: &App) -> Result<Option<u64>, String> {
    let wallet_path = app.wallet_path.clone().ok_or("no --wallet configured")?;
    let (min, fee_rate) = {
        let s = &app.config.read().unwrap().settings;
        (s.min_payout_grains.max(DUST_FLOOR), s.payout_fee_rate)
    };
    let mut due: Vec<(String, u64)> = app
        .ledger
        .lock()
        .unwrap()
        .accounts
        .iter()
        .filter(|(_, a)| a.pending >= min)
        .map(|(addr, a)| (addr.clone(), a.pending))
        .collect();
    if due.is_empty() {
        return Ok(None);
    }
    due.sort_by_key(|(_, v)| std::cmp::Reverse(*v));
    due.truncate(MAX_STANDARD_TX_OUTPUTS - 1); // room for change
    let mut recipients = Vec::with_capacity(due.len());
    for (addr, amount) in &due {
        let (v, h, _) = parse_address_for_network(addr, app.network)?;
        recipients.push((v, h, *amount));
    }

    let _lock = WalletFileLock::acquire(&wallet_path).map_err(|e| e.to_string())?;
    let pass = app.wallet_pass.as_deref();
    let mut w = Wallet::load(&wallet_path, pass).map_err(|e| e.to_string())?;
    let hashes: Vec<String> = w.keys.iter().map(|k| k.addr_hash_hex.clone()).collect();
    let list = app.node.utxos(&hashes)?;
    let live: HashMap<OutPoint, Utxo> = list.iter().map(|u| (u.outpoint, u.utxo.clone())).collect();
    w.reconcile_with_utxos(&live);
    let mature: Vec<(OutPoint, Utxo)> = list
        .into_iter()
        .filter(|u| u.mature)
        .map(|u| (u.outpoint, u.utxo))
        .collect();
    let (tx, preview) = w
        .build_and_sign_multi_recipient_tx(&mature, None, &recipients, fee_rate, None, |h| {
            app.node.is_addr_used(&hex::encode(h))
        })
        .map_err(|e| format!("building payout: {e}"))?;

    // Debit balances and lock the coins before broadcasting, so a crash after the broadcast can
    // never pay twice; undo both only if the node certainly didn't get the tx.
    let total: u64 = due.iter().map(|(_, v)| v).sum();
    let txid_hex = hex::encode(tx.txid());
    let prev_pending = w.pending_spent.clone();
    let prev_raw = w.pending_tx_raw.clone();
    let prev_history = w.tx_history.len();
    w.record_pending_tx_with_label(
        &tx,
        format!("pool payout ({} recipients)", due.len()),
        total,
        preview.fee,
    );
    w.save_with_passphrase(&wallet_path, pass)
        .map_err(|e| format!("saving wallet before broadcast: {e}"))?;
    let payout_id = {
        let mut ledger = app.ledger.lock().unwrap();
        for (addr, v) in &due {
            let a = ledger.account(addr);
            a.pending -= v;
            a.paid += v;
        }
        ledger.save_payout(PayoutRecord {
            id: 0,
            txid: txid_hex.clone(),
            total,
            fee: preview.fee,
            recipients: due.clone(),
            timestamp: now_unix_secs(),
            kind: "payout".into(),
        })?
    };

    match broadcast(app, &tx) {
        Ok(_) => {
            println!(
                "[payout] {txid_hex}: {total} grains to {} miners",
                due.len()
            );
            Ok(Some(payout_id))
        }
        Err((e, true)) => {
            w.pending_spent = prev_pending;
            w.pending_tx_raw = prev_raw;
            w.tx_history.truncate(prev_history);
            let _ = w.save_with_passphrase(&wallet_path, pass);
            let mut ledger = app.ledger.lock().unwrap();
            for (addr, v) in &due {
                let a = ledger.account(addr);
                a.pending += v;
                a.paid -= v;
            }
            ledger.payouts.retain(|p| p.id != payout_id);
            ledger.flush()?;
            ledger.delete_payout(payout_id)?;
            Err(format!("payout rejected: {e}"))
        }
        Err((e, false)) => Err(format!(
            "payout {txid_hex} broadcast is ambiguous ({e}); balances stay debited, check the node"
        )),
    }
}

pub async fn payout_loop(app: Arc<App>) {
    loop {
        let (secs, enabled) = {
            let s = &app.config.read().unwrap().settings;
            (s.payout_interval_secs.max(30), s.payouts_enabled)
        };
        tokio::time::sleep(Duration::from_secs(secs)).await;
        if !enabled || app.wallet_path.is_none() {
            continue;
        }
        let _guard = app.wallet_lock.lock().await;
        let a = app.clone();
        match tokio::task::spawn_blocking(move || run_payouts(&a)).await {
            Ok(Err(e)) => eprintln!("[payout] {e}"),
            Err(e) => eprintln!("[payout] {e}"),
            Ok(Ok(_)) => {}
        }
    }
}

/// Spend every sweepable commitment output `1-of-2 {P, DC_M(aux_root)}` to the reward address,
/// signing with `P`. Returns the sweep txid, or `None` if there was nothing worth sweeping.
pub fn sweep_commitments(app: &App, fee_rate: u64) -> Result<Option<String>, String> {
    let items: Vec<_> = sweepable(app).into_iter().take(500).collect();
    if items.is_empty() {
        return Ok(None);
    }
    let hashes: Vec<String> = items.iter().map(|(_, o)| o.addr_hash.clone()).collect();
    let live = app.node.utxos(&hashes)?;
    let mut inputs: Vec<(OutPoint, Utxo, Vec<[u8; PK_LEN]>)> = Vec::new();
    for (b, o) in &items {
        let op = OutPoint {
            height: b.height,
            tx_index: 0,
            out_index: o.index,
        };
        let Some(u) = live.iter().find(|u| u.outpoint == op && u.mature) else {
            continue;
        };
        let pubkeys = o
            .pubkeys
            .iter()
            .map(|k| hex::decode(k).ok().and_then(|b| b.try_into().ok()))
            .collect::<Option<Vec<[u8; PK_LEN]>>>()
            .ok_or("bad pubkeys in ledger")?;
        inputs.push((op, u.utxo.clone(), pubkeys));
    }
    if inputs.is_empty() {
        return Ok(None);
    }
    inputs.sort_by_key(|(op, _, _)| *op);
    let (to_v, to_h) = app.reward_address()?;
    let spent: Vec<Utxo> = inputs.iter().map(|(_, u, _)| u.clone()).collect();
    let total: u64 = spent.iter().map(|u| u.output.amount).sum();
    let build = |amount: u64| -> Result<Transaction, String> {
        let mut tx = Transaction {
            coinbase_height: None,
            inputs: inputs.iter().map(|(op, _, _)| *op).collect(),
            outputs: vec![Output::new(to_v, to_h, amount)],
            auth: Vec::new(),
        };
        let sighash = tx.sighash(&spent);
        let sig = sign_message(&app.mm_sk, &sighash).map_err(|e| e.to_string())?;
        let mut seen: Vec<Hash32> = Vec::new();
        for (_, u, pubkeys) in &inputs {
            if seen.contains(&u.output.addr_hash) {
                continue;
            }
            seen.push(u.output.addr_hash);
            let idx = pubkeys
                .iter()
                .position(|p| *p == app.mm_pk)
                .ok_or("commitment output without the pool key")? as u8;
            tx.auth
                .push(TxAuth::multisig(1, pubkeys.clone(), vec![(idx, sig)]));
        }
        tx.auth.sort_by_key(|a| (a.addr_version(), a.addr_hash()));
        Ok(tx)
    };
    // Signature sizes vary slightly, so leave some slack over the measured size.
    let size = build(total)?.to_bytes().len() as u64 + 64;
    let fee = size * fee_rate.max(1);
    let amount = total
        .checked_sub(fee)
        .filter(|a| *a >= DUST_FLOOR)
        .ok_or_else(|| format!("{total} grains don't cover the {fee}-grain fee"))?;
    let tx = build(amount)?;
    let txid = broadcast(app, &tx).map_err(|(e, _)| format!("sweep rejected: {e}"))?;

    let swept: Vec<OutPoint> = inputs.iter().map(|(op, _, _)| *op).collect();
    let mut ledger = app.ledger.lock().unwrap();
    let blocks: Vec<_> = ledger
        .blocks
        .iter()
        .filter(|b| {
            b.status == crate::ledger::BlockStatus::Confirmed
                && swept.iter().any(|op| op.height == b.height)
        })
        .cloned()
        .collect();
    for mut b in blocks {
        for o in b.outputs.iter_mut() {
            if swept.contains(&OutPoint {
                height: b.height,
                tx_index: 0,
                out_index: o.index,
            }) {
                o.swept_by = Some(txid.clone());
            }
        }
        ledger.save_block(b)?;
    }
    ledger.save_payout(PayoutRecord {
        id: 0,
        txid: txid.clone(),
        total: amount,
        fee,
        recipients: vec![(app.address(to_v, &to_h), amount)],
        timestamp: now_unix_secs(),
        kind: "sweep".into(),
    })?;
    println!(
        "[sweep] {txid}: {} commitment outputs, {amount} grains",
        inputs.len()
    );
    Ok(Some(txid))
}
