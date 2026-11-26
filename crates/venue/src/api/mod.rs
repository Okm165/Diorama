//! The simulator's HTTP surface: the consumer-facing info API (8090) and the
//! control API (8091).
//!
//! Two routers, one state ([`ApiState`]): the info router answers the venue's
//! info types (simulated for touched accounts, passed through to the real
//! venue for untouched ones), the control router drives scenarios. The error
//! mapping keeps the taxonomy's meaning on the wire: control refusals are
//! 4xx, a warming market plane is 503, a venue fault is 502.
pub(crate) mod arbitrage;
pub(crate) mod candles;
pub(crate) mod control;
pub(crate) mod cors;
pub(crate) mod exchange;
pub(crate) mod info;
#[cfg(test)]
mod liquidation_parity;
#[cfg(test)]
mod parity;
pub(crate) mod shape;
pub(crate) mod signing;
mod user_actions;
pub(crate) mod ws;
pub(crate) mod ws_codec;

use crate::error::Result;
use crate::feed::rest::RestClient;
use crate::feed::MarketFeed;
use crate::sim::Sim;
use axum::Router;
use std::sync::Arc;

/// Everything both routers read. Built once by the bin.
pub struct ApiState {
    pub feed: Arc<MarketFeed>,
    pub sim: Arc<Sim>,
    /// The venue's public API (passthrough reads).
    pub api: RestClient,
    /// The venue engine's admin base (`/admin/epoch`), for `epoch_new`.
    pub engine_admin: Option<String>,
    /// Plain client for the engine admin call.
    pub http: reqwest::Client,
    /// The bridge's counters (rendered with the sim's metrics), when the
    /// bridge is configured.
    pub bridge: Option<Arc<crate::bridge::metrics::BridgeMetrics>>,
    /// The market websocket lane's shared pool, when the service runs one.
    /// Kept optional so the API can be built without a live plane in tests;
    /// `/metrics` renders it when present.
    pub ws_pool: Option<diorama_anvil::EndpointPool>,
    /// The venue websocket's push cadence (the account automaton's configured
    /// tick, not a second hardcoded second).
    pub push_interval: std::time::Duration,
    /// The relayed candle streams (the venue serves candles; the sim has no
    /// trade tape to build them from).
    pub candles: Arc<candles::CandleHub>,
    /// The arbitrageur of the scenario table's chain-999 pools, when the
    /// deployment mounts the table: the control API's pool routes are its.
    pub(crate) arbitrage: Option<Arc<crate::arbitrage::Arbitrageur>>,
    /// The last `/readyz` verdict (`None` before the first probe), so a flip
    /// speaks once with its reason: the epoch of 2026-11-25 had 23 readiness
    /// 503s and not one line saying which gate refused.
    pub(crate) last_ready: std::sync::Mutex<Option<bool>>,
}

