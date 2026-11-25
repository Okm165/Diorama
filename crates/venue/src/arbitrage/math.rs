//! The pool's arithmetic: a v3 `sqrtPriceX96` as the asset's price, a price
//! as the `sqrtPriceX96` a swap is limited to, and the fee-band test.
//!
//! Pure and integer: the price a swap is sent to must be the price the band
//! test reads back, so neither side goes through a float.
use alloy_primitives::ruint::UintTryFrom;
use alloy_primitives::{U256, U512};
use rust_decimal::Decimal;

/// The fractional digits a pool price is carried at.
const PRICE_SCALE: u32 = 18;
/// `10^18`, the price scale as a factor.
const PRICE_UNIT: u64 = 1_000_000_000_000_000_000;
/// Fee tiers are parts per million (`fee()` on a v3 pool: 3000 = 0.30 %).
const FEE_SCALE: u32 = 6;
/// The largest token decimals the arithmetic is sized for (`10^36` beside a
/// 160-bit square root stays inside 512 bits). No listed token exceeds 18.
const MAX_DECIMALS: u8 = 36;

/// The v3 price bounds (`TickMath.MIN_SQRT_RATIO` / `MAX_SQRT_RATIO`): a swap's
/// limit must lie strictly inside them.
const MIN_SQRT_RATIO: U256 = U256::from_limbs([4_295_128_739, 0, 0, 0]);
const MAX_SQRT_RATIO: U256 = U256::from_limbs([
    0x5d95_1d52_6398_8d26,
    0xefd1_fc6a_5064_8849,
    0xfffd_8963,
    0,
]);

/// How one asset sits in its pool: which token it is, and both tokens'
/// decimals. The price is always quote tokens per one whole asset token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Orientation {
    /// The asset is the pool's `token0` (else `token1`).
    pub base_is_token0: bool,
    pub decimals0: u8,
    pub decimals1: u8,
}

impl Orientation {
    fn sized(self) -> Option<Self> {
        (self.decimals0 <= MAX_DECIMALS && self.decimals1 <= MAX_DECIMALS).then_some(self)
    }
}

fn pow10(exp: u32) -> U512 {
    U512::from(10u8).pow(U512::from(exp))
}

/// `2^192`: a `sqrtPriceX96` squared carries this factor.
fn q192() -> U512 {
    U512::from(1u8) << 192usize
}

/// The asset's price at `sqrt_price_x96`, in whole quote tokens per whole
/// asset token (floored at 18 fractional digits). `None` for a zero price or
/// one that does not fit a decimal — a pool this harness does not price.
pub(crate) fn price_at(sqrt_price_x96: U256, o: Orientation) -> Option<Decimal> {
    let o = o.sized()?;
    if sqrt_price_x96.is_zero() {
        return None;
    }
    let sqrt = U512::from(sqrt_price_x96);
    // token1 per token0, whole tokens: sqrt² / 2^192 × 10^(d0 − d1).
    let one_per_zero_num = sqrt * sqrt * pow10(u32::from(o.decimals0));
    let one_per_zero_den = q192() * pow10(u32::from(o.decimals1));
    let (num, den) = if o.base_is_token0 {
        (one_per_zero_num, one_per_zero_den)
    } else {
        (one_per_zero_den, one_per_zero_num)
    };
    let scaled = num * U512::from(PRICE_UNIT) / den;
    let scaled = i128::try_from(u128::try_from(scaled).ok()?).ok()?;
    let price = Decimal::try_from_i128_with_scale(scaled, PRICE_SCALE).ok()?;
    (!price.is_zero()).then_some(price)
}

