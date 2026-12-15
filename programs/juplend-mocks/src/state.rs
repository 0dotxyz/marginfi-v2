use anchor_lang::prelude::*;
use fixed::types::I80F48;

// Account discriminator from JupLend IDL for `Lending`.
// Anchor discriminator = sha256("account:Lending")[0..8].
pub const LENDING_DISCRIMINATOR: [u8; 8] = [135, 199, 82, 16, 249, 131, 182, 241];

// Anchor discriminator = sha256("account:TokenReserve")[0..8].
pub const TOKEN_RESERVE_DISCRIMINATOR: [u8; 8] = [21, 18, 59, 135, 120, 20, 31, 12];
pub const REWARDS_RATE_MODEL_DISCRIMINATOR: [u8; 8] = [166, 72, 71, 131, 172, 74, 166, 181];
pub const RATE_MODEL_DISCRIMINATOR: [u8; 8] = [94, 3, 203, 219, 107, 137, 4, 162];
pub const LIQUIDITY_DISCRIMINATOR: [u8; 8] = [54, 252, 249, 226, 137, 172, 121, 58];
pub const SUPPLY_POSITION_DISCRIMINATOR: [u8; 8] = [202, 219, 136, 118, 61, 177, 21, 146];

// Offsets and lengths include the 8-byte Anchor account discriminator.
pub const LIQUIDITY_STATUS_OFFSET: usize = 8 + 32 + 32;
pub const RESERVE_INTERACTING_PROTOCOL_OFFSET: usize =
    8 + core::mem::offset_of!(TokenReserve, interacting_protocol);
pub const RESERVE_LEN: usize = 8 + core::mem::size_of::<TokenReserve>();
pub const SUPPLY_POSITION_STATUS_OFFSET: usize = 123;

/// Precision used for exchange prices in JupLend (1e12).
///
/// Source: JupLend lending program constant `EXCHANGE_PRICES_PRECISION`.
pub const EXCHANGE_PRICES_PRECISION: u128 = 1_000_000_000_000;

/// Pure helper for JupLend withdraw preview math.
///
/// Formula (1e12 precision): `shares = ceil(assets * 1e12 / token_exchange_price)`.
#[inline]
pub fn expected_shares_for_withdraw_from_rate(
    assets: u64,
    token_exchange_price: u64,
) -> Option<u64> {
    let token_exchange_price = token_exchange_price as u128;
    if token_exchange_price == 0 {
        return None;
    }

    let numerator = (assets as u128)
        .checked_mul(EXCHANGE_PRICES_PRECISION)?
        .checked_add(token_exchange_price - 1)?;

    let shares_u128 = numerator.checked_div(token_exchange_price)?;

    shares_u128.try_into().ok()
}

/// Pure helper for JupLend redeem preview math.
///
/// Formula (1e12 precision): `assets = floor(shares * token_exchange_price / 1e12)`.
#[inline]
pub fn expected_assets_for_redeem_from_rate(shares: u64, token_exchange_price: u64) -> Option<u64> {
    let token_exchange_price = token_exchange_price as u128;
    if token_exchange_price == 0 {
        return None;
    }

    let assets_u128 = (shares as u128)
        .checked_mul(token_exchange_price)?
        .checked_div(EXCHANGE_PRICES_PRECISION)?;

    assets_u128.try_into().ok()
}

/// Pure helper for JupLend deposit preview math.
///
/// Mirrors lending + liquidity two-step conversion:
/// ```text
/// raw    = floor(assets * 1e12 / liquidity_exchange_price)
/// norm   = floor(raw * liquidity_exchange_price / 1e12)
/// shares = floor(norm * 1e12 / token_exchange_price)
/// ```
#[inline]
pub fn expected_shares_for_deposit_from_rates(
    assets: u64,
    liquidity_exchange_price: u64,
    token_exchange_price: u64,
) -> Option<u64> {
    let liquidity_ex_price = liquidity_exchange_price as u128;
    let token_ex_price = token_exchange_price as u128;
    if liquidity_ex_price == 0 || token_ex_price == 0 {
        return None;
    }

    let registered_amount_raw = (assets as u128)
        .checked_mul(EXCHANGE_PRICES_PRECISION)?
        .checked_div(liquidity_ex_price)?;

    let registered_amount = registered_amount_raw
        .checked_mul(liquidity_ex_price)?
        .checked_div(EXCHANGE_PRICES_PRECISION)?;

    let shares_u128 = registered_amount
        .checked_mul(EXCHANGE_PRICES_PRECISION)?
        .checked_div(token_ex_price)?;

    shares_u128.try_into().ok()
}

/// Minimal representation of the on-chain JupLend `Lending` account.
///
/// Notes:
/// - We intentionally use a **zero-copy** layout here to match how other integrations load large
///   external accounts (and to avoid paying Borsh (de)serialization cost on every access).
/// - `repr(C, packed)` keeps the byte layout identical to a field-by-field serialization
///   (i.e. no implicit padding). This is important because `Pubkey` has alignment=1 while `u64`
///   has alignment=8; using plain `repr(C)` would insert padding before the first `u64`.
#[account(zero_copy, discriminator = &LENDING_DISCRIMINATOR)]
#[repr(C, packed)]
pub struct Lending {
    pub mint: Pubkey,
    pub f_token_mint: Pubkey,

