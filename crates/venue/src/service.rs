//! The simulator service's composition root (the `diorama-venue-sim` bin is the
//! shell over [`sim_entry`] — the same shell as the engines').
//!
//! Boot order: load the instance, build the market plane (REST
//! poller + WS client) and the account plane (persisted registry), then serve
//! the consumer-facing info API (8090) and the control API (8091) beside the
//! self-advance tick (the configured cadence: accrue funding, check
//! liquidations, persist when
//! something moved).
use crate::ctx::Ctx;
use crate::Result;
use crate::{driver, http};
use clap::{Parser, Subcommand};
use diorama_config::boot;
use std::sync::Arc;
use std::time::Duration;

pub async fn sim_entry(args: Vec<String>) -> crate::Result<()> {
    boot::init_logging();
    let config = boot::service_config_or_exit(&args);
    let mut cfg = load_wiring(&config)?;
    let (chain, sim_section) = cfg.take_venue_sim()?;
    let Planes {
        feed,
        sim,
        api_client,
        ws_pool,
        bridge_metrics,
        state,
    } = build_planes(&cfg, &chain, &sim_section)?;

    spawn_market_plane(&feed, api_client, ws_pool, &sim_section);
    spawn_plane_heartbeat(
        &feed,
        &sim,
        chain.api_urls.primary(),
        &bridge_metrics,
        Duration::from_secs(sim_section.heartbeat_interval_secs),
    );
    spawn_bridge(&sim_section, &sim, &feed, &bridge_metrics)?;
    crate::print_sync::spawn(&sim_section, &feed, state.http.clone());
    spawn_arbitrageur(&state);
    spawn_tick(
        &sim,
        &feed,
        Duration::from_millis(sim_section.tick_interval_ms),
    );
    let (info, control) = serve(&sim_section, &state);
    tracing::info!(
        info = %format!("{}:{}", sim_section.info.addr, sim_section.info.port),
        control = %format!("{}:{}", sim_section.control.addr, sim_section.control.port),
        markets = sim_section.markets.len(),
        api = %chain.api_urls,
        "venue simulator listening"
    );

    boot::shutdown_signal().await;
    tracing::info!("shutdown signal received");
    info.abort();
    control.abort();
    sim.save()?;
    Ok(())
}

/// The simulator's planes and the API state built over them.
struct Planes {
    feed: Arc<crate::feed::MarketFeed>,
    sim: Arc<crate::sim::Sim>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
    bridge_metrics: Arc<crate::bridge::metrics::BridgeMetrics>,
    state: Arc<crate::api::ApiState>,
}

/// Build the market/account planes and the API state from the instance's
/// endpoint specs and the simulator section.
fn build_planes(
    cfg: &diorama_config::Instance,
    chain: &diorama_config::ChainVenue,
    sim_section: &diorama_config::VenueSimSection,
) -> crate::Result<Planes> {
    let policy = cfg.endpoint_policy();
    let feed = Arc::new(
        crate::feed::MarketFeed::load(
            sim_section.state_dir.join("feed.json"),
            sim_section.markets.clone(),
        )?
        .with_spot_markets(sim_section.spot_markets.clone()),
    );
    let sim = Arc::new(crate::sim::Sim::load(
        sim_section.state_dir.join("sim.json"),
        sim_section.terminal_orders,
    )?);
    let api_client = crate::feed::rest::RestClient::with_specs(
        cfg.endpoint_specs(chain.api_urls.as_slice()),
        policy,
        Duration::from_secs(sim_section.rest_timeout_secs),
    )?;
    // The order door's on-demand book read fills a coin's gap before it fills.
    feed.attach_rest(api_client.clone());
    let ws_pool = diorama_anvil::EndpointPool::from_specs(
        cfg.endpoint_specs(chain.ws_urls.as_slice()),
        diorama_anvil::Scheme::Ws,
        policy,
    )?;
    let bridge_metrics = Arc::new(crate::bridge::metrics::BridgeMetrics::default());
    let state = Arc::new(
        crate::api::ApiState::new(
            feed.clone(),
            sim.clone(),
            api_client.clone(),
            sim_section.engine_admin_url.clone(),
            Some(bridge_metrics.clone()),
            Duration::from_secs(sim_section.admin_timeout_secs),
            Duration::from_millis(sim_section.tick_interval_ms),
        )?
        .with_ws_pool(ws_pool.clone())
        .with_arbitrageur(build_arbitrageur(sim_section, &feed)?),
    );
    Ok(Planes {
        feed,
        sim,
        api_client,
        ws_pool,
        bridge_metrics,
        state,
    })
}

