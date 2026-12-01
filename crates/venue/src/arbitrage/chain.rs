//! The arbitrageur's chain: anvil V and the engine's faucet.
//!
//! The same calls `scripts/price.sh` used to make with `cast` — the pool's
//! `slot0`, an `approve`, SwapRouter02's `exactInputSingle` with a
//! `sqrtPriceLimitX96`, from the same account, with the engine's
//! `POST /admin/deal` as the faucet — now made from one place, and sized
//! first: the quoter answers the exact input a move takes, so a move that
//! cannot be funded is refused before anything is sent.
use super::{Chain, Fault, Leg, PoolFacts, Reach};
use crate::error::{Error, Result};
use alloy_primitives::aliases::{U160, U24};
use alloy_primitives::ruint::UintTryFrom;
use alloy_primitives::{Address, U256};
use alloy_rpc_types_eth::TransactionRequest;
use alloy_sol_types::{sol, SolCall};
use diorama_anvil::Rpc;
use diorama_config::ScenarioChain;
use futures_util::future::BoxFuture;

sol! {
    interface V3Pool {
        function token0() external view returns (address);
        function token1() external view returns (address);
        function fee() external view returns (uint24);
        function slot0() external view returns (
            uint160 sqrtPriceX96,
            int24 tick,
            uint16 observationIndex,
            uint16 observationCardinality,
            uint16 observationCardinalityNext,
            uint8 feeProtocol,
            bool unlocked
        );
    }

    interface Erc20 {
        function decimals() external view returns (uint8);
        function balanceOf(address owner) external view returns (uint256);
        function allowance(address owner, address spender) external view returns (uint256);
        function approve(address spender, uint256 amount) external returns (bool);
    }

    struct ExactInputSingleParams {
        address tokenIn;
        address tokenOut;
        uint24 fee;
        address recipient;
        uint256 amountIn;
        uint256 amountOutMinimum;
        uint160 sqrtPriceLimitX96;
    }

    interface SwapRouter {
        function exactInputSingle(ExactInputSingleParams params) external payable returns (uint256 amountOut);
    }

    struct QuoteExactOutputSingleParams {
        address tokenIn;
        address tokenOut;
        uint256 amount;
        uint24 fee;
        uint160 sqrtPriceLimitX96;
    }

    interface Quoter {
        function quoteExactOutputSingle(QuoteExactOutputSingleParams params) external returns (
            uint256 amountIn,
            uint160 sqrtPriceX96After,
            uint32 initializedTicksCrossed,
            uint256 gasEstimate
        );
    }
}

/// An output no pool holds. Asked for it with a price limit, the quoter's
/// swap ends at the limit and answers the input that took it there — the
/// exact amount the router's price-limited swap consumes (measured on V,
/// 2026-11-25: quoted 14,146.271607 USDC; one unit less and the router's swap
/// stopped short). Below 2^255, as the quoter's signed amount requires.
const UNBOUNDED_OUTPUT: U256 = U256::from_limbs([0, 0, 0, 1 << 8]);

/// V, the router and quoter of the scenario table, the arbitrageur's account,
/// and the engine's faucet.
pub(crate) struct AnvilChain {
    rpc: Rpc,
    http: reqwest::Client,
    /// The engine's `POST /admin/deal`.
    faucet_url: String,
    account: Address,
    router: Address,
    quoter: Address,
    gas_stipend: U256,
}

impl AnvilChain {
    pub(crate) fn new(
        rpc: Rpc,
        http: reqwest::Client,
        engine_admin: &str,
        declared: &ScenarioChain,
    ) -> Self {
        Self {
            rpc,
            http,
            faucet_url: format!("{}/admin/deal", engine_admin.trim_end_matches('/')),
            account: declared.arbitrageur.account,
            router: declared.swap_router,
            quoter: declared.swap_quoter,
            gas_stipend: declared.arbitrageur.gas_stipend_wei,
        }
    }

