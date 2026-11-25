//! The client-facing info API (8090): one `POST /info` endpoint, dispatched by
//! the request's `type`.
//!
//! The account plane is the **mirror's own**: a **touched** account is
//! answered from the sim, an **untouched** one with the venue's measured
//! empty shape (the sim holds no Core state for it, so that is the truth here
//! — and the same JSON the live venue returns for an address it has never
//! seen). No per-user read waits on the live venue: a 250 ms round trip per
//! poll turned the live API's rate budget into venue-series gaps and refused
//! HF checks. The few types whose empty shape this mirror does not model keep
//! the verbatim passthrough. Market data is answered from the composed feed,
//! so a crashed mark is the same number the sim priced with.
use super::ApiState;
use crate::error::{Error, Result};
use crate::feed::dex::{dex_of_coin, ALL_DEXS};
use crate::feed::MarketFeed;
use crate::sim::{account, Sim};
use crate::wire::{
    ActiveAssetData, ClearinghouseState, ExchangeStatus, InfoRequest, Leverage, LeverageType, Meta,
    MetaAndAssetCtxs, UserAbstraction,
};
use alloy_primitives::Address;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use rust_decimal::Decimal;
use std::sync::Arc;

/// The readiness gate's freshness window (the plan's ≤6 s client gate, with
/// margin for a poll interval).
/// The wire's order-type names (the venue's own vocabulary): one spelling.
/// A resting order is `Limit`; a trigger names its take-profit/stop and its
/// market/limit execution, exactly as the real venue's `orderType` does
/// (measured on `frontendOpenOrders`: `Take Profit Market`, `Stop Market`,
/// `Take Profit Limit`, `Stop Limit`).
const LIMIT: &str = "Limit";
const TP_MARKET: &str = "Take Profit Market";
const TP_LIMIT: &str = "Take Profit Limit";
const STOP_MARKET: &str = "Stop Market";
const STOP_LIMIT: &str = "Stop Limit";

/// The wire's `orderType`: `Limit` for a resting order, else the trigger's own
/// take-profit/stop-and-market/limit name (the venue's vocabulary).
fn order_type(r: &crate::sim::order::RestingOrder) -> &'static str {
    use crate::sim::order::Tpsl;
    let Some(t) = r.trigger else { return LIMIT };
    match (t.tpsl, t.is_market) {
        (Tpsl::Tp, true) => TP_MARKET,
        (Tpsl::Tp, false) => TP_LIMIT,
        (Tpsl::Sl, true) => STOP_MARKET,
        (Tpsl::Sl, false) => STOP_LIMIT,
    }
}

pub async fn healthz(State(state): State<Arc<ApiState>>) -> Response {
    if let Err(refusal) = super::sim_gate(&state) {
        return refusal.into_response();
    }
    (StatusCode::OK, "ok").into_response()
}

/// `GET /health`: the inter-service health contract on the info port.
///
/// The shared `the HTTP client::health_verdict` reads a JSON `status`; the
/// text liveness body (`/healthz`) is for humans and orchestrators, while a
/// the consumer's service probing this port needs the same shape every other service
/// serves. Both answer the sim-poisoned gate identically.
pub async fn health(State(state): State<Arc<ApiState>>) -> Response {
    if let Err(refusal) = super::sim_gate(&state) {
        return refusal.into_response();
    }
    (StatusCode::OK, Json(serde_json::json!({"status":"ok"}))).into_response()
}

pub(crate) async fn readyz(State(state): State<Arc<ApiState>>) -> Response {
    if let Err(refusal) = super::sim_gate(&state) {
        return refusal.into_response();
    }
    let verdict = state.readiness(crate::feed::MarketFeed::MAX_STALE_MS);
    let was = state
        .last_ready
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .replace(verdict.is_ok());
    match (&verdict, was) {
        (Ok(()), Some(false) | None) => {
            tracing::info!("venue-sim ready: the market plane is serving");
        }
        (Err(reason), Some(true)) => tracing::warn!(reason = %reason, "venue-sim not ready"),
        (Err(reason), None) => {
            tracing::info!(reason = %reason, "venue-sim not ready yet (warming)");
        }
        _ => {}
    }
    match verdict {
        Ok(()) => (StatusCode::OK, "ready").into_response(),
        // The body names the failing market: a 503 with no reason is what made
        // the venue's flapping readiness indistinguishable from an outage.
        Err(reason) => (
            StatusCode::SERVICE_UNAVAILABLE,
            format!("market plane warming up: {reason}"),
        )
            .into_response(),
    }
}

/// `POST /info`: parse the typed request, dispatch, or pass through.
#[allow(clippy::too_many_lines)] // one dispatch over every info type
pub async fn info(State(state): State<Arc<ApiState>>, body: Bytes) -> Result<Response> {
    // A body the venue cannot deserialize is the caller's fault, answered the
    // way the real API answers it: HTTP 422 with a plain-text reason (measured
    // live). The verifier once measured a 500 here, which reads as "the sim
    // is broken".
    let Ok(req) = serde_json::from_slice::<InfoRequest>(&body) else {
        return Ok(deserialize_failure());
    };
    match req {
        // A type the sim does not serve is a type the real API does not know:
        // the same 422 (never a 200 with a bare string, which a typed client
        // would parse as data).
        InfoRequest::Unrouted => unrouted(&state, body).await,
        // ---- account-scoped: the sim's, or the venue's -------------------
        InfoRequest::ClearinghouseState { user, dex } => {
            clearinghouse(&state, body, user, dex).await
        }
        InfoRequest::SpotClearinghouseState { user } => spot_state(&state, body, user).await,
        InfoRequest::UserAbstraction { user } => abstraction(&state, body, user).await,
        InfoRequest::OpenOrders { user, dex } => open_orders(&state, body, user, dex).await,
        InfoRequest::FrontendOpenOrders { user, dex } => {
            frontend_open_orders(&state, body, user, dex).await
        }
        InfoRequest::OrderStatus { user, oid } => order_status(&state, body, user, oid).await,
        InfoRequest::PerpsAtOpenInterestCap { dex } => open_interest_caps(&dex, &state),
        InfoRequest::ActiveAssetData { user, coin } => active_asset(&state, body, user, coin).await,
        // ---- market-scoped: the feed's -----------------------------------
        InfoRequest::Meta { dex } => meta(&dex, &state),
        InfoRequest::MetaAndAssetCtxs { dex } => meta_and_ctxs(&dex, &state),
        InfoRequest::PerpDexs => perp_dexs(&state),
        InfoRequest::L2Book {
            coin,
            n_sig_figs,
            mantissa,
        } => l2_book(&coin, (n_sig_figs, mantissa), &state, &body).await,
        InfoRequest::MarginTable { id } => margin_table(id, &state),
        InfoRequest::ExchangeStatus => Ok(exchange_status()),
        InfoRequest::SpotMeta => {
            Ok(Json(state.feed.served_spot_meta().ok_or(Error::Warming)?).into_response())
        }
        InfoRequest::AllMids { dex } => Ok(all_mids(&dex, &state)),
        InfoRequest::AllPerpMetas => all_perp_metas(&state),
        // Market data the sim holds no copy of: the same answer for every
        // consumer, from the venue the marks come from. The annotations and
        // categories describe the builder dexes' coins; the venue's
        // are lists (never a bare string).
        InfoRequest::CandleSnapshot { .. }
        | InfoRequest::PerpConciseAnnotations
        | InfoRequest::PerpCategories
        | InfoRequest::SpotMetaAndAssetCtxs
        | InfoRequest::FundingHistory { .. }
        | InfoRequest::PredictedFundings
        | InfoRequest::PerpDexLimits { .. }
        | InfoRequest::PerpDexStatus { .. }
        | InfoRequest::MaxMarketOrderNtls
        | InfoRequest::VaultSummaries
        | InfoRequest::TokenDetails { .. }
        | InfoRequest::PerpDeployAuctionStatus
        | InfoRequest::SpotPairDeployAuctionStatus
        | InfoRequest::SpotDeployState { .. }
        | InfoRequest::OutcomeMeta
        | InfoRequest::AllBorrowLendReserveStates
        | InfoRequest::BorrowLendReserveState { .. }
        | InfoRequest::LeadingVaults { .. }
        | InfoRequest::VaultDetails { .. } => pass_through(&state, &body).await,
        InfoRequest::UserFills { user, .. } => user_fills(&state, body, user).await,
        InfoRequest::UserFunding {
            user,
            start_time,
            end_time,
        } => user_funding(&state, body, user, start_time, end_time).await,
        InfoRequest::UserNonFundingLedgerUpdates {
            user,
            start_time,
            end_time,
        } => ledger_updates(&state, body, user, (start_time, end_time)).await,
        InfoRequest::MaxBuilderFee { user, builder } => max_fee(&state, body, user, builder).await,
        InfoRequest::PreTransferCheck { user, source } => pre_transfer_check(&state, user, source),
    }
}

/// The real API's answer for a `dex` it does not know, and for `ALL_DEXS` on
/// the types that do not take it: HTTP 500 with the body `null` (measured on
/// `meta`, `metaAndAssetCtxs`, `clearinghouseState`, `openOrders`,
/// `frontendOpenOrders`, `perpsAtOpenInterestCap`).
fn unknown_dex() -> Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(header::CONTENT_TYPE, diorama_anvil::JSON_CONTENT_TYPE)],
        "null",
    )
        .into_response()
}

/// The dex scope for an **account-scoped** read.
///
/// [`dex_scope`] answers "may this request be served from the sim's book", which
/// is the right question for market data but the wrong one for an account. A
/// dex `perpDexs` **advertises** but the sim carries no book for is a dex the
/// venue knows: the account holds no positions there and the real venue answers
/// an empty state. Answering [`unknown_dex`] instead refused every unified
/// account read — the client enumerates every advertised dex to prove it saw no
/// unseen book — and with it the venue-term projection behind the HF scan
/// (measured 2026-11-21: six account feeds refused, four Active books blind, the
/// gateway degraded). The empty scope produces exactly that empty state: no
/// position matches, no resting order matches.
fn account_scope(feed: &MarketFeed, dex: &str, allow_all: bool) -> Option<DexScope> {
    dex_scope(feed, dex, allow_all)
        .or_else(|| feed.advertises_dex(dex).then(|| DexScope::One(dex.to_string())))
}