    pub lending_id: u16,

    /// number of decimals for the fToken, same as underlying mint
    pub decimals: u8,

    /// PDA of rewards rate model (LRRM)
    pub rewards_rate_model: Pubkey,

    /// exchange price in the liquidity layer (no rewards)
    pub liquidity_exchange_price: u64,

    /// exchange price between fToken and underlying (with rewards)
    pub token_exchange_price: u64,

    /// unix timestamp when exchange prices were updated last
    pub last_update_timestamp: u64,

    pub token_reserves_liquidity: Pubkey,
    pub supply_position_on_liquidity: Pubkey,

    pub bump: u8,
}

impl Lending {
    /// Returns true if the lending exchange rate is not updated for the current timestamp.
    ///
    /// Note that we allow last_update_timestamp to be in the *future* compared to the current timestamp.
    /// This is useful for the external callers of the functions we expose, such as try_from_bank(),
    /// because they do not have to synchronize their clock before every call.
    #[inline]
    pub fn is_stale(&self, current_timestamp: i64) -> bool {
        (self.last_update_timestamp as i64) < current_timestamp
    }

    /// Expected fToken shares minted when depositing `assets` underlying.
    ///
    /// Mirrors JupLend's actual deposit flow: **round down** via the liquidity layer.
    ///
    /// The deposit goes through a two-step conversion in the liquidity layer before
    /// computing shares. The intermediate floor divisions can cause up to 1 unit of
    /// rounding loss vs the naive single-step formula when exchange prices != 1e12.
    ///
    /// Formula (1e12 precision):
    /// ```text
    /// raw   = floor(assets * 1e12 / liquidity_exchange_price)
    /// norm  = floor(raw * liquidity_exchange_price / 1e12)
    /// shares = floor(norm * 1e12 / token_exchange_price)
    /// ```
    /// https://github.com/Instadapp/fluid-solana-programs/blob/830458299be42eaeb6e1fe8fef6aa23444430a10/programs/lending/src/utils/deposit.rs#L68-L86
    #[inline]
    pub fn expected_shares_for_deposit(&self, assets: u64) -> Option<u64> {
        expected_shares_for_deposit_from_rates(
            assets,
            self.liquidity_exchange_price,
            self.token_exchange_price,
        )
    }

    /// Expected fToken shares burned when withdrawing `assets` underlying.
    ///
    /// Mirrors JupLend's ERC-4626 style `preview_withdraw` semantics: **round up**.
    ///
    /// Formula (1e12 precision): `shares = ceil(assets * 1e12 / token_exchange_price)`.
    ///
    /// # Ceiling Division Implementation
    ///
    /// Uses the standard integer ceiling division identity:
    /// ```text
    /// ceil(a / b) = floor((a + b - 1) / b)
    /// ```
    ///
    /// The `+ (b - 1)` bumps the numerator into the next bucket when there's any
    /// remainder, but has no effect when `a` is exactly divisible by `b`.
    ///
    /// JupLend uses `safe_div_ceil()` which is mathematically equivalent.
    /// https://github.com/Instadapp/fluid-solana-programs/blob/830458299be42eaeb6e1fe8fef6aa23444430a10/programs/lending/src/utils/withdraw.rs#L52-L59
    #[inline]
    pub fn expected_shares_for_withdraw(&self, assets: u64) -> Option<u64> {
        expected_shares_for_withdraw_from_rate(assets, self.token_exchange_price)
    }

    /// Expected underlying assets returned when redeeming `shares` fTokens.
    ///
    /// Mirrors JupLend's ERC-4626 style `preview_redeem` semantics: **round down**.
    ///
    /// Formula (1e12 precision): `assets = floor(shares * token_exchange_price / 1e12)`.
    /// https://github.com/Instadapp/fluid-solana-programs/blob/830458299be42eaeb6e1fe8fef6aa23444430a10/programs/lending/src/state/context.rs#L399-L411
    /// https://github.com/Instadapp/fluid-solana-programs/blob/830458299be42eaeb6e1fe8fef6aa23444430a10/programs/lending/src/utils/helpers.rs#L37-L41
    #[inline]
    pub fn expected_assets_for_redeem(&self, shares: u64) -> Option<u64> {
        expected_assets_for_redeem_from_rate(shares, self.token_exchange_price)
    }
}

const _: () = assert!(core::mem::size_of::<TokenReserve>() == 184);

/// Minimal mirror of the Juplend's liquidity-layer `TokenReserve` account — the rate-bearing account a
/// JupLend `Lending` references via `token_reserves_liquidity`.
/// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/liquidity/src/state/token_reserve.rs#L14-L40
/// The `u64`s JupLend places at unaligned offsets are held as little-endian bytes.
#[zero_copy]
#[repr(C)]
pub struct TokenReserve {
    pub mint: Pubkey,
    pub vault: Pubkey,

