use fixed::types::I80F48;

use crate::{
    constants::EXP_10_I80F48,
    types::{OraclePriceType, RequirementType, MAX_LENDING_ACCOUNT_BALANCES},
};

#[derive(Copy, Clone, Debug)]
pub enum PriceBias {
    Low,
    High,
}

#[derive(Copy, Clone, Debug)]
pub struct OraclePriceWithConfidence {
    /// Spot oracle price in USD, no bias.
    pub price: I80F48,
    /// Confidence band in absolute price units (same scale as `price`), already multiplied by
    /// `oracle_max_confidence` and clamped to the bank's max-confidence ceiling.
    pub confidence: I80F48,
    /// Publisher-side timestamp (unix seconds): Pyth `publish_time` or Switchboard
    /// `last_update_timestamp`. Zero when the adapter doesn't expose one (e.g. `Fixed`).
    pub source_time: i64,
}

/// Temporary struct used to store prices during receivership liquidation, these price will
/// ultimately populate the respective Bank's BankCache, and then be loaded at End Liqudation.
#[derive(Default)]
pub struct LiquidationPriceCache {
    real_time: [Option<OraclePriceWithConfidence>; MAX_LENDING_ACCOUNT_BALANCES],
    time_weighted: [Option<OraclePriceWithConfidence>; MAX_LENDING_ACCOUNT_BALANCES],
    /// Raw balance slots with positive effective maintenance collateral weight at start.
    receivership_collateral: u16,
    /// Summed by the Equity pass at start, over the `receivership_collateral` slots and every
    /// liability.
    collateral_equity: CollateralEquity,
}

/// The Equity value of what a receivership can seize and of the debt: the receivership collateral
/// at the EMA and at the real-time price, and every liability at the real-time price.
#[derive(Default)]
pub struct CollateralEquity {
    pub collateral_value_equity: I80F48,
    pub collateral_value_equity_rt: I80F48,
    pub liability_value_equity_rt: I80F48,
}

impl LiquidationPriceCache {
    pub fn record_receivership_collateral(&mut self, balance_index: usize) {
        self.receivership_collateral |= 1u16 << balance_index;
    }

    pub fn is_receivership_collateral(&self, balance_index: usize) -> bool {
        self.receivership_collateral & (1u16 << balance_index) != 0
    }

    pub fn collateral_equity(&self) -> &CollateralEquity {
        &self.collateral_equity
    }

    pub fn collateral_equity_mut(&mut self) -> &mut CollateralEquity {
        &mut self.collateral_equity
    }

    pub fn record(
        &mut self,
        requirement_type: RequirementType,
        index: usize,
        price: OraclePriceWithConfidence,
    ) {
        match requirement_type.get_oracle_price_type() {
            OraclePriceType::RealTime => self.real_time[index] = Some(price),
            OraclePriceType::TimeWeighted => self.time_weighted[index] = Some(price),
        }
    }

    pub fn get_price(
        &self,
        price_type: OraclePriceType,
        index: usize,
    ) -> Option<OraclePriceWithConfidence> {
        match price_type {
            OraclePriceType::RealTime => self.real_time[index],
            OraclePriceType::TimeWeighted => self.time_weighted[index],
        }
    }
}

pub enum HealthPriceMode<'a> {
    Live {
        liq_cache: Option<&'a mut LiquidationPriceCache>,
    },
    /// The prices cached at the start of a receivership. With `collateral_equity`, the Equity
    /// pass also totals the receivership collateral and debt the account holds now.
    Cached {
        collateral_equity: Option<&'a mut CollateralEquity>,
    },
    #[cfg(feature = "anchor")]
    Client(anchor_lang::prelude::Clock),
}

/// Convert an `i128` into `I80F48` only if it fits without overflow.
#[inline]
pub fn i80_from_i128_checked(x: i128) -> Option<I80F48> {
    const FRAC_BITS: u32 = 48;
    const SHIFTED_MAX_I128: i128 = i128::MAX >> FRAC_BITS;
    const SHIFTED_MIN_I128: i128 = i128::MIN >> FRAC_BITS;

    if !(SHIFTED_MIN_I128..=SHIFTED_MAX_I128).contains(&x) {
        return None;
    }

    Some(I80F48::from_bits(x << FRAC_BITS))
}

