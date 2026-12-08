use crate::{
    constants::PREMIUM_ACTIVE,
    types::{
        u32_to_centi, u32_to_milli, BalanceSide, Bank, BorrowOrder, BorrowOrderRates,
        MarginfiAccount, MarginfiGroup,
    },
};
use fixed::types::I80F48;

#[cfg(feature = "anchor")]
use anchor_lang::prelude::Pubkey;

#[cfg(not(feature = "anchor"))]
use crate::types::Pubkey;

/// The least a careful keeper moves, in basis points of the total a fill is measured against.
pub const MIN_FILL_BPS: u64 = 100;

/// The least a careful keeper moves against `total`: `MIN_FILL_BPS` of it, at least one unit.
pub fn min_fill(total: u64) -> u64 {
    let least = u128::from(total) * u128::from(MIN_FILL_BPS) / 10_000;
    u64::try_from(least).unwrap_or(u64::MAX).max(1)
}

/// The least an open measured against `total` borrows: a minimum fill, or all that an order with
/// an amount has left.
pub fn open_floor(order: &BorrowOrder, total: u64) -> u64 {
    let least = min_fill(total);
    if order.fills_to_health() {
        least
    } else {
        least.min(order.remaining())
    }
}

/// The least a close repays when it can reach `reachable`: all of it up to one minimum fill of
/// the order's amount, otherwise all but one minimum fill.
pub fn close_floor(order: &BorrowOrder, reachable: I80F48) -> u64 {
    let reachable = reachable.max(I80F48::ZERO).floor();
    let reachable = reachable.checked_to_num::<u64>().unwrap_or(u64::MAX);
    let least = min_fill(order.amount);
    reachable.saturating_sub(least).max(reachable.min(least))
}

/// Whether `cooldown_seconds` have passed since `last_fill`, the unix time of the order's last
/// fill and zero when it has none.
pub fn cooldown_elapsed(last_fill: i64, cooldown_seconds: u32, now: i64) -> bool {
    last_fill == 0 || now.saturating_sub(last_fill) >= i64::from(cooldown_seconds)
}

