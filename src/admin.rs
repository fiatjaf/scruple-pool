//! The admin interface at `/admin`: one page whose sections a Datastar SSE stream
//! (`/admin/stream`) keeps current, plus the actions its forms and buttons send. Every action
//! answers with HTML that Datastar morphs into the page by id. Logging in with the admin token
//! sets a cookie that everything else checks.

use std::collections::HashMap;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post, put};
use axum::{Form, Router};
use datastar::axum::ReadSignals;
use datastar::prelude::{ExecuteScript, PatchElements};
use maud::{html, Html};
use scruple::crypto::parse_address_for_network;
use scruple::drivechain::SLOTS;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::app::App;
use crate::config::{HookConfig, PoolConfig, Settings, SlotPolicy};
use crate::payouts;
use crate::sidechains;
use crate::views::{self, Tab};
use crate::web::ct_eq;

type AppState = State<Arc<App>>;

const COOKIE: &str = "scruple_pool_admin";
const DATASTAR_JS: &str = include_str!("../web/datastar.js");
/// How often the stream re-renders the open tab when nothing wakes it sooner.
const TICK: Duration = Duration::from_secs(3);

pub fn router() -> Router<Arc<App>> {
    Router::new()
        .route("/admin", get(page))
        .route("/admin/datastar.js", get(datastar_js))
        .route("/admin/login", post(login))
        .route("/admin/logout", post(logout))
        .route("/admin/stream", get(stream))
        .route("/admin/settings", post(save_settings))
        .route("/admin/hooks", post(save_hooks))
        .route("/admin/votes/{slot}", put(set_vote))
        .route("/admin/sweep", post(sweep))
        .route("/admin/payouts/run", post(run_payouts))
        .route("/admin/sidechains/run", post(run_sidechains))
        .route("/admin/sidechains/{id}/{outcome}", post(settle_sidechain))
}

/// Whether the request carries the admin cookie. The cookie holds the token hex-encoded, so
/// any token survives being a cookie value.
fn logged_in(app: &App, headers: &HeaderMap) -> bool {
    let want = hex::encode(&app.admin_token);
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|c| c.trim().strip_prefix(COOKIE)?.strip_prefix('='))
        .any(|t| ct_eq(t, &want))
}

/// Actions also need Datastar's request header: a cross-site form can't set it.
macro_rules! guard {
    ($app:expr, $headers:expr) => {
        if !logged_in(&$app, &$headers) || !$headers.contains_key("datastar-request") {
            return views::flash(Err("not logged in (reload the page)".into()));
        }
    };
}

/// Apply `f` to a copy of the config, validate, persist, and swap it in.
fn edit_config(
    app: &App,
    f: impl FnOnce(&mut PoolConfig) -> Result<(), String>,
) -> Result<PoolConfig, String> {
    let mut cfg = app.config.read().unwrap().clone();
    f(&mut cfg)?;
    cfg.validate()?;
    cfg.save(&app.data_dir)?;
    *app.config.write().unwrap() = cfg.clone();
    app.rebuild.notify_one();
    app.admin_changed.send_replace(());
    Ok(cfg)
}

async fn page(State(app): AppState, headers: HeaderMap) -> Html {
    if logged_in(&app, &headers) {
        views::page(&app)
    } else {
        views::login(None)
    }
}

async fn datastar_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "max-age=86400"),
        ],
        DATASTAR_JS,
    )
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

async fn login(State(app): AppState, Form(f): Form<LoginForm>) -> Response {
    if !ct_eq(f.token.trim(), &app.admin_token) {
        return views::login(Some("wrong token")).into_response();
    }
    let cookie = format!(
        "{COOKIE}={}; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=31536000",
        hex::encode(&app.admin_token)
    );
    ([(header::SET_COOKIE, cookie)], Redirect::to("/admin")).into_response()
}

async fn logout() -> Response {
    let cookie = format!("{COOKIE}=; Path=/admin; HttpOnly; SameSite=Strict; Max-Age=0");
    ([(header::SET_COOKIE, cookie)], Redirect::to("/admin")).into_response()
}

#[derive(Deserialize, Default)]
struct StreamSignals {
    #[serde(default)]
    tab: String,
}

