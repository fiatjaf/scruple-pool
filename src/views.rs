//! The admin interface's HTML. Every section with an `id` is a unit the admin stream patches
//! (Datastar morphs it in place by that id); forms outside those sections are only replaced by
//! the responses of the actions that submit them.

use maud::{html, Html, DOCTYPE};
use scruple::chain::now_unix_secs;
use scruple::types::TxAuth;
use serde_json::Value;

use crate::app::{bits_work, App, SlotVote};
use crate::config::{Settings, SlotPolicy};
use crate::ledger::{AuxLeaf, BlockStatus, CoinbaseOutput, OutputKind, SidePayoutStatus};

const CSS: &str = r#"
  body { font-family: sans-serif; max-width: 1100px; margin: 0 auto; padding: 8px 16px; }
  table { border-collapse: collapse; margin: 4px 0 12px; }
  th, td { border: 1px solid #999; padding: 2px 6px; text-align: left; vertical-align: top; font-size: 13px; }
  code, .h { font-family: monospace; font-size: 12px; word-break: break-all; }
  span.h { display: inline-block; max-width: 17ch; overflow: hidden; text-overflow: ellipsis; white-space: nowrap;
    vertical-align: bottom; user-select: all; }
  .err { color: #b00; }
  section { overflow-x: auto; }
  header { display: flex; flex-wrap: wrap; align-items: baseline; gap: 4px 16px; }
  nav { display: flex; flex-wrap: wrap; gap: 4px; }
  nav button.active { font-weight: bold; }
  #flash:not(:empty) { margin: 8px 0; padding: 4px 8px; border: 1px solid #999; cursor: pointer; }
"#;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Status,
    Mining,
    Drivechain,
    Blocks,
    Miners,
    Payouts,
    Settings,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::Status,
        Tab::Mining,
        Tab::Drivechain,
        Tab::Blocks,
        Tab::Miners,
        Tab::Payouts,
        Tab::Settings,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Tab::Status => "status",
            Tab::Mining => "mining",
            Tab::Drivechain => "drivechain",
            Tab::Blocks => "blocks",
            Tab::Miners => "miners",
            Tab::Payouts => "payouts",
            Tab::Settings => "settings",
        }
    }

    pub fn parse(s: &str) -> Tab {
        Tab::ALL
            .into_iter()
            .find(|t| t.name() == s)
            .unwrap_or(Tab::Status)
    }
}

fn xsl(grains: u64) -> String {
    format!("{:.8}", grains as f64 / 1e8)
}

/// A hash, cut short, with the whole of it on hover.
/// A long string, shortened only by the CSS: it is all there to be copied, and a click selects it.
fn h(s: &str) -> Html {
    html! { span.h title=(s) { (s) } }
}

fn ago(t: u64) -> String {
    if t == 0 {
        return String::new();
    }
    format!("{}s ago", now_unix_secs().saturating_sub(t))
}

fn fmt_hps(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.2} MH/s", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.2} kH/s", n as f64 / 1e3)
    } else {
        format!("{n} H/s")
    }
}

fn output_state(o: &CoinbaseOutput) -> Html {
    html! {
        @match (&o.swept_by, o.unspent) {
            (Some(txid), _) => { "swept " (h(txid)) }
            (None, None) => {}
            (None, Some(unspent)) => {
                @if unspent { "unspent" } @else { "spent" }
                @if o.mature { ", mature" }
            }
        }
    }
}

fn none() -> Html {
    html! { p { i { "none" } } }
}

/// A tab's stream-patched section before the stream fills it.
fn placeholder(id: &str) -> Html {
    html! { section id=(id) { p { i { "loading…" } } } }
}

pub fn login(error: Option<&str>) -> Html {
    html! {
        (DOCTYPE)
        html {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { "scruple pool admin" }
                style { (Html::from_already_escaped_const(CSS)) }
            }
            body {
                h1 { "scruple pool admin" }
                @if let Some(e) = error { p.err { (e) } }
                form method="post" action="/admin/login" {
                    "token " input name="token" type="password" size="40" autofocus;
                    " " button { "log in" }
                }
                p { small { "the token is in admin.token in the data dir" } }
            }
        }
    }
}