/// The largest size up to `top` that `fits`. `fits` may fail for small sizes and hold for larger
/// ones: the search walks down from the top a `step` at a time, then refines within the last.
pub fn largest_fit<E>(
    top: u64,
    step: u64,
    fits: impl Fn(u64) -> Result<bool, E>,
) -> Result<u64, E> {
    let mut lo = top;
    while lo > 0 && !fits(lo)? {
        lo = lo.saturating_sub(step);
    }
    let mut hi = lo.saturating_add(step.saturating_sub(1)).min(top);
    while lo < hi {
        let mid = lo + (hi - lo) / 2 + (hi - lo) % 2;
        if fits(mid)? {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    Ok(lo)
}

/// The largest open up to `cap` the order's triggers admit. `rates_at` and `premium_apr_at` give
/// the rates and the premium a fill of each size leaves.
pub fn largest_open_by_triggers<E>(
    order: &BorrowOrder,
    cap: u64,
    rates_at: impl Fn(u64) -> Result<BorrowOrderRates, E>,
    premium_apr_at: impl Fn(u64) -> Result<I80F48, E>,
) -> Result<u64, E> {
    // The banks alone cap an order that fills to health here. Its health sizes it at the open.
    let top = if order.fills_to_health() {
        cap
    } else {
        order.remaining().min(cap)
    };
    largest_fit(top, (top / 100).max(1), |size| {
        Ok(order.may_open(rates_at(size)?, premium_apr_at(size)?))
    })
}

/// Whether an open of `opened` took all that fit of `total`, with `order` as it stood before it:
/// under one minimum fill is left, `cap_left` lets none through, or one more would not open.
pub fn open_is_maximal(
    order: &BorrowOrder,
    opened: u64,
    total: u64,
    cap_left: u64,
    one_more_opens: bool,
) -> bool {
    let least = min_fill(total);
    opened.saturating_add(least) >= total.saturating_sub(order.filled)
        || least > cap_left
        || !one_more_opens
}

/// The USD value `amount` of `bank`'s token carries in the premium's collateral mix, at the bank's
/// cached oracle price. `None` on overflow, or when a counted bank has no cached price.
fn premium_collateral_usd(bank: &Bank, amount: I80F48) -> Option<I80F48> {
    // The cache holds a venue bank's price as the oracle price and the venue's exchange rate.
    let price = I80F48::from(bank.cache.last_oracle_price)
        .checked_mul(bank.cache.price_multiplier.into())?;
    if price <= I80F48::ZERO && bank.premium_mix_tag().is_some() {
        return None;
    }
    bank.premium_collateral_usd(amount, price)
}

/// The account's collateral mix as `(usd_value, premium_tag)` legs once a fill of `filled` native
/// tokens lands. A fill that deposits sits in `destination` as collateral.
fn collateral_legs_after_fill<'a>(
    destination: Option<Pubkey>,
    account: &MarginfiAccount,
    bank_of: &impl Fn(&Pubkey) -> Option<&'a Bank>,
    filled: u64,
) -> Option<Vec<(I80F48, u16)>> {
    let mut deposited = match destination {
        Some(_) => I80F48::from_num(filled),
        None => I80F48::ZERO,
    };
    let mut legs = Vec::new();
    for balance in account
        .lending_account
        .balances
        .iter()
        .filter(|b| b.is_active() && matches!(b.get_side(), Some(BalanceSide::Assets)))
    {
        let collateral = bank_of(&balance.bank_pk)?;
        let mut amount = collateral.asset_amount(balance.asset_shares.into())?;
        if Some(balance.bank_pk) == destination {
            amount = amount.checked_add(deposited)?;
            deposited = I80F48::ZERO;
        }
        legs.push((
            premium_collateral_usd(collateral, amount)?,
            collateral.premium_tag,
        ));
    }
    // A first fill into a bank opens the destination balance.
    match destination {
        Some(destination) if deposited > I80F48::ZERO => {
            let destination = bank_of(&destination)?;
            legs.push((
                premium_collateral_usd(destination, deposited)?,
                destination.premium_tag,
            ));
        }
        _ => {}
    }
    Some(legs)
}

/// The variable-borrow premium APR the account pays on the order's debt once a fill of `filled`
/// native tokens lands in `destination`. `None` on overflow or a bank `bank_of` does not know.
pub fn premium_apr_after_fill<'a>(
    order: &BorrowOrder,
    destination: Option<Pubkey>,
    account: &MarginfiAccount,
    bank_of: impl Fn(&Pubkey) -> Option<&'a Bank>,
    group: &MarginfiGroup,
    filled: u64,
) -> Option<I80F48> {
    let bank = bank_of(&order.bank)?;
    if bank.flags & PREMIUM_ACTIVE == 0 {
        return Some(I80F48::ZERO);
    }
    let legs = collateral_legs_after_fill(destination, account, &bank_of, filled)?;
    let rate = group.weighted_premium_rate(legs.into_iter(), bank.premium_tag)?;
    Some(u32_to_milli(rate))
}

/// Whether a fill that deposits into `destination` leaves every other debt of the account that
/// pays a premium at no higher a rate, which the program requires of the deposit.
pub fn fill_keeps_other_premiums<'a>(
    order: &BorrowOrder,
    destination: Option<Pubkey>,
    account: &MarginfiAccount,
    bank_of: impl Fn(&Pubkey) -> Option<&'a Bank>,
    group: &MarginfiGroup,
) -> Option<bool> {
    let Some(destination_pk) = destination else {
        return Some(true);
    };
    let Some(destination_tag) = bank_of(&destination_pk)?.premium_mix_tag() else {
        return Some(true);
    };
    let legs = collateral_legs_after_fill(destination, account, &bank_of, 0)?;
    for balance in account.lending_account.balances.iter().filter(|b| {
        b.is_active()
            && b.bank_pk != order.bank
            && matches!(b.get_side(), Some(BalanceSide::Liabilities))
    }) {
        let debt = bank_of(&balance.bank_pk)?;
        if debt.flags & PREMIUM_ACTIVE == 0 {
            continue;
        }
        let cannot_raise = group.deposit_cannot_raise_premium(
            legs.iter().copied(),
            destination_tag,
            debt.premium_tag,
        )?;
        if !cannot_raise {
            return Some(false);
        }
    }
    Some(true)
}