    /// Stored borrow rate (1e2: 100% == 10_000).
    pub borrow_rate: u16,
    /// Fee taken on interest (1e2: 100% == 10_000).
    pub fee_on_interest: u16,
    /// Last stored utilization (1e2: 100% == 10_000).
    pub last_utilization: u16,
    pub last_update_timestamp: [u8; 8],
    /// Supply exchange price (1e12).
    pub supply_exchange_price: [u8; 8],
    /// Borrow exchange price (1e12).
    pub borrow_exchange_price: [u8; 8],

    pub max_utilization: u16,

    pub total_supply_with_interest: u64,
    pub total_supply_interest_free: u64,
    pub total_borrow_with_interest: u64,
    pub total_borrow_interest_free: u64,
    pub total_claim_amount: u64,

    pub interacting_protocol: Pubkey,
    pub interacting_timestamp: u64,
    pub interacting_balance: u64,
}

impl TokenReserve {
    /// True when the reserve's rate/exchange prices were not updated for `current_timestamp`.
    /// A future `last_update_timestamp` is treated as fresh (mirrors `Lending::is_stale`).
    #[inline]
    pub fn is_stale(&self, current_timestamp: i64) -> bool {
        (u64::from_le_bytes(self.last_update_timestamp) as i64) < current_timestamp
    }

    pub fn supply_exchange_price(&self) -> u64 {
        u64::from_le_bytes(self.supply_exchange_price)
    }

    pub fn borrow_exchange_price(&self) -> u64 {
        u64::from_le_bytes(self.borrow_exchange_price)
    }

    /// Decode a `TokenReserve` from raw JupLend account data: an 8-byte Anchor discriminator followed
    /// by the body. Returns `None` on a length or discriminator mismatch, or a body that is not
    /// 8-byte aligned.
    pub fn from_account_data(data: &[u8]) -> Option<Self> {
        const LEN: usize = core::mem::size_of::<TokenReserve>();
        if data.len() < 8 + LEN || data[..8] != TOKEN_RESERVE_DISCRIMINATOR {
            return None;
        }
        bytemuck::try_from_bytes(&data[8..8 + LEN]).ok().copied()
    }

    /// JupLend liquidity-layer supply rate (I80F48, 1.0 == 100%) from the lagged stored fields. The
    /// caller must ensure the reserve was refreshed this slot (see [`TokenReserve::is_stale`]).
    /// Yields zero for an uninitialized reserve and `None` on overflow. Mirrors the supply branch of
    /// `TokenReserve::calculate_exchange_prices`:
    /// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/liquidity/src/state/token_reserve.rs#L362-L539
    pub fn supply_rate(&self) -> Option<I80F48> {
        self.supply_rate_at(0, None)
    }

    /// Tokens the reserve can pay out to withdrawals, in native mint units: its supply less its
    /// borrows, each at its exchange price. JupLend's own withdrawal limits are not read.
    pub fn available_liquidity(&self) -> Option<u64> {
        let supply = u128::from(self.total_supply_with_interest)
            .checked_mul(u128::from(self.supply_exchange_price()))?
            .checked_div(EXCHANGE_PRICES_PRECISION)?
            .checked_add(u128::from(self.total_supply_interest_free))?;
        let borrow = u128::from(self.total_borrow_with_interest)
            .checked_mul(u128::from(self.borrow_exchange_price()))?
            .checked_add(EXCHANGE_PRICES_PRECISION - 1)?
            .checked_div(EXCHANGE_PRICES_PRECISION)?
            .checked_add(u128::from(self.total_borrow_interest_free))?;
        Some(supply.saturating_sub(borrow).min(u128::from(u64::MAX)) as u64)
    }

    /// Utilization (1e2 scale, 100% == 10_000) after `extra` native tokens are supplied. Both sides
    /// are scaled by their exchange price, and `extra` is converted to the raw shares it mints.
    fn utilization_at(&self, extra: u64) -> Option<u128> {
        let sep = u128::from(self.supply_exchange_price());
        let bep = u128::from(self.borrow_exchange_price());
        if sep == 0 || bep == 0 {
            return None;
        }
        let extra_raw = u128::from(extra)
            .checked_mul(EXCHANGE_PRICES_PRECISION)?
            .checked_div(sep)?;
        let scaled_supply = u128::from(self.total_supply_with_interest)
            .checked_add(extra_raw)?
            .checked_mul(sep)?
            .checked_add(
                u128::from(self.total_supply_interest_free)
                    .checked_mul(EXCHANGE_PRICES_PRECISION)?,
            )?;
        if scaled_supply == 0 {
            return Some(0);
        }
        let scaled_borrow = u128::from(self.total_borrow_with_interest)
            .checked_mul(bep)?
            .checked_add(
                u128::from(self.total_borrow_interest_free)
                    .checked_mul(EXCHANGE_PRICES_PRECISION)?,
            )?;
        scaled_borrow
            .checked_mul(FOUR_DECIMALS)?
            .checked_div(scaled_supply)
    }