impl ApiState {
    #[expect(
        clippy::too_many_arguments,
        reason = "the state's inputs are the deployment's own boundaries; grouping them would \
                  hide which caller supplied each"
    )]
    pub fn new(
        feed: Arc<MarketFeed>,
        sim: Arc<Sim>,
        api: RestClient,
        engine_admin: Option<String>,
        bridge: Option<Arc<crate::bridge::metrics::BridgeMetrics>>,
        admin_timeout: std::time::Duration,
        push_interval: std::time::Duration,
    ) -> Result<Self> {
        Ok(Self {
            feed,
            sim,
            api,
            engine_admin,
            // The engine's re-pin forks from a public RPC: the deployment
            // sets this call's own budget.
            http: reqwest::Client::builder().timeout(admin_timeout).build()?,
            bridge,
            ws_pool: None,
            push_interval,
            candles: Arc::new(candles::CandleHub::default()),
            arbitrage: None,
            last_ready: std::sync::Mutex::new(None),
        })
    }

    /// Attach the arbitrageur (the deployment's scenario table declares
    /// chain-999 pools): the control API serves its status, step and holds.
    #[must_use]
    pub(crate) fn with_arbitrageur(
        mut self,
        arbitrageur: Option<Arc<crate::arbitrage::Arbitrageur>>,
    ) -> Self {
        self.arbitrage = arbitrageur;
        self
    }

    /// Attach the market websocket lane's pool so `/metrics` can expose its
    /// per-endpoint health. One pool per lane, not a second policy; the
    /// candle relays use the same venue endpoints.
    #[must_use]
    pub fn with_ws_pool(mut self, pool: diorama_anvil::EndpointPool) -> Self {
        self.candles.set_pool(pool.clone());
        self.ws_pool = Some(pool);
        self
    }

    /// Readiness: the market plane is serving — its meta, dex list and spot
    /// registry are loaded, every configured market has warmed, and the plane
    /// delivered a context within `max_stale_ms`.
    #[cfg(test)]
    pub fn ready(&self, max_stale_ms: u64) -> bool {
        self.readiness(max_stale_ms).is_ok()
    }

    /// [`Self::ready`] with the **reason** a gate failed: an operator reading a
    /// 503 needs to know whether the plane is down, a registry row is missing,
    /// or a market has not warmed — the body names it.
    pub fn readiness(&self, max_stale_ms: u64) -> Result<(), String> {
        if self.feed.meta().is_none() {
            return Err("meta not loaded".into());
        }
        // A configured HIP-3 market (`xyz:*`) is addressable only through the
        // upstream `perpDexs` list: the asset index encodes that list's
        // position. Before the list lands — or if the venue does not quote a
        // configured dex — the order lane cannot reach the market, so
        // readiness would be a lie.
        for market in &self.feed.markets {
            let Some((dex, _)) = market.split_once(':') else {
                continue;
            };
            if self.feed.dex_index(dex).is_none() {
                return Err(format!("dex `{dex}` not resolved"));
            }
        }
        // The spot token registry is part of the served contract (spot deals,
        // `spotClearinghouseState`'s token mapping). The poller fetches it in
        // the same pass as the meta, one HEAVY call later — readiness that
        // passed between the two left the first spot deal hitting the gap
        // (found by the local run).
        if !self.feed.spot_registry_loaded() {
            return Err("spot token registry not loaded".into());
        }
        let now = crate::now_ms();
        // **Readiness is the plane's, a market's freshness is the market's.**
        // One replica serves every market, so an unready pod takes all of
        // them out of the Service (and NodePort 31090) at once. Gating it on
        // each of the 45 configured markets being fresh made one quiet market
        // a whole-venue outage: measured 2026-11-25, 23 readiness 503s in the
        // first 50 min of the epoch with every minute sample of every context
        // under 1.2 s, no REST fault and no socket reconnect. A quiet HIP-3
        // market's context arrives on change over the socket and every 8 s
        // pass over REST, and a pass the rate budget skips (passthrough reads
        // share it) skips the dex's context call; a cached book the `l2`
        // channel has nothing to push for ages the same way. Those are one
        // market's faults, and that market's own lane refuses them (the order
        // lane refuses a stale book, `sim::validate`). The pod is not serving
        // when the plane is: no context landed for a configured market yet
        // (warming), the plane delivered nothing within the window (the
        // upstream or the stall drill), or the socket is down while a
        // configured book is not live.
        let plane_healthy = !self.feed.stalled() && self.feed.metrics.ws_up();
        let book_unservable = |coin: &str| {
            !plane_healthy
                && !matches!(
                    self.feed.book_age(coin, now, max_stale_ms),
                    crate::feed::BookAge::Scripted | crate::feed::BookAge::Fresh
                )
        };
        let socket_down =
            |coin: &str| format!("{coin}: book not ready (the market socket is down)");
        let mut freshest: Option<u64> = None;
        for coin in &self.feed.markets {
            let Some(stale) = self.feed.stale_ms(coin, now) else {
                return Err(format!("{coin}: no live context"));
            };
            freshest = Some(freshest.map_or(stale, |f| f.min(stale)));
            if book_unservable(coin) {
                return Err(socket_down(coin));
            }
        }
        if let Some(stale) = freshest.filter(|stale| *stale > max_stale_ms) {
            return Err(format!(
                "market plane stale: the freshest configured context is {stale} ms old"
            ));
        }
        // A mirrored spot pair has a book and an `allMids` entry, but no
        // `activeAssetCtx` (there is no spot funding), so its warm-up is its
        // mark. Its book is the perps' rule: a quiet pair's cached book ages
        // with the socket up (measured 2026-11-21: `@142` and `@151` froze
        // 32–37 s with every ctx fresh) and `book()` re-reads a stale book over
        // REST on demand, so only the socket being down while a book is not
        // live is the plane's fault (the same rule as the perps above).
        for coin in &self.feed.spot_markets {
            if self.feed.mark(coin).is_none() {
                return Err(format!("{coin}: no mark"));
            }
            if book_unservable(coin) {
                return Err(socket_down(coin));
            }
        }
        Ok(())
    }
}

