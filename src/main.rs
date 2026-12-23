//! scruple-pool: a `scruple-pool-v1` mining pool that merge-mines sidechains and votes on their
//! drivechain slots, both driven by `scruple-mm-hook-v1` hooks configured from a web interface.

mod admin;
mod app;
mod config;
mod hooks;
mod ledger;
mod miner;
mod node;
mod payouts;
mod sidechains;
mod tasks;
mod views;
mod web;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex, RwLock};

use clap::Parser;
use scruple::chain::now_unix_secs;
use scruple::crypto::{generate_keypair_from_seed, parse_address_for_network, Hash32};
use scruple::params::{Network, NetworkParams};
use scruple::pow::SharedVerifier;
use scruple::wallet::Wallet;

use crate::app::App;
use crate::config::PoolConfig;
use crate::ledger::Ledger;
use crate::node::Node;
use crate::sidechains::SideSeeds;

#[derive(Parser)]
#[command(
    about = "scruple-pool-v1 mining pool with merge-mining and drivechain voting through sidechain hooks",
    after_help = "Miners: `scruple-pool sign-account --help` registers where to get sidechain coins."
)]
struct Cli {
    /// mainnet, testnet or devnet
    #[arg(long, default_value = "mainnet")]
    network: String,
    /// Pool data directory (config.json, ledger.redb, mm-key.seed, admin.token)
    #[arg(long, default_value = "./scruple-pool-data")]
    data_dir: PathBuf,
    /// HTTP listen address (WebSocket at /ws, admin at /admin)
    #[arg(long, default_value = "0.0.0.0:8334")]
    listen: String,
    /// scruple node JSON-RPC address (default: 127.0.0.1:<network RPC port>)
    #[arg(long)]
    rpc: Option<String>,
    /// scruple node data directory (its .cookie authenticates the RPC)
    #[arg(long)]
    scruple_dir: PathBuf,
    /// scruple wallet the pool pays miners from (its first address is the default reward address)
    #[arg(long)]
    wallet: Option<PathBuf>,
    /// Admin token (default: generated into <data-dir>/admin.token)
    #[arg(long, env = "SCRUPLE_POOL_ADMIN_TOKEN")]
    admin_token: Option<String>,
}

fn parse_network(s: &str) -> Result<Network, String> {
    match s {
        "mainnet" => Ok(Network::Mainnet),
        "testnet" => Ok(Network::Testnet),
        "devnet" => Ok(Network::Devnet),
        _ => Err(format!("unknown network {s:?}")),
    }
}

fn resolve_rpc_addr(arg: Option<String>, network: Network) -> Result<String, String> {
    let params = NetworkParams::for_network(network);
    let addr = arg.unwrap_or_else(|| format!("127.0.0.1:{}", params.default_rpc_port));
    let port = addr
        .rsplit_once(':')
        .and_then(|(_, p)| p.parse::<u16>().ok());
    if port == Some(params.default_p2p_port) {
        return Err(format!(
            "--rpc {addr} uses the {network:?} P2P port {}; the node's JSON-RPC port is {} (default 127.0.0.1:{})",
            params.default_p2p_port,
            params.default_rpc_port,
            params.default_rpc_port
        ));
    }
    Ok(addr)
}