/// Multiply two `I80F48` values, returning `None` on overflow.
#[inline]
pub fn mul_i80f48(value: I80F48, multiplier: I80F48) -> Option<I80F48> {
    value.checked_mul(multiplier)
}

/// Multiply and divide `I80F48` values, returning `None` on overflow or divide-by-zero.
#[inline]
pub fn mul_div_i80f48(value: I80F48, numerator: I80F48, denominator: I80F48) -> Option<I80F48> {
    if denominator == I80F48::ZERO {
        return None;
    }

    value.checked_mul(numerator)?.checked_div(denominator)
}

/// Multiply an `i128` by an `I80F48` multiplier, returning `None` on overflow.
#[inline]
pub fn mul_i128_by_i80f48(value: i128, multiplier: I80F48) -> Option<i128> {
    let value_i80f48: I80F48 = i80_from_i128_checked(value)?;
    let product_i80f48 = mul_i80f48(value_i80f48, multiplier)?;
    product_i80f48.checked_to_num::<i128>()
}

/// Multiply an `i64` by an `I80F48` multiplier, returning `None` on overflow.
#[inline]
pub fn mul_i64_by_i80f48(value: i64, multiplier: I80F48) -> Option<i64> {
    let value_i80f48 = I80F48::from_num(value);
    let product_i80f48 = mul_i80f48(value_i80f48, multiplier)?;
    product_i80f48.checked_to_num::<i64>()
}

/// Multiply a `u64` by an `I80F48` multiplier, returning `None` on overflow.
#[inline]
pub fn mul_u64_by_i80f48(value: u64, multiplier: I80F48) -> Option<u64> {
    let value_i80f48 = I80F48::from_num(value);
    let product_i80f48 = mul_i80f48(value_i80f48, multiplier)?;
    product_i80f48.checked_to_num::<u64>()
}

/// Multiply a `u128` by a `u128` ratio (`numerator/denominator`) with floor rounding.
#[inline]
pub fn mul_div_u128(value: u128, numerator: u128, denominator: u128) -> Option<u128> {
    if denominator == 0 {
        return None;
    }

    value.checked_mul(numerator)?.checked_div(denominator)
}

/// Multiply an `i64` by a `u128` ratio (`numerator/denominator`) with floor rounding.
#[inline]
pub fn mul_div_i64(value: i64, numerator: u128, denominator: u128) -> Option<i64> {
    let value_u128 = u128::try_from(value).ok()?;
    let adjusted_value = mul_div_u128(value_u128, numerator, denominator)?;
    adjusted_value.try_into().ok()
}

/// Multiply a `u64` by a `u128` ratio (`numerator/denominator`) with floor rounding.
#[inline]
pub fn mul_div_u64(value: u64, numerator: u128, denominator: u128) -> Option<u64> {
    let adjusted_value = mul_div_u128(value as u128, numerator, denominator)?;
    adjusted_value.try_into().ok()
}

/// Multiply an `i128` by a `u128` ratio (`numerator/denominator`) with floor rounding.
#[inline]
pub fn mul_div_i128(value: i128, numerator: u128, denominator: u128) -> Option<i128> {
    let value_u128 = u128::try_from(value).ok()?;
    let adjusted_value = mul_div_u128(value_u128, numerator, denominator)?;
    adjusted_value.try_into().ok()
}

/// Convert collateral tokens to liquidity tokens given scaled supplies (`collateral * total_liq /
/// total_col`). Shared by the Kamino and Solend mocks; equals their
/// `CollateralExchangeRate::collateral_to_liquidity` in inverse-ratio form:
/// https://github.com/Kamino-Finance/klend/blob/master/programs/klend/src/state/reserve.rs#L1404-L1441
/// https://github.com/solendprotocol/solana-program-library/blob/master/token-lending/sdk/src/state/reserve.rs#L903-L915
/// Returns None on overflow or divide-by-zero.
#[inline]
pub fn collateral_to_liquidity_from_scaled(
    collateral: u64,
    total_liq: I80F48,
    total_col: I80F48,
) -> Option<u64> {
    if total_col == I80F48::ZERO {
        return None;
    }

    I80F48::from_num(collateral)
        .checked_mul(total_liq)?
        .checked_div(total_col)?
        .checked_to_num::<u64>()
}

