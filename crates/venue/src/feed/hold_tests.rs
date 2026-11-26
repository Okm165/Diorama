//! A held price's posture and scope ([`super::hold`]): what the served
//! context says, which planes follow, and what the journal keeps.
use super::hold::{Action, Hold, Posture, Scope};
use super::{MarketFeed, Overrides, PriceOverride};
use crate::wire::{test_ctx, L2Book, Level};
use rust_decimal::Decimal;

fn d(s: &str) -> Decimal {
    s.parse().expect("a decimal")
}

fn meta_with(coins: &[&str]) -> crate::wire::Meta {
    let universe: Vec<String> = coins
        .iter()
        .map(|coin| format!(r#"{{"name":"{coin}","szDecimals":2,"maxLeverage":10}}"#))
        .collect();
    serde_json::from_str(&format!(r#"{{"universe":[{}]}}"#, universe.join(", ")))
        .expect("a well-formed meta")
}

/// A HYPE market whose live feed says mark 61.90, oracle 61.93.
fn hype() -> MarketFeed {
    let feed = MarketFeed::memory(vec!["HYPE".into()]);
    feed.put_meta(meta_with(&["HYPE"]), 1_000);
    feed.put_ctx("HYPE".into(), test_ctx("61.90", "61.93"), 1_000);
    feed
}

fn hold(posture: Posture, scope: Scope) -> Hold {
    Hold {
        posture,
        scope,
        since_ms: crate::now_ms(),
        reason: "make price ASSET=WHYPE PCT=-12 MODE=market".into(),
        book: false,
    }
}

fn at(price: &str) -> PriceOverride {
    PriceOverride {
        mark: d(price),
        oracle: d(price),
    }
}

fn served(feed: &MarketFeed) -> crate::wire::AssetCtx {
    feed.meta_and_ctxs()
        .expect("served")
        .1
        .into_iter()
        .next()
        .expect("the HYPE ctx")
}

fn book(bid: &str, ask: &str) -> L2Book {
    let level = |px: &str| Level {
        px: d(px),
        sz: Decimal::from(100),
        n: 1,
    };
    L2Book {
        coin: "HYPE".into(),
        time: 1_000,
        levels: [vec![level(bid)], vec![level(ask)]],
        spread: None,
    }
}

/// The controlled-test posture: the held price is served exactly as an owned
/// one is — mark, oracle, mid — but without `controlOwned`, so the consumer
/// reads it as a market. Funding is not touched by a price hold, so
/// `fundingOwned` stays unset and the served rate is the live venue's.
#[test]
fn a_market_posture_hold_is_served_as_a_market_at_the_held_price() {
    let feed = hype();
    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    let ctx = served(&feed);
    assert_eq!(ctx.mark_px, d("54.4984"));
    assert_eq!(ctx.oracle_px, d("54.4984"));
    assert!(
        !ctx.control_owned,
        "a market-posture hold is served as a market"
    );
    assert!(!ctx.funding_owned, "a price hold does not own funding");
    assert!(!feed.market_is_owned("HYPE"));
    assert_eq!(
        feed.all_mids().0.get("HYPE"),
        Some(&d("54.4984")),
        "allMids serves the held price"
    );

    // The same number held in the default posture is served owned.
    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Owned, Scope::Asset))
        .expect("held");
    assert!(
        served(&feed).control_owned,
        "the default posture is unchanged"
    );
    assert!(feed.market_is_owned("HYPE"));
}

/// The live feed keeps landing under a hold (the stamps advance, so the
/// account plane's served `time` stays an honest observation) and is never
/// served for the coin until the hand-back — in either posture.
#[test]
fn the_live_feed_does_not_overwrite_a_held_price_until_the_hand_back() {
    let feed = hype();
    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    feed.put_ctx("HYPE".into(), test_ctx("62.40", "62.41"), 9_000);
    feed.put_mids([("HYPE".to_string(), d("62.40"))].into(), 9_000);

    assert_eq!(
        served(&feed).mark_px,
        d("54.4984"),
        "the held price wins over a live update"
    );
    assert_eq!(feed.mark("HYPE"), Some(d("54.4984")));
    assert_eq!(feed.all_mids().0.get("HYPE"), Some(&d("54.4984")));
    assert_eq!(
        feed.live_oracle("HYPE"),
        Some(d("62.41")),
        "the live feed is cached underneath"
    );
    assert_eq!(
        feed.last_ctx_at("HYPE"),
        Some(9_000),
        "the live stamp advances"
    );

    feed.clear_price("HYPE").expect("handed back");
    let ctx = served(&feed);
    assert_eq!(
        ctx.mark_px,
        d("62.40"),
        "the hand-back serves the live market again"
    );
    assert!(!ctx.control_owned);
}

/// The book a held price moves with it carries the hold's posture; a book
/// scripted by `/control/set_book` is a control write and is served owned
/// whatever the price's posture.
#[test]
fn a_scripted_book_is_a_control_write_unless_it_is_the_market_moves_own() {
    let feed = hype();
    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    feed.own_move_book(&book("54.49", "54.51"))
        .expect("the move's book");
    let ctx = served(&feed);
    assert!(
        !ctx.control_owned,
        "the move's own book keeps the market posture"
    );
    assert_eq!(
        ctx.mid_px,
        Some(d("54.50")),
        "the served mid is the held book's"
    );

    feed.own_book(&book("50", "51")).expect("a set_book write");
    assert!(
        served(&feed).control_owned,
        "a set_book over a market move is a control write"
    );
    assert_eq!(feed.scripted_books(), vec!["HYPE".to_string()]);
}

/// The scope decides which planes follow: a hold of the whole asset is the
/// pool's and the chain print's reference; a perp-only hold (`make basis`)
/// is not — they stay on the live market, which is the basis it opens.
#[test]
fn a_perp_only_hold_is_not_followed_by_the_planes_that_follow_the_asset() {
    let feed = hype();
    feed.hold_price("HYPE", at("62.4254"), hold(Posture::Market, Scope::Perp))
        .expect("held");
    assert_eq!(
        served(&feed).mark_px,
        d("62.4254"),
        "the venue's perp is moved"
    );
    assert_eq!(
        feed.asset_hold_oracle("HYPE"),
        None,
        "the other planes are not"
    );
    assert_eq!(feed.live_oracle("HYPE"), Some(d("61.93")));

    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    assert_eq!(feed.asset_hold_oracle("HYPE"), Some(d("54.4984")));
}

/// The journal is the scenario record a market-posture hold leaves: every
/// hold and release with its posture, scope and reason, kept through a
/// hand-back and a reset.
#[test]
fn the_journal_keeps_every_hold_and_release_through_a_reset() {
    let feed = hype();
    feed.hold_price("HYPE", at("59.4"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
        .expect("held");
    feed.clear_price("HYPE").expect("handed back");
    feed.clear_price("HYPE")
        .expect("a second hand-back is a no-op");
    feed.hold_price("HYPE", at("62.4254"), hold(Posture::Owned, Scope::Perp))
        .expect("held");
    feed.clear_overrides().expect("reset");

    let journal = feed.journal();
    let actions: Vec<Action> = journal.iter().map(|e| e.action).collect();
    assert_eq!(
        actions,
        [
            Action::Hold,
            Action::Hold,
            Action::Release,
            Action::Hold,
            Action::Reset
        ],
        "a hand-back of nothing is not an entry"
    );
    assert_eq!(journal[0].posture, Some(Posture::Market));
    assert_eq!(journal[1].mark, Some(d("54.4984")));
    assert_eq!(
        journal[2].posture,
        Some(Posture::Market),
        "a release names what it released"
    );
    assert_eq!(journal[3].scope, Some(Scope::Perp));
    assert_eq!(
        journal[0].reason.as_deref(),
        Some("make price ASSET=WHYPE PCT=-12 MODE=market")
    );
    assert!(feed.holds().is_empty(), "the reset dropped the hold");
}

/// A state file is a scenario's memory: the hold's posture and the journal
/// come back with a restarted simulator, and a file written before postures
/// existed reads every held price as owned.
#[test]
fn a_restart_keeps_the_posture_and_the_journal_and_an_old_state_file_reads_owned() {
    let dir = std::env::temp_dir().join(format!("venue-feed-hold-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("feed.json");
    {
        let feed = MarketFeed::load(path.clone(), vec!["HYPE".into()]).expect("a fresh feed");
        feed.hold_price("HYPE", at("54.4984"), hold(Posture::Market, Scope::Asset))
            .expect("held");
    }
    let feed = MarketFeed::load(path, vec!["HYPE".into()]).expect("reloaded");
    let holds = feed.holds();
    assert_eq!(holds.len(), 1);
    assert_eq!(holds[0].2.posture, Posture::Market);
    assert_eq!(feed.journal().len(), 1);
    let _ = std::fs::remove_dir_all(&dir);

    let old: Overrides = serde_json::from_str(r#"{"prices":{"HYPE":{"mark":"54","oracle":"54"}}}"#)
        .expect("an old state file");
    assert!(
        old.control_owns("HYPE", false),
        "a price with no provenance is owned"
    );
}