    /// [`TokenReserve::supply_rate`] after `extra` native tokens are supplied, the diluted
    /// utilization priced on `model` as `operate` does. `extra == 0` reads the stored rate.
    pub fn supply_rate_at(&self, extra: u64, model: Option<&RateModel>) -> Option<I80F48> {
        let (borrow_rate, utilization) = if extra == 0 {
            (
                u128::from(self.borrow_rate),
                u128::from(self.last_utilization),
            )
        } else {
            let utilization = self.utilization_at(extra)?;
            let borrow_rate = model?.borrow_rate_at(utilization)?;
            (u128::from(borrow_rate), utilization)
        };
        juplend_supply_rate_from_parts(
            borrow_rate,
            u128::from(self.fee_on_interest),
            utilization,
            u128::from(self.supply_exchange_price()),
            u128::from(self.borrow_exchange_price()),
            u128::from(self.total_supply_with_interest).saturating_add(
                u128::from(extra)
                    .saturating_mul(EXCHANGE_PRICES_PRECISION)
                    .checked_div(u128::from(self.supply_exchange_price()))
                    .unwrap_or(0),
            ),
            u128::from(self.total_supply_interest_free),
            u128::from(self.total_borrow_with_interest),
            u128::from(self.total_borrow_interest_free),
        )
    }
}

const _: () = assert!(core::mem::size_of::<RateModel>() == 45);

/// Minimal mirror of JupLend's liquidity-layer `RateModel`, the per-mint borrow-rate curve that
/// `operate` re-prices a reserve on after every supply or borrow change.
/// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/liquidity/src/state/rate_model.rs
/// JupLend's `u16` fields start at odd offsets, so they are held as little-endian bytes.
#[zero_copy]
#[repr(C)]
pub struct RateModel {
    pub mint: Pubkey,
    pub version: u8,
    pub rate_at_zero: [u8; 2],
    pub kink1_utilization: [u8; 2],
    pub rate_at_kink1: [u8; 2],
    pub rate_at_max: [u8; 2],
    pub kink2_utilization: [u8; 2],
    pub rate_at_kink2: [u8; 2],
}

/// Borrow rates are 1e2-scaled and capped at `u16::MAX`.
const MAX_RATE: u128 = 65_535;
const TWELVE_DECIMALS: i128 = 1_000_000_000_000;

impl RateModel {
    pub fn from_account_data(data: &[u8]) -> Option<Self> {
        const LEN: usize = core::mem::size_of::<RateModel>();
        if data.len() < 8 + LEN || data[..8] != RATE_MODEL_DISCRIMINATOR {
            return None;
        }
        bytemuck::try_from_bytes(&data[8..8 + LEN]).ok().copied()
    }

    /// Borrow rate (1e2: 100% == 10_000) at `utilization` (1e2) on the curve segment it falls in,
    /// capped at `MAX_RATE`. `None` for an unsupported version or a negative interpolation.
    pub fn borrow_rate_at(&self, utilization: u128) -> Option<u16> {
        let read = |bytes: [u8; 2]| u128::from(u16::from_le_bytes(bytes));
        let (zero, kink1, at_kink1, max) = (
            read(self.rate_at_zero),
            read(self.kink1_utilization),
            read(self.rate_at_kink1),
            read(self.rate_at_max),
        );
        let (kink2, at_kink2) = (read(self.kink2_utilization), read(self.rate_at_kink2));
        let (y1, y2, x1, x2) = match self.version {
            1 if utilization < kink1 => (zero, at_kink1, 0, kink1),
            1 => (at_kink1, max, kink1, FOUR_DECIMALS),
            2 if utilization < kink1 => (zero, at_kink1, 0, kink1),
            2 if utilization < kink2 => (at_kink1, at_kink2, kink1, kink2),
            2 => (at_kink2, max, kink2, FOUR_DECIMALS),
            _ => return None,
        };
        let rate = interpolate_rate(y1, y2, x1, x2, utilization)?;
        u16::try_from(rate.min(MAX_RATE)).ok()
    }
}

/// Upstream `get_rate`: the line through `(x1, y1)` and `(x2, y2)` evaluated at `utilization`, with
/// the slope held at 1e12 precision. `None` on a zero-width segment or a negative result.
fn interpolate_rate(y1: u128, y2: u128, x1: u128, x2: u128, utilization: u128) -> Option<u128> {
    let num = i128::try_from(y2)
        .ok()?
        .checked_sub(i128::try_from(y1).ok()?)?
        .checked_mul(TWELVE_DECIMALS)?;
    let den = i128::try_from(x2.checked_sub(x1)?).ok()?;
    let slope = num.checked_div(den)?;
    let constant = i128::try_from(y1)
        .ok()?
        .checked_mul(TWELVE_DECIMALS)?
        .checked_sub(slope.checked_mul(i128::try_from(x1).ok()?)?)?;
    let rate = slope
        .checked_mul(i128::try_from(utilization).ok()?)?
        .checked_add(constant)?
        .checked_div(TWELVE_DECIMALS)?;
    u128::try_from(rate).ok()
}