/// The account plane's poison answer (503): one spelling for the three
/// health routes that raise it.
pub(crate) const SIM_POISONED: &str = "sim state poisoned";

/// The sim-poisoned gate's refusal: the 503 every health surface returns
/// while the account plane is poisoned (the reason is the shared constant).
pub(crate) struct SimPoisoned;

impl axum::response::IntoResponse for SimPoisoned {
    fn into_response(self) -> axum::response::Response {
        (axum::http::StatusCode::SERVICE_UNAVAILABLE, SIM_POISONED).into_response()
    }
}

/// The sim-poisoned gate every health surface shares: a poisoned account
/// plane refuses every read, so a 200 would hide an outage from the
/// orchestrator (the verifier's readiness-gap find). `Err` = the refusal.
pub(crate) fn sim_gate(state: &ApiState) -> Result<(), SimPoisoned> {
    if state.sim.is_poisoned() {
        Err(SimPoisoned)
    } else {
        Ok(())
    }
}

/// The info router (8090): the venue's `POST /info`, liveness, readiness.
// The market channels ride this step's tick + dedup (the fork's relay is a
// separate lane); the candle hub is attached and its `candle` channel
// subscribes it.
pub fn info_router(state: Arc<ApiState>) -> Router {
    Router::new()
        .route(
            diorama_devnet::handlers::HEALTHZ,
            axum::routing::get(info::healthz),
        )
        // The info port's liveness alias. The shared inter-service health probe
        // (`the HTTP client::health_verdict`) reads a JSON `status`; the control
        // port's text body is for humans and orchestrators.
        .route("/health", axum::routing::get(info::health))
        .route("/readyz", axum::routing::get(info::readyz))
        .route("/info", axum::routing::post(info::info))
        // The matching lane's named refusal: their client posts
        // actions here; the envelope is HL's own err shape, never a 404.
        .route("/exchange", axum::routing::post(exchange::exchange))
        // The venue's websocket lane ("info + WS" on this port).
        .route("/ws", axum::routing::get(ws::ws))
        // Browsers call this port straight from the page (a JSON POST, so a
        // preflight first): the info surface answers any origin, like the
        // venue it mirrors. The control router stays closed to browsers.
        .layer(axum::middleware::from_fn(cors::cors))
        .with_state(state)
}

