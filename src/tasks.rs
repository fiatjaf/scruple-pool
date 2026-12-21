//! Background loops: found-block tracking and stats.

use std::sync::Arc;
use std::time::Duration;

use scruple::chain::now_unix_secs;

use crate::app::App;
use crate::ledger::{BlockStatus, OutputKind};

/// Follow found blocks: confirmations, orphaning, maturity (moving credits from immature to
/// pending), and the spent state of every coinbase output.
pub async fn tracker_loop(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let a = app.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || track_once(&a))
            .await
            .unwrap_or_else(|e| Err(e.to_string()))
        {
            eprintln!("[tracker] {e}");
        }
    }
}

fn track_once(app: &App) -> Result<(), String> {
    let tip = app.node.call("info", serde_json::json!({}))?["height"]
        .as_u64()
        .ok_or("info without height")?;
    let maturity = app.params.coinbase_maturity;
    let open: Vec<_> = {
        let ledger = app.ledger.lock().unwrap();
        ledger
            .blocks
            .iter()
            .filter(|b| {
                b.status == BlockStatus::Pending
                    || (b.status == BlockStatus::Confirmed
                        && b.outputs.iter().any(|o| o.unspent != Some(false)))
            })
            .cloned()
            .collect()
    };
    for mut b in open {
        let active = app.node.active_hash(b.height)?;
        let on_chain = active.as_deref() == Some(b.hash.as_str());
        let before = (
            b.status.clone(),
            b.confirmations,
            serde_json::to_string(&b.outputs).unwrap(),
        );
        if !on_chain {
            // Only give up once the chain is clearly past it, so a block we just submitted isn't
            // orphaned before the node switches to it.
            if active.is_some() && tip >= b.height + 2 && b.status == BlockStatus::Pending {
                b.status = BlockStatus::Orphaned;
                let mut ledger = app.ledger.lock().unwrap();
                for (addr, v) in &b.credits {
                    let acct = ledger.account(addr);
                    acct.immature = acct.immature.saturating_sub(*v);
                }
                println!("[tracker] block {} at height {} orphaned", b.hash, b.height);
                ledger.save_block(b)?;
            }
            continue;
        }
        b.confirmations = tip + 1 - b.height;
        let hashes: Vec<String> = b.outputs.iter().map(|o| o.addr_hash.clone()).collect();
        let utxos = app.node.utxos(&hashes)?;
        for o in b.outputs.iter_mut() {
            let found = utxos.iter().find(|u| {
                u.outpoint.height == b.height
                    && u.outpoint.tx_index == 0
                    && u.outpoint.out_index == o.index
            });
            o.unspent = Some(found.is_some());
            o.mature = found.map_or(o.mature, |u| u.mature);
        }
        if b.status == BlockStatus::Pending && tip + 1 >= b.height + maturity {
            b.status = BlockStatus::Confirmed;
            let mut ledger = app.ledger.lock().unwrap();
            for (addr, v) in &b.credits {
                let acct = ledger.account(addr);
                acct.immature = acct.immature.saturating_sub(*v);
                acct.pending += v;
            }
            println!("[tracker] block {} at height {} matured", b.hash, b.height);
        }
        let after = (
            b.status.clone(),
            b.confirmations,
            serde_json::to_string(&b.outputs).unwrap(),
        );
        if before != after {
            app.ledger.lock().unwrap().save_block(b)?;
        }
    }
    Ok(())
}

/// Hashrate history samples and periodic ledger flushes.
pub async fn stats_loop(app: Arc<App>) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let now = now_unix_secs();
        app.share_log
            .lock()
            .unwrap()
            .retain(|(t, _)| now.saturating_sub(*t) < 3600);
        let workers = app.workers.lock().unwrap().len();
        let hps = app.hashrate(600);
        {
            let mut h = app.hashrate_history.lock().unwrap();
            h.push_back((now, hps, workers));
            while h.len() > 240 {
                h.pop_front();
            }
        }
        if let Err(e) = app.ledger.lock().unwrap().flush() {
            eprintln!("[ledger] {e}");
        }
    }
}

/// Commitment outputs the pool can sweep now: confirmed, unspent, mature, not already swept.
pub fn sweepable(app: &App) -> Vec<(crate::ledger::BlockRecord, crate::ledger::CoinbaseOutput)> {
    let ledger = app.ledger.lock().unwrap();
    ledger
        .blocks
        .iter()
        .filter(|b| b.status == BlockStatus::Confirmed)
        .flat_map(|b| {
            b.outputs
                .iter()
                .filter(|o| {
                    o.kind == OutputKind::Commitment
                        && o.unspent == Some(true)
                        && o.mature
                        && o.swept_by.is_none()
                })
                .map(move |o| (b.clone(), o.clone()))
        })
        .collect()
}