pub fn page(app: &App) -> Html {
    let cfg = app.config.read().unwrap().clone();
    html! {
        (DOCTYPE)
        html {
            head {
                meta charset="utf-8";
                meta name="viewport" content="width=device-width, initial-scale=1";
                title { (cfg.settings.pool_name) " admin" }
                style { (Html::from_already_escaped_const(CSS)) }
                script type="module" src="/admin/datastar.js" {}
            }
            body data-signals:tab="location.hash.slice(1) || 'status'"
                data-on:hashchange__window="$tab = location.hash.slice(1) || 'status'" {
                // Reopened (cancelling the previous one) whenever the tab changes.
                div data-effect="location.hash = $tab; @get('/admin/stream')" {}
                header {
                    h1 { (cfg.settings.pool_name) " admin" }
                    nav {
                        @for t in Tab::ALL {
                            button data-on:click={ "$tab = '" (t.name()) "'" }
                                data-class:active={ "$tab == '" (t.name()) "'" } { (t.name()) }
                        }
                    }
                    form method="post" action="/admin/logout" { button { "log out" } }
                }
                (flash(Ok(String::new())))
                @for t in Tab::ALL {
                    main data-show={ "$tab == '" (t.name()) "'" } style="display: none" {
                        @match t {
                            Tab::Status => (placeholder("overview")),
                            Tab::Mining => {
                                (placeholder("template"))
                                (placeholder("aux"))
                            }
                            Tab::Drivechain => {
                                (placeholder("hooks"))
                                (placeholder("votes"))
                            }
                            Tab::Blocks => {
                                (placeholder("blocks"))
                                (placeholder("commitments"))
                            }
                            Tab::Miners => {
                                (placeholder("accounts"))
                                (placeholder("workers"))
                            }
                            Tab::Payouts => {
                                (placeholder("payouts"))
                                (placeholder("sidechains"))
                            }
                            Tab::Settings => {
                                (info(app))
                                (settings_form(&cfg.settings))
                            }
                        }
                    }
                }
            }
        }
    }
}

/// The outcome of the last action. Click to dismiss.
pub fn flash(msg: Result<String, String>) -> Html {
    match msg {
        Ok(m) => html! { div #flash data-on:click="el.textContent = ''" { (m) } },
        Err(e) => html! { div #flash .err data-on:click="el.textContent = ''" { (e) } },
    }
}

pub fn overview(app: &App) -> Html {
    let job = app.current_job();
    let error = app.last_error.lock().unwrap().clone();
    let workers = app.workers.lock().unwrap().len();
    let reward_address = app.reward_address().map(|(v, h)| app.address(v, &h)).ok();
    let ledger = app.ledger.lock().unwrap();
    let immature: u64 = ledger.accounts.values().map(|a| a.immature).sum();
    let pending: u64 = ledger.accounts.values().map(|a| a.pending).sum();
    let paid: u64 = ledger.accounts.values().map(|a| a.paid).sum();
    let unswept: u64 = ledger
        .blocks
        .iter()
        .filter(|b| b.status != BlockStatus::Orphaned)
        .flat_map(|b| b.outputs.iter())
        .filter(|o| {
            o.kind == OutputKind::Commitment && o.unspent != Some(false) && o.swept_by.is_none()
        })
        .map(|o| o.amount)
        .sum();
    let net_work = bits_work(job.as_ref().map_or(0, |j| j.block.header.target_bits)).max(1);
    let effort = ledger.pplns.round_work as f64 / net_work as f64 * 100.0;
    html! {
        section #overview {
            h2 { "overview" }
            @if let Some(e) = error { p.err { (e) } }
            table {
                tr { th { "network" } td { (format!("{:?}", app.network).to_lowercase()) } }
                tr { th { "hashrate" } td {
                    (fmt_hps(app.hashrate(600))) " (10m), " (fmt_hps(app.hashrate(3600))) " (1h), "
                    (workers) " workers"
                } }
                tr { th { "mining" } td {
                    @if let Some(j) = &job {
                        "height " (j.height) ", reward " (xsl(j.reward_total)) " XSL, "
                        (j.block.transactions.len()) " txs, " (j.aux.len()) " aux chains, job age "
                        (j.created.elapsed().as_secs()) "s — "
                        a href="#mining" { "template" }
                    } @else {
                        i { "no job yet" }
                    }
                } }
                tr { th { "round" } td {
                    "effort " (format!("{effort:.1}")) "%, PPLNS window " (ledger.pplns.shares.len()) " shares"
                } }
                tr { th { "balances" } td {
                    "immature " (xsl(immature)) ", pending " (xsl(pending)) ", paid " (xsl(paid)) " XSL"
                } }
                tr { th { "unswept commitments" } td { (xsl(unswept)) " XSL" } }
                tr { th { "found" } td {
                    (ledger.blocks.len()) " blocks, " (ledger.aux_blocks.len()) " aux blocks"
                } }
                tr { th { "reward address" } td { code { (reward_address.as_deref().unwrap_or("none!")) } } }
                tr { th { "payout wallet" } td {
                    @match &app.wallet_path {
                        Some(p) => (p.display().to_string()),
                        None => "none (payouts disabled)",
                    }
                } }
            }
        }
    }
}

fn outputs_table(outs: &[CoinbaseOutput]) -> Html {
    if outs.is_empty() {
        return none();
    }
    html! {
        table {
            tr { th { "#" } th { "kind" } th { "address" } th { "XSL" } th { "state" } }
            @for o in outs {
                tr {
                    td { (o.index) }
                    td { (format!("{:?}", o.kind).to_lowercase()) }
                    td { code { (o.address) } }
                    td { (xsl(o.amount)) }
                    td { (output_state(o)) }
                }
            }
        }
    }
}

fn aux_table(aux: &[AuxLeaf]) -> Html {
    if aux.is_empty() {
        return none();
    }
    html! {
        table {
            tr { th { "chain" } th { "chain id" } th { "block hash" } th { "target" } }
            @for a in aux {
                tr {
                    td { (a.hook_name) }
                    td { (h(&a.chain_id)) }
                    td { (h(&a.block_hash)) }
                    td { (format!("0x{:x}", a.target_bits)) }
                }
            }
        }
    }
}

/// The current job's block template. Nothing in it changes until the job does.
pub fn template(app: &App) -> Html {
    let Some(job) = app.current_job() else {
        return html! { section #template { h2 { "block template" } p { i { "no job yet" } } } };
    };
    let hdr = &job.block.header;
    let txs = &job.block.transactions;
    html! {
        section #template {
            h2 { "block template" }
            p {
                "job " (job.id) ", height " (job.height) ", " (txs.len()) " txs, "
                (job.block.to_bytes().len()) " bytes, reward " (xsl(job.reward_total)) " XSL" br;
                "version " (hdr.version) ", prev " (h(&hex::encode(hdr.prev_hash)))
                ", merkle root " (h(&hex::encode(hdr.merkle_root))) ", time " (hdr.timestamp)
                ", bits " (format!("0x{:08x}", hdr.target_bits)) ", seed " (h(&hex::encode(job.seed)))
                ", aux root "
                @match job.aux_root {
                    Some(r) => (h(&hex::encode(r))),
                    None => i { "none" },
                }
            }
            h3 { "coinbase outputs" }
            (outputs_table(&job.outputs))
            h3 { "aux chains" }
            (aux_table(&job.aux))
            details #template-txs data-preserve-attr="open" {
                summary { (txs.len()) " transactions" }
                table {
                    tr { th { "#" } th { "txid" } th { "wtxid" } th { "bytes" } th { "inputs" } th { "outputs" } th { "auth" } }
                    @for (i, tx) in txs.iter().enumerate() {
                        tr {
                            td { (i) @if tx.coinbase_height.is_some() { " (coinbase)" } }
                            td { (h(&hex::encode(tx.txid()))) }
                            td { (h(&hex::encode(tx.wtxid()))) }
                            td { (tx.to_bytes().len()) }
                            td { @for o in &tx.inputs { (o.height) ":" (o.tx_index) ":" (o.out_index) br; } }
                            td { @for o in &tx.outputs {
                                code { (app.address(o.addr_version, &o.addr_hash)) } " " (xsl(o.amount)) br;
                            } }
                            td { @for a in &tx.auth {
                                @match a {
                                    TxAuth::SingleSig { .. } => "single-sig",
                                    TxAuth::Multisig { threshold, pubkeys, .. } => { (threshold) "-of-" (pubkeys.len()) " multisig" }
                                }
                                br;
                            } }
                        }
                    }
                }
            }
        }
    }
}