    async fn read_facts(&self, pool: Address) -> Result<PoolFacts> {
        let token0 = self.rpc.call_decode(pool, &V3Pool::token0Call {}).await?;
        let token1 = self.rpc.call_decode(pool, &V3Pool::token1Call {}).await?;
        let fee = self.rpc.call_decode(pool, &V3Pool::feeCall {}).await?;
        Ok(PoolFacts {
            token0,
            token1,
            decimals0: self.rpc.call_decode(token0, &Erc20::decimalsCall {}).await?,
            decimals1: self.rpc.call_decode(token1, &Erc20::decimalsCall {}).await?,
            fee_pips: fee.to::<u32>(),
        })
    }

    async fn quote(&self, leg: Leg, target: U256) -> Result<Reach> {
        let call = Quoter::quoteExactOutputSingleCall {
            params: QuoteExactOutputSingleParams {
                tokenIn: leg.token_in,
                tokenOut: leg.token_out,
                amount: UNBOUNDED_OUTPUT,
                fee: U24::from(leg.fee_pips),
                sqrtPriceLimitX96: limit(target)?,
            },
        };
        let quoted = self.rpc.call_decode(self.quoter, &call).await?;
        Ok(Reach {
            amount_in: quoted.amountIn,
            sqrt_after: U256::from(quoted.sqrtPriceX96After),
        })
    }

    /// The faucet: the engine sets the account's balance of `token`.
    async fn deal(&self, token: Address, amount: U256) -> Result<()> {
        let body = deal_request(token, self.account, amount);
        let response = self.http.post(&self.faucet_url).json(&body).send().await?;
        let status = response.status();
        let answer = response.text().await?;
        let dealt = serde_json::from_str::<serde_json::Value>(&answer)
            .ok()
            .is_some_and(|outcome| outcome["ok"] == serde_json::Value::Bool(true));
        if status.is_success() && dealt {
            return Ok(());
        }
        Err(Fault::Faucet {
            token,
            status: status.as_u16(),
            answer: diorama_anvil::truncate(&answer, 200).to_string(),
        }
        .into())
    }

    /// The account pays gas on V: keep it at the declared stipend (the rule
    /// the Core↔EVM system addresses follow — top up below it, not at zero).
    async fn ensure_gas(&self) -> Result<()> {
        if self.rpc.balance_latest(self.account).await? < self.gas_stipend {
            self.rpc
                .anvil_set_balance(self.account, self.gas_stipend)
                .await?;
        }
        Ok(())
    }

    /// The router may pull `amount` of `token`: one standing approval, made
    /// when the allowance is short of what a swap offers.
    async fn ensure_allowance(&self, token: Address, amount: U256) -> Result<()> {
        let allowance = Erc20::allowanceCall {
            owner: self.account,
            spender: self.router,
        };
        if self.rpc.call_decode(token, &allowance).await? >= amount {
            return Ok(());
        }
        let approve = Erc20::approveCall {
            spender: self.router,
            amount: U256::MAX,
        };
        self.send(token, approve.abi_encode()).await
    }

    async fn send(&self, to: Address, input: Vec<u8>) -> Result<()> {
        let tx = TransactionRequest::default()
            .from(self.account)
            .to(to)
            .input(input.into());
        self.rpc.send_transaction_confirmed(tx).await?;
        Ok(())
    }

    async fn send_swap(&self, leg: Leg, amount_in: U256, target: U256) -> Result<()> {
        self.ensure_gas().await?;
        self.ensure_allowance(leg.token_in, amount_in).await?;
        let swap = SwapRouter::exactInputSingleCall {
            params: ExactInputSingleParams {
                tokenIn: leg.token_in,
                tokenOut: leg.token_out,
                fee: U24::from(leg.fee_pips),
                recipient: self.account,
                amountIn: amount_in,
                // The price limit is the bound on what this swap may pay.
                amountOutMinimum: U256::ZERO,
                sqrtPriceLimitX96: limit(target)?,
            },
        };
        self.send(self.router, swap.abi_encode()).await
    }
}