/// The sections of a tab, as the stream sends them.
async fn render(app: &App, tab: Tab) -> Vec<Html> {
    match tab {
        Tab::Status => vec![views::overview(app)],
        Tab::Mining => vec![
            views::template(app),
            views::hooks(app),
            views::aux_blocks(app),
        ],
        Tab::Drivechain => {
            let info = app.node.call_async("drivechain_info", json!({})).await;
            vec![views::votes(app, &info)]
        }
        Tab::Blocks => vec![views::blocks(app), views::commitments(app)],
        Tab::Miners => vec![views::accounts(app), views::workers(app)],
        Tab::Payouts => vec![views::payouts(app), views::sidechains(app)],
        Tab::Settings => vec![],
    }
}

/// Keeps the open tab's sections current: re-renders them on every new job, admin action or
/// tick, and sends the ones that differ from what this client last got. The page reopens it
/// (with the new `tab` signal) when the tab changes.
async fn stream(
    State(app): AppState,
    headers: HeaderMap,
    signals: Option<ReadSignals<StreamSignals>>,
) -> Response {
    let authed = logged_in(&app, &headers);
    let tab = Tab::parse(&signals.map(|s| s.0.tab).unwrap_or_default());
    let mut jobs = app.job_tx.subscribe();
    let mut changed = app.admin_changed.subscribe();
    let events = async_stream::stream! {
        if !authed {
            // Back to the login form.
            yield Ok::<_, Infallible>(Event::from(ExecuteScript::new("location.reload()")));
            return;
        }
        let mut sent: Vec<String> = Vec::new();
        let mut tick = tokio::time::interval(TICK);
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = jobs.changed() => {}
                _ = changed.changed() => {}
            }
            for (i, section) in render(&app, tab).await.into_iter().enumerate() {
                let section = section.into_string();
                if sent.get(i) == Some(&section) {
                    continue;
                }
                yield Ok(Event::from(PatchElements::new(section.as_str())));
                match sent.get_mut(i) {
                    Some(s) => *s = section,
                    None => sent.push(section),
                }
            }
        }
    };
    Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response()
}