/// The hook of every slot, as one form: what the admin sets and what the sidechain pushed.
/// Patching the section keeps unsaved edits, since Datastar only touches an input whose
/// rendered value changed.
pub fn hooks(app: &App) -> Html {
    let hooks = app.config.read().unwrap().hooks.clone();
    let states = app.hooks.lock().unwrap().clone();
    html! {
        section #hooks {
            h2 { "hooks" }
            p { small {
                "one per drivechain slot: give a slot's token to the node of the sidechain pegged to it. "
                "Blank a token and save to generate a new one."
            } }
            form data-on:submit="@post('/admin/hooks', {contentType: 'form'})" {
                table {
                    tr {
                        th { "slot" } th { "name" } th { "token" } th { "enabled" } th { "merge-mine" } th { "work" }
                        th { "last push" } th { "aux found/accepted" } th { "error" }
                    }
                    @for (i, (c, st)) in hooks.iter().zip(&states).enumerate() {
                        tr {
                            td { (i) }
                            td { input name={ "name_" (i) } size="12" value=(c.name); }
                            td { input.h name={ "token_" (i) } size="34" autocomplete="off" value=(c.token); }
                            td { input type="checkbox" name={ "enabled_" (i) } checked[c.enabled]; }
                            td { input type="checkbox" name={ "merge_mine_" (i) } checked[c.merge_mine]; }
                            td {
                                @if let Some(w) = &st.work {
                                    (w.name) " " (h(&hex::encode(w.chain_id))) br;
                                    "block "
                                    @match w.block_hash {
                                        Some(b) => {
                                            (h(&hex::encode(b))) br;
                                            "reward " (w.reward) ", " (w.deposits) " deposits"
                                            @if w.block_to_mine().is_none() { ": " i { "not worth mining" } }
                                        }
                                        None => i { "none" },
                                    }
                                }
                            }
                            td { (ago(st.last_seen)) @if st.pushes > 0 { " (" (st.pushes) " total)" } }
                            td { (st.aux_found) "/" (st.aux_accepted) }
                            td.err { (st.last_error.as_deref().unwrap_or_default()) }
                        }
                    }
                }
                button { "save hooks" }
            }
        }
    }
}