/// A plain 200 `null` (the real `allMids` answer for an unknown dex).
fn null_ok() -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, diorama_anvil::JSON_CONTENT_TYPE)],
        "null",
    )
        .into_response()
}

/// The dexes a request's `dex` selects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DexScope {
    /// One dex (`""` = the default dex).
    One(String),
    /// `ALL_DEXS`.
    All,
}

impl DexScope {
    /// Whether a coin belongs to the selected dexes.
    pub(crate) fn covers(&self, coin: &str) -> bool {
        match self {
            DexScope::One(dex) => dex_of_coin(coin) == dex,
            DexScope::All => true,
        }
    }
}

/// Resolve a `dex` argument: `None` is the default dex, `ALL_DEXS` selects
/// every dex only where `allow_all` (the types that take it), a listed name
/// selects itself, and anything else is unknown (`None`).
pub(crate) fn dex_scope(feed: &MarketFeed, dex: &str, allow_all: bool) -> Option<DexScope> {
    if dex == ALL_DEXS {
        return allow_all.then_some(DexScope::All);
    }
    (dex.is_empty() || feed.has_dex(dex)).then(|| DexScope::One(dex.to_string()))
}

/// `maxBuilderFee`: the maximum fee (tenths of a basis point) a simulated
/// account approved for `builder` through CoreWriter `approveBuilderFee`, as a
/// bare JSON integer (0 when never approved — measured for an untouched
/// account too).
async fn max_fee(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    builder: Address,
) -> Result<Response> {
    served(
        state,
        user,
        |account| {
            let max = account
                .builder_approvals
                .get(&builder)
                .copied()
                .unwrap_or(0);
            Ok(Json(max).into_response())
        },
        || Json(0u64).into_response(),
    )
    .await
}

/// The most `userFills` serves (the venue's own page: the newest 2000).
const USER_FILLS_PAGE: usize = 2_000;

/// `userFills`: a simulated account's fills, newest first (the venue's
/// order); `[]` for an untouched one (measured).
async fn user_fills(state: &ApiState, _body: Bytes, user: Address) -> Result<Response> {
    match state.sim.user_fills(user) {
        Some(mut fills) => {
            fills.reverse();
            fills.truncate(USER_FILLS_PAGE);
            Ok(Json(fills).into_response())
        }
        None => Ok(Json(serde_json::Value::Array(Vec::new())).into_response()),
    }
}

/// `userFunding`: a simulated account's funding payments from `startTime`
/// (to `endTime` when given), oldest first, each wrapped as the venue's ledger
/// update; `[]` for an untouched account (measured).
async fn user_funding(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    start_time: u64,
    end_time: Option<u64>,
) -> Result<Response> {
    let Some(fundings) = state.sim.user_fundings(user, start_time) else {
        return Ok(Json(serde_json::Value::Array(Vec::new())).into_response());
    };
    let rows: Vec<serde_json::Value> = fundings
        .into_iter()
        .filter(|f| end_time.is_none_or(|end| f.time <= end))
        .map(|f| {
            serde_json::json!({
                "time": f.time,
                "hash": ZERO_HASH,
                "delta": {
                    "type": "funding",
                    "coin": f.coin,
                    "usdc": crate::wire::decimal_nano::text(&f.usdc),
                    "szi": crate::wire::decimal_nano::text(&f.szi),
                    "fundingRate": crate::wire::decimal_nano::text(&f.funding_rate),
                    "nSamples": f.n_samples,
                },
            })
        })
        .collect();
    Ok(Json(rows).into_response())
}

/// `userNonFundingLedgerUpdates`: a simulated account's transfer rows
/// (`spotTransfer`, `send`, `accountClassTransfer`, `accountActivationGas`),
/// oldest first, each `{time, hash, delta}`; `[]` for an untouched account
/// (measured).
async fn ledger_updates(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    window: (u64, Option<u64>),
) -> Result<Response> {
    match state.sim.ledger_updates(user, window) {
        Some(rows) => Ok(Json(rows).into_response()),
        None => Ok(Json(serde_json::Value::Array(Vec::new())).into_response()),
    }
}

/// The hash the venue stamps on funding ledger rows (they have no transaction).
const ZERO_HASH: &str = "0x0000000000000000000000000000000000000000000000000000000000000000";

/// The real API's answer to a request it cannot deserialize (an unknown
/// `type`, a missing field): HTTP 422, plain text.
/// The neutral address the venue is asked about for a simulated account's
/// figures the sim holds no ledger for (fee tier, rate limit, referral): a
/// fresh account with no volume, which is what a sim account is.
const NEUTRAL_USER: &str = "0x0000000000000000000000000000000000000001";

/// The types the sim has no typed route for. The venue serves them, so the
/// sim must too (a 422 for a type the venue knows would read as the sim being
/// broken): the venue's market-wide ones are forwarded; `userFillsByTime` and
/// `historicalOrders` are the account's own ledgers; the rest of the
/// account-scoped ones answer for a simulated account like a fresh venue
/// account (empty lists, or the venue's own answer for a neutral account) and
/// are forwarded for any other user. A type the venue does not know is its 422.
#[allow(clippy::too_many_lines)] // one table of account-scoped info types
async fn unrouted(state: &ApiState, body: Bytes) -> Result<Response> {
    let Ok(request) = serde_json::from_slice::<serde_json::Value>(&body) else {
        return Ok(deserialize_failure());
    };
    let kind = request
        .get("type")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    let user = request
        .get("user")
        .and_then(serde_json::Value::as_str)
        .and_then(|u| u.parse::<Address>().ok());
    match (kind, user) {
        ("recentTrades" | "validatorSummaries", _) => pass_through(state, &body).await,
        ("userFillsByTime", Some(user)) => {
            let Some(start) = request.get("startTime").and_then(serde_json::Value::as_u64) else {
                return Ok(deserialize_failure());
            };
            let end = request.get("endTime").and_then(serde_json::Value::as_u64);
            match state.sim.user_fills(user) {
                Some(fills) => Ok(Json(
                    fills
                        .into_iter()
                        .filter(|f| f.time >= start && end.is_none_or(|e| f.time <= e))
                        .take(USER_FILLS_PAGE)
                        .collect::<Vec<_>>(),
                )
                .into_response()),
                None => Ok(Json(serde_json::Value::Array(Vec::new())).into_response()),
            }
        }
        ("historicalOrders", Some(user)) => historical_orders(state, &body, user).await,
        (
            "userRole"
            | "subAccounts"
            | "userVaultEquities"
            | "delegations"
            | "twapHistory"
            | "userTwapSliceFills"
            | "extraAgents"
            | "isVip"
            | "userToMultiSigSigners"
            | "userFees"
            | "userRateLimit"
            | "referral"
            | "legalCheck"
            | "delegatorSummary",
            Some(user),
        ) => fresh_account_read(state, &body, kind, user, &request).await,
        // A simulated account keeps no value/PnL history: the old answer
        // forwarded the request to the real venue with a neutral user, so the
        // account read **another account's** series (measured 2026-11-22: a dealt
        // account with a 448 USDC book saw `day` 17.92 and `perpDay` a flat 0.1).
        // A wrong number is worse than a refusal; the fills are the ledger.
        ("portfolio", Some(user)) => portfolio(state, &body, user).await,
        _ => Ok(deserialize_failure()),
    }
}

/// `portfolio`: the venue's account-value/PnL history. The sim prices every
/// read from live state and keeps no history, so for a simulated account it
/// refuses by name instead of forwarding the read to the real venue with a
/// neutral user (that served a stranger's balances and PnL). A real account's
/// read still passes through.
async fn portfolio(state: &ApiState, body: &Bytes, user: Address) -> Result<Response> {
    if state.sim.account(user)?.is_none() {
        return pass_through(state, body).await;
    }
    Ok((
        StatusCode::UNPROCESSABLE_ENTITY,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "venue-sim: portfolio history is not tracked for a simulated account (the sim prices every read \
         from live state); the account's fills and their closedPnl are in userFills",
    )
        .into_response())
}

/// An account-scoped read the sim holds no ledger for: a simulated account is
/// a fresh venue account.
async fn fresh_account_read(
    state: &ApiState,
    body: &Bytes,
    kind: &str,
    user: Address,
    request: &serde_json::Value,
) -> Result<Response> {
    if state.sim.account(user)?.is_none() {
        return pass_through(state, body).await;
    }
    let fixed = match kind {
        "userRole" => Some(serde_json::json!({"role": "user"})),
        "subAccounts" | "userToMultiSigSigners" => Some(serde_json::Value::Null),
        "isVip" => Some(serde_json::json!(false)),
        "userVaultEquities" | "delegations" | "twapHistory" | "userTwapSliceFills" => Some(serde_json::json!([])),
        // The account's own registered API wallets (CoreWriter action 9 and the
        // `approveAgent` lane): the venue-side half of the agent-key registration, and
        // the read-back the registration follow-up verifies. A fixed `[]` made a live
        // book's key unverifiable — the sim held the agent (it recovered its
        // signatures) while every `extraAgents` read answered empty (measured
        // 2026-11-23). `validUntil: 0` reads as "no expiry": the CoreWriter
        // registration carries none.
        "extraAgents" => Some(serde_json::json!(state
            .sim
            .agents_of(user)
            .into_iter()
            .map(|(wallet, name)| serde_json::json!({
                "address": format!("{wallet:#x}"),
                "name": name,
                "validUntil": 0u64,
            }))
            .collect::<Vec<_>>())),
        _ => None,
    };
    if let Some(answer) = fixed {
        return Ok(Json(answer).into_response());
    }
    let mut neutral = request.clone();
    neutral["user"] = serde_json::Value::String(NEUTRAL_USER.to_string());
    pass_through(state, &Bytes::from(neutral.to_string())).await
}

/// `historicalOrders`: the account's open orders and its terminal history,
/// newest first (by status time), at most a page.
async fn historical_orders(state: &ApiState, _body: &Bytes, user: Address) -> Result<Response> {
    if state.sim.account(user)?.is_none() {
        return Ok(Json(serde_json::Value::Array(Vec::new())).into_response());
    }
    let (resting, terminal) = state.sim.order_history(user)?;
    let mut rows: Vec<StatusOrder> = resting
        .iter()
        .map(|r| StatusOrder {
            order: status_inner(r, dtext(&r.sz)),
            status: "open",
            status_timestamp: r.placed_ms,
        })
        .chain(terminal.iter().map(|t| StatusOrder {
            order: status_inner(&t.order, dtext(&t.order.sz)),
            status: terminal_status_label(t.status),
            status_timestamp: t.status_ms,
        }))
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.status_timestamp));
    rows.truncate(USER_FILLS_PAGE);
    Ok(Json(rows).into_response())
}