/// The `sqrtPriceX96` at which the asset's price is `price` (floored): the
/// limit a swap to that price is sent with. `None` for a non-positive price
/// or one outside the pool's representable range.
pub(crate) fn sqrt_price_for(price: Decimal, o: Orientation) -> Option<U256> {
    let o = o.sized()?;
    if price <= Decimal::ZERO {
        return None;
    }
    // price = mantissa / 10^scale, exactly.
    let mantissa = U512::from(u128::try_from(price.mantissa()).ok()?);
    let scale = pow10(price.scale());
    let (d0, d1) = (pow10(u32::from(o.decimals0)), pow10(u32::from(o.decimals1)));
    // token1 per token0 in raw units: price × 10^(d1 − d0) when the asset is
    // token0, its reciprocal × 10^(d1 − d0) when it is token1.
    let (num, den) = if o.base_is_token0 {
        (mantissa * d1, scale * d0)
    } else {
        (scale * d1, mantissa * d0)
    };
    let sqrt = isqrt(num * q192() / den);
    let sqrt = U256::uint_try_from(sqrt).ok()?;
    (sqrt > MIN_SQRT_RATIO && sqrt < MAX_SQRT_RATIO).then_some(sqrt)
}

/// The integer square root (floor), by Newton's iteration from above.
fn isqrt(n: U512) -> U512 {
    if n.is_zero() {
        return U512::ZERO;
    }
    // 2^ceil(bits / 2) is at or above the root, so the iteration only falls.
    let mut x = U512::from(1u8) << n.bit_len().div_ceil(2);
    loop {
        let next = (x + n / x) >> 1usize;
        if next >= x {
            return x;
        }
        x = next;
    }
}

/// How far the pool is from the reference: `pool / reference − 1`.
pub(crate) fn gap(pool: Decimal, reference: Decimal) -> Option<Decimal> {
    pool.checked_div(reference)?.checked_sub(Decimal::ONE)
}

/// The pool's own fee band, as a fraction of the reference (`fee()` is parts
/// per million).
pub(crate) fn band(fee_pips: u32) -> Decimal {
    Decimal::new(i64::from(fee_pips), FEE_SCALE)
}