/// Peg-out proposals and how the pool votes on them: everything about the proposals comes from
/// the node's `drivechain_info`.
pub fn votes(app: &App, info: &Result<Value, String>) -> Html {
    let (policies, hooks) = {
        let c = app.config.read().unwrap();
        (c.slots.clone(), c.hooks.clone())
    };
    let states = app.hooks.lock().unwrap().clone();
    let names: Vec<String> = hooks
        .iter()
        .zip(&states)
        .map(|(h, st)| match &st.work {
            Some(w) if h.name.is_empty() => w.name.clone(),
            _ => h.name.clone(),
        })
        .collect();
    let job = app.current_job();
    let cast = job.as_ref().map_or(&[][..], |j| &j.votes);
    let height = job.as_ref().map(|j| j.height);
    html! {
        section #votes {
            h2 { "peg-out proposals" }
            @match info {
                Err(e) => p.err { "asking the scruple node: " (e) },
                Ok(info) => (proposals(info, &names, &policies, cast, height)),
            }
            h2 { "how we vote" }
            p { small {
                "each block we mine casts one vote per slot. \"hook\" lets the slot's sidechain node decide; "
                "anything else overrides it."
            } }
            table {
                tr { th { "slot" } th { "sidechain" } th { "holds" } th { "policy" } th { "voting now" } }
                @for (i, policy) in policies.iter().enumerate() {
                    @let (mode, bundle) = match policy {
                        SlotPolicy::Hook => ("hook", ""),
                        SlotPolicy::Abstain => ("abstain", ""),
                        SlotPolicy::Down => ("down", ""),
                        SlotPolicy::Up { bundle } => ("up", bundle.as_str()),
                    };
                    tr {
                        td { (i) }
                        td { (names[i]) }
                        td {
                            @if let Some(b) = info.as_ref().ok().and_then(|v| v["slots"][i]["balance"].as_u64()) {
                                (xsl(b)) " XSL"
                            }
                        }
                        td {
                            form data-on:submit={ "@put('/admin/votes/" (i) "', {contentType: 'form'})" } {
                                select name="mode" {
                                    @for m in ["hook", "abstain", "down", "up"] {
                                        option selected[m == mode] { (m) }
                                    }
                                }
                                br;
                                "bundle " input name="bundle" size="20" placeholder="bundle id (hex)" value=(bundle);
                                " " button { "set" }
                            }
                        }
                        td { @if let Some(v) = cast.get(i) { (vote_meaning(v)) } }
                    }
                }
            }
        }
    }
}

/// A slot's vote in words, and who decided it.
fn vote_meaning(v: &SlotVote) -> Html {
    html! {
        @match (v.vote.vote.as_str(), &v.vote.bundle) {
            ("up", Some(b)) => { "for " (h(b)) ", against the slot's others" }
            ("down", _) => "against all of the slot's proposals",
            _ => "abstaining",
        }
        br;
        small {
            @match v.source.as_str() {
                "none" => "the sidechain's node isn't telling us how to vote",
                "manual" => "set by the policy",
                s => { "decided by " (s) }
            }
        }
    }
}

/// A button that sets a slot's policy, like the form in "how we vote" does.
fn policy_button(slot: u64, mode: &str, bundle: &str, label: &str) -> Html {
    html! {
        form style="display: inline" data-on:submit={ "@put('/admin/votes/" (slot) "', {contentType: 'form'})" } {
            input type="hidden" name="mode" value=(mode);
            input type="hidden" name="bundle" value=(bundle);
            button { (label) }
        }
    }
}

/// Buttons to vote on a proposal by hand, leaving out what the slot's policy already is.
/// Voting down is always about the whole slot, so `others` says if there is more there.
fn vote_buttons(slot: u64, bundle: &str, policy: &SlotPolicy, live: bool, others: bool) -> Html {
    let up = matches!(policy, SlotPolicy::Up { bundle: b } if b == bundle);
    html! {
        br;
        @if !up { (policy_button(slot, "up", bundle, "vote for")) " " }
        // Nothing to vote against until it is in the drivechain state.
        @if live && *policy != SlotPolicy::Down {
            (policy_button(slot, "down", "", if others { "vote against all in this slot" } else { "vote against" }))
            " "
        }
        @if *policy != SlotPolicy::Hook { (policy_button(slot, "hook", "", "let the hook decide")) }
    }
}