fn deserialize_failure() -> Response {
    (
        StatusCode::UNPROCESSABLE_ENTITY,
        [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
        "Failed to deserialize the JSON body into the target type",
    )
        .into_response()
}

/// `preTransferCheck`: `user` is the destination, `source` the sender. The
/// shape is the real venue's. The sim answers from its own state: `userExists`
/// is whether the destination exists on the sim, `userHasSentTx` whether it
/// exists and has paid its activation (it made its first outbound transfer, or
/// was funded by a seed or `deal`), and `fee` is the 1 USDC activation the
/// *source* would pay on this transfer (Circle's rule: charged once, on an
/// account's first outbound action) or `0.0`. The real venue answers
/// `fee: "1.0"` for a destination it has never seen; the sim does not tie the
/// fee to the destination.
fn pre_transfer_check(state: &ApiState, user: Address, source: Address) -> Result<Response> {
    let check = state.sim.pre_transfer(user, source)?;
    let fee = if check.source_owes {
        crate::sim::fees::ACTIVATION_FEE
    } else {
        rust_decimal::Decimal::ZERO
    };
    Ok(Json(serde_json::json!({
        "isSanctioned": false,
        "userExists": check.destination_exists,
        "fee": crate::sim::fees::real_text(fee),
        "userHasSentTx": check.destination_has_sent,
    }))
    .into_response())
}

/// `clearinghouseState`: the sim's one-dex clearinghouse for a touched
/// account, the venue's verbatim otherwise. A dex the venue does not list (and
/// `ALL_DEXS`, which this type does not take) is the venue's 500 `null`.
/// `clearinghouseState`: the sim's for an account it has touched; the venue's
/// empty shape for an untouched one (this mirror's own truth: the sim holds no
/// Core state for it — the same shape the live venue answers for an address it
/// has never seen, and the same one the WS lane serves).
async fn clearinghouse(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    dex: Option<String>,
) -> Result<Response> {
    let name = dex.as_deref().unwrap_or("");
    let Some(DexScope::One(name)) = account_scope(&state.feed, name, false) else {
        return Ok(unknown_dex());
    };
    match dex_clearinghouse_of(state, user, &name)? {
        Some(served) => Ok(Json(served).into_response()),
        None => Ok(Json(empty_clearinghouse(Sim::served_time(crate::now_ms()))).into_response()),
    }
}

/// The venue's empty `clearinghouseState`: zero summaries, no positions, the
/// served clock. This is the shape the live venue returns for an untouched
/// address — not a fabricated position, and not a refusal.
pub(crate) fn empty_clearinghouse(time: u64) -> crate::wire::ClearinghouseState {
    let zero = crate::wire::MarginSummary {
        account_value: Decimal::ZERO,
        total_ntl_pos: Decimal::ZERO,
        total_raw_usd: Decimal::ZERO,
        total_margin_used: Decimal::ZERO,
    };
    crate::wire::ClearinghouseState {
        margin_summary: zero.clone(),
        cross_margin_summary: zero,
        cross_maintenance_margin_used: Decimal::ZERO,
        withdrawable: Decimal::ZERO,
        asset_positions: Vec::new(),
        time,
        control_owned: false,
    }
}

/// The venue's empty `spotClearinghouseState` (an address with no spot
/// balances): the shape both the live venue and the WS lane answer.
pub(crate) fn empty_spot_state() -> crate::wire::SpotClearinghouseState {
    crate::wire::SpotClearinghouseState {
        balances: Vec::new(),
        token_to_available_after_maintenance: Vec::new(),
    }
}

/// `spotClearinghouseState`: the unified reconciliation
/// (`available + maintenance == balance`), or the venue's empty shape.
async fn spot_state(state: &ApiState, _body: Bytes, user: Address) -> Result<Response> {
    // Pure observation; the 1 Hz tick owns accrual and liquidation.
    served(
        state,
        user,
        |account| {
            Ok(Json(crate::wire::SpotClearinghouseState {
                balances: account::served_spot_balances(account, &state.feed)?,
                token_to_available_after_maintenance: account::available_after_maintenance(
                    account,
                    &state.feed,
                )?,
            })
            .into_response())
        },
        || Json(empty_spot_state()).into_response(),
    )
    .await
}

/// `userAbstraction`: the account's parseable mode (`default` for an account
/// the sim has never touched, as the venue answers).
async fn abstraction(state: &ApiState, _body: Bytes, user: Address) -> Result<Response> {
    served(
        state,
        user,
        |account| Ok(Json(account::mode_of(account)).into_response()),
        || Json(crate::wire::UserAbstraction::default()).into_response(),
    )
    .await
}

/// One `openOrders` row (the docs' shape: coin, limitPx, oid, side, sz,
/// timestamp; a resting order the devnet's book holds).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct OpenOrder {
    pub coin: String,
    pub limit_px: String,
    pub oid: u64,
    /// "A" (ask) or "B" (bid) — the venue's own letters.
    pub side: &'static str,
    pub sz: String,
    pub timestamp: u64,
    pub orig_sz: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloid: Option<alloy_primitives::B128>,
}

/// One `frontendOpenOrders` row (the docs' fuller shape).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FrontendOpenOrder {
    pub coin: String,
    pub is_position_tpsl: bool,
    pub is_trigger: bool,
    pub limit_px: String,
    pub oid: u64,
    pub order_type: &'static str,
    pub orig_sz: String,
    pub reduce_only: bool,
    pub side: &'static str,
    pub sz: String,
    pub timestamp: u64,
    /// "N/A" for a plain order, "Triggered"/"Stop …" for triggers (the
    /// venue's own vocabulary; ours names the condition).
    pub trigger_condition: String,
    pub trigger_px: String,
    /// TP/SL children (the sim never creates them; the shape is the venue's).
    pub children: Vec<ChildOrder>,
    /// `null` for a trigger order, the limit's time in force otherwise.
    pub tif: Option<&'static str>,
    pub cloid: Option<alloy_primitives::B128>,
}

/// A decimal in the venue's text (see [`crate::wire::decimal_nano::text`]).
pub(crate) fn dtext(value: &rust_decimal::Decimal) -> String {
    crate::wire::decimal_nano::text(value)
}

pub(crate) fn side_letter(side: crate::sim::order::Side) -> &'static str {
    match side {
        crate::sim::order::Side::Buy => "B",
        crate::sim::order::Side::Sell => "A",
    }
}

fn trigger_condition(order: &crate::sim::order::RestingOrder) -> String {
    use crate::sim::order::{Side, Tpsl};
    match &order.trigger {
        None => "N/A".into(),
        Some(t) => {
            // The venue prints the **firing direction**: "Price above X" when
            // the trigger fires on a rise, "Price below X" on a fall. That is
            // exactly `fire_triggers`' rule, per side and tpsl.
            let above = matches!(
                (order.side, t.tpsl),
                (Side::Sell, Tpsl::Tp) | (Side::Buy, Tpsl::Sl)
            );
            let arrow = if above { "above" } else { "below" };
            // The venue prints the trigger price without a forced `.0` (a whole
            // price is `60780`, not `60780.0`; a fractional one keeps its
            // decimals), unlike `triggerPx` which keeps the point.
            format!("Price {arrow} {}", t.trigger_px.normalize())
        }
    }
}

/// The account's resting orders in the selected dexes, newest first (the
/// venue's order: the sampled lists run from the latest oid down).
pub(crate) fn resting_in(
    state: &ApiState,
    user: Address,
    scope: &DexScope,
) -> Result<Vec<crate::sim::order::RestingOrder>> {
    let mut rows: Vec<_> = state
        .sim
        .resting_orders(Some(user))?
        .into_iter()
        .filter(|r| scope.covers(&r.coin))
        .collect();
    rows.sort_by_key(|r| std::cmp::Reverse(r.oid));
    Ok(rows)
}

/// `openOrders`: the devnet's resting book for a touched account (the venue's
/// own row shape), per dex or `ALL_DEXS`; `[]` for an untouched account; an
/// unlisted dex is the venue's 500 `null`.
async fn open_orders(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    dex: Option<String>,
) -> Result<Response> {
    let Some(scope) = account_scope(&state.feed, dex.as_deref().unwrap_or(""), true) else {
        return Ok(unknown_dex());
    };
    served(
        state,
        user,
        |_| {
            let rows: Vec<OpenOrder> = resting_in(state, user, &scope)?
                .into_iter()
                .map(|r| OpenOrder {
                    coin: r.coin.clone(),
                    limit_px: dtext(&r.px),
                    oid: r.oid,
                    side: side_letter(r.side),
                    sz: dtext(&r.sz),
                    timestamp: r.placed_ms,
                    orig_sz: dtext(&r.orig_sz),
                    cloid: r.cloid,
                })
                .collect();
            Ok(Json(rows).into_response())
        },
        || Json(Vec::<OpenOrder>::new()).into_response(),
    )
    .await
}

/// `frontendOpenOrders`: the same rows with the frontend's extra fields.
async fn frontend_open_orders(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    dex: Option<String>,
) -> Result<Response> {
    let Some(scope) = account_scope(&state.feed, dex.as_deref().unwrap_or(""), true) else {
        return Ok(unknown_dex());
    };
    served(
        state,
        user,
        |_| {
            let rows: Vec<FrontendOpenOrder> = resting_in(state, user, &scope)?
                .iter()
                .map(frontend_row)
                .collect();
            Ok(Json(rows).into_response())
        },
        || Json(Vec::<FrontendOpenOrder>::new()).into_response(),
    )
    .await
}

/// One order's status row inside `orderStatus` (the docs' `order` object).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusOrderInner {
    pub coin: String,
    pub side: &'static str,
    pub limit_px: String,
    pub sz: String,
    pub oid: u64,
    pub timestamp: u64,
    pub trigger_condition: String,
    pub is_trigger: bool,
    pub trigger_px: String,
    /// TP/SL children (the devnet never creates them; the shape is the docs').
    pub children: Vec<ChildOrder>,
    pub is_position_tpsl: bool,
    pub reduce_only: bool,
    pub order_type: &'static str,
    pub orig_sz: String,
    pub tif: &'static str,
    pub cloid: Option<alloy_primitives::B128>,
}