/// Whether an account with these weighted `assets` and `liabilities` holds the health buffer:
/// `assets >= with_health_buffer(liabilities)`. `None` on overflow.
pub fn holds_health_buffer(assets: I80F48, liabilities: I80F48) -> Option<bool> {
    Some(assets >= BorrowOrder::with_health_buffer(liabilities)?)
}

/// The open to send where health may stop it: `by_triggers` while the account `holds` its health
/// rule with it, else 0.5% under the most it holds the rule with.
pub fn largest_open_within_health<E>(
    by_triggers: u64,
    holds: impl Fn(u64) -> Result<bool, E>,
) -> Result<u64, E> {
    if holds(by_triggers)? {
        return Ok(by_triggers);
    }
    let most = largest_fit(by_triggers, (by_triggers / 100).max(1), holds)?;
    Ok(most - most / 200)
}

/// The most a close can repay from the order's deposit: the least of what the order owes, what
/// the account holds in the destination and what that bank can pay out, in native tokens.
pub fn reachable_from_deposit(closable: I80F48, held: I80F48, payable: I80F48) -> I80F48 {
    closable.min(held).min(payable)
}

/// The least debt, by value, a sale of collateral worth `collateral_value` repays at the order's
/// max slippage: the inverse of `collateral_allowance`. `None` on overflow.
pub fn collateral_cover(order: &BorrowOrder, collateral_value: I80F48) -> Option<I80F48> {
    collateral_value.checked_div(I80F48::ONE.checked_add(u32_to_centi(order.max_slippage))?)
}

/// The part of a deposit worth `collateral_value` that its bank can pay out, when the deposit is
/// `held` native tokens and the bank can pay `payable`. `None` on overflow.
pub fn sellable_value(collateral_value: I80F48, held: I80F48, payable: I80F48) -> Option<I80F48> {
    if payable >= held {
        return Some(collateral_value);
    }
    collateral_value.checked_mul(payable.checked_div(held)?)
}

/// The debt a close can repay, out of `closable` worth `closable_value`, by selling collateral
/// worth `sellable_value` at the order's max slippage. `None` on overflow.
pub fn reachable_by_sale(
    order: &BorrowOrder,
    closable: I80F48,
    closable_value: I80F48,
    sellable_value: I80F48,
) -> Option<I80F48> {
    let cover_value = collateral_cover(order, sellable_value)?;
    if cover_value >= closable_value {
        return Some(closable);
    }
    closable.checked_mul(cover_value.checked_div(closable_value)?)
}