/// The arbitrageur of the mounted scenario table's chain-999 pools
/// (`services.venue_sim.scenario_file`). No table, or a table with no pool,
/// is a simulator without one. A table that declares pools on a deployment
/// with no V or no engine faucet is a boot error: a declared writer that
/// cannot write must not start as if it could.
fn build_arbitrageur(
    sim_section: &diorama_config::VenueSimSection,
    feed: &Arc<crate::feed::MarketFeed>,
) -> crate::Result<Option<Arc<crate::arbitrage::Arbitrageur>>> {
    let Some(path) = &sim_section.scenario_file else {
        return Ok(None);
    };
    let table = diorama_config::ScenarioTable::load(path)?;
    let Some(declared) = table.pool_chain() else {
        return Ok(None);
    };
    let (Some(anvil_url), Some(engine_admin)) =
        (&sim_section.anvil_url, &sim_section.engine_admin_url)
    else {
        return Err(crate::Error::NotConfigured {
            what: "services.venue_sim.anvil_url and engine_admin_url (the scenario table declares chain-999 pools)",
        });
    };
    let rpc = diorama_anvil::Rpc::new(anvil_url, Duration::from_secs(sim_section.rpc_timeout_secs))?;
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(sim_section.admin_timeout_secs))
        .build()?;
    let chain = Arc::new(crate::arbitrage::AnvilChain::new(rpc, http, engine_admin, declared));
    Ok(crate::arbitrage::Arbitrageur::from_table(&table, chain, feed.clone()).map(Arc::new))
}

/// The arbitrageur's passes, when the deployment has one.
fn spawn_arbitrageur(state: &Arc<crate::api::ApiState>) {
    let Some(arbitrageur) = &state.arbitrage else {
        return;
    };
    tracing::info!(
        kept = %arbitrageur.kept().join(" "),
        "arbitrageur: keeping the scenario table's chain-999 pools at the venue's price (inside each pool's own fee band)"
    );
    tokio::spawn(arbitrageur.clone().run());
}

/// Load the instance and require this pod's wiring to be resolved: one
/// instance file, many readers — the venue engine's and the bridge's
/// references stay unresolved here, by design.
fn load_wiring(config: &std::path::Path) -> crate::Result<diorama_config::Instance> {
    let (cfg, unresolved) = diorama_config::Instance::inspect(config)?;
    if let (Some(chain), Some(sim)) = (cfg.chains.venue.as_ref(), cfg.services.venue_sim.as_ref()) {
        let state_dir = sim.state_dir.to_string_lossy().to_string();
        // The simulator owns the market plane: its REST and WS pools are this
        // pod's wiring too. Omitting them let an unresolved `${HL_INFO_API_URL}`
        // reach the consumer as a literal.
        let mut values: Vec<&str> = chain.source_urls.iter().collect();
        values.extend(chain.api_urls.iter());
        values.extend(chain.ws_urls.iter());
        values.push(&state_dir);
        values.push(sim.engine_admin_url.as_deref().unwrap_or_default());
        values.push(sim.anvil_url.as_deref().unwrap_or_default());
        diorama_config::require_resolved_logged("venue simulator wiring", &values, &unresolved)?;
    }
    Ok(cfg)
}