/// Every peg-out the node knows of, by how far along it is: approved, being voted on, and
/// announced but not in the drivechain state yet. `height` is that of the block being mined.
fn proposals(
    info: &Value,
    names: &[String],
    policies: &[SlotPolicy],
    cast: &[SlotVote],
    height: Option<u64>,
) -> Html {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let num = |v: &Value| v.as_u64().unwrap_or(0);
    let threshold = num(&info["threshold"]);
    let vote = |slot: u64| cast.get(slot as usize).map(|v| &v.vote);
    let backed = |slot: u64, bundle: &Value| {
        vote(slot).is_some_and(|v| v.vote == "up" && v.bundle.as_deref() == bundle.as_str())
    };
    let buttons = |slot: u64, p: &Value, live: bool, others: bool| {
        let bundle = p["bundle"].as_str().unwrap_or_default();
        html! {
            @if let Some(policy) = policies.get(slot as usize) {
                (vote_buttons(slot, bundle, policy, live, others))
            }
        }
    };
    let row = |slot: u64, p: &Value, state: Html, ours: Html| {
        let receivers = list(&p["receivers"]);
        html! {
            tr {
                td { (slot) " " (names.get(slot as usize).map_or("", |n| n)) }
                td { (state) }
                td {
                    b { (xsl(num(&p["amount"]))) " XSL" } " to " (receivers.len())
                    @if receivers.len() == 1 { " address" } @else { " addresses" }
                    @for r in &receivers {
                        br; (xsl(num(&r["amount"]))) " to " code { (r["receiver"].as_str().unwrap_or_default()) }
                    }
                    @if !p["bond"].is_null() {
                        br; small {
                            "plus the " (xsl(num(&p["bond"]["amount"]))) " bond back to "
                            code { (p["bond"]["receiver"].as_str().unwrap_or_default()) }
                        }
                    }
                }
                td { (h(p["bundle"].as_str().unwrap_or_default())) }
                td { (ours) }
            }
        }
    };

    let mut rows: Vec<Html> = Vec::new();
    for p in list(&info["owed"]) {
        let state = html! { b { "approved" } br; "to be paid by the next treasury tx" };
        rows.push(row(num(&p["slot"]), &p, state, html! { "voting is over" }));
    }
    for s in list(&info["slots"]) {
        let (slot, balance) = (num(&s["slot"]), num(&s["balance"]));
        let candidates = list(&s["candidates"]);
        for p in &candidates {
            let votes = num(&p["votes"]);
            let cost = num(&p["amount"]) + num(&p["bond"]["amount"]);
            let state = html! {
                b { "being voted on" } br;
                (votes) " of " (threshold) " votes "
                progress value=(votes) max=(threshold) {}
                br;
                @if votes >= threshold { "has the votes" } @else { (threshold - votes) " to go" }
                @if let Some(deadline) = p["deadline"].as_u64() {
                    ", "
                    @if let Some(now) = height { (deadline.saturating_sub(now)) " blocks left " }
                    "(ends at height " (deadline) ")"
                }
                @if cost > balance {
                    br; span.err {
                        "can't be paid for now: it costs " (xsl(cost)) " XSL and the slot holds " (xsl(balance))
                    }
                }
            };
            let ours = match vote(slot).map(|v| v.vote.as_str()) {
                None => html! {},
                Some("up") if backed(slot, &p["bundle"]) => html! { b { "for" } },
                Some("up") => html! { b { "against" } br; small { "we back another bundle" } },
                Some("down") => html! { b { "against" } },
                Some(_) => html! { "abstaining" },
            };
            let ours = html! { (ours) (buttons(slot, p, true, candidates.len() > 1)) };
            rows.push(row(slot, p, state, ours));
        }
    }
    // The live ones are already among the candidates.
    for p in list(&info["proposals"]) {
        if p["live"] == true {
            continue;
        }
        let slot = num(&p["slot"]);
        let state = html! {
            b { "announced" } br; "voting starts when a miner who backs it includes it"
        };
        let ours = if backed(slot, &p["bundle"]) {
            html! { b { "for" } br; small { "including it in our next block, if the slot has room" } }
        } else {
            html! { "not including it" }
        };
        let ours = html! { (ours) (buttons(slot, &p, false, false)) };
        rows.push(row(slot, &p, state, ours));
    }
    html! {
        p { small {
            "each asks to pay coins out of a sidechain's slot to scruple addresses. Miners vote with every block: "
            "+1 for, -1 against. It is approved at " (threshold) " votes, within "
            (num(&info["period_blocks"])) " blocks."
        } }
        @if rows.is_empty() { (none()) } @else {
            table {
                tr { th { "slot" } th { "state" } th { "pays" } th { "bundle" } th { "our vote" } }
                @for r in &rows { (r) }
            }
        }
    }
}