/// A TP/SL child (docs' `children` element shape).
#[derive(Debug, serde::Serialize)]
pub(crate) struct ChildOrder {
    pub order: StatusOrderInner,
    pub r#type: &'static str,
}

/// The `orderStatus` wrapper (docs: `{order, status, statusTimestamp}`).
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StatusOrder {
    pub order: StatusOrderInner,
    pub status: &'static str,
    pub status_timestamp: u64,
}

/// The `orderStatus` response: the docs' two shapes.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub(crate) enum OrderStatusResponse {
    /// Boxed: the order row dwarfs the unknown marker (clippy's large-variant
    /// rule; the enum rides every orderStatus response).
    Order {
        order: Box<StatusOrder>,
    },
    UnknownOid,
}

fn tif_name(tif: crate::sim::order::Tif) -> &'static str {
    match tif {
        crate::sim::order::Tif::Ioc => "Ioc",
        crate::sim::order::Tif::Gtc => "Gtc",
        crate::sim::order::Tif::Alo => "Alo",
    }
}

/// One resting order's frontend-row fields: the single mapping the two served
/// shapes share (`frontendOpenOrders` uses it whole; `orderStatus` extends it
/// with its own fields).
pub(crate) fn frontend_row(r: &crate::sim::order::RestingOrder) -> FrontendOpenOrder {
    FrontendOpenOrder {
        coin: r.coin.clone(),
        is_position_tpsl: false,
        is_trigger: r.trigger.is_some(),
        limit_px: dtext(&r.px),
        oid: r.oid,
        order_type: order_type(r),
        orig_sz: dtext(&r.orig_sz),
        reduce_only: matches!(r.reduce, crate::sim::order::Reduce::Only),
        side: side_letter(r.side),
        sz: dtext(&r.sz),
        timestamp: r.placed_ms,
        trigger_condition: trigger_condition(r),
        trigger_px: r
            .trigger
            .map(|t| dtext(&t.trigger_px))
            .unwrap_or_else(|| "0.0".into()),
        children: Vec::new(),
        tif: if r.trigger.is_some() {
            None
        } else {
            Some(tif_name(r.tif))
        },
        cloid: r.cloid,
    }
}

/// The status row: the frontend row's fields (one mapping for both shapes)
/// plus the status-only extras.
fn status_from_frontend(
    front: FrontendOpenOrder,
    sz: String,
    tif: &'static str,
    cloid: Option<alloy_primitives::B128>,
) -> StatusOrderInner {
    StatusOrderInner {
        coin: front.coin,
        side: front.side,
        limit_px: front.limit_px,
        sz,
        oid: front.oid,
        timestamp: front.timestamp,
        trigger_condition: front.trigger_condition,
        is_trigger: front.is_trigger,
        trigger_px: front.trigger_px,
        children: Vec::new(),
        is_position_tpsl: front.is_position_tpsl,
        reduce_only: front.reduce_only,
        order_type: front.order_type,
        orig_sz: front.orig_sz,
        tif,
        cloid,
    }
}

fn status_inner(r: &crate::sim::order::RestingOrder, sz: String) -> StatusOrderInner {
    status_from_frontend(frontend_row(r), sz, tif_name(r.tif), r.cloid)
}

/// The terminal status label (the docs' orderStatus strings).
pub(crate) fn terminal_status_label(status: crate::sim::order::TerminalStatus) -> &'static str {
    match status {
        crate::sim::order::TerminalStatus::Filled => "filled",
        crate::sim::order::TerminalStatus::Canceled => "canceled",
        crate::sim::order::TerminalStatus::MarginCanceled => "marginCanceled",
        crate::sim::order::TerminalStatus::Triggered => "triggered",
    }
}

/// `orderStatus`: open from the book, terminal from the history, else the
/// docs' `unknownOid`.
async fn order_status(
    state: &ApiState,
    _body: Bytes,
    user: Address,
    oid: crate::wire::OidOrCloid,
) -> Result<Response> {
    if state.sim.account(user)?.is_none() {
        // The venue's answer for an oid no account of its holds (measured).
        return Ok(Json(serde_json::json!({"status": "unknownOid"})).into_response());
    }
    let found = match oid {
        crate::wire::OidOrCloid::Oid(o) => match state.sim.resting_by_oid(user, o)? {
            Some(r) => Some((status_inner(&r, dtext(&r.sz)), "open", r.placed_ms)),
            None => state.sim.terminal_by_oid(user, o)?.map(|t| {
                (
                    status_inner(&t.order, dtext(&t.order.sz)),
                    terminal_status_label(t.status),
                    t.status_ms,
                )
            }),
        },
        crate::wire::OidOrCloid::Cloid(c) => match state.sim.resting_by_cloid(user, c)? {
            Some(r) => Some((status_inner(&r, dtext(&r.sz)), "open", r.placed_ms)),
            None => state.sim.terminal_by_cloid(user, c)?.map(|t| {
                (
                    status_inner(&t.order, dtext(&t.order.sz)),
                    terminal_status_label(t.status),
                    t.status_ms,
                )
            }),
        },
    };
    Ok(match found {
        Some((order, status, status_timestamp)) => Json(OrderStatusResponse::Order {
            order: Box::new(StatusOrder {
                order,
                status,
                status_timestamp,
            }),
        })
        .into_response(),
        None => Json(OrderStatusResponse::UnknownOid).into_response(),
    })
}

/// `activeAssetData`: the sim's derived row, or the venue's verbatim.
async fn active_asset(
    state: &ApiState,
    body: Bytes,
    user: Address,
    coin: String,
) -> Result<Response> {
    // A coin no dex lists is the venue's 500 `null` (on a builder coin as on
    // a default one), whoever asks.
    if state.feed.meta_for_coin(&coin).is_none() {
        return Ok(unknown_dex());
    }
    simulated(state, &body, user, |account| {
        Ok(Json(active_asset_data(state, user, account, &coin)?).into_response())
    })
    .await
}

/// The metadata of a dex the venue **advertises** but this mirror carries no
/// book for: an empty universe.
///
/// The mirror relays the venue's full `perpDexs` list (the order encodes the
/// HIP-3 asset index) while carrying metadata for the configured dexes only.
/// A consumer enumerates every advertised dex; a dex the venue knows and this
/// mirror does not carry has no markets here, which is an empty universe — not
/// the unknown-dex 500. Same rule as [`account_scope`], which closed the
/// account-side half of this (measured 2026-11-21: `flx`/`vntl`/… advertised,
/// no metadata, the risk-engine pin-poll and indexer reads failing on a 500).
fn empty_meta() -> Meta {
    Meta {
        universe: Vec::new(),
        margin_tables: Vec::new(),
        collateral_token: 0,
    }
}

/// `meta`: one dex's cached metadata (`""` or no `dex` = the default dex). A
/// dex the venue does not list, and `ALL_DEXS`, are the venue's 500 `null`; a
/// listed dex this mirror carries no book for is [`empty_meta`], and a listed
/// dex whose metadata has not landed yet is warming.
fn meta(dex: &Option<String>, state: &ApiState) -> Result<Response> {
    match dex.as_deref().unwrap_or("") {
        "" => Ok(Json(state.feed.meta().ok_or(Error::Warming)?).into_response()),
        name => Ok(match state.feed.meta_of(name) {
            Some(meta) => Json(meta).into_response(),
            None if state.feed.advertises_dex(name) => Json(empty_meta()).into_response(),
            None => unknown_dex(),
        }),
    }
}

/// `allPerpMetas`: one metadata entry per perp dex, in `perpDexs` order.
fn all_perp_metas(state: &ApiState) -> Result<Response> {
    let metas = state.feed.metas();
    if metas.is_empty() {
        return Err(Error::Warming);
    }
    Ok(Json(metas).into_response())
}

/// `metaAndAssetCtxs`: one dex's cached metadata and its coins' contexts, the
/// two lists the same length (the venue's positional contract; a dex whose
/// contexts have not all landed is warming, never a short list).
fn meta_and_ctxs(dex: &Option<String>, state: &ApiState) -> Result<Response> {
    let name = dex.as_deref().unwrap_or("");
    let served = if name.is_empty() {
        state.feed.meta_and_ctxs()
    } else {
        state.feed.dex_meta_and_ctxs(name)
    };
    // Same triage as [`meta`]: listed-but-unmirrored is an empty pair, a
    // mirrored dex whose metadata or contexts have not landed is warming, and
    // only a name the venue does not list is the unknown-dex 500.
    if !name.is_empty() && served.is_none() {
        return Ok(if state.feed.advertises_dex(name) {
            Json(MetaAndAssetCtxs(empty_meta(), Vec::new())).into_response()
        } else {
            unknown_dex()
        });
    }
    let MetaAndAssetCtxs(meta, ctxs) = served.ok_or(Error::Warming)?;
    if ctxs.len() != meta.universe.len() {
        return Err(Error::Warming);
    }
    Ok(Json(MetaAndAssetCtxs(meta, ctxs)).into_response())
}

/// `allMids`: a dex's own keys (the default dex's also carry the spot `@N` and
/// outcome `#N` keys), or every dex's at once for `ALL_DEXS`. An unlisted dex
/// is the venue's 200 `null`.
fn all_mids(dex: &Option<String>, state: &ApiState) -> Response {
    let Some(scope) = dex_scope(&state.feed, dex.as_deref().unwrap_or(""), true) else {
        return null_ok();
    };
    Json(mids_in(&state.feed, &scope)).into_response()
}

/// The `allMids` map of the selected dexes: one dex's own keys (the default
/// dex's also carry the spot `@N` and outcome `#N` keys), or every dex's at
/// once.
pub(crate) fn mids_in(feed: &MarketFeed, scope: &DexScope) -> crate::wire::AllMids {
    match scope {
        DexScope::One(name) => feed.all_mids_of(name),
        DexScope::All => crate::wire::AllMids(
            feed.dex_collateral_tokens()
                .into_iter()
                .map(|(name, _)| name)
                .chain(std::iter::once(String::new()))
                .flat_map(|name| feed.all_mids_of(&name).0)
                .collect(),
        ),
    }
}