/// The market plane: REST snapshots + WS pushes (both write the same cache).
fn spawn_market_plane(
    feed: &Arc<crate::feed::MarketFeed>,
    api_client: crate::feed::rest::RestClient,
    ws_pool: diorama_anvil::EndpointPool,
    sim_section: &diorama_config::VenueSimSection,
) {
    let poller = crate::feed::rest::Poller::new(
        feed.clone(),
        api_client,
        Duration::from_millis(sim_section.poll_interval_ms),
    );
    let ws = crate::feed::ws::WsClient::new(feed.clone(), ws_pool);
    tokio::spawn(poller.run());
    tokio::spawn(ws.run());
}

/// The market plane's heartbeat: one INFO line per configured interval naming
/// the live
/// market — each coin's mark and its age (the live-following visibility the
/// WS connect line alone never gives; a scripted coin's mark reads
/// `scripted`).
fn spawn_plane_heartbeat(
    feed: &Arc<crate::feed::MarketFeed>,
    sim: &Arc<crate::sim::Sim>,
    api_url: &str,
    bridge: &Arc<crate::bridge::metrics::BridgeMetrics>,
    interval: Duration,
) {
    let feed = feed.clone();
    let sim = sim.clone();
    let bridge = bridge.clone();
    let via = diorama_devnet::engine::source_host(api_url).to_string();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let now = crate::now_ms();
            let coins: Vec<String> = feed
                .markets
                .iter()
                .map(|c| match (feed.mark(c), feed.stale_ms(c, now)) {
                    (Some(m), age) => format!(
                        "{c}={m}@{}",
                        age.map(|a| format!("{a}ms"))
                            .unwrap_or_else(|| "scripted".to_string())
                    ),
                    _ => format!("{c}=-"),
                })
                .collect();
            // The account plane beside the market plane: the registered
            // accounts, the scenario-owned book levels, and the identity
            // violations (any nonzero value is a construction regression).
            tracing::info!(
                coins = %coins.join(" "),
                via = %via,
                // The chain side beside the market: how old V's newest block
                // is (V mines one a second). The bridge's block lag read 0
                // through a 198 s stall (measured 2026-11-25 13:51-13:53Z):
                // it is caught up to a chain that is not moving.
                v_head_age_s = %bridge
                    .head_age_s(now)
                    .map_or_else(|| "-".to_owned(), |s| s.to_string()),
                v_bridge_lag = bridge.lag_blocks(),
                accounts = sim.metrics.accounts.load(std::sync::atomic::Ordering::Relaxed),
                owned_levels = feed.owned_levels(),
                identity_violations = sim
                    .metrics
                    .identity_violations
                    .load(std::sync::atomic::Ordering::Relaxed),
                "market plane live"
            );
        }
    });
}

/// The Core↔EVM bridge (when V is configured): system-address credits and
/// CoreWriter actions become sim state.
fn spawn_bridge(
    sim_section: &diorama_config::VenueSimSection,
    sim: &Arc<crate::sim::Sim>,
    feed: &Arc<crate::feed::MarketFeed>,
    metrics: &Arc<crate::bridge::metrics::BridgeMetrics>,
) -> crate::Result<()> {
    match &sim_section.anvil_url {
        Some(v_url) => {
            let v =
                diorama_anvil::Rpc::new(v_url, Duration::from_secs(sim_section.rpc_timeout_secs))?;
            let bridge = crate::bridge::Bridge::new(
                v,
                sim.clone(),
                feed.clone(),
                metrics.clone(),
                crate::bridge::BridgePolicy {
                    poll: Duration::from_millis(sim_section.bridge_poll_interval_ms),
                    system_gas_stipend: sim_section.system_gas_stipend_wei,
                },
            )?;
            tokio::spawn(bridge.run());
        }
        None => {
            tracing::warn!("services.sim.anvil_url is not set: the Core<->EVM bridge is disabled");
        }
    }
    Ok(())
}