/// Whether a pool `gap` away from its reference is outside its own fee band —
/// the one threshold the arbitrageur has, and the test the attestation
/// applies. On the band's edge is inside: a trade there earns nothing.
pub(crate) fn outside_band(gap: Decimal, fee_pips: u32) -> bool {
    gap.abs() > band(fee_pips)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    const WHYPE_USDC: Orientation = Orientation {
        base_is_token0: true,
        decimals0: 18,
        decimals1: 6,
    };
    /// USDC is token0 and USDT0 (the asset) token1; both carry 6 decimals.
    const USDT0_USDC: Orientation = Orientation {
        base_is_token0: false,
        decimals0: 6,
        decimals1: 6,
    };

    fn d(s: &str) -> Decimal {
        Decimal::from_str(s).expect("a decimal")
    }
    fn u(s: &str) -> U256 {
        U256::from_str(s).expect("an integer")
    }

    /// The live pools' own words (chain 999, 2026-11-25): the prices this
    /// module reads are the prices `make substrate-attest` printed from the
    /// same `slot0`.
    #[test]
    fn the_live_slot0_words_read_as_the_attested_prices() {
        let whype = price_at(u("619860808993757106013210"), WHYPE_USDC).expect("a price");
        assert_eq!(whype.round_dp(6), d("61.210960"));
        let usdt = price_at(u("79273070538334161360818581645"), USDT0_USDC).expect("a price");
        assert_eq!(usdt.round_dp(6), d("0.998867"));
    }

    /// The limit a swap is sent with is the integer the scenario verb's own
    /// arithmetic produced for the same price (`isqrt(raw × 2^192)`), for the
    /// asset on either side of the pool; the quoter and the router took these
    /// exact words as price limits.
    #[test]
    fn a_price_becomes_the_limit_the_router_was_measured_with() {
        assert_eq!(
            sqrt_price_for(d("61.932"), WHYPE_USDC),
            Some(u("623500974077801993184877"))
        );
        assert_eq!(
            sqrt_price_for(d("0.998975"), USDT0_USDC),
            Some(u("79268798188897444128267374170"))
        );
        assert_eq!(
            sqrt_price_for(d("0.97"), USDT0_USDC),
            Some(u("80444010979441444263624219665"))
        );
    }

    /// A swap sent to a price reads back as that price: the band test after a
    /// correction sees a pool at its reference, to the eighteenth digit's
    /// flooring.
    #[test]
    fn a_limit_reads_back_as_its_price() {
        for (price, o) in [
            ("61.932", WHYPE_USDC),
            ("0.998975", USDT0_USDC),
            ("0.000012345678", WHYPE_USDC),
            ("104250.5", WHYPE_USDC),
        ] {
            let price = d(price);
            let back = price_at(sqrt_price_for(price, o).expect("a limit"), o).expect("a price");
            let off = gap(back, price).expect("a gap").abs();
            assert!(off < d("0.000000000001"), "{price} read back as {back}");
        }
    }

    #[test]
    fn what_is_not_a_price_has_no_limit_and_no_reading() {
        assert_eq!(sqrt_price_for(Decimal::ZERO, WHYPE_USDC), None);
        assert_eq!(sqrt_price_for(d("-1"), WHYPE_USDC), None);
        assert_eq!(price_at(U256::ZERO, WHYPE_USDC), None);
        let unsized_pool = Orientation {
            decimals0: 77,
            ..WHYPE_USDC
        };
        assert_eq!(price_at(u("619860808993757106013210"), unsized_pool), None);
        assert_eq!(sqrt_price_for(d("1"), unsized_pool), None);
        // A price whose limit would leave the pool's own range.
        assert_eq!(sqrt_price_for(d("0.0000000000000000000000000001"), WHYPE_USDC), None);
    }

    #[test]
    fn the_integer_root_is_the_floor() {
        for n in [0u64, 1, 2, 3, 4, 15, 16, 17, 99, 100, 101, u64::MAX] {
            let root = isqrt(U512::from(n));
            assert!(root * root <= U512::from(n));
            let next = root + U512::from(1u8);
            assert!(next * next > U512::from(n), "isqrt({n})");
        }
    }

    /// The band is the pool's own fee tier and nothing else, and it is the
    /// attestation's test: `abs(pool / oracle − 1) > fee / 1e6` is outside.
    #[test]
    fn the_band_is_the_pools_fee_tier() {
        assert_eq!(band(3000), d("0.003"));
        assert_eq!(band(100), d("0.0001"));
        // Today's evidence: 61.210960 against 61.9995 is −1.272 %, outside 0.30 %.
        let today = gap(d("61.210960"), d("61.9995")).expect("a gap");
        assert_eq!((today * d("100")).round_dp(3), d("-1.272"));
        assert!(outside_band(today, 3000));
        // On the edge is inside; one step past it is outside, on either side.
        assert!(!outside_band(d("0.003"), 3000));
        assert!(!outside_band(d("-0.003"), 3000));
        assert!(outside_band(d("0.0030000001"), 3000));
        assert!(outside_band(d("-0.0030000001"), 3000));
        assert!(!outside_band(Decimal::ZERO, 100));
    }

    /// Why a correction stops at the reference and not at a real
    /// arbitrageur's edge: its no-trade interval is
    /// `[reference × (1 − fee), reference / (1 − fee)]`, and the upper end is
    /// already outside the symmetric band the consumer and the attestation
    /// test, while the lower end sits on the band with nothing to spare.
    #[test]
    fn a_real_arbitrageurs_edge_is_not_inside_the_tested_band() {
        let fee = band(3000);
        let reference = d("61.932");
        let upper_edge = reference / (Decimal::ONE - fee);
        let lower_edge = reference * (Decimal::ONE - fee);
        assert!(outside_band(gap(upper_edge, reference).expect("a gap"), 3000));
        let at_lower = gap(lower_edge, reference).expect("a gap");
        assert!(!outside_band(at_lower, 3000));
        // One oracle tick against it (HYPE's price step is 0.001) and the
        // lower edge is outside too.
        assert!(outside_band(gap(lower_edge, reference + d("0.001")).expect("a gap"), 3000));
        // The reference itself keeps the whole tier on both sides.
        assert_eq!(gap(reference, reference), Some(Decimal::ZERO));
    }
}