const _: () = assert!(core::mem::size_of::<LendingRewardsRateModel>() == 81);

/// Minimal mirror of JupLend's `LendingRewardsRateModel`, the reward schedule whose emissions grow
/// `Lending.token_exchange_price` alongside the liquidity-layer supply return.
/// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/lendingRewardRateModel/src/state/state.rs#L19-L44
#[zero_copy]
#[repr(C, packed)]
pub struct LendingRewardsRateModel {
    pub mint: Pubkey,
    /// TVL below which the rewards rate is zero.
    pub start_tvl: u64,
    pub duration: u64,
    pub start_time: u64,
    /// Annualized reward for the current phase, in native mint units.
    pub yearly_reward: u64,
    pub next_duration: u64,
    pub next_reward_amount: u64,
    pub bump: u8,
}

/// Reward rates are `1e14`-scaled, and clamp at 50%.
const REWARDS_RATE_PRECISION: u128 = 100_000_000_000_000;
const MAX_REWARDS_RATE: u128 = 50_000_000_000_000;
const SECONDS_PER_YEAR: u128 = 31_536_000;

impl LendingRewardsRateModel {
    pub fn from_account_data(data: &[u8]) -> Option<Self> {
        const LEN: usize = core::mem::size_of::<LendingRewardsRateModel>();
        if data.len() < 8 + LEN || data[..8] != REWARDS_RATE_MODEL_DISCRIMINATOR {
            return None;
        }
        bytemuck::try_pod_read_unaligned(&data[8..8 + LEN]).ok()
    }

    /// Reward APR (I80F48, 1.0 == 100%) earned by fToken holders at `now`, given the lending's
    /// `total_assets` in native mint units. Zero outside a live phase or below `start_tvl`. The two
    /// phases are disjoint (the next one starts when the current ends), so at most one is live.
    /// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/lendingRewardRateModel/src/state/state.rs#L58-L108
    pub fn rewards_apr(&self, total_assets: u128, now: u64) -> Option<I80F48> {
        let (start_time, duration, start_tvl) = (self.start_time, self.duration, self.start_tvl);
        if total_assets == 0 || total_assets < u128::from(start_tvl) {
            return Some(I80F48::ZERO);
        }
        let end = start_time.checked_add(duration)?;
        let yearly = if start_time > 0 && now >= start_time && now < end {
            u128::from(self.yearly_reward)
        } else {
            let (next_duration, next_amount) = (self.next_duration, self.next_reward_amount);
            let next_end = end.checked_add(next_duration)?;
            if next_amount > 0 && next_duration > 0 && now > end && now < next_end {
                u128::from(next_amount)
                    .checked_mul(SECONDS_PER_YEAR)?
                    .checked_div(u128::from(next_duration))?
            } else {
                return Some(I80F48::ZERO);
            }
        };
        let rate = yearly
            .checked_mul(REWARDS_RATE_PRECISION)?
            .checked_div(total_assets)?
            .min(MAX_REWARDS_RATE);
        I80F48::checked_from_num(rate)?.checked_div(I80F48::from_num(REWARDS_RATE_PRECISION))
    }
}

/// JupLend liquidity-layer scale constants: `FOUR_DECIMALS` (1e4) and
/// `EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS` (1e17).
const FOUR_DECIMALS: u128 = 10_000;
const EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS: u128 = 100_000_000_000_000_000;

/// Mirrors JupLend `get_with_interest_vs_free_ratio`: the smaller-over-larger ratio scaled to
/// `FOUR_DECIMALS`.
/// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/liquidity/src/state/token_reserve.rs#L67-L94
fn get_with_interest_vs_free_ratio(with_interest: u128, interest_free: u128) -> u128 {
    if with_interest > interest_free {
        interest_free * FOUR_DECIMALS / with_interest
    } else if with_interest < interest_free {
        with_interest * FOUR_DECIMALS / interest_free
    } else if with_interest > 0 {
        FOUR_DECIMALS
    } else {
        0
    }
}