/// Whether a close that paid `paid` repaid all it could reach, to within one minimum fill and
/// the `dust` its legs may leave. `None` on overflow.
pub fn close_is_complete(
    order: &BorrowOrder,
    paid: I80F48,
    reachable: I80F48,
    dust: I80F48,
) -> Option<bool> {
    Some(paid.checked_add(dust)? >= I80F48::from_num(close_floor(order, reachable)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PremiumEntry;
    use bytemuck::Zeroable;

    fn key(n: u8) -> Pubkey {
        bytemuck::cast([n; 32])
    }

    /// An order for `amount` that has borrowed `filled` of it.
    fn order(amount: u64, filled: u64) -> BorrowOrder {
        let mut order = BorrowOrder::zeroed();
        order.amount = amount;
        order.filled = filled;
        order
    }

    #[test]
    fn the_minimum_fill_is_a_hundredth_of_the_total_and_one_unit_at_the_least() {
        assert_eq!(min_fill(100_000), 1_000);
        // The total keeps its full precision, and a tiny one still has one unit.
        assert_eq!(min_fill(19_999), 199);
        assert_eq!(min_fill(50), 1);
        assert_eq!(min_fill(0), 1);
        assert_eq!(min_fill(u64::MAX), u64::MAX / 100);
    }

    #[test]
    fn the_least_an_open_borrows_is_a_minimum_fill_or_what_an_amount_has_left() {
        let mut o = order(100_000, 40_000);
        assert_eq!(open_floor(&o, o.amount), 1_000);
        o.filled = 99_400;
        assert_eq!(open_floor(&o, o.amount), 600);
        // An order that fills to health is held to a minimum fill of its total, whatever it holds.
        o.flags |= BorrowOrder::FILL_TO_HEALTH;
        assert_eq!(open_floor(&o, 100_000), 1_000);
        o.filled = 100_000;
        assert_eq!(open_floor(&o, 100_000), 1_000);
    }

    #[test]
    fn the_close_floor_leaves_at_most_a_minimum_fill_and_never_admits_dust() {
        let o = order(100_000, 100_000);
        let floor = |reachable: u64| close_floor(&o, I80F48::from_num(reachable));
        assert_eq!(floor(50_000), 49_000);
        // Within two minimum fills the floor is a whole one. Under one it is all that is reachable.
        assert_eq!(floor(1_500), 1_000);
        assert_eq!(floor(500), 500);
        assert_eq!(floor(0), 0);
        // A reach under zero is none, and one past `u64::MAX` is all a `u64` holds.
        assert_eq!(close_floor(&o, I80F48::from_num(-1)), 0);
        assert_eq!(close_floor(&o, I80F48::MAX), u64::MAX - 1_000);

        // A close is complete from the floor up, counting the dust its legs may leave.
        let complete = |paid: u64| {
            let dust = I80F48::from_num(2);
            close_is_complete(&o, I80F48::from_num(paid), I80F48::from_num(50_000), dust)
        };
        assert_eq!(complete(48_997), Some(false));
        assert_eq!(complete(48_998), Some(true));
        assert_eq!(complete(50_000), Some(true));
    }

    #[test]
    fn the_cooldown_gates_from_the_last_fill_only() {
        assert!(cooldown_elapsed(0, 600, 5));
        assert!(!cooldown_elapsed(1_000, 600, 1_599));
        assert!(cooldown_elapsed(1_000, 600, 1_600));
        assert!(cooldown_elapsed(1_000, 0, 1_000));
    }

    #[test]
    fn the_largest_fit_is_found_even_where_small_sizes_do_not_fit() {
        let largest = |top: u64, fits: &dyn Fn(u64) -> bool| {
            largest_fit(top, 1_000, |x| Ok::<bool, ()>(fits(x))).unwrap()
        };
        assert_eq!(largest(100_000, &|x| x <= 42_424), 42_424);
        assert_eq!(largest(30_000, &|x| x <= 42_424), 30_000);
        // A fill that dilutes its own premium fits only inside a window of sizes.
        let window = |x: u64| (10_500..=42_424).contains(&x);
        assert_eq!(largest(100_000, &window), 42_424);
        assert_eq!(largest(10_499, &window), 0);
        assert_eq!(largest(100_000, &|_| false), 0);
        assert_eq!(largest(10_000, &|_| true), 10_000);
        // A size the predicate cannot judge stops the search with its error.
        assert_eq!(largest_fit(10, 1, |_| Err::<bool, u8>(7)), Err(7));
    }

    /// An order that opens under 5%, on a bank whose rate rises a millionth of a percent a token.
    fn rate_order(amount: u64) -> (BorrowOrder, impl Fn(u64) -> Result<BorrowOrderRates, ()>) {
        let mut o = order(amount, 0);
        o.open_below_apr = crate::types::milli_to_u32(I80F48::from_num(0.05));
        let rates_at = |size: u64| {
            Ok(BorrowOrderRates {
                borrow_apr: I80F48::from_num(0.03) + I80F48::from_num(size) / 100_000_000,
                supply_apr: None,
            })
        };
        (o, rates_at)
    }

    #[test]
    fn the_largest_open_is_the_last_size_that_leaves_the_rate_under_the_level() {
        let (o, rates_at) = rate_order(10_000_000);
        let no_premium = |_| Ok(I80F48::ZERO);
        // The stored level is a hair under 5%, which 2,000,000 tokens would reach.
        let level = u32_to_milli(o.open_below_apr);
        let most = largest_open_by_triggers(&o, u64::MAX, &rates_at, no_premium).unwrap();
        assert!(rates_at(most).unwrap().borrow_apr < level);
        assert!(rates_at(most + 1).unwrap().borrow_apr >= level);
        assert_eq!(most, 1_999_999);

        // The banks' cap and the order's amount each stop it sooner.
        let capped = largest_open_by_triggers(&o, 500_000, &rates_at, no_premium);
        assert_eq!(capped, Ok(500_000));
        let (small, rates_at) = rate_order(300_000);
        let by_amount = largest_open_by_triggers(&small, u64::MAX, &rates_at, no_premium);
        assert_eq!(by_amount, Ok(300_000));
        // A premium of 3% leaves no room under the level at all.
        let dear = |_| Ok(I80F48::from_num(0.03));
        assert_eq!(
            largest_open_by_triggers(&o, u64::MAX, &rates_at, dear),
            Ok(0)
        );
    }

    #[test]
    fn an_open_is_maximal_when_nothing_more_fits() {
        let o = order(100_000, 40_000);
        // The minimum fill of 100,000 is 1,000, and 60,000 is left to borrow.
        assert!(!open_is_maximal(&o, 58_999, o.amount, u64::MAX, true));
        assert!(open_is_maximal(&o, 59_000, o.amount, u64::MAX, true));
        // A smaller open is maximal when the banks let under a minimum fill more through.
        assert!(!open_is_maximal(&o, 10_000, o.amount, 1_000, true));
        assert!(open_is_maximal(&o, 10_000, o.amount, 999, true));
        // It is also maximal when the rates one more minimum fill would leave shut the order.
        assert!(open_is_maximal(&o, 10_000, o.amount, u64::MAX, false));
    }

    #[test]
    fn a_fill_the_health_buffer_stops_is_sized_half_a_percent_inside_it() {
        // The account holds the buffer with a fill of up to `most`.
        let size = |by_triggers: u64, most: u64| {
            largest_open_within_health(by_triggers, |fill| Ok::<bool, ()>(fill <= most)).unwrap()
        };
        // The buffer admits all the triggers do: the fill is theirs.
        assert_eq!(size(40_000, 40_000), 40_000);
        assert_eq!(size(40_000, 90_000), 40_000);
        // The buffer stops it first, at 25,300: the fill is 0.5%, 126, under that.
        assert_eq!(size(40_000, 25_300), 25_174);
        assert_eq!(size(40_000, 199), 199);
        assert_eq!(size(40_000, 0), 0);
    }

    #[test]
    fn the_health_buffer_holds_while_assets_cover_a_tenth_more_than_the_debt() {
        let debt = I80F48::from_num(1_000);
        let buffered = BorrowOrder::with_health_buffer(debt).unwrap();
        assert_eq!(holds_health_buffer(buffered, debt), Some(true));
        assert_eq!(
            holds_health_buffer(buffered - I80F48::DELTA, debt),
            Some(false)
        );
        assert_eq!(holds_health_buffer(I80F48::ZERO, I80F48::ZERO), Some(true));
        assert_eq!(holds_health_buffer(I80F48::MAX, I80F48::MAX), None);
    }

    /// A bank the premium's collateral mix counts, at $1 a token and one atom a share.
    fn bank(premium_tag: u16, flags: u64) -> Bank {
        let mut bank = Bank::zeroed();
        bank.premium_tag = premium_tag;
        bank.flags = flags;
        bank.mint_decimals = 6;
        bank.asset_share_value = I80F48::ONE.into();
        bank.config.asset_weight_maint = I80F48::ONE.into();
        bank.cache.last_oracle_price = I80F48::ONE.into();
        bank.cache.price_multiplier = I80F48::ONE.into();
        bank
    }

    #[test]
    fn a_fill_keeps_other_premiums_only_while_its_deposit_pays_no_more_than_the_mix() {
        const TAG_COLLATERAL: u16 = 100;
        const TAG_DESTINATION: u16 = 300;
        const TAG_DEBT: u16 = 400;
        let [collateral, order_bank, destination, debt] = [key(1), key(2), key(3), key(4)];
        let mut banks = [
            (collateral, bank(TAG_COLLATERAL, 0)),
            (order_bank, bank(TAG_DEBT, PREMIUM_ACTIVE)),
            (destination, bank(TAG_DESTINATION, 0)),
            (debt, bank(TAG_DEBT, PREMIUM_ACTIVE)),
        ];
        // $1,000 of collateral, with a debt in the order's bank and one in a second bank.
        let mut account = MarginfiAccount::zeroed();
        for (slot, (bank, assets, liabilities)) in [
            (collateral, 1_000_000_000, 0),
            (order_bank, 0, 5),
            (debt, 0, 5),
        ]
        .into_iter()
        .enumerate()
        {
            let balance = &mut account.lending_account.balances[slot];
            balance.active = 1;
            balance.bank_pk = bank;
            balance.asset_shares = I80F48::from_num(assets).into();
            balance.liability_shares = I80F48::from_num(liabilities).into();
        }
        let mut o = BorrowOrder::zeroed();
        o.bank = order_bank;
        let group_pricing = |destination_rate: u32| {
            let mut group = MarginfiGroup::zeroed();
            group.premium_entries[0] = PremiumEntry {
                collateral_tag: TAG_COLLATERAL,
                liability_tag: TAG_DEBT,
                rate: 100,
            };
            group.premium_entries[1] = PremiumEntry {
                collateral_tag: TAG_DESTINATION,
                liability_tag: TAG_DEBT,
                rate: destination_rate,
            };
            group.premium_settings.entry_count = 2;
            group
        };
        let keeps = |into: Option<Pubkey>, banks: &[(Pubkey, Bank); 4], destination_rate| {
            let group = group_pricing(destination_rate);
            let bank_of = |key: &Pubkey| banks.iter().find(|(k, _)| k == key).map(|(_, b)| b);
            fill_keeps_other_premiums(&o, into, &account, bank_of, &group)
        };
        let into = Some(destination);

        assert_eq!(keeps(into, &banks, 99), Some(true));
        assert_eq!(keeps(into, &banks, 100), Some(true));
        assert_eq!(keeps(into, &banks, 101), Some(false));

        // The second debt's bank stops charging, which leaves only the order's own debt.
        banks[3].1.flags = 0;
        assert_eq!(keeps(into, &banks, 101), Some(true));
        banks[3].1.flags = PREMIUM_ACTIVE;

        // A wallet fill deposits nothing, and a destination the mix leaves out prices nothing.
        assert_eq!(keeps(None, &banks, 101), Some(true));
        banks[2].1.config.asset_weight_maint = I80F48::ZERO.into();
        assert_eq!(keeps(into, &banks, 101), Some(true));
        banks[2].1.config.asset_weight_maint = I80F48::ONE.into();

        // The order's debt pays the mix of what the collateral and the deposit each cost it. The
        // u32 encoding rounds a rate down one unit when it is read back.
        let group = group_pricing(300);
        let bank_of = |key: &Pubkey| banks.iter().find(|(k, _)| k == key).map(|(_, b)| b);
        let premium = |filled| premium_apr_after_fill(&o, into, &account, bank_of, &group, filled);
        assert_eq!(premium(0), Some(u32_to_milli(99)));
        // 1,000 USDC of collateral at rate 100 and 1,000 deposited at rate 300 average 200.
        assert_eq!(premium(1_000_000_000), Some(u32_to_milli(199)));

        // Collateral with no cached price cannot be weighed.
        banks[0].1.cache.last_oracle_price = I80F48::ZERO.into();
        assert_eq!(keeps(into, &banks, 101), None);
    }

    #[test]
    fn a_close_reaches_the_least_of_the_debt_the_deposit_and_the_banks_liquidity() {
        let reach = |closable: u64, held: u64, payable: u64| {
            reachable_from_deposit(
                I80F48::from_num(closable),
                I80F48::from_num(held),
                I80F48::from_num(payable),
            )
        };
        assert_eq!(reach(500, 800, 900), I80F48::from_num(500));
        assert_eq!(reach(500, 300, 900), I80F48::from_num(300));
        assert_eq!(reach(500, 800, 200), I80F48::from_num(200));
        assert_eq!(reach(500, 800, 0), I80F48::ZERO);
    }

    #[test]
    fn a_sale_reaches_the_debt_its_collateral_covers_and_no_more_than_the_order_owes() {
        let mut o = BorrowOrder::zeroed();
        let paid = I80F48::from_num(5_000);
        // No slippage: collateral worth the debt covers all of it.
        assert_eq!(collateral_cover(&o, paid), Some(paid));
        // At 100% slippage a sale may take twice the payment's worth, which covers the payment.
        o.max_slippage = u32::MAX;
        let allowance = o.collateral_allowance(paid).unwrap();
        assert_eq!(allowance, paid * 2);
        assert_eq!(collateral_cover(&o, allowance), Some(paid));

        let reach = |closable: u64, closable_value: u64, sellable_value: u64| {
            reachable_by_sale(
                &o,
                I80F48::from_num(closable),
                I80F48::from_num(closable_value),
                I80F48::from_num(sellable_value),
            )
        };
        // At 100% slippage, collateral worth 2,000 covers 1,000 of debt: all of it, on the line.
        assert_eq!(collateral_cover(&o, paid), Some(paid / 2));
        assert_eq!(reach(5_000, 1_000, 2_000), Some(I80F48::from_num(5_000)));
        assert_eq!(reach(5_000, 1_000, 4_000), Some(I80F48::from_num(5_000)));
        // Collateral worth 1,000 covers half the debt's worth, so half the debt.
        assert_eq!(reach(5_000, 1_000, 1_000), Some(I80F48::from_num(2_500)));
        assert_eq!(reach(5_000, 1_000, 0), Some(I80F48::ZERO));

        // A bank that can pay half of the deposit leaves half of its worth to sell.
        let sellable = |held: u64, payable: u64| {
            sellable_value(paid, I80F48::from_num(held), I80F48::from_num(payable))
        };
        assert_eq!(sellable(800, 400), Some(paid / 2));
        assert_eq!(sellable(800, 800), Some(paid));
        assert_eq!(sellable(800, 900), Some(paid));
        assert_eq!(sellable(800, 0), Some(I80F48::ZERO));
        assert_eq!(sellable(0, 0), Some(paid));

        // The largest debt a balance holds, worth a trillion dollars, half covered: no overflow.
        let trillion = 1_000_000_000_000;
        assert_eq!(
            reach(u64::MAX, trillion, trillion),
            Some(I80F48::from_num(u64::MAX) / 2)
        );
    }
}