/// Settings come as the form the settings tab renders: a field per key of [`Settings`], with
/// checkboxes absent when unchecked.
async fn save_settings(
    State(app): AppState,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Html {
    guard!(app, headers);
    let res = (|| {
        let current = serde_json::to_value(&app.config.read().unwrap().settings).unwrap();
        let mut fields = serde_json::Map::new();
        for (k, v) in current.as_object().into_iter().flatten() {
            let raw = form.get(k).map(|s| s.trim());
            let new = match v {
                Value::Bool(_) => Value::Bool(raw.is_some()),
                Value::Number(_) => Value::Number(
                    raw.unwrap_or_default()
                        .parse()
                        .map_err(|_| format!("{k}: not a number"))?,
                ),
                _ => Value::String(raw.unwrap_or_default().to_string()),
            };
            fields.insert(k.clone(), new);
        }
        let s: Settings =
            serde_json::from_value(Value::Object(fields)).map_err(|e| e.to_string())?;
        if !s.reward_address.is_empty() {
            parse_address_for_network(&s.reward_address, app.network)
                .map_err(|e| format!("reward_address: {e}"))?;
        }
        edit_config(&app, |c| {
            c.settings = s;
            Ok(())
        })
    })();
    match res {
        Ok(cfg) => html! {
            (views::flash(Ok("settings saved".into())))
            (views::settings_form(&cfg.settings))
        },
        Err(e) => views::flash(Err(e)),
    }
}

/// Saves every slot's hook from the one form of the hooks table, whose fields end in the slot:
/// `name_0`, `token_0`, `enabled_0`, `merge_mine_0`... A blank token generates a new one.
async fn save_hooks(
    State(app): AppState,
    headers: HeaderMap,
    Form(form): Form<HashMap<String, String>>,
) -> Html {
    guard!(app, headers);
    let mut changed = [false; SLOTS];
    let res = edit_config(&app, |c| {
        let old = c.hooks.clone();
        for (i, h) in c.hooks.iter_mut().enumerate() {
            let text = |k: &str| {
                form.get(&format!("{k}_{i}"))
                    .map(|s| s.trim().to_string())
                    .ok_or(format!("slot {i}: no {k} (reload the page)"))
            };
            *h = HookConfig {
                name: text("name")?,
                token: text("token")?,
                enabled: form.contains_key(&format!("enabled_{i}")),
                merge_mine: form.contains_key(&format!("merge_mine_{i}")),
            };
        }
        c.fill_tokens();
        for (i, h) in c.hooks.iter().enumerate() {
            changed[i] = h.token != old[i].token;
        }
        Ok(())
    });
    if res.is_ok() && changed.contains(&true) {
        // Another token is another sidechain: forget what the previous one pushed.
        let mut states = app.hooks.lock().unwrap();
        for (st, _) in states.iter_mut().zip(changed).filter(|(_, c)| *c) {
            *st = Default::default();
        }
        drop(states);
        app.rebuild.notify_one();
        app.admin_changed.send_replace(());
    }
    views::flash(res.map(|_| "hooks saved".into()))
}

#[derive(Deserialize)]
struct VoteForm {
    mode: String,
    #[serde(default)]
    bundle: String,
}

async fn set_vote(
    State(app): AppState,
    headers: HeaderMap,
    Path(slot): Path<usize>,
    Form(f): Form<VoteForm>,
) -> Html {
    guard!(app, headers);
    let res = (|| {
        if slot >= SLOTS {
            return Err(format!("slots are 0..{}", SLOTS - 1));
        }
        let policy = match f.mode.as_str() {
            "hook" => SlotPolicy::Hook,
            "abstain" => SlotPolicy::Abstain,
            "down" => SlotPolicy::Down,
            "up" => {
                let bundle = f.bundle.trim().to_lowercase();
                if bundle.len() != 64 || hex::decode(&bundle).is_err() {
                    return Err("bundle must be 64 hex chars".into());
                }
                SlotPolicy::Up { bundle }
            }
            m => return Err(format!("unknown mode {m:?}")),
        };
        edit_config(&app, |c| {
            c.slots[slot] = policy;
            Ok(())
        })
    })();
    views::flash(res.map(|_| format!("slot {slot} policy set to {}", f.mode)))
}

async fn sweep(State(app): AppState, headers: HeaderMap) -> Html {
    guard!(app, headers);
    let fee_rate = app.config.read().unwrap().settings.payout_fee_rate;
    let a = app.clone();
    let res =
        match tokio::task::spawn_blocking(move || payouts::sweep_commitments(&a, fee_rate)).await {
            Ok(Ok(Some(txid))) => Ok(format!("sweep {txid}")),
            Ok(Ok(None)) => Ok("nothing to sweep".into()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.to_string()),
        };
    app.admin_changed.send_replace(());
    views::flash(res)
}

async fn run_sidechains(State(app): AppState, headers: HeaderMap) -> Html {
    guard!(app, headers);
    sidechains::run_all(&app).await;
    views::flash(Ok("sidechain payouts ran, see each slot's result".into()))
}

/// The admin found out whether a payment the script wasn't sure about was sent.
async fn settle_sidechain(
    State(app): AppState,
    headers: HeaderMap,
    Path((id, outcome)): Path<(u64, String)>,
) -> Html {
    guard!(app, headers);
    // Not while a round is running: the payment could be the one being sent.
    let _guard = app.side_lock.lock().await;
    let res = match outcome.as_str() {
        "sent" => Ok(true),
        "unsent" => Ok(false),
        o => Err(format!("unknown outcome {o:?}")),
    }
    .and_then(|sent| {
        let mut ledger = app.ledger.lock().unwrap();
        ledger.end_side_payout(id, Some(sent), None)
    });
    app.admin_changed.send_replace(());
    views::flash(res.map(|_| format!("sidechain payout {id} marked {outcome}")))
}

async fn run_payouts(State(app): AppState, headers: HeaderMap) -> Html {
    guard!(app, headers);
    let res = {
        let _guard = app.wallet_lock.lock().await;
        let a = app.clone();
        match tokio::task::spawn_blocking(move || payouts::run_payouts(&a)).await {
            Ok(Ok(Some(id))) => Ok(format!("payout {id}")),
            Ok(Ok(None)) => Ok("nobody is due".into()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e.to_string()),
        }
    };
    app.admin_changed.send_replace(());
    views::flash(res)
}