/// The account plane's self-advance tick: funding + liquidations + persist.
fn spawn_tick(sim: &Arc<crate::sim::Sim>, feed: &Arc<crate::feed::MarketFeed>, tick: Duration) {
    let tick_feed = feed.clone();
    let tick_sim = sim.clone();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(tick);
        loop {
            ticker.tick().await;
            // A coin an account holds or rests an order on keeps its book
            // wanted: the poller refreshes it however long it sits idle.
            match tick_sim.held_coins() {
                Ok(coins) => tick_feed.want_books(coins.iter().map(String::as_str)),
                Err(e) => {
                    tracing::warn!(error = %e, "held coins unavailable; books not kept wanted");
                }
            }
            if let Err(e) = tick_sim.evaluate(&tick_feed) {
                tracing::warn!(error = %e, "sim tick failed; will retry");
            }
        }
    });
}

/// Serve the two listeners: the info API the consumer reads, the control API the
/// harness drives. The handles are the shutdown tail's.
fn serve(
    sim_section: &diorama_config::VenueSimSection,
    state: &Arc<crate::api::ApiState>,
) -> (
    tokio::task::JoinHandle<crate::Result<()>>,
    tokio::task::JoinHandle<crate::Result<()>>,
) {
    let info_addr = format!("{}:{}", sim_section.info.addr, sim_section.info.port);
    let control_addr = format!("{}:{}", sim_section.control.addr, sim_section.control.port);
    let info = tokio::spawn(crate::api::serve(
        info_addr,
        crate::api::info_router(state.clone()),
    ));
    let control = tokio::spawn(crate::api::serve(
        control_addr,
        crate::api::control_router(state.clone()),
    ));
    (info, control)
}

// ---- the engine entry -----------------------------------------------------

/// The Venue Mirror engine's CLI.
#[derive(Parser)]
#[command(name = "diorama-venue-engine", version, about)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

/// The subcommands: `run` | `selftest` (the same shape as the mainnet
/// engine's, minus `rewind` — the venue's journal holds only the engine's own
/// writes, so a parent-diff rewind is not a venue operation).
#[derive(Subcommand)]
enum Cmd {
    /// Run the engine loops and the HTTP API.
    Run {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_INSTANCE_PATH)]
        config: std::path::PathBuf,
    },
    /// Run the forwarder anvil V forks through (bounded attempts, failover
    /// between the instance's fork sources).
    ForkSource {
        #[arg(long, default_value = diorama_config::boot::DEFAULT_INSTANCE_PATH)]
        config: std::path::PathBuf,
    },
    /// End-to-end self test against a public RPC + one scratch Anvil fork.
    Selftest {
        #[arg(long)]
        rpc: String,
        #[arg(long)]
        target_rpc: String,
        #[arg(long, default_value = diorama_config::boot::DEFAULT_INSTANCE_PATH)]
        config: std::path::PathBuf,
        /// Minimum windows to compose (the run continues until a window
        /// composes a change).
        #[arg(long, default_value_t = 5)]
        windows: u64,
        /// The wait bound for one window's source movement (the operator's
        /// observed source cadence, not a code constant).
        #[arg(long)]
        move_wait_secs: u64,
        /// Stop after this many windows even if none composed a change.
        /// `0` = no code-side cap (the process/Job deadline bounds the run).
        #[arg(long, default_value_t = 0)]
        max_windows: u64,
    },
}

/// The Venue Mirror engine's entrypoint (the bin is the shell over this; the
/// same shell as `diorama-mainnet-engine`, R3).
///
/// Boot order: wait for anvil V, assert the chain, reconcile the
/// registry (reset detection + the epoch rule; the reconcile also anchors the
/// epoch pin before any writes exist — the counterpart of the mainnet
/// engine's explicit boot anchor), run the at-pin probes, then serve the HTTP
/// surface and the driver loop. A boot fault is fatal: a driver over the wrong
/// chain or a broken registry must not serve.
///
/// Shutdown mirrors the mainnet engine's: the signal aborts the tasks; every
/// mutation persists its state as it happens (shadow registry, cursor), so
/// there is nothing to drain.
pub async fn main_entry(args: Vec<String>) -> Result<()> {
    diorama_config::boot::init_logging();
    let cli: Cli = boot::parse_cli("diorama-venue-engine", args);
    match cli.cmd {
        Cmd::Run { config } => run(config).await,
        Cmd::ForkSource { config } => diorama_devnet::fork_source::run(&config).await,
        Cmd::Selftest {
            rpc,
            target_rpc,
            config,
            windows,
            move_wait_secs,
            max_windows,
        } => {
            selftest_cmd(
                config,
                crate::selftest::Targets {
                    rpc,
                    anvil: target_rpc,
                },
                windows,
                std::time::Duration::from_secs(move_wait_secs),
                max_windows,
            )
            .await
        }
    }
}