pub fn blocks(app: &App) -> Html {
    let ledger = app.ledger.lock().unwrap();
    html! {
        section #blocks {
            h2 { "blocks found" }
            @if ledger.blocks.is_empty() { (none()) }
            @for b in ledger.blocks.iter().rev().take(200) {
                details id={ "block-" (b.id) } data-preserve-attr="open" {
                    summary {
                        "height " (b.height) " " (h(&b.hash)) " — " (format!("{:?}", b.status).to_lowercase())
                        @if !b.submit_ok { " (submit failed)" }
                        ", " (b.confirmations) " conf, " (xsl(b.reward_total)) " XSL, found by "
                        code { (b.finder) } " " (ago(b.found_at))
                    }
                    @if let Some(e) = &b.submit_error { p.err { (e) } }
                    p {
                        "coinbase " (h(&b.coinbase_txid)) ", distributed " (xsl(b.distributed))
                        ", fee " (xsl(b.fee_grains)) ", effort " (format!("{:.1}", b.effort_pct)) "%"
                    }
                    @if let Some(root) = &b.aux_root {
                        p { "aux root " (h(root)) ", P " (h(b.miner_pk.as_deref().unwrap_or_default())) }
                        (aux_table(&b.aux))
                    }
                    (outputs_table(&b.outputs))
                    table {
                        tr { th { "miner" } th { "credit XSL" } }
                        @for (miner, credit) in &b.credits {
                            tr { td { code { (miner) } } td { (xsl(*credit)) } }
                        }
                    }
                }
            }
        }
    }
}