/// Juplend's supply-rate computation from `TokenReserve` parts (all 1e2/1e12 native units)
/// Returns the supply APR as I80F48 (zero when uninitialized, `None` on overflow). Mirrors the `ratio_supply_yield` +
/// `supply_rate` block of `TokenReserve::calculate_exchange_prices` (`get_supply_ratio` /
/// `get_borrow_ratio` are `get_with_interest_vs_free_ratio` at the supply / borrow totals):
/// https://github.com/Instadapp/fluid-solana-programs/blob/master/programs/liquidity/src/state/token_reserve.rs#L422-L520
#[allow(clippy::too_many_arguments)]
pub fn juplend_supply_rate_from_parts(
    borrow_rate: u128,
    fee_on_interest: u128,
    utilization: u128,
    supply_exchange_price: u128,
    borrow_exchange_price: u128,
    total_supply_with_interest: u128,
    total_supply_interest_free: u128,
    total_borrow_with_interest: u128,
    total_borrow_interest_free: u128,
) -> Option<I80F48> {
    if borrow_rate == 0
        || total_borrow_with_interest == 0
        || total_supply_with_interest == 0
        || supply_exchange_price == 0
        || borrow_exchange_price == 0
    {
        return Some(I80F48::ZERO);
    }
    // `get_supply_ratio`
    let supply_ratio =
        get_with_interest_vs_free_ratio(total_supply_with_interest, total_supply_interest_free);

    // step 1: ratio_supply_yield without the borrow_ratio part.
    let mut ratio_supply_yield = if total_supply_with_interest < total_supply_interest_free {
        if supply_ratio == 0 {
            return Some(I80F48::ZERO);
        }

        let supply_ratio = EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS * FOUR_DECIMALS / supply_ratio;
        utilization.saturating_mul(EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS + supply_ratio)
            / FOUR_DECIMALS
    } else {
        utilization
            .saturating_mul(EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS)
            .saturating_mul(FOUR_DECIMALS + supply_ratio)
            / (FOUR_DECIMALS * FOUR_DECIMALS)
    };

    // `get_borrow_ratio`, then x of borrowers paying yield (scaled to EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS).
    let borrow_ratio =
        get_with_interest_vs_free_ratio(total_borrow_with_interest, total_borrow_interest_free);
    let borrow_ratio = if total_borrow_with_interest < total_borrow_interest_free {
        borrow_ratio * EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS / (FOUR_DECIMALS + borrow_ratio)
    } else {
        EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS
            - borrow_ratio * EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS / (FOUR_DECIMALS + borrow_ratio)
    };

    // safe_multiply_divide(ratio_supply_yield, borrow_ratio, E17), then * FOUR_DECIMALS / E17. JupLend
    // uses u256 here; we checked-mul in u128 (None on overflow is fine for a ranking signal).
    ratio_supply_yield = ratio_supply_yield.checked_mul(borrow_ratio)?
        / EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS
        * FOUR_DECIMALS
        / EXCHANGE_PRICE_RATE_OUTPUT_DECIMALS;

    // supply_rate = borrow_rate * ratio_supply_yield * (FOUR_DECIMALS - fee_on_interest).
    let supply_rate = borrow_rate
        .checked_mul(ratio_supply_yield)?
        .checked_mul(FOUR_DECIMALS.saturating_sub(fee_on_interest))?;
    Some(I80F48::from_num(supply_rate) / I80F48::from_num(1_000_000_000_000u128))
}

#[cfg(test)]
mod rate_tests {
    use super::*;

    /// Utilization scales both sides by their exchange price and counts an arriving deposit as the
    /// raw shares it mints.
    #[test]
    fn utilization_scales_by_exchange_prices() {
        use bytemuck::Zeroable;
        let mut r = TokenReserve::zeroed();
        r.supply_exchange_price = 1_030_000_000_000u64.to_le_bytes(); // 1.03e12
        r.borrow_exchange_price = 1_070_000_000_000u64.to_le_bytes(); // 1.07e12
        r.total_supply_with_interest = 400_000_000_000_000;
        r.total_borrow_with_interest = 321_783_551_401_869;
        // scaled: borrow*bep*1e4 / (supply*sep) == 8356 (1e2 scale), matching upstream's formula.
        assert_eq!(r.utilization_at(0).unwrap(), 8356);
        // One native unit mints floor(1 * 1e12 / sep) == 0 shares, so utilization must not move.
        assert_eq!(r.utilization_at(1).unwrap(), 8356);
    }

    #[test]
    fn available_liquidity_is_supply_less_borrow_at_their_exchange_prices() {
        use bytemuck::Zeroable;
        let mut r = TokenReserve::zeroed();
        r.supply_exchange_price = 1_250_000_000_000u64.to_le_bytes(); // 1.25e12
        r.borrow_exchange_price = 1_500_000_000_000u64.to_le_bytes(); // 1.50e12
        r.total_supply_with_interest = 500_000;
        r.total_borrow_with_interest = 400_000;
        // 625_000 supplied against 600_000 borrowed.
        assert_eq!(r.available_liquidity(), Some(25_000));
        r.total_supply_interest_free = 10;
        r.total_borrow_interest_free = 4;
        assert_eq!(r.available_liquidity(), Some(25_006));
        // Borrows round up, and a reserve that owes more than it holds pays out nothing.
        r.total_borrow_with_interest = 400_001;
        assert_eq!(r.available_liquidity(), Some(25_004));
        r.total_borrow_with_interest = 500_000;
        assert_eq!(r.available_liquidity(), Some(0));
    }