/// The `selftest` subcommand: load the instance, run the scratch-anvil
/// pipeline against the real source, and exit with its verdict.
async fn selftest_cmd(
    config: std::path::PathBuf,
    targets: crate::selftest::Targets,
    windows: u64,
    move_wait: std::time::Duration,
    max_windows: u64,
) -> Result<()> {
    diorama_devnet::engine::selftest_entry(
        &config,
        |cfg, unresolved| {
            // The scratch run's endpoints come from the CLI: only the
            // boundaries `Ctx::new` builds regardless are this command's to
            // require.
            require_wiring(cfg, unresolved, "venue selftest wiring", &[])
                .map_err(crate::error::Error::from)
        },
        move |cfg| {
            Box::pin(crate::selftest::run(
                cfg,
                targets,
                windows,
                move_wait,
                max_windows,
            ))
        },
    )
    .await
}

async fn run(config: std::path::PathBuf) -> Result<()> {
    diorama_devnet::engine::run_engine::<Ctx>(config).await
}

/// This command's wiring, by name: the endpoint values it needs (`endpoints`
/// — empty when the CLI supplies them) plus the state dir, which `Ctx::new`
/// builds unconditionally. Unresolved here is a boot error naming the
/// variable, never a literal used as an endpoint; the other services'
/// references in the same instance file are not this pod's to provide.
fn require_wiring(
    cfg: &diorama_config::Instance,
    unresolved: &[String],
    what: &'static str,
    endpoints: &[&str],
) -> std::result::Result<(), diorama_config::ConfigError> {
    diorama_devnet::engine::require_engine_wiring(cfg, unresolved, what, endpoints, &[])
}

/// The shell's service hooks (`diorama_devnet::engine::EngineService`): the
/// sequence is the spine's; these are V's own pieces.
impl diorama_devnet::engine::EngineService for Ctx {
    fn wiring_label() -> &'static str {
        "venue engine wiring"
    }

    fn urls(cfg: &diorama_config::Instance) -> Result<(diorama_config::Endpoints, String)> {
        Ok(cfg.venue_urls()?)
    }

    fn context(
        cfg: diorama_config::Instance,
        source_urls: &diorama_config::Endpoints,
        target_url: &str,
    ) -> Result<Self> {
        Ctx::new(cfg, source_urls, target_url)
    }

    fn boot(ctx: &Self) -> futures_util::future::BoxFuture<'_, Result<()>> {
        Box::pin(driver::boot(ctx))
    }

    fn log_start(ctx: &Self) {
        tracing::info!(
            source = %diorama_anvil::endpoint_label(ctx.source_rpc.url()),
            target_rpc = %diorama_anvil::endpoint_label(ctx.target_rpc.url()),
            pin = ?diorama_devnet::pin::resolved_pin(&ctx.pin),
            watchlist = ctx.mirror.scope().watch().accounts.len(),
            "mirror engine starting"
        );
    }

    fn spawn_loops(
        ctx: &std::sync::Arc<Ctx>,
    ) -> futures_util::future::BoxFuture<'_, Result<Vec<tokio::task::JoinHandle<()>>>> {
        Box::pin(async move {
            let tasks = vec![
                diorama_devnet::engine::spawn_http(ctx, http::app(ctx.clone())),
                tokio::spawn(driver::follow_loop(ctx.clone())),
                tokio::spawn(driver::mine_loop(ctx.clone())),
                tokio::spawn(crate::feeds::run(ctx.clone())),
            ];
            Ok(tasks)
        })
    }
}
