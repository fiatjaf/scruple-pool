//! Sharing what merge-mining earns with the miners, in the sidechains' own coins.
//!
//! Each slot has a pool account, which the sidechain's node credits with the fees of the blocks
//! the pool mines. Sidechains differ in their keys, addresses and how they are talked to, so all
//! of that is left to a script per slot (see README.md): it gets a seed derived from the wallet's
//! and makes the pool's account out of it, reads its balance, judges miners' accounts and pays
//! them. To the pool, accounts are just strings. Whatever the balance gains is credited to miners
//! by the PPLNS window each accepted aux block was found with.

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use scruple::chain::now_unix_secs;
use scruple::crypto::{
    address_hash_from_pubkey, blake3_domain, format_address_bech32m, parse_address,
    parse_address_for_network, sign_message, verify_signature, Hash32,
};
use scruple::drivechain::SLOTS;
use scruple::wallet::Wallet;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::app::App;

const SCRIPT_TIMEOUT: Duration = Duration::from_secs(60);
/// Exit code of a payout script that is certain it sent nothing.
const EXIT_NOT_SENT: i32 = 10;
/// Payments per slot in one round.
const MAX_PAYMENTS: usize = 200;
/// How far from our clock the timestamp of a registration may be.
const MAX_CLOCK_SKEW: u64 = 3_600;

/// Longest account a miner can register.
const MAX_ACCOUNT_LEN: usize = 256;

/// The seed each slot's script makes the pool's keys from, all derived from the wallet's.
pub struct SideSeeds([Zeroizing<String>; SLOTS]);

impl SideSeeds {
    pub fn derive(master_seed: &[u8; 64]) -> Self {
        SideSeeds(std::array::from_fn(|slot| {
            let mut data = Zeroizing::new(master_seed.to_vec());
            data.push(slot as u8);
            let seed = Zeroizing::new(blake3_domain(b"scruple-pool-sidechain-seed-v1", &data));
            Zeroizing::new(hex::encode(*seed))
        }))
    }
}

/// Accounts become script arguments, so nothing that could pass for an option, and no spaces or
/// control characters. The rest is for the script to judge.
fn check_account(account: &str) -> Result<(), String> {
    if account.is_empty()
        || account.len() > MAX_ACCOUNT_LEN
        || account.starts_with('-')
        || !account.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!(
            "an account is 1 to {MAX_ACCOUNT_LEN} printable ASCII characters, not starting with '-'"
        ));
    }
    Ok(())
}

pub fn script_path(app: &App, slot: usize) -> PathBuf {
    app.data_dir
        .join("sidechain-payouts")
        .join(slot.to_string())
}