    /// A real deposit dilutes utilization: `extra` converts to the raw shares it mints at the supply
    /// exchange price before entering the scaled ratio.
    #[test]
    fn utilization_at_dilutes_by_native_deposit() {
        use bytemuck::Zeroable;
        let mut r = TokenReserve::zeroed();
        r.supply_exchange_price = 1_250_000_000_000u64.to_le_bytes(); // 1.25e12
        r.borrow_exchange_price = 1_500_000_000_000u64.to_le_bytes(); // 1.50e12
        r.total_supply_with_interest = 500_000_000_000_000;
        r.total_borrow_with_interest = 400_000_000_000_000;
        // scaled 600_000 borrow over 625_000 supply == 96%.
        assert_eq!(r.utilization_at(0).unwrap(), 9_600);
        // 100_000 tokens (9 dp) mint 80_000 * 1e9 shares, lifting scaled supply to 725_000.
        assert_eq!(r.utilization_at(100_000_000_000_000).unwrap(), 8_275);
    }

    /// Emissions are live only strictly inside a phase, floor at `start_tvl`, and clamp at 50%.
    #[test]
    fn rewards_apr_across_phases_and_clamp() {
        use bytemuck::Zeroable;
        let mut m = LendingRewardsRateModel::zeroed();
        m.start_tvl = 10_000_000_000_000;
        m.start_time = 1_750_000_000;
        m.duration = 7_776_000;
        m.yearly_reward = 2_000_000_000_000;
        m.next_duration = 7_884_000;
        m.next_reward_amount = 500_000_000_000;
        let end = m.start_time + m.duration;
        let assets = 64_000_000_000_000u128;
        // 2e12 yearly over 64e12 assets.
        assert_eq!(
            m.rewards_apr(assets, m.start_time + 86_400).unwrap(),
            I80F48::from_num(1u32) / I80F48::from_num(32u32)
        );
        // The next phase annualizes 500_000 over a quarter to the same 2e12.
        assert_eq!(
            m.rewards_apr(assets, end + 1).unwrap(),
            I80F48::from_num(1u32) / I80F48::from_num(32u32)
        );
        // Both phases are strict, so the seam between them pays nothing.
        assert_eq!(m.rewards_apr(assets, end).unwrap(), I80F48::ZERO);
        assert_eq!(
            m.rewards_apr(u128::from(m.start_tvl) - 1, m.start_time + 86_400)
                .unwrap(),
            I80F48::ZERO
        );
        // A yearly reward equal to TVL would pay 100%, above the clamp.
        let mut c = LendingRewardsRateModel::zeroed();
        c.start_time = m.start_time;
        c.duration = m.duration;
        c.yearly_reward = 1_000_000_000_000;
        assert_eq!(
            c.rewards_apr(1_000_000_000_000, c.start_time + 86_400)
                .unwrap(),
            I80F48::from_num(0.5)
        );
    }

    #[test]
    fn supply_rate_from_real_mainnet_values() {
        // USDC TokenReserve (94vK29np...): borrow_rate 4.42%, fee 10%, util 83.57%. With no
        // interest-free split the formula reduces to borrow * util * (1 - fee) ≈ 0.033244.
        let r = juplend_supply_rate_from_parts(
            442,
            1000,
            8357,
            1_029_996_710_353,
            1_000_000_000_000,
            401_387_174_957_279,
            0,
            100_000_000_000,
            0,
        );
        // 442 * 8357 * 9000 = 33_244_146_000 at 1e12 scale; floor(that * 2^48 / 1e12).
        assert_eq!(r.unwrap(), I80F48::from_bits(9_357_395_221_115));
    }

    #[test]
    fn supply_rate_uninitialized_reserve_is_zero() {
        let r = juplend_supply_rate_from_parts(0, 0, 0, 0, 0, 0, 0, 0, 0).unwrap();
        assert_eq!(r, I80F48::ZERO);
    }

    /// The `supply_rate()` method must forward `TokenReserve` fields to
    /// `juplend_supply_rate_from_parts` in the right order.
    #[test]
    fn supply_rate_method_matches_from_parts() {
        use bytemuck::Zeroable;
        let mut tr = TokenReserve::zeroed();
        tr.borrow_rate = 442;
        tr.fee_on_interest = 1000;
        tr.last_utilization = 8357;
        tr.supply_exchange_price = 1_029_996_710_353u64.to_le_bytes();
        tr.borrow_exchange_price = 1_000_000_000_000u64.to_le_bytes();
        tr.total_supply_with_interest = 401_387_174_957_279;
        tr.total_borrow_with_interest = 100_000_000_000;
        assert_eq!(
            tr.supply_rate(),
            juplend_supply_rate_from_parts(
                442,
                1000,
                8357,
                1_029_996_710_353,
                1_000_000_000_000,
                401_387_174_957_279,
                0,
                100_000_000_000,
                0
            )
        );
    }