/// The engine's `POST /admin/deal` body (`diorama_devnet::deal::DealRequest`).
fn deal_request(token: Address, to: Address, amount: U256) -> serde_json::Value {
    serde_json::json!({ "token": token, "to": to, "amount": amount })
}

/// A price limit as the pool's 160-bit word.
fn limit(target: U256) -> Result<U160> {
    U160::uint_try_from(target).map_err(|_| Error::Overflow {
        what: "a sqrtPriceX96 limit",
    })
}

impl Chain for AnvilChain {
    fn pool_facts(&self, pool: Address) -> BoxFuture<'_, Result<PoolFacts>> {
        Box::pin(self.read_facts(pool))
    }

    fn decimals(&self, token: Address) -> BoxFuture<'_, Result<u8>> {
        Box::pin(async move { Ok(self.rpc.call_decode(token, &Erc20::decimalsCall {}).await?) })
    }

    fn sqrt_price(&self, pool: Address) -> BoxFuture<'_, Result<U256>> {
        Box::pin(async move {
            let slot0 = self.rpc.call_decode(pool, &V3Pool::slot0Call {}).await?;
            Ok(U256::from(slot0.sqrtPriceX96))
        })
    }

    fn input_to_reach(&self, leg: Leg, target: U256) -> BoxFuture<'_, Result<Reach>> {
        Box::pin(self.quote(leg, target))
    }

    fn balance(&self, token: Address) -> BoxFuture<'_, Result<U256>> {
        Box::pin(async move {
            let call = Erc20::balanceOfCall {
                owner: self.account,
            };
            Ok(self.rpc.call_decode(token, &call).await?)
        })
    }

    fn refill(&self, token: Address, amount: U256) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.deal(token, amount))
    }

    fn swap(&self, leg: Leg, amount_in: U256, target: U256) -> BoxFuture<'_, Result<()>> {
        Box::pin(self.send_swap(leg, amount_in, target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The quote asks for an output of 2^200: more than any pool holds, and
    /// inside the quoter's signed range.
    #[test]
    fn the_unbounded_output_is_two_to_the_two_hundredth() {
        assert_eq!(UNBOUNDED_OUTPUT, U256::from(1u8) << 200usize);
        assert!(UNBOUNDED_OUTPUT < U256::from(1u8) << 255usize);
    }

    /// The calls are the ones the scenario verb sent with `cast`: the same
    /// selectors reach the same router and quoter.
    #[test]
    fn the_router_and_quoter_calls_carry_their_measured_selectors() {
        // exactInputSingle((address,address,uint24,address,uint256,uint256,uint160))
        assert_eq!(SwapRouter::exactInputSingleCall::SELECTOR, [0x04, 0xe4, 0x5a, 0xaf]);
        // quoteExactOutputSingle((address,address,uint256,uint24,uint160))
        assert_eq!(Quoter::quoteExactOutputSingleCall::SELECTOR, [0xbd, 0x21, 0x70, 0x4a]);
    }

    /// The refill is the engine's own faucet request: the body this module
    /// posts is the one `POST /admin/deal` deserializes, unknown keys refused.
    #[test]
    fn the_refill_is_the_engines_deal_request() {
        let token = Address::repeat_byte(0x55);
        let account = Address::repeat_byte(0xa1);
        let million_usdc = U256::from(1_000_000_000_000u64);
        let body = deal_request(token, account, million_usdc);
        let parsed: diorama_devnet::deal::DealRequest =
            serde_json::from_value(body).expect("the engine reads the body");
        assert_eq!((parsed.token, parsed.to, parsed.amount), (token, account, million_usdc));
    }

    #[test]
    fn a_limit_wider_than_the_pools_word_is_refused() {
        assert!(limit(U256::from(1u8) << 159usize).is_ok());
        assert!(limit(U256::from(1u8) << 160usize).is_err());
    }
}