/// The control router (8091): scenario mutations, the state read, metrics.
pub fn control_router(state: Arc<ApiState>) -> Router {
    use axum::routing::{get, post};
    Router::new()
        .route("/health", get(control::health))
        .route(diorama_devnet::handlers::METRICS, get(control::metrics))
        .route("/control/deal", post(control::deal))
        .route("/control/order", post(control::order))
        .route("/control/cancel", post(control::cancel))
        .route("/control/advance", post(control::advance))
        .route(
            "/control/clock",
            get(control::get_clock).post(control::set_clock),
        )
        .route("/control/crash", post(control::crash))
        .route("/control/rally", post(control::rally))
        .route("/control/price", post(control::price))
        .route("/control/stall", post(control::stall))
        .route("/control/set_book", post(control::set_book))
        .route("/control/set_funding", post(control::set_funding))
        .route("/control/set_account", post(control::set_account))
        .route("/control/agent", post(control::agent))
        .route(
            "/control/clear_account/{address}",
            post(control::clear_account),
        )
        .route(
            "/control/clear_fixture/{address}",
            post(control::clear_fixture),
        )
        .route(
            "/control/state/{address}",
            get(control::get_state).post(control::post_state),
        )
        .route("/control/scenarios", get(control::scenarios))
        .route("/control/arbitrage", get(arbitrage::status))
        .route("/control/arbitrage/step", post(arbitrage::step))
        .route("/control/arbitrage/hold", post(arbitrage::hold))
        .route("/control/arbitrage/release", post(arbitrage::release))
        .route("/control/reset", post(control::reset))
        .route("/control/epoch_new", post(control::epoch_new))
        .with_state(state)
}

/// Serve one router on one listener (the bin's two ports): the spine's
/// shared boundary — one bind fault, one listening line, one serve fault.
pub async fn serve(addr: String, router: Router) -> Result<()> {
    diorama_devnet::engine::serve_router("venue sim api", addr, router).await
}

// The HTTP mapping of the error taxonomy lives in the engine's `http` module
// (one impl for both surfaces: the engine's admin routes and the simulator's
// info/control routers).

#[cfg(test)]
mod readiness_tests {
    //! Readiness is the plane's liveness, not a completeness claim: the book
    //! cache is demand-driven, so an idle (evicted) book is not a fault while
    //! the live plane is healthy, and one market's frozen book or quiet
    //! context is that market's refusal, not the pod's.

    use super::*;
    use crate::feed::{MarketFeed, rest::RestClient};
    use rust_decimal::Decimal;
    use std::time::Duration;

    fn feed_with(coin: &str) -> MarketFeed {
        let feed = MarketFeed::memory(vec![coin.into()]);
        feed.put_meta(crate::sim::meta_with(coin, 10), 1);
        feed.put_ctx(coin.into(), crate::wire::funding_ctx("101", "101"), crate::now_ms());
        feed.put_mids(
            std::collections::BTreeMap::from([(coin.to_string(), Decimal::from(101))]),
            crate::now_ms(),
        );
        feed
    }

    fn state(feed: MarketFeed) -> Arc<ApiState> {
        Arc::new(
            ApiState::new(
                Arc::new(feed),
                Arc::new(crate::sim::Sim::memory()),
                RestClient::new(&["http://127.0.0.1:1".to_string()]).unwrap(),
                None,
                None,
                Duration::from_secs(1),
                Duration::from_secs(1),
            )
            .unwrap(),
        )
    }

    #[test]
    fn an_idle_book_is_ready_while_the_plane_is_healthy() {
        let feed = feed_with("ETH");
        feed.put_spot_meta(crate::wire::SpotMeta { tokens: vec![], universe: vec![] });
        feed.metrics.mark_ws_up();
        // No book at all (evicted / never asked): the order lane rebuilds it.
        assert!(state(feed).ready(MarketFeed::MAX_STALE_MS), "an idle cache is not a fault");
    }

    /// DI-05: a frozen book is that market's refusal (the order lane refuses
    /// it), not the pod's: one replica serves every market.
    #[test]
    fn a_frozen_cached_book_keeps_the_pod_ready() {
        let feed = feed_with("ETH");
        feed.put_spot_meta(crate::wire::SpotMeta { tokens: vec![], universe: vec![] });
        feed.metrics.mark_ws_up();
        // A book stamped 10 minutes ago and never confirmed since: cached but
        // frozen — exactly the failure the stamp exists to catch.
        feed.put_book(
            crate::wire::L2Book {
                coin: "ETH".into(),
                time: 1,
                spread: None,
                levels: [vec![], vec![]],
            },
            crate::now_ms() - 600_000,
        );
        assert!(state(feed).ready(MarketFeed::MAX_STALE_MS), "one frozen book is the market's fault, not the plane's");
    }