    /// `from_account_data` must round-trip a valid `[discriminator][body]` buffer and reject a wrong
    /// discriminator or a truncated body.
    #[test]
    fn from_account_data_round_trips_and_rejects_bad_input() {
        use bytemuck::Zeroable;
        let mut tr = TokenReserve::zeroed();
        tr.borrow_rate = 442;
        tr.last_update_timestamp = 1_700_000_000u64.to_le_bytes();

        let mut buf = TOKEN_RESERVE_DISCRIMINATOR.to_vec();
        buf.extend_from_slice(bytemuck::bytes_of(&tr));

        let decoded = TokenReserve::from_account_data(&buf).unwrap();
        assert_eq!(decoded.borrow_rate, 442);
        assert_eq!(
            u64::from_le_bytes(decoded.last_update_timestamp),
            1_700_000_000
        );

        let mut wrong_discriminator = buf.clone();
        wrong_discriminator[0] ^= 0xFF;
        assert!(TokenReserve::from_account_data(&wrong_discriminator).is_none());

        assert!(TokenReserve::from_account_data(&buf[..buf.len() - 1]).is_none());
    }

    fn rate_model_v1(kink: u16, at_zero: u16, at_kink: u16, at_max: u16) -> RateModel {
        use bytemuck::Zeroable;
        let mut m = RateModel::zeroed();
        m.version = 1;
        m.kink1_utilization = kink.to_le_bytes();
        m.rate_at_zero = at_zero.to_le_bytes();
        m.rate_at_kink1 = at_kink.to_le_bytes();
        m.rate_at_max = at_max.to_le_bytes();
        m
    }

    /// Upstream's own one-kink vectors: both segments, the kink itself, and the cap.
    #[test]
    fn rate_model_v1_matches_upstream_vectors() {
        let m = rate_model_v1(9_000, 0, 300, 10_000);
        assert_eq!(m.borrow_rate_at(0).unwrap(), 0);
        assert_eq!(m.borrow_rate_at(577).unwrap(), 19);
        assert_eq!(m.borrow_rate_at(4_500).unwrap(), 149);
        assert_eq!(m.borrow_rate_at(9_000).unwrap(), 300);
        assert_eq!(m.borrow_rate_at(9_500).unwrap(), 5_150);
        assert_eq!(m.borrow_rate_at(10_000).unwrap(), 10_000);
        let capped = rate_model_v1(9_000, 0, 300, u16::MAX);
        assert_eq!(capped.borrow_rate_at(20_000).unwrap(), u16::MAX);
    }

    /// Upstream's own two-kink vectors across all three segments, plus the unsupported version.
    #[test]
    fn rate_model_v2_matches_upstream_vectors() {
        use bytemuck::Zeroable;
        let mut m = RateModel::zeroed();
        m.version = 2;
        m.kink1_utilization = 8_500u16.to_le_bytes();
        m.kink2_utilization = 9_300u16.to_le_bytes();
        m.rate_at_zero = 0u16.to_le_bytes();
        m.rate_at_kink1 = 600u16.to_le_bytes();
        m.rate_at_kink2 = 800u16.to_le_bytes();
        m.rate_at_max = 10_000u16.to_le_bytes();
        assert_eq!(m.borrow_rate_at(4_250).unwrap(), 299);
        assert_eq!(m.borrow_rate_at(8_500).unwrap(), 600);
        assert_eq!(m.borrow_rate_at(8_900).unwrap(), 700);
        assert_eq!(m.borrow_rate_at(9_300).unwrap(), 800);
        assert_eq!(m.borrow_rate_at(9_650).unwrap(), 5_399);
        assert_eq!(m.borrow_rate_at(10_000).unwrap(), 9_999);
        m.version = 3;
        assert!(m.borrow_rate_at(5_000).is_none());
    }

    /// A deposit is priced at the borrow rate the curve pays at the diluted utilization, while a
    /// zero deposit reads the stored rate.
    #[test]
    fn supply_rate_at_prices_a_deposit_on_the_curve() {
        use bytemuck::Zeroable;
        let mut r = TokenReserve::zeroed();
        r.borrow_rate = 15_000;
        r.last_utilization = 9_000;
        r.supply_exchange_price = 1_000_000_000_000u64.to_le_bytes();
        r.borrow_exchange_price = 1_000_000_000_000u64.to_le_bytes();
        r.total_supply_with_interest = 1_000_000_000;
        r.total_borrow_with_interest = 900_000_000;
        let m = rate_model_v1(8_000, 400, 1_000, 15_000);
        let expected = |borrow_rate: u128, utilization: u128, supply: u128| {
            juplend_supply_rate_from_parts(
                borrow_rate,
                0,
                utilization,
                1_000_000_000_000,
                1_000_000_000_000,
                supply,
                0,
                900_000_000,
                0,
            )
        };
        assert_eq!(
            r.supply_rate_at(0, None),
            expected(15_000, 9_000, 1_000_000_000)
        );
        // 100_000_000 more lands at 8181 utilization, where the curve pays 2267.
        assert_eq!(m.borrow_rate_at(8_181).unwrap(), 2_267);
        assert_eq!(
            r.supply_rate_at(100_000_000, Some(&m)),
            expected(2_267, 8_181, 1_100_000_000)
        );
        assert!(r.supply_rate_at(100_000_000, None).is_none());
    }
}