/// Every commitment output the pool ever created, with the preimage needed to spend it tucked
/// away per row.
pub fn commitments(app: &App) -> Html {
    let ledger = app.ledger.lock().unwrap();
    let rows: Vec<_> = ledger
        .blocks
        .iter()
        .rev()
        .flat_map(|b| {
            b.outputs
                .iter()
                .filter(|o| o.kind == OutputKind::Commitment)
                .map(move |o| (b, o))
        })
        .collect();
    html! {
        section #commitments {
            h2 { "commitment outputs" }
            p { button data-on:click="@post('/admin/sweep')" { "sweep mature commitments to reward address" } }
            @if rows.is_empty() { (none()) } @else {
                table {
                    tr { th { "outpoint" } th { "block" } th { "XSL" } th { "address" } th { "state" } th { "preimage" } }
                    @for (b, o) in rows {
                        tr {
                            td { (b.height) ":0:" (o.index) }
                            td { (format!("{:?}", b.status).to_lowercase()) }
                            td { (xsl(o.amount)) }
                            td { code { (o.address) } }
                            td { @if o.unspent.is_none() && o.swept_by.is_none() { "unconfirmed" } @else { (output_state(o)) } }
                            td {
                                details id={ "commit-" (b.id) "-" (o.index) } data-preserve-attr="open" {
                                    summary { "aux root " (h(b.aux_root.as_deref().unwrap_or_default())) }
                                    "pubkeys (sorted)" br;
                                    @for k in &o.pubkeys { (h(k)) br; }
                                    "committed blocks" br;
                                    @for a in &b.aux { (a.hook_name) " " (h(&a.block_hash)) br; }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

pub fn aux_blocks(app: &App) -> Html {
    let ledger = app.ledger.lock().unwrap();
    html! {
        section #aux {
            h2 { "aux blocks" }
            @if ledger.aux_blocks.is_empty() { (none()) } @else {
                table {
                    tr {
                        th { "when" } th { "chain" } th { "aux block" } th { "scruple height" } th { "header" }
                        th { "finder" } th { "accepted" } th { "response" }
                    }
                    @for r in ledger.aux_blocks.iter().rev().take(200) {
                        tr {
                            td { (ago(r.found_at)) }
                            td { (r.hook_name) }
                            td { (h(&r.aux_block_hash)) }
                            td { (r.scruple_height) @if r.also_scruple_block { " (also a scruple block)" } }
                            td { (h(&r.header_hash)) }
                            td { code { (r.finder) } }
                            td { (match r.accepted { None => "pending", Some(true) => "yes", Some(false) => "no" }) }
                            td { (r.response) }
                        }
                    }
                }
            }
        }
    }
}

pub fn accounts(app: &App) -> Html {
    let ledger = app.ledger.lock().unwrap();
    html! {
        section #accounts {
            h2 { "accounts" }
            @if ledger.accounts.is_empty() { (none()) } @else {
                table {
                    tr {
                        th { "address" } th { "immature" } th { "pending" } th { "paid" } th { "shares ok/bad" }
                        th { "PPLNS" } th { "blocks" } th { "seen" }
                    }
                    @for (addr, a) in &ledger.accounts {
                        tr {
                            td { code { (addr) } }
                            td { (xsl(a.immature)) }
                            td { (xsl(a.pending)) }
                            td { (xsl(a.paid)) }
                            td { (a.accepted_shares) "/" (a.rejected_shares) }
                            td { (format!("{:.2}%", ledger.pplns.share_of(addr) * 100.0)) }
                            td { (a.blocks_found) }
                            td { (ago(a.last_seen)) }
                        }
                    }
                }
            }
        }
    }
}

pub fn workers(app: &App) -> Html {
    let mut workers: Vec<_> = app.workers.lock().unwrap().values().cloned().collect();
    workers.sort_by_key(|w| w.id);
    html! {
        section #workers {
            h2 { "workers" }
            @if workers.is_empty() { (none()) } @else {
                table {
                    tr {
                        th { "id" } th { "address" } th { "worker" } th { "agent" } th { "reported" } th { "diff" }
                        th { "best" } th { "ok/bad" } th { "last share" }
                    }
                    @for w in &workers {
                        tr {
                            td { (w.id) }
                            td { code { (w.address) } }
                            td { (w.worker) }
                            td { (w.agent) }
                            td { (fmt_hps(w.reported_hps)) }
                            td { (w.difficulty) }
                            td { (w.best_difficulty) }
                            td { (w.accepted) "/" (w.rejected) }
                            td { (ago(w.last_share)) }
                        }
                    }
                }
            }
        }
    }
}

pub fn payouts(app: &App) -> Html {
    let ledger = app.ledger.lock().unwrap();
    html! {
        section #payouts {
            h2 { "payouts" }
            p { button data-on:click="@post('/admin/payouts/run')" { "run payouts now" } }
            @if ledger.payouts.is_empty() { (none()) } @else {
                table {
                    tr { th { "id" } th { "kind" } th { "txid" } th { "XSL" } th { "fee" } th { "recipients" } th { "when" } }
                    @for p in ledger.payouts.iter().rev().take(200) {
                        tr {
                            td { (p.id) }
                            td { (p.kind) }
                            td { (h(&p.txid)) }
                            td { (xsl(p.total)) }
                            td { (p.fee) }
                            td { (p.recipients.len()) }
                            td { (ago(p.timestamp)) }
                        }
                    }
                }
            }
        }
    }
}

/// The pool's account on each slot's sidechain, what it owes there, and the payments made.
pub fn sidechains(app: &App) -> Html {
    let states = app.hooks.lock().unwrap().clone();
    let accounts = app.side_accounts.lock().unwrap().clone();
    let status = app.side_status.lock().unwrap().clone();
    let ledger = app.ledger.lock().unwrap();
    html! {
        section #sidechains {
            h2 { "sidechain payouts" }
            p { small {
                "a sidechain's node must send its fees to the pool account of its slot (" code { "--pool-account" }
                "). The slot's payout script makes that account from the wallet's seed, and pays miners from it."
            } }
            @match &app.side_seeds {
                None => p.err { "needs --wallet, with a wallet that has a seed" },
                Some(_) => {
                    table {
                        tr {
                            th { "slot" } th { "sidechain" } th { "pool account" } th { "script" } th { "owed" }
                            th { "of it, to miners without an account" } th { "last run" }
                        }
                        @for (i, st) in states.iter().enumerate() {
                            @let chain = st.work.as_ref().map(|w| hex::encode(w.chain_id)).unwrap_or_default();
                            @let owed = ledger.accounts.values().filter_map(|a| a.sidechains.get(&chain));
                            @let script = crate::sidechains::script_path(app, i);
                            tr {
                                td { (i) }
                                td { @if let Some(w) = &st.work { (w.name) } }
                                td { code { (accounts[i].as_deref().unwrap_or_default()) } }
                                td { code { (script.display()) } @if !script.exists() { " (missing)" } }
                                td { (owed.clone().map(|s| s.pending).sum::<u64>()) }
                                td { (owed.filter(|s| s.account.is_none()).map(|s| s.pending).sum::<u64>()) }
                                td { (status[i]) }
                            }
                        }
                    }
                    p { button data-on:click="@post('/admin/sidechains/run')" { "run sidechain payouts now" } }
                }
            }
            @if !ledger.side_payouts.is_empty() {
                table {
                    tr {
                        th { "id" } th { "chain" } th { "miner" } th { "account" } th { "grains" } th { "when" }
                        th { "status" } th { "script said" }
                    }
                    @for p in ledger.side_payouts.iter().rev().take(200) {
                        tr {
                            td { (p.id) }
                            td { (h(&p.chain_id)) }
                            td { (h(&p.address)) }
                            td { (h(&p.account)) }
                            td { (p.amount) }
                            td { (ago(p.timestamp)) }
                            td {
                                @if p.status == SidePayoutStatus::Sent { "sent" } @else {
                                    "unknown: check the sidechain, it was "
                                    button data-on:click={ "@post('/admin/sidechains/" (p.id) "/sent')" } { "sent" }
                                    " "
                                    button data-on:click={ "@post('/admin/sidechains/" (p.id) "/unsent')" } { "not sent" }
                                }
                            }
                            td { (p.note) }
                        }
                    }
                }
            }
        }
    }
}

/// What the pool was started with, as opposed to the settings it can change.
fn info(app: &App) -> Html {
    html! {
        section {
            h2 { "node and keys" }
            table {
                tr { th { "node" } td { (app.node.rpc) } }
                tr { th { "data dir" } td { (app.data_dir.display().to_string()) } }
                tr { th { "merge-mining key P" } td { code { (hex::encode(app.mm_pk)) } } }
            }
        }
    }
}

pub fn settings_form(s: &Settings) -> Html {
    let fields = serde_json::to_value(s).unwrap();
    html! {
        form #settings-form data-on:submit="@post('/admin/settings', {contentType: 'form'})" {
            h2 { "settings" }
            table {
                @for (k, v) in fields.as_object().into_iter().flatten() {
                    tr {
                        th { (k) }
                        td {
                            @match v {
                                Value::Bool(b) => input type="checkbox" name=(k) checked[*b];,
                                Value::String(s) => input name=(k) size="40" value=(s);,
                                v => input name=(k) size="40" value=(v.to_string());,
                            }
                        }
                    }
                }
            }
            button { "save settings" }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::HookVote;
    use serde_json::json;

    fn text(info: &Value, vote: &str, bundle: Option<&str>) -> String {
        let cast = SlotVote {
            vote: HookVote {
                slot: 0,
                vote: vote.into(),
                bundle: bundle.map(Into::into),
            },
            source: "toychain".into(),
        };
        proposals(
            info,
            &["toychain".into()],
            &[SlotPolicy::Hook],
            &[cast],
            Some(110),
        )
        .into_string()
    }

    #[test]
    fn vote_buttons_leave_out_the_current_policy() {
        let labels = |policy: SlotPolicy, live, others| {
            let html = vote_buttons(1, "aa", &policy, live, others).into_string();
            html.split("<button>")
                .skip(1)
                .map(|b| b.split('<').next().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        let up = |b: &str| SlotPolicy::Up { bundle: b.into() };
        let (yes, no, hook) = ("vote for", "vote against", "let the hook decide");
        assert_eq!(labels(SlotPolicy::Hook, true, false), [yes, no]);
        assert_eq!(labels(up("aa"), true, false), [no, hook]);
        assert_eq!(labels(up("bb"), true, false), [yes, no, hook]);
        assert_eq!(labels(SlotPolicy::Down, true, false), [yes, hook]);
        assert_eq!(labels(SlotPolicy::Hook, false, false), [yes]);
        assert_eq!(
            labels(SlotPolicy::Hook, true, true),
            [yes, "vote against all in this slot"]
        );
    }

    #[test]
    fn proposals_show_their_state_and_our_vote() {
        let p = |id: &str, more: Value| {
            let mut v = json!({
                "bundle": id, "amount": 500, "slot": 0,
                "receivers": [{ "receiver": "addr", "amount": 500 }],
                "bond": { "receiver": "refund", "amount": 100 },
            });
            v.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            v
        };
        let live = p("aa", json!({ "votes": 4, "height": 100, "deadline": 120 }));
        let mut info = json!({
            "threshold": 10, "period_blocks": 20,
            "slots": [{ "slot": 0, "balance": 600, "candidates": [live] }],
            "proposals": [p("aa", json!({ "live": true })), p("bb", json!({ "live": false }))],
            "owed": [p("cc", json!({}))],
        });
        let t = text(&info, "up", Some("aa"));
        assert!(t.contains("4 of 10 votes") && t.contains("6 to go, 10 blocks left"));
        assert!(t.contains("<b>for</b>") && t.contains("not including it"));
        // The announcement of a live one isn't shown again.
        assert_eq!(t.matches("<b>announced</b>").count(), 1);
        assert_eq!(t.matches("<b>approved</b>").count(), 1);
        assert!(!t.contains("can't be paid"));

        let t = text(&info, "up", Some("bb"));
        assert!(
            t.contains("we back another bundle") && t.contains("including it in our next block")
        );
        assert!(text(&info, "down", None).contains("<b>against</b>"));
        assert!(text(&info, "abstain", None).contains("abstaining"));
        // The bond has to fit in the balance too.
        info["slots"][0]["balance"] = json!(599);
        assert!(text(&info, "abstain", None).contains("can't be paid"));
    }
}