/// `perpDexs`: `null` for the default dex, then the venue's own record of each
/// builder dex, in the upstream order (the order the HIP-3 asset namespace
/// encodes).
fn perp_dexs(state: &ApiState) -> Result<Response> {
    let dexs = state.feed.perp_dexs().ok_or(Error::Warming)?;
    if dexs.is_empty() {
        return Err(Error::Warming);
    }
    Ok(Json(dexs).into_response())
}

/// `perpsAtOpenInterestCap`: one dex's coins at their cap. An unlisted dex,
/// and `ALL_DEXS`, are the venue's 500 `null`.
fn open_interest_caps(dex: &Option<String>, state: &ApiState) -> Result<Response> {
    let Some(DexScope::One(name)) = dex_scope(&state.feed, dex.as_deref().unwrap_or(""), false)
    else {
        return Ok(unknown_dex());
    };
    let caps = state
        .feed
        .open_interest_caps_of(&name)
        .ok_or(Error::Warming)?;
    Ok(Json(caps).into_response())
}

/// `l2Book`: the cached, relayed or scripted book for one coin, aggregated per the
/// request's parameters (docs: `nSigFigs ∈ {2,3,4,5}`, `mantissa ∈ {1,2,5}`
/// only with `nSigFigs = 5`). A parameter outside the documented set is a
/// named 400 — never silently ignored.
/// The wire's `l2Book.time`: the served clock, never older than the book's
/// last change. Measured on the live venue (2026-11-21): `l2Book.time`
/// advances while the levels are identical (an 8 s gap, same level hash), so
/// the stamp is the *response's* freshness, not the last change — a thin book
/// whose levels have not moved for minutes must not read as a stalled feed at
/// the wire (the report's `xyz:ANT`/`para:SMH` staleness). The mirror's true
/// book age stays where it belongs: `/metrics` and the health gate.
pub(crate) fn wire_book_time(book_time: u64, now_ms: u64) -> u64 {
    book_time.max(Sim::served_time(now_ms))
}

async fn l2_book(
    coin: &str,
    (n_sig_figs, mantissa): (Option<u8>, Option<u8>),
    state: &ApiState,
    body: &Bytes,
) -> Result<Response> {
    book_params_ok(n_sig_figs, mantissa)?;
    // An aggregated book is the venue's own, built from its whole depth (twenty
    // aggregated levels a side); the sim holds twenty raw levels, which would
    // merge into one or two. A coin the scenario owns the book of is the sim's.
    // A spot pair is a book like a perp's for this purpose: the venue's
    // aggregated answer comes from its whole depth, not the sim's twenty raw
    // levels. Only a scenario-owned book is the sim's own.
    if n_sig_figs.is_some() && state.feed.is_listed(coin) && !state.feed.scripted_book(coin) {
        return pass_through(state, body).await;
    }
    // Every coin a dex lists (default or builder) is a market: its book is
    // the relayed live one (the read keeps the coin's stream wanted), fetched
    // once from the venue only when none has landed yet.
    let book = state.feed.ensure_book(coin).await;
    let Some(book) = book else {
        // The venue's own absence shape (measured live: `l2Book` for an
        // unknown coin answers HTTP 500 `null`, builder dexes included). A
        // coin the venue lists with no book yet is a different fault: the
        // plane is warming (503).
        return if state.feed.is_listed(coin) {
            Err(Error::Warming)
        } else {
            Ok(unknown_dex())
        };
    };
    // The sim's resting makers are participants: their orders join the book
    // before the aggregation (see `with_resting`).
    let mut book = with_resting(book, &state.sim.resting_book(coin));
    book.time = wire_book_time(book.time, crate::now_ms());
    Ok(Json(aggregate_book(book, n_sig_figs, mantissa.unwrap_or(1))).into_response())
}

/// The documented parameter set, refused by name otherwise.
pub(crate) fn book_params_ok(n_sig_figs: Option<u8>, mantissa: Option<u8>) -> Result<()> {
    if let Some(n) = n_sig_figs {
        if !(2..=5).contains(&n) {
            return Err(Error::bad_request(format!(
                "nSigFigs {n} is not in {{2,3,4,5}}"
            )));
        }
    }
    match (n_sig_figs, mantissa) {
        (None, Some(_)) => Err(Error::bad_request("mantissa requires nSigFigs = 5 (docs)")),
        (Some(5), Some(m)) if !matches!(m, 1 | 2 | 5) => Err(Error::bad_request(format!(
            "mantissa {m} is not in {{1,2,5}}"
        ))),
        (Some(n), Some(_)) if n != 5 => {
            Err(Error::bad_request("mantissa requires nSigFigs = 5 (docs)"))
        }
        _ => Ok(()),
    }
}

/// The served book gains the sim's own resting orders: the real venue's
/// `l2Book` shows every participant's resting liquidity, and the sim's
/// makers are participants. Each order's remaining size joins its price
/// level (a level the live book doesn't have is created; a live level grows,
/// its order count too — one order each). Composition order matters: this
/// runs *after* `feed.book` (which already subtracted the order lane's
/// consumed levels) and *before* the aggregation, so a resting order inside
/// an aggregated tick shows up in the tick it belongs to, exactly as the
/// venue's aggregation does.
pub(crate) fn with_resting(
    mut book: crate::wire::L2Book,
    resting: &[(crate::sim::order::Side, rust_decimal::Decimal, rust_decimal::Decimal)],
) -> crate::wire::L2Book {
    use crate::sim::order::Side;
    for (side, px, sz) in resting {
        let levels = &mut book.levels[match side {
            Side::Buy => 0,
            Side::Sell => 1,
        }];
        match levels.iter_mut().find(|l| l.px == *px) {
            Some(level) => {
                level.sz = level.sz.saturating_add(*sz);
                level.n = level.n.saturating_add(1);
            }
            None => levels.push(crate::wire::Level {
                px: *px,
                sz: *sz,
                n: 1,
            }),
        }
    }
    // Keep the book's own ordering invariant (bids descending, asks
    // ascending) after any inserted level.
    book.levels[0].sort_by_key(|l| std::cmp::Reverse(l.px));
    book.levels[1].sort_by_key(|l| l.px);
    // A narrowed spread only matters where the venue reports one (the
    // aggregated book): a raw book carries no `spread` field and must stay
    // that way (the parity harness: the sim sends `spread`, the venue does
    // not).
    if book.spread.is_some() {
        book.spread = match (book.levels[0].first(), book.levels[1].first()) {
            (Some(bid), Some(ask)) => Some(ask.px - bid.px),
            _ => None,
        };
    }
    book
}

/// The venue's aggregation: prices round to `n` significant figures (the tick
/// is `mantissa × 10^(integer digits − n)`), levels at the same rounded price
/// merge (sizes and counts sum, saturating — a merge never panics), and each
/// side keeps its order (bids descending, asks ascending).
pub(crate) fn aggregate_book(
    book: crate::wire::L2Book,
    n_sig_figs: Option<u8>,
    mantissa: u8,
) -> crate::wire::L2Book {
    let Some(n) = n_sig_figs else {
        return book;
    };
    // The venue's aggregated books carry the raw book's spread (best ask less
    // best bid, measured: `1.0` whatever the aggregation).
    let spread = match (book.levels[0].first(), book.levels[1].first()) {
        (Some(bid), Some(ask)) => Some(ask.px - bid.px),
        _ => None,
    };
    let mut out = book;
    out.spread = spread;
    for side in 0..2usize {
        let mut merged: std::collections::BTreeMap<Decimal, (Decimal, u64)> =
            std::collections::BTreeMap::new();
        for level in &out.levels[side] {
            let px = round_to_sig_figs(level.px, n, mantissa);
            let entry = merged.entry(px).or_insert((Decimal::ZERO, 0));
            entry.0 = entry.0.saturating_add(level.sz);
            entry.1 = entry.1.saturating_add(level.n);
        }
        let mut levels: Vec<crate::wire::Level> = merged
            .into_iter()
            .map(|(px, (sz, n))| crate::wire::Level { px, sz, n })
            .collect();
        if side == 0 {
            levels.reverse();
        }
        out.levels[side] = levels;
    }
    out
}

/// Round a price to `n` significant figures on a `mantissa`-scaled tick.
fn round_to_sig_figs(px: Decimal, n: u8, mantissa: u8) -> Decimal {
    if px <= Decimal::ZERO {
        return px;
    }
    let norm = px.normalize();
    let int_digits = norm.mantissa().unsigned_abs().ilog10() as i32 + 1 - norm.scale() as i32;
    let step_exp = int_digits - i32::from(n);
    // 10^step_exp by repeated multiply: exact for the magnitudes a book
    // carries; beyond them the price is served unrounded (a bounded,
    // documented degradation rather than a panic).
    let ten = Decimal::from(10u64);
    let mut step = Decimal::ONE;
    for _ in 0..step_exp.abs().min(28) {
        step = if step_exp >= 0 {
            step.saturating_mul(ten)
        } else {
            step.saturating_mul(Decimal::new(1, 1))
        };
    }
    let step = step.saturating_mul(Decimal::from(mantissa));
    if step.is_zero() {
        return px;
    }
    (px / step).round().saturating_mul(step)
}

/// The venue's implicit default table (id 1): the metadata never lists it,
/// but the real API serves it (measured live 2026-10-25:
/// `{"description":"","marginTiers":[{"lowerBound":"0.0","maxLeverage":1}]}`),
/// so the simulator must too.
pub(crate) fn default_margin_table() -> crate::wire::MarginTable {
    crate::wire::MarginTable {
        description: String::new(),
        margin_tiers: vec![crate::wire::MarginTier {
            lower_bound: Decimal::new(0, 1),
            max_leverage: 1,
        }],
    }
}

/// `marginTable`: one table by id, resolved across every dex's tables (the
/// ids are the dexes' own: a builder dex's table 30 sits in its meta), with
/// the venue's implicit default served for id 1. An id no dex lists is the
/// venue's 500 `null`.
fn margin_table(id: u32, state: &ApiState) -> Result<Response> {
    if id == 1 {
        return Ok(Json(default_margin_table()).into_response());
    }
    let metas = state.feed.metas();
    if metas.is_empty() {
        return Err(Error::Warming);
    }
    Ok(metas
        .iter()
        .flat_map(|meta| meta.margin_tables.iter())
        .find(|(tid, _)| *tid == id)
        .map_or_else(unknown_dex, |(_, table)| Json(table).into_response()))
}