struct ScriptOutput {
    /// `None` when it was killed or timed out.
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

async fn run_script(
    app: &App,
    slot: usize,
    chain_id: &str,
    args: &[&str],
) -> Result<ScriptOutput, String> {
    let seeds = app.side_seeds.as_ref().ok_or("the wallet has no seed")?;
    let child = tokio::process::Command::new(script_path(app, slot))
        .args(args)
        .env_remove("SCRUPLE_POOL_WALLET_PASSPHRASE")
        .env_remove("SCRUPLE_POOL_ADMIN_TOKEN")
        .env("SIDECHAIN_SLOT", slot.to_string())
        .env("SIDECHAIN_CHAIN_ID", chain_id)
        .env("SIDECHAIN_SEED", seeds.0[slot].as_str())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| format!("running the script: {e}"))?;
    Ok(
        match tokio::time::timeout(SCRIPT_TIMEOUT, child.wait_with_output()).await {
            Ok(Ok(out)) => ScriptOutput {
                code: out.status.code(),
                stdout: String::from_utf8_lossy(&out.stdout).trim().to_string(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            },
            Ok(Err(e)) => ScriptOutput {
                code: None,
                stdout: String::new(),
                stderr: e.to_string(),
            },
            Err(_) => ScriptOutput {
                code: None,
                stdout: String::new(),
                stderr: "timed out".into(),
            },
        },
    )
}

/// Ask the slot's script for the pool's account, for the admin to see. Needs no sidechain node,
/// since that one can only start once it knows the account.
async fn refresh_account(app: &App, slot: usize) -> Result<(), String> {
    let res = async {
        if !script_path(app, slot).exists() {
            return Ok(None);
        }
        let out = run_script(app, slot, "", &["account"]).await?;
        if out.code != Some(0) {
            return Err(format!("account: {}", out.stderr));
        }
        check_account(&out.stdout).map_err(|e| format!("account: {e}"))?;
        Ok(Some(out.stdout))
    }
    .await;
    let (account, res) = match res {
        Ok(a) => (a, Ok(())),
        Err(e) => (None, Err(e)),
    };
    app.side_accounts.lock().unwrap()[slot] = account;
    res
}

/// Credit the slot's new income to miners and pay those who are due. Returns a line on how it
/// went, or `None` if the slot isn't set up for it.
async fn run_slot(app: &App, slot: usize) -> Result<Option<String>, String> {
    let (fee_bps, min, enabled) = {
        let c = app.config.read().unwrap();
        (
            c.settings.fee_bps,
            c.settings.min_sidechain_payout_grains.max(1),
            c.hooks[slot].enabled,
        )
    };
    refresh_account(app, slot).await?;
    if !enabled || !script_path(app, slot).exists() {
        return Ok(None);
    }
    let chain_id = app.hooks.lock().unwrap()[slot]
        .work
        .as_ref()
        .map(|w| hex::encode(w.chain_id));
    let Some(chain_id) = chain_id else {
        return Ok(Some("waiting for the sidechain's node to push work".into()));
    };
    let pool_address = app.wallet_address.clone().ok_or("no wallet")?;

    let out = run_script(app, slot, &chain_id, &["balance"]).await?;
    if out.code != Some(0) {
        return Err(format!("balance: {}", out.stderr));
    }
    let balance: u64 = out
        .stdout
        .parse()
        .map_err(|_| format!("balance: {:?} is not a number", out.stdout))?;

    let (income, due) = {
        let mut ledger = app.ledger.lock().unwrap();
        let income = ledger.share_side_income(&chain_id, balance, fee_bps, &pool_address)?;
        let mut due: Vec<(String, u64)> = ledger
            .accounts
            .iter()
            .filter_map(|(addr, a)| Some((addr, a.sidechains.get(&chain_id)?)))
            .filter(|(_, s)| s.account.is_some() && s.pending >= min)
            .map(|(addr, s)| (addr.clone(), s.pending))
            .collect();
        due.sort_by_key(|(_, v)| std::cmp::Reverse(*v));
        due.truncate(MAX_PAYMENTS);
        (income, due)
    };

    let (mut paid, mut count) = (0, 0);
    let mut unsent: Option<(usize, String)> = None;
    for (addr, _) in due {
        // Debited and on disk before the script runs: if we die meanwhile, the admin finds the
        // payment as unknown instead of us sending it twice.
        let p = app
            .ledger
            .lock()
            .unwrap()
            .begin_side_payout(&chain_id, &addr, now_unix_secs())?;
        let amount = p.amount.to_string();
        let res = run_script(app, slot, &chain_id, &["pay", &p.account, &amount]).await;
        let (sent, note) = match res {
            // It never ran.
            Err(e) => (Some(false), e),
            Ok(o) => match o.code {
                Some(0) => (Some(true), o.stdout),
                Some(EXIT_NOT_SENT) => (Some(false), o.stderr),
                _ => (None, o.stderr),
            },
        };
        let note: String = note.chars().take(200).collect();
        app.ledger
            .lock()
            .unwrap()
            .end_side_payout(p.id, sent, Some(note.clone()))?;
        match sent {
            Some(true) => {
                paid += p.amount;
                count += 1;
            }
            // Go on: it may be about this account alone, which mustn't keep others from theirs.
            Some(false) => unsent = Some((unsent.map_or(1, |(n, _)| n + 1), note)),
            None => {
                return Err(format!(
                "paid {paid} to {count} miners; payment {} may or may not have been sent: {note}",
                p.id
            ))
            }
        }
    }
    if let Some((n, note)) = unsent {
        return Err(format!(
            "paid {paid} to {count} miners, {n} payments not sent, the last because: {note}"
        ));
    }
    Ok(Some(format!(
        "balance {balance}, credited {income}, paid {paid} to {count} miners"
    )))
}

/// One round over every slot, leaving the results in `side_status`.
pub async fn run_all(app: &App) {
    if app.side_seeds.is_none() {
        return;
    }
    let _guard = app.side_lock.lock().await;
    for slot in 0..SLOTS {
        let line = match run_slot(app, slot).await {
            Ok(None) => String::new(),
            Ok(Some(s)) => s,
            Err(e) => {
                eprintln!("[sidechain payout] slot {slot}: {e}");
                format!("error: {e}")
            }
        };
        app.side_status.lock().unwrap()[slot] = line;
    }
    app.admin_changed.send_replace(());
}

pub async fn payout_loop(app: Arc<App>) {
    if app.side_seeds.is_none() {
        return;
    }
    for slot in 0..SLOTS {
        if let Err(e) = refresh_account(&app, slot).await {
            eprintln!("[sidechain payout] slot {slot}: {e}");
        }
    }
    loop {
        let secs = app.config.read().unwrap().settings.payout_interval_secs;
        tokio::time::sleep(Duration::from_secs(secs.max(30))).await;
        if app.config.read().unwrap().settings.payouts_enabled {
            run_all(&app).await;
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Miners registering their sidechain accounts
// ---------------------------------------------------------------------------------------------

/// `POST /api/v1/miner/{addr}/sidechain` body. The signature is what keeps others from pointing
/// a miner's coins at themselves, since anybody can connect with any address.
#[derive(Debug, Serialize, Deserialize)]
pub struct Registration {
    pub chain_id: String,
    /// Account on the sidechain, in whatever form it uses.
    pub account: String,
    pub timestamp: u64,
    /// The scruple address's public key and its signature (hex).
    pub pubkey: String,
    pub sig: String,
}

fn hex_array<const N: usize>(s: &str, what: &str) -> Result<[u8; N], String> {
    hex::decode(s.trim())
        .ok()
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| format!("{what} must be {} hex chars", N * 2))
}

impl Registration {
    /// The signed message.
    fn message(&self) -> Result<Hash32, String> {
        let chain: Hash32 = hex_array(&self.chain_id, "chain_id")?;
        check_account(&self.account)?;
        let mut data = chain.to_vec();
        data.extend_from_slice(&self.timestamp.to_le_bytes());
        data.extend_from_slice(self.account.as_bytes());
        Ok(blake3_domain(b"scruple-pool-sidechain-account-v1", &data))
    }

    fn verify(&self, version: u8, addr_hash: &Hash32) -> Result<(), String> {
        let msg = self.message()?;
        let pubkey = hex_array(&self.pubkey, "pubkey")?;
        if version != 1 || address_hash_from_pubkey(&pubkey) != *addr_hash {
            return Err("pubkey is not the address's".into());
        }
        verify_signature(&pubkey, &msg, &hex_array(&self.sig, "sig")?).map_err(|e| e.to_string())
    }
}

pub async fn register(app: &App, addr: &str, r: Registration) -> Result<(), String> {
    let (v, h, _) = parse_address_for_network(addr.trim(), app.network)?;
    let addr = format_address_bech32m(app.network, v, &h);
    if r.timestamp.abs_diff(now_unix_secs()) > MAX_CLOCK_SKEW {
        return Err("timestamp too far from the pool's clock: sign again".into());
    }
    // Only for miners and chains we know, so nobody can fill the ledger with junk.
    let known_account = app.ledger.lock().unwrap().accounts.contains_key(&addr);
    if !known_account {
        return Err("no such miner here: mine a share first".into());
    }
    let chain = r.chain_id.trim().to_lowercase();
    let slot = app
        .hooks
        .lock()
        .unwrap()
        .iter()
        .position(|st| {
            st.work
                .as_ref()
                .is_some_and(|w| hex::encode(w.chain_id) == chain)
        })
        .ok_or("this pool doesn't mine that chain (see /api/v1/sidechains)")?;
    let r = tokio::task::spawn_blocking(move || r.verify(v, &h).map(|_| r))
        .await
        .map_err(|e| e.to_string())??;
    if !script_path(app, slot).exists() {
        return Err("the pool has no payouts set up for that chain yet".into());
    }
    let out = run_script(app, slot, &chain, &["check", &r.account]).await?;
    if out.code != Some(0) {
        return Err("the sidechain's payout script says that is not a valid account".into());
    }
    let mut ledger = app.ledger.lock().unwrap();
    let s = ledger.side_account(&addr, &chain);
    if r.timestamp <= s.registered_at {
        return Err("a later registration is already in place".into());
    }
    s.account = Some(r.account);
    s.registered_at = r.timestamp;
    ledger.flush()
}

/// Sign which account gets a miner's coins on a sidechain. Prints the JSON to POST to the
/// pool's /api/v1/miner/<address>/sidechain.
#[derive(clap::Parser)]
#[command(name = "scruple-pool sign-account")]
pub struct SignAccount {
    /// scruple wallet holding the key of the address mined to (its passphrase, if any, comes
    /// from SCRUPLE_WALLET_PASSPHRASE)
    #[arg(long)]
    wallet: PathBuf,
    /// scruple address mined to
    #[arg(long)]
    address: String,
    /// Chain id, from the pool's /api/v1/sidechains
    #[arg(long)]
    chain_id: String,
    /// Account on the sidechain to be paid at
    #[arg(long)]
    account: String,
}

impl SignAccount {
    pub fn parse_from(args: impl Iterator<Item = String>) -> Self {
        <Self as clap::Parser>::parse_from(args)
    }
}

pub fn sign_account(args: &SignAccount) -> Result<String, String> {
    let pass = std::env::var("SCRUPLE_WALLET_PASSPHRASE").ok();
    let w = Wallet::load(&args.wallet, pass.as_deref()).map_err(|e| format!("wallet: {e}"))?;
    let (_, h) = parse_address(args.address.trim())?;
    let key = w
        .keys
        .iter()
        .find(|k| k.addr_hash().is_ok_and(|a| a == h))
        .ok_or("the wallet has no key for that address")?;
    let secret = Zeroizing::new(key.secret_key_bytes().map_err(|e| e.to_string())?);
    let r = signed(
        &args.chain_id,
        &args.account,
        now_unix_secs(),
        &key.pubkey_hex,
        &secret,
    )?;
    serde_json::to_string(&r).map_err(|e| e.to_string())
}

fn signed(
    chain_id: &str,
    account: &str,
    timestamp: u64,
    pubkey: &str,
    secret: &[u8],
) -> Result<Registration, String> {
    let mut r = Registration {
        chain_id: chain_id.into(),
        account: account.into(),
        timestamp,
        pubkey: pubkey.into(),
        sig: String::new(),
    };
    r.sig = hex::encode(sign_message(secret, &r.message()?).map_err(|e| e.to_string())?);
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scruple::crypto::generate_keypair_from_seed;

    #[test]
    fn seeds_are_stable_and_differ_by_slot() {
        let a = SideSeeds::derive(&[7; 64]);
        let b = SideSeeds::derive(&[7; 64]);
        let c = SideSeeds::derive(&[8; 64]);
        for i in 0..SLOTS {
            assert_eq!(a.0[i], b.0[i]);
            assert_ne!(a.0[i], c.0[i]);
            assert!((0..i).all(|j| a.0[i] != a.0[j]));
        }
    }

    #[test]
    fn only_the_address_owner_registers_an_account() {
        let (pk, sk) = generate_keypair_from_seed([1; 32]);
        let (other_pk, other_sk) = generate_keypair_from_seed([2; 32]);
        let (pk_hex, other_hex) = (hex::encode(pk), hex::encode(other_pk));
        let hash = address_hash_from_pubkey(&pk);
        let chain = hex::encode([3; 32]);

        // Accounts of any shape.
        for acc in ["0xAbC123", "bc1qexample", "alice@example", "4f"] {
            let mut r = signed(&chain, acc, 5, &pk_hex, &sk).unwrap();
            assert_eq!(r.verify(1, &hash), Ok(()));
            assert!(r.verify(2, &hash).is_err());
            r.account.push('x');
            assert!(r.verify(1, &hash).is_err());
        }
        // Somebody else's key, claimed honestly or not.
        let r = signed(&chain, "acc", 5, &other_hex, &other_sk).unwrap();
        assert!(r.verify(1, &hash).is_err());
        let r = signed(&chain, "acc", 5, &pk_hex, &other_sk).unwrap();
        assert!(r.verify(1, &hash).is_err());
        // Nothing that could trip a script.
        let long = "a".repeat(MAX_ACCOUNT_LEN + 1);
        for bad in ["", "--help", "a b", "a\nb", "\u{e9}", long.as_str()] {
            assert!(signed(&chain, bad, 5, &pk_hex, &sk).is_err());
        }
    }
}