/// Convert liquidity tokens to collateral tokens given scaled supplies (`liquidity * total_col /
/// total_liq`). Shared by the Kamino and Solend mocks; equals their
/// `CollateralExchangeRate::liquidity_to_collateral` in inverse-ratio form:
/// https://github.com/Kamino-Finance/klend/blob/master/programs/klend/src/state/reserve.rs#L1488-L1514
/// https://github.com/solendprotocol/solana-program-library/blob/master/token-lending/sdk/src/state/reserve.rs#L917-L929
/// Returns None on overflow or divide-by-zero.
#[inline]
pub fn liquidity_to_collateral_from_scaled(
    liquidity: u64,
    total_liq: I80F48,
    total_col: I80F48,
) -> Option<u64> {
    if total_liq == I80F48::ZERO {
        return None;
    }

    I80F48::from_num(liquidity)
        .checked_mul(total_col)?
        .checked_div(total_liq)?
        .checked_to_num::<u64>()
}

/// Compute liquidity-to-collateral ratio; returns None if total_col is zero.
#[inline]
pub fn liq_to_col_ratio(total_liq: I80F48, total_col: I80F48) -> Option<I80F48> {
    if total_col == I80F48::ZERO {
        None
    } else {
        total_liq.checked_div(total_col)
    }
}

/// Compute collateral-to-liquidity ratio; returns None if total_liq is zero.
#[inline]
pub fn col_to_liq_ratio(total_liq: I80F48, total_col: I80F48) -> Option<I80F48> {
    if total_liq == I80F48::ZERO {
        None
    } else {
        total_col.checked_div(total_liq)
    }
}

/// Scale raw total_liq and total_col by 10^decimals. Returns None on overflow or bad index.
/// Mock-only normalization (Kamino/Solend keep raw token units); the common 10^decimals factor
/// cancels in the exchange-rate ratio, so results still match upstream.
#[inline]
pub fn scale_supplies(
    total_liq_raw: I80F48,
    total_col_raw: u64,
    decimals: u8,
) -> Option<(I80F48, I80F48)> {
    let scale: I80F48 = *EXP_10_I80F48.get(decimals as usize)?;
    let total_liq: I80F48 = total_liq_raw.checked_div(scale)?;
    let total_col: I80F48 = I80F48::from_num(total_col_raw).checked_div(scale)?;
    Some((total_liq, total_col))
}

/// Convert between decimal precisions. Returns None on unsupported diff or overflow.
#[inline]
pub fn convert_decimals(n: I80F48, from_dec: u8, to_dec: u8) -> Option<I80F48> {
    if from_dec == to_dec {
        return Some(n);
    }

    let diff = (to_dec as i32) - (from_dec as i32);
    let abs = diff.unsigned_abs() as usize;

    if abs > 23 {
        return None;
    }

    let scale: I80F48 = EXP_10_I80F48[abs];

    let out: I80F48 = if diff > 0 {
        n.checked_mul(scale)?
    } else {
        n.checked_div(scale)?
    };

    Some(out)
}

#[inline]
pub fn calc_value(
    amount: I80F48,
    price: I80F48,
    mint_decimals: u8,
    weight: Option<I80F48>,
) -> Option<I80F48> {
    if amount == I80F48::ZERO {
        return Some(I80F48::ZERO);
    }

    let scaling_factor = *EXP_10_I80F48.get(mint_decimals as usize)?;

    let weighted_amount = match weight {
        Some(weight) => amount.checked_mul(weight)?,
        None => amount,
    };

    weighted_amount
        .checked_mul(price)?
        .checked_div(scaling_factor)
}

#[inline]
pub fn calc_amount(value: I80F48, price: I80F48, mint_decimals: u8) -> Option<I80F48> {
    let scaling_factor = *EXP_10_I80F48.get(mint_decimals as usize)?;

    value.checked_mul(scaling_factor)?.checked_div(price)
}