/// `exchangeStatus`: the served clock.
fn exchange_status() -> Response {
    Json(ExchangeStatus {
        special_statuses: None,
        time: Sim::served_time(crate::now_ms()),
    })
    .into_response()
}

/// The default dex's served `clearinghouseState` for a touched account (the
/// control plane's read).
pub(crate) fn clearinghouse_of(
    state: &ApiState,
    address: Address,
) -> Result<Option<ClearinghouseState>> {
    dex_clearinghouse_of(state, address, "")
}

/// The served `clearinghouseState` of one dex for a touched account: accrual
/// *first*, then the read (the verifier caught the reverse order: the served
/// figures lagged one accrual window behind the stored state).
pub(crate) fn dex_clearinghouse_of(
    state: &ApiState,
    address: Address,
    dex: &str,
) -> Result<Option<ClearinghouseState>> {
    let now = crate::now_ms();
    let served_time = Sim::served_time(now);
    // A read is an observation, not a step: the 1 Hz account tick owns
    // funding/liquidation. Running the automaton here made a read of an
    // underwater account liquidate it, so two pollers could change the
    // state they were sent to observe.
    let Some(account) = state.sim.account(address)? else {
        return Ok(None);
    };
    // The served `time` is the **oldest live mark** the account is priced
    // from, not the read's clock. A stalled feed keeps its old mark; stamping
    // the read's clock made that stale mark look fresh and passed the
    // client's age gate. Scenario-owned coins are exempt (their stamp is the
    // scenario's present, not a market observation).
    let observation_time = account
        .positions
        .keys()
        .filter(|coin| dex_of_coin(coin) == dex)
        .filter(|coin| !state.feed.market_is_owned(coin))
        .filter_map(|coin| state.feed.last_ctx_at(coin))
        .min()
        .map_or(served_time, |oldest| served_time.min(oldest));
    let served = account::clearinghouse(&account, &state.feed, dex, observation_time)?;
    if !account::identity_holds(&served) {
        state
            .sim
            .metrics
            .identity_violations
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        tracing::error!(
            address = %address,
            "served clearinghouseState failed the identity re-check; the consumer's gate would refuse it"
        );
    }
    Ok(Some(served))
}

/// The per-user read's guard: a simulated account computes the answer; an
/// untouched one gets the venue's **measured empty shape** (`empty`).
///
/// The account plane is answered from the mirror's own truth. An account the
/// sim has never touched holds no Core state here, so its state *is* empty —
/// the same shape the live venue returns for an address it has never seen (and
/// the shape the WS lane serves). A live-venue round trip (the `pass_through`
/// below) answered the same JSON but cost 250–350 ms *and* a spot in the live
/// API's rate budget on every poll: the indexer polls each account every 5 s,
/// so the venue's latency became the swarm's, and a throttled live API turned
/// into venue-series gaps and refused HF checks. Types whose empty shape this
/// mirror does not model keep the verbatim passthrough ([`simulated`]).
async fn served(
    state: &ApiState,
    user: Address,
    compute: impl FnOnce(&crate::sim::account::Account) -> Result<Response>,
    empty: impl FnOnce() -> Response,
) -> Result<Response> {
    match state.sim.account(user)? {
        Some(account) => compute(&account),
        None => Ok(empty()),
    }
}

/// The venue's own answer for an untouched account (verbatim passthrough):
/// the types whose empty shape this mirror does not model.
async fn simulated(
    state: &ApiState,
    body: &Bytes,
    user: Address,
    compute: impl FnOnce(&crate::sim::account::Account) -> Result<Response>,
) -> Result<Response> {
    match state.sim.account(user)? {
        Some(account) => compute(&account),
        None => pass_through(state, body).await,
    }
}

async fn pass_through(state: &ApiState, body: &Bytes) -> Result<Response> {
    // Budget accounting: a pass-through is an outbound venue
    // read, so it spends the conservative heavy weight (most info types weigh
    // 20; clearinghouseState/l2Book/allMids weigh 2) — the poller backs off
    // when test reads and its own polls add up. Not gated: refusing a caller's
    // read would look like a venue outage.
    state
        .feed
        .budget
        .try_spend(crate::feed::budget::weight::HEAVY);
    let resp = state.api.raw_info(body.to_vec()).await?;
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let bytes = resp.bytes().await?;
    Ok((
        status,
        [(header::CONTENT_TYPE, diorama_anvil::JSON_CONTENT_TYPE)],
        bytes,
    )
        .into_response())
}

/// `activeAssetData`: the coin's mark, the user's leverage, and the sizes the
/// withdrawable margin supports at that leverage.
pub(crate) fn active_asset_data(
    state: &ApiState,
    user: Address,
    account: &account::Account,
    coin: &str,
) -> Result<ActiveAssetData> {
    let mark = state.feed.mark(coin).ok_or_else(|| Error::NoMarket {
        coin: coin.to_string(),
    })?;
    // The leverage the next order on the coin would use: the open position's
    // own, else the account's last setting, else the venue's default (measured
    // on real accounts with no position: cross at min(max, 20), isolated with
    // `rawUsd: "0.0"` on an isolated-only market).
    let meta = state.feed.meta_for_lookup(coin);
    let setting = state.sim.leverage_setting_for(user, coin, meta.as_ref())?;
    let raw_usd = (setting.mode == LeverageType::Isolated).then(|| {
        // The row's figure: the isolated equity less the signed position value.
        account.positions.get(coin).map_or(Decimal::ZERO, |p| {
            let value = mark * p.szi.abs();
            let signed = if p.szi.is_sign_negative() {
                -value
            } else {
                value
            };
            let pnl = p.unrealized_pnl(mark).unwrap_or(Decimal::ZERO);
            p.margin_used + pnl - signed
        })
    });
    let leverage = Leverage {
        kind: setting.mode,
        value: setting.leverage,
        raw_usd,
    };
    // `availableToTrade` is the free margin (value minus used minus the open
    // orders' reservations) — the same figure the placement check reads — not
    // `withdrawable`, which the docs' transfer rule bounds. The account's view
    // spans every dex (its positions may sit on a builder dex), so the union
    // meta prices it, not the coin's own dex's.
    let available = state
        .sim
        .available_for(&state.feed, user, crate::feed::dex::dex_of_coin(coin), None)?
        .ok_or_else(|| Error::NotFound {
            what: format!("{user} is not a simulated account"),
        })?
        .max(Decimal::ZERO);
    let max_sz = account::ratio_or(
        account::mul(available, Decimal::from(leverage.value), "max size")?,
        mark,
        Decimal::ZERO,
    );
    Ok(ActiveAssetData {
        user,
        coin: coin.to_string(),
        leverage,
        max_trade_szs: [max_sz, max_sz],
        available_to_trade: [available, available],
        mark_px: mark,
    })
}