/// Read a 32-byte hex secret from `path`, creating it if missing.
fn secret_file(path: &Path) -> Result<Hash32, String> {
    match fs::read_to_string(path) {
        Ok(s) => hex::decode(s.trim())
            .ok()
            .and_then(|b| b.try_into().ok())
            .ok_or_else(|| format!("{} must hold 64 hex chars", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let secret: Hash32 = rand::random();
            fs::write(path, hex::encode(secret)).map_err(|e| format!("{}: {e}", path.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
            }
            Ok(secret)
        }
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

async fn run(cli: Cli) -> Result<(), String> {
    let network = parse_network(&cli.network)?;
    let rpc = resolve_rpc_addr(cli.rpc, network)?;
    fs::create_dir_all(&cli.data_dir).map_err(|e| e.to_string())?;
    let config = PoolConfig::load(&cli.data_dir)?;
    config.validate()?;

    // The merge-mining key `P`: the only key that can spend commitment outputs. Back it up.
    let (mm_pk, mm_sk) =
        generate_keypair_from_seed(secret_file(&cli.data_dir.join("mm-key.seed"))?);
    let admin_token = match cli.admin_token {
        Some(t) => t,
        None => hex::encode(secret_file(&cli.data_dir.join("admin.token"))?),
    };

    let wallet_pass = std::env::var("SCRUPLE_POOL_WALLET_PASSPHRASE").ok();
    let (wallet_address, side_seeds) = match &cli.wallet {
        Some(p) => {
            let w = Wallet::load(p, wallet_pass.as_deref()).map_err(|e| format!("wallet: {e}"))?;
            let k = w.keys.first().ok_or("wallet has no keys")?;
            let (v, h, _) = parse_address_for_network(&k.address, network)?;
            let seed = w.master_seed_bytes().map_err(|e| format!("wallet: {e}"))?;
            (
                Some(scruple::crypto::format_address_bech32m(network, v, &h)),
                seed.map(|s| SideSeeds::derive(&s)),
            )
        }
        None => (None, None),
    };

    let node = Node {
        rpc: rpc.clone(),
        data_dir: cli.scruple_dir.clone(),
    };
    let info = node.call("info", serde_json::json!({}))?;
    if info["network"]
        .as_str()
        .is_some_and(|n| !n.is_empty() && n != cli.network)
    {
        return Err(format!(
            "node is on {}, not {}",
            info["network"], cli.network
        ));
    }

    let ledger = Ledger::open(&cli.data_dir.join("ledger.redb"))?;
    let (job_tx, _) = tokio::sync::watch::channel(None);
    let app = Arc::new(App {
        network,
        params: NetworkParams::for_network(network),
        data_dir: cli.data_dir.clone(),
        node,
        wallet_path: cli.wallet.clone(),
        wallet_pass,
        wallet_address,
        admin_token: admin_token.clone(),
        config: RwLock::new(config),
        ledger: Mutex::new(ledger),
        hooks: Mutex::new(Default::default()),
        jobs: Mutex::new(Default::default()),
        job_tx,
        rebuild: Default::default(),
        proofs: Default::default(),
        admin_changed: tokio::sync::watch::channel(()).0,
        workers: Mutex::new(Default::default()),
        next_worker: AtomicU64::new(rand::random::<u16>() as u64),
        verifier: Arc::new(SharedVerifier::new()),
        mm_pk,
        mm_sk,
        started: now_unix_secs(),
        share_log: Mutex::new(Default::default()),
        hashrate_history: Mutex::new(Default::default()),
        wallet_lock: tokio::sync::Mutex::new(()),
        last_error: Mutex::new(None),
        side_seeds,
        side_accounts: Mutex::new(Default::default()),
        side_status: Mutex::new(Default::default()),
        side_lock: tokio::sync::Mutex::new(()),
    });

    tokio::spawn(app::job_loop(app.clone()));
    tokio::spawn(tasks::tracker_loop(app.clone()));
    tokio::spawn(tasks::stats_loop(app.clone()));
    tokio::spawn(payouts::payout_loop(app.clone()));
    tokio::spawn(sidechains::payout_loop(app.clone()));

    let listener = tokio::net::TcpListener::bind(&cli.listen)
        .await
        .map_err(|e| format!("listen {}: {e}", cli.listen))?;
    println!("[pool] {network:?} pool on http://{}", cli.listen);
    println!("[pool] miners: scruple mine --pool ws://{}/ws", cli.listen);
    println!("[pool] hooks:  http://{}/mm/v1", cli.listen);
    println!(
        "[pool] admin:  http://{}/admin (token in {})",
        cli.listen,
        cli.data_dir.join("admin.token").display()
    );
    println!("[pool] merge-mining key P = {}…", &hex::encode(mm_pk)[..16]);

    let shutdown_app = app.clone();
    axum::serve(listener, web::router(app))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            println!("[pool] shutting down");
            let _ = shutdown_app.ledger.lock().unwrap().flush();
        })
        .await
        .map_err(|e| e.to_string())
}

#[tokio::main]
async fn main() {
    // Run by miners, so it needs none of the pool's arguments.
    if std::env::args().nth(1).as_deref() == Some("sign-account") {
        let args = sidechains::SignAccount::parse_from(std::env::args().skip(1));
        match sidechains::sign_account(&args) {
            Ok(json) => println!("{json}"),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    if let Err(e) = run(Cli::parse()).await {
        eprintln!("error: {e}");
        std::process::exit(1);
    }
}