    /// **A quiet spot pair is not a frozen book.** The venue's `l2` channel
    /// pushes on change only, so a HIP-1 pair nobody trades ages its cache
    /// stamp while the plane is healthy (measured 2026-11-21: `@142`/`@151`
    /// froze 32–37 s). Readiness accepts it — the read path re-fetches over
    /// REST on demand.
    #[test]
    fn a_quiet_spot_book_is_ready() {
        let feed = feed_with("ETH");
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![],
            universe: vec![crate::wire::SpotPair {
                tokens: [1, 0],
                name: "@151".into(),
                index: 151,
                is_canonical: false,
            }],
        });
        feed.metrics.mark_ws_up();
        // The spot pair's book is cached and stale (a quiet market).
        feed.put_book(
            crate::wire::L2Book {
                coin: "@151".into(),
                time: 1,
                spread: None,
                levels: [vec![], vec![]],
            },
            crate::now_ms() - 600_000,
        );
        // The spot mark lands in `allMids`.
        feed.put_mids(
            std::collections::BTreeMap::from([("@151".to_string(), Decimal::from(3))]),
            crate::now_ms(),
        );
        let quiet = state(feed);
        assert!(quiet.ready(MarketFeed::MAX_STALE_MS), "a quiet spot book is served on demand, not a fault: {:?}", quiet.readiness(MarketFeed::MAX_STALE_MS));
    }

    #[test]
    fn a_missing_book_is_not_ready_with_the_plane_down() {
        let feed = feed_with("ETH");
        feed.put_spot_meta(crate::wire::SpotMeta { tokens: vec![], universe: vec![] });
        // The socket never came up: an idle cache cannot be rebuilt on demand.
        assert!(!state(feed).ready(MarketFeed::MAX_STALE_MS), "a dead plane is not ready");
    }

    /// DI-05: a quiet market whose context aged past the window while the
    /// plane keeps delivering (measured 2026-11-25: 41 of the 45 configured
    /// markets are HIP-3 `xyz:*`, whose contexts come on change and on the
    /// budget-gated REST pass) keeps the pod ready; a plane that delivered
    /// nothing within the window does not.
    #[test]
    fn one_quiet_market_keeps_the_pod_ready_but_a_silent_plane_does_not() {
        let feed = MarketFeed::memory(vec!["ETH".into(), "BTC".into()]);
        feed.put_meta(crate::sim::meta_with("ETH", 10), 1);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![],
            universe: vec![],
        });
        feed.metrics.mark_ws_up();
        let now = crate::now_ms();
        feed.put_ctx("ETH".into(), crate::wire::funding_ctx("101", "101"), now);
        feed.put_ctx(
            "BTC".into(),
            crate::wire::funding_ctx("101", "101"),
            now - 600_000,
        );
        let quiet = state(feed);
        assert!(
            quiet.ready(MarketFeed::MAX_STALE_MS),
            "one quiet market is not an outage: {:?}",
            quiet.readiness(MarketFeed::MAX_STALE_MS)
        );

        let feed = MarketFeed::memory(vec!["ETH".into(), "BTC".into()]);
        feed.put_meta(crate::sim::meta_with("ETH", 10), 1);
        feed.put_spot_meta(crate::wire::SpotMeta {
            tokens: vec![],
            universe: vec![],
        });
        feed.metrics.mark_ws_up();
        feed.put_ctx(
            "ETH".into(),
            crate::wire::funding_ctx("101", "101"),
            now - 600_000,
        );
        feed.put_ctx(
            "BTC".into(),
            crate::wire::funding_ctx("101", "101"),
            now - 600_000,
        );
        let silent = state(feed);
        let reason = silent.readiness(MarketFeed::MAX_STALE_MS).unwrap_err();
        assert!(reason.starts_with("market plane stale"), "{reason}");
    }
}