/// `userAbstraction` for a sim account (the control read shares it).
pub(crate) fn abstraction_of(account: &account::Account) -> UserAbstraction {
    account::mode_of(account)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The venue's trigger vocabulary, measured on the real `frontendOpenOrders`
    /// (2026-11-23): `orderType` names take-profit/stop and market/limit, and
    /// `triggerCondition` is the **firing direction** ("Price above/below X",
    /// the whole price printed without a forced `.0`). The mirror used to send a
    /// generic `Trigger` and a non-venue condition string.
    #[test]
    fn a_trigger_reports_the_venue_order_type_and_condition() {
        use crate::sim::order::{Reduce, RestingOrder, Side, Tif, Tpsl, Trigger};
        use alloy_primitives::Address;
        use rust_decimal::Decimal;
        let row = |side: Side, tpsl: Tpsl, is_market: bool, px: &str, trig: bool| RestingOrder {
            oid: 1,
            account: Address::ZERO,
            coin: "BTC".into(),
            side,
            px: Decimal::from(100),
            sz: Decimal::from(1),
            orig_sz: Decimal::from(1),
            reduce: Reduce::Only,
            tif: Tif::Gtc,
            cloid: None,
            trigger: trig.then(|| Trigger {
                is_market,
                trigger_px: px.parse().unwrap(),
                tpsl,
            }),
            placed_ms: 0,
            filled_sz: Decimal::ZERO,
            filled_ntl: Decimal::ZERO,
            builder: None,
            spot_hold: None,
        };
        // A plain resting order.
        let plain = row(Side::Buy, Tpsl::Tp, true, "1", false);
        assert_eq!(order_type(&plain), "Limit");
        assert_eq!(trigger_condition(&plain), "N/A");
        // A sell take-profit fires on a rise: "Price above".
        let sell_tp = row(Side::Sell, Tpsl::Tp, true, "60780.0", true);
        assert_eq!(order_type(&sell_tp), "Take Profit Market");
        assert_eq!(trigger_condition(&sell_tp), "Price above 60780");
        // A sell stop (limit) fires on a fall: "Price below", keeps decimals.
        let sell_sl = row(Side::Sell, Tpsl::Sl, false, "10.155", true);
        assert_eq!(order_type(&sell_sl), "Stop Limit");
        assert_eq!(trigger_condition(&sell_sl), "Price below 10.155");
        // A buy stop fires on a rise; a buy take-profit on a fall.
        assert_eq!(order_type(&row(Side::Buy, Tpsl::Sl, true, "5", true)), "Stop Market");
        assert_eq!(order_type(&row(Side::Buy, Tpsl::Tp, false, "5", true)), "Take Profit Limit");
        assert_eq!(trigger_condition(&row(Side::Buy, Tpsl::Sl, true, "5", true)), "Price above 5");
        assert_eq!(trigger_condition(&row(Side::Buy, Tpsl::Tp, false, "5", true)), "Price below 5");
    }

    fn state_with(feed: crate::feed::MarketFeed) -> Arc<ApiState> {
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        Arc::new(
            ApiState::new(
                Arc::new(feed),
                Arc::new(crate::sim::Sim::memory()),
                api,
                None,
                None,
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
            )
            .unwrap(),
        )
    }

    fn state_with_sim(feed: crate::feed::MarketFeed, sim: Arc<crate::sim::Sim>) -> Arc<ApiState> {
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        Arc::new(
            ApiState::new(
                Arc::new(feed),
                sim,
                api,
                None,
                None,
                std::time::Duration::from_secs(1),
                std::time::Duration::from_secs(1),
            )
            .unwrap(),
        )
    }

    async fn response_json(response: Response) -> serde_json::Value {
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert!(
            serde_json::from_slice::<serde_json::Value>(&bytes).is_ok()
                || status == StatusCode::UNPROCESSABLE_ENTITY,
            "the body is not JSON: {}",
            String::from_utf8_lossy(&bytes)
        );
        serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null)
    }

    fn perp_dex(name: &str) -> crate::wire::PerpDex {
        crate::wire::PerpDex {
            name: name.into(),
            full_name: format!("{name} dex"),
            deployer: Address::repeat_byte(0x01),
            oracle_updater: None,
            fee_recipient: None,
            asset_to_streaming_oi_cap: Vec::new(),
            asset_to_funding_clamp: Vec::new(),
            asset_to_funding_interest_rate: Vec::new(),
            asset_to_funding_multiplier: Vec::new(),
            sub_deployers: Vec::new(),
        }
    }

    /// The book aggregation follows the docs: prices round to `n` significant
    /// figures, levels at the same rounded price merge, and out-of-set
    /// parameters refuse by name.
    #[test]
    fn l2_book_aggregation_follows_the_docs() {
        let level = |px: &str, sz: &str, n: u64| crate::wire::Level {
            px: px.parse().unwrap(),
            sz: sz.parse().unwrap(),
            n,
        };
        let book = crate::wire::L2Book {
            coin: "ETH".into(),
            time: 0,
            levels: [
                vec![level("100.4", "1", 2), level("100.9", "2", 1)],
                vec![level("106.0", "1", 1)],
            ],
            spread: None,
        };
        // n=2: 100.4 and 100.9 both round to 100 (merged: sz 3, n 3);
        // 106 rounds to 110 (half away from zero on the step of 10).
        let a = aggregate_book(book.clone(), Some(2), 1);
        assert_eq!(a.levels[0].len(), 1, "same rounded price merges");
        assert_eq!(a.levels[0][0].px, "100".parse().unwrap());
        assert_eq!(a.levels[0][0].sz, "3".parse().unwrap());
        assert_eq!(a.levels[0][0].n, 3);
        assert_eq!(a.levels[1][0].px, "110".parse().unwrap());
        // The aggregated book carries the raw book's spread (106.0 - 100.4).
        assert_eq!(a.spread, Some("5.6".parse().unwrap()));
        // No params: verbatim, both sides in their own order.
        let c = aggregate_book(book, None, 1);
        assert_eq!(c.spread, None, "a raw book has no spread field");
        assert_eq!(c.levels[0].len(), 2);
        assert_eq!(c.levels[0][0].px, "100.4".parse().unwrap());
        // The documented parameter set, refused by name otherwise.
        assert!(book_params_ok(Some(2), None).is_ok());
        assert!(book_params_ok(Some(5), Some(5)).is_ok());
        assert!(book_params_ok(Some(6), None).is_err());
        assert!(book_params_ok(None, Some(5)).is_err());
        assert!(book_params_ok(Some(4), Some(5)).is_err());
        assert!(book_params_ok(Some(5), Some(3)).is_err());
    }

    /// The implicit default table's served body, pinned against the real
    /// API's measured answer (live 2026-10-25) — the venue serves it for
    /// `marginTable` id 1 although the metadata never lists id 1.
    #[test]
    fn the_default_margin_table_matches_the_venue() {
        let body = serde_json::to_value(default_margin_table()).unwrap();
        assert_eq!(
            body,
            serde_json::json!({
                // The venue's own text: a whole number carries ".0".
                "description": "",
                "marginTiers": [{"lowerBound": "0.0", "maxLeverage": 1}]
            })
        );
    }

    /// `activeAssetData` for an account the sim never saw is refused by name:
    /// the old zero available balance fabricated a tradable row for an
    /// unknown user.
    #[test]
    fn active_asset_data_refuses_an_unsimulated_account() {
        let feed = crate::sim::feed_with(&[("ETH", "100", "101")]);
        feed.put_meta(crate::sim::meta_with("ETH", 10), crate::now_ms());
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        let state = ApiState::new(
            Arc::new(feed),
            Arc::new(crate::sim::Sim::memory()),
            api,
            None,
            None,
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        let user = Address::repeat_byte(0xaa);
        let err = active_asset_data(&state, user, &account::Account::default(), "ETH").unwrap_err();
        assert!(matches!(err, Error::NotFound { .. }), "{err}");
        assert!(err.to_string().contains("not a simulated account"), "{err}");
    }

    /// `allPerpMetas` is `meta` in a one-element list (the first dex only);
    /// the annotation and category lists are empty arrays, never a string.
    #[test]
    fn all_perp_metas_wraps_the_first_dex_meta() {
        let feed = crate::sim::feed_with(&[("ETH", "100", "101")]);
        feed.put_meta(crate::sim::meta_with("ETH", 10), crate::now_ms());
        let api = crate::feed::rest::RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap();
        let state = ApiState::new(
            Arc::new(feed),
            Arc::new(crate::sim::Sim::memory()),
            api,
            None,
            None,
            std::time::Duration::from_secs(1),
            std::time::Duration::from_secs(1),
        )
        .unwrap();
        let metas = serde_json::to_value(vec![state.feed.meta().unwrap()]).unwrap();
        let arr = metas.as_array().unwrap();
        assert_eq!(arr.len(), 1);
        assert_eq!(arr[0]["universe"][0]["name"], "ETH");
        assert_eq!(arr[0]["collateralToken"], 0);
        assert!(all_perp_metas(&state).is_ok());
    }

    /// `meta?dex=` answers the named builder dex's cached meta; the default
    /// read stays the default dex, and an unknown dex (or `ALL_DEXS`, which
    /// this type does not take) is the venue's 500 `null` — never a silent
    /// fallback.
    #[tokio::test]
    async fn meta_scopes_each_dex_and_refuses_an_unlisted_one() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:NVDA", 10)]), 2);
        let state = state_with(feed);

        let out = response_json(meta(&Some("xyz".into()), &state).unwrap()).await;
        assert_eq!(out["universe"][0]["name"], "xyz:NVDA");
        assert_eq!(out["universe"][0]["maxLeverage"], 10);

        let default = response_json(meta(&None, &state).unwrap()).await;
        assert_eq!(default["universe"][0]["name"], "BTC");

        for dex in ["unknown", ALL_DEXS] {
            let response = meta(&Some(dex.into()), &state).unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(response_json(response).await.is_null());
        }
    }

    /// A dex `perpDexs` advertises but the sim carries no book for is a
    /// **known** dex: the account holds nothing there and the real venue
    /// answers an empty state. It must never answer the unknown-dex 500 — a
    /// unified account read enumerates every advertised dex, so that 500
    /// refused the whole read and starved the venue-term projection.
    #[tokio::test]
    async fn an_advertised_dex_the_sim_does_not_serve_is_an_empty_account_not_a_500() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:NVDA", 10)]), 2);
        feed.put_perp_dexs(vec![None, Some(perp_dex("flx")), Some(perp_dex("xyz"))]);
        let sim = Arc::new(crate::sim::Sim::memory());
        let user = Address::repeat_byte(0x11);
        sim.set_account(
            user,
            crate::sim::seed::AccountSeed {
                user_abstraction: Some(crate::wire::UserAbstraction::UnifiedAccount),
                ..Default::default()
            },
        )
        .unwrap();
        let state = state_with_sim(feed, sim);

        // Listed but unserved: an empty book, not the unknown-dex 500.
        let response = clearinghouse(&state, Bytes::from_static(br#"{}"#), user, Some("flx".into()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let out = response_json(response).await;
        assert_eq!(out["marginSummary"]["accountValue"], "0.0");
        assert!(out["assetPositions"].as_array().unwrap().is_empty());

        // A name the venue does not list is still the venue's 500 `null`.
        let response = clearinghouse(
            &state,
            Bytes::from_static(br#"{}"#),
            user,
            Some("not-a-dex".into()),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response_json(response).await.is_null());
    }

    /// A dex `perpDexs` advertises with no mirror book answers an empty
    /// universe (and an empty context list), never the unknown-dex 500: a
    /// consumer enumerates every advertised dex, and a name the venue knows is
    /// not a name it does not. A name the venue does not list is still the 500
    /// `null`.
    #[tokio::test]
    async fn meta_of_a_listed_but_unmirrored_dex_is_an_empty_universe() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_perp_dexs(vec![None, Some(perp_dex("flx")), Some(perp_dex("xyz"))]);
        let state = state_with(feed);

        let response = info(
            State(state.clone()),
            Bytes::from_static(br#"{"type":"meta","dex":"flx"}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let out = response_json(response).await;
        assert!(out["universe"].as_array().unwrap().is_empty());

        let response = info(
            State(state.clone()),
            Bytes::from_static(br#"{"type":"metaAndAssetCtxs","dex":"flx"}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let out = response_json(response).await;
        assert!(out[0]["universe"].as_array().unwrap().is_empty());
        assert!(out[1].as_array().unwrap().is_empty());

        let response = info(
            State(state),
            Bytes::from_static(br#"{"type":"meta","dex":"not-a-dex"}"#),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response_json(response).await.is_null());
    }

    /// `perpDexs` serves the upstream list verbatim: leading `null`, then the
    /// dexes in the order the venue returned them (the order the HIP-3 asset
    /// namespace encodes).
    #[tokio::test]
    async fn perp_dexs_serves_the_cached_list_in_upstream_order() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_perp_dexs(vec![None, Some(perp_dex("km")), Some(perp_dex("xyz"))]);
        let state = state_with(feed);
        let response = info(State(state), Bytes::from(r#"{"type":"perpDexs"}"#))
            .await
            .unwrap();
        let out = response_json(response).await;
        assert!(out[0].is_null(), "the default dex is `null`");
        assert_eq!(out[1]["name"], "km");
        assert_eq!(out[2]["name"], "xyz");
    }

    /// `allMids` scopes to one dex (the default dex's spot and outcome keys
    /// included), unions every dex for `ALL_DEXS`, and answers the venue's 200
    /// `null` for a dex it does not list.
    #[tokio::test]
    async fn all_mids_scopes_each_dex_and_answers_null_for_an_unknown_one() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:NVDA".into()]);
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:NVDA", 10)]), 2);
        feed.put_mids(
            [
                ("BTC".to_string(), "100".parse().unwrap()),
                ("@107".to_string(), "1".parse().unwrap()),
                ("xyz:NVDA".to_string(), "50".parse().unwrap()),
            ]
            .into_iter()
            .collect(),
            3,
        );
        let state = state_with(feed);

        let default = response_json(all_mids(&None, &state)).await;
        assert!(default.get("BTC").is_some());
        assert!(default.get("@107").is_some(), "the default dex's spot keys");
        assert!(default.get("xyz:NVDA").is_none());

        let xyz = response_json(all_mids(&Some("xyz".into()), &state)).await;
        assert_eq!(xyz.as_object().unwrap().len(), 1);
        assert!(xyz.get("xyz:NVDA").is_some());

        let all = response_json(all_mids(&Some(ALL_DEXS.into()), &state)).await;
        assert!(all.get("BTC").is_some());
        assert!(all.get("xyz:NVDA").is_some());

        let unknown = all_mids(&Some("nope".into()), &state);
        assert_eq!(unknown.status(), StatusCode::OK);
        assert!(response_json(unknown).await.is_null());
    }

    /// `perpsAtOpenInterestCap` is one dex's list; an unlisted dex and
    /// `ALL_DEXS` are the venue's 500 `null`.
    #[tokio::test]
    async fn open_interest_caps_are_per_dex() {
        let feed = crate::feed::MarketFeed::memory(vec!["xyz:TSLA".into()]);
        feed.put_meta(crate::sim::meta_of(&[("BTC", 40)]), 1);
        feed.put_dex_meta("xyz".into(), crate::sim::meta_of(&[("xyz:TSLA", 10)]), 2);
        feed.put_oi_caps(vec!["BTC".into()]);
        feed.put_oi_caps_of("xyz", vec!["xyz:TSLA".into()]);
        let state = state_with(feed);

        let default = response_json(open_interest_caps(&None, &state).unwrap()).await;
        assert_eq!(default, serde_json::json!(["BTC"]));
        let xyz = response_json(open_interest_caps(&Some("xyz".into()), &state).unwrap()).await;
        assert_eq!(xyz, serde_json::json!(["xyz:TSLA"]));

        for dex in ["nope", ALL_DEXS] {
            let response = open_interest_caps(&Some(dex.into()), &state).unwrap();
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert!(response_json(response).await.is_null());
        }
    }

    /// **`portfolio` is refused by name for a simulated account.** The older
    /// answer forwarded the read to the real venue with a neutral user, so a
    /// simulated book was served a stranger's value and PnL (measured
    /// 2026-11-22: `day` 17.92 and `perpDay` 0.1 for a 448 USDC account). The
    /// sim keeps no history to serve; `userFills` is the ledger.
    #[tokio::test]
    async fn a_simulated_accounts_portfolio_history_is_refused_by_name() {
        let feed = crate::feed::MarketFeed::memory(Vec::new());
        let sim = Arc::new(crate::sim::Sim::memory());
        let user = Address::repeat_byte(0x11);
        sim.set_account(
            user,
            crate::sim::seed::AccountSeed {
                user_abstraction: Some(crate::wire::UserAbstraction::UnifiedAccount),
                ..Default::default()
            },
        )
        .unwrap();
        let state = state_with_sim(feed, sim);
        let body = Bytes::from(format!(r#"{{"type":"portfolio","user":"{user}"}}"#));
        let response = portfolio(&state, &body, user).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(
            text.contains("portfolio history is not tracked"),
            "the refusal names the reason: {text}"
        );
    }

    /// A body the venue cannot deserialize is its 422 plain text, not a 500.
    #[tokio::test]
    async fn an_undeserializable_info_body_is_the_venues_422() {
        let state = state_with(crate::feed::MarketFeed::memory(Vec::new()));
        let response = info(State(state), Bytes::from(r#"{"type":"meta","dex":null}"#))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&bytes),
            "Failed to deserialize the JSON body into the target type"
        );
    }

    /// The account plane is the mirror's own: every per-user read for an
    /// untouched account answers the venue's measured empty shape **locally**
    /// (the test's venue client points at a dead address, so a passthrough
    /// would fail instead of answering).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table: the empty shapes share one rule
    async fn untouched_account_reads_are_the_venues_empty_shapes() {
        let state = state_with(crate::feed::MarketFeed::memory(Vec::new()));
        let user = Address::repeat_byte(0x11);
        let ask = |body: String| {
            let state = state.clone();
            async move { info(State(state), Bytes::from(body)).await.unwrap() }
        };
        // Every per-user type answers 200 (the dead venue would fail a
        // passthrough), and the shapes below are the venue's measured empties.
        let bodies = [
            format!(r#"{{"type":"clearinghouseState","user":"{user}"}}"#),
            format!(r#"{{"type":"clearinghouseState","user":"{user}","dex":""}}"#),
            format!(r#"{{"type":"spotClearinghouseState","user":"{user}"}}"#),
            format!(r#"{{"type":"openOrders","user":"{user}"}}"#),
            format!(r#"{{"type":"frontendOpenOrders","user":"{user}"}}"#),
            format!(r#"{{"type":"userFills","user":"{user}"}}"#),
            format!(r#"{{"type":"userFunding","user":"{user}","startTime":0}}"#),
            format!(r#"{{"type":"userNonFundingLedgerUpdates","user":"{user}","startTime":0}}"#),
            format!(r#"{{"type":"historicalOrders","user":"{user}"}}"#),
            format!(r#"{{"type":"maxBuilderFee","user":"{user}","builder":"0x0000000000000000000000000000000000000001"}}"#),
            format!(r#"{{"type":"userAbstraction","user":"{user}"}}"#),
            format!(r#"{{"type":"orderStatus","user":"{user}","oid":123456789}}"#),
        ];
        for body in &bodies {
            let response = ask(body.clone()).await;
            assert_eq!(response.status(), StatusCode::OK, "{body}");
        }

        let out = response_json(
            ask(format!(r#"{{"type":"clearinghouseState","user":"{user}"}}"#)).await,
        )
        .await;
        assert_eq!(out["marginSummary"]["accountValue"], "0.0");
        assert_eq!(out["crossMarginSummary"]["accountValue"], "0.0");
        assert_eq!(out["withdrawable"], "0.0");
        assert_eq!(out["assetPositions"], serde_json::json!([]));
        assert!(out["time"].as_u64().unwrap() > 0, "the served clock");

        let out =
            response_json(ask(format!(r#"{{"type":"spotClearinghouseState","user":"{user}"}}"#)).await)
                .await;
        assert_eq!(out["balances"], serde_json::json!([]));

        for body in [
            format!(r#"{{"type":"openOrders","user":"{user}"}}"#),
            format!(r#"{{"type":"frontendOpenOrders","user":"{user}"}}"#),
            format!(r#"{{"type":"userFills","user":"{user}"}}"#),
            format!(r#"{{"type":"userFunding","user":"{user}","startTime":0}}"#),
            format!(r#"{{"type":"userNonFundingLedgerUpdates","user":"{user}","startTime":0}}"#),
            format!(r#"{{"type":"historicalOrders","user":"{user}"}}"#),
        ] {
            assert_eq!(
                response_json(ask(body.clone()).await).await,
                serde_json::json!([]),
                "{body}"
            );
        }

        assert_eq!(
            response_json(ask(format!(r#"{{"type":"userAbstraction","user":"{user}"}}"#)).await)
                .await,
            serde_json::json!("default")
        );
        assert_eq!(
            response_json(ask(format!(r#"{{"type":"maxBuilderFee","user":"{user}","builder":"0x0000000000000000000000000000000000000001"}}"#)).await)
                .await,
            serde_json::json!(0)
        );
        assert_eq!(
            response_json(ask(format!(r#"{{"type":"orderStatus","user":"{user}","oid":123456789}}"#)).await)
                .await,
            serde_json::json!({"status": "unknownOid"})
        );
    }

    /// The account-scoped reads the sim keeps a ledger for answer from it:
    /// `userFills`, `userFunding`, the transfer ledger, `maxBuilderFee` and
    /// `preTransferCheck` (one dispatch through the typed wire).
    #[tokio::test]
    #[allow(clippy::too_many_lines)] // one table of the sim's ledger reads: splitting it would hide their shared dispatch
    async fn account_ledger_reads_answer_from_the_sim() {
        let feed = crate::sim::feed_with(&[("ETH", "100", "101")]);
        feed.put_meta(crate::sim::meta_with("ETH", 10), crate::now_ms());
        let sim = Arc::new(crate::sim::Sim::memory());
        let user = Address::repeat_byte(0xaa);
        sim.deal(
            &feed,
            &crate::sim::Deal {
                address: user,
                class: crate::sim::DealClass::Perp,
                coin: None,
                dex: None,
                amount: "100".parse().unwrap(),
            },
        )
        .unwrap();
        let state = state_with_sim(feed, sim);
        let hex = format!("{user:#x}");
        let builder = Address::repeat_byte(0xbb);

        for (body, expected) in [
            (
                format!(r#"{{"type":"userFills","user":"{hex}"}}"#),
                serde_json::json!([]),
            ),
            (
                format!(r#"{{"type":"userFunding","user":"{hex}","startTime":0}}"#),
                serde_json::json!([]),
            ),
            (
                format!(r#"{{"type":"userNonFundingLedgerUpdates","user":"{hex}"}}"#),
                serde_json::json!([]),
            ),
            (
                format!(r#"{{"type":"maxBuilderFee","user":"{hex}","builder":"{builder:#x}"}}"#),
                serde_json::json!(0),
            ),
        ] {
            let response = info(State(state.clone()), Bytes::from(body)).await.unwrap();
            assert_eq!(response_json(response).await, expected);
        }

        let response = info(
            State(state),
            Bytes::from(format!(
                r#"{{"type":"preTransferCheck","user":"{hex}","source":"{hex}"}}"#
            )),
        )
        .await
        .unwrap();
        let out = response_json(response).await;
        assert_eq!(out["isSanctioned"], false);
        assert_eq!(out["userExists"], true);
        assert_eq!(out["fee"], "0.0");
        assert_eq!(out["userHasSentTx"], true);
    }
}
