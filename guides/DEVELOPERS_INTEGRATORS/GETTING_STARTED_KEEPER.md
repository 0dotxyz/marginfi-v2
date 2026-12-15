# Getting Started as a Keeper

A Keeper runs other people's orders. It fills and closes Borrow Orders, moves deposits for
auto-rebalance orders, and executes Orders on their triggers. Each execution pays the Keeper a tip
the user set.

This guide covers who may keep, what the program checks, what it leaves to the Keeper, and the
functions that do a Keeper's calculations. For what the orders are and how a user places them, see
[Orders](../USER/ORDERS.md).

## Who May Keep

An order that acts on an interest rate is run only by a Keeper on the group's keeper whitelist. The
group admin sets the whitelist with `LendingPoolConfigureGroupKeeper`. It has 16 slots, and each
call names the slot it changes. `MarginfiGroup::is_keeper` tells whether a key is on it.

| Action | Who may run it |
|---|---|
| Open or close a Borrow Order | whitelisted Keeper |
| Run an auto-rebalance | whitelisted Keeper |
| Execute an Order on its interest trigger | whitelisted Keeper |
| Execute an Order on its Stop Loss or Take Profit | anyone |
| Close an Order that has nothing left to do | anyone |

A rate at one moment can be moved by whoever borrows or lends enough. A whitelisted Keeper is
trusted to act on real market rates. One that moves a rate to bring an execution about is taken
off the list.

## What the Program Checks, and What It Leaves to You

The program holds every execution to the user's terms. It does not judge whether an execution was
the best one for the user. That part is the Keeper's job.

| Execution | The program checks | Left to the Keeper |
|---|---|---|
| Borrow Order open | The rates the fill leaves meet an open trigger and no close trigger. The deposit equals the borrow. No other debt's premium rises. The account is healthy, with the health buffer for an order that fills to health. No other balance changed. | Whether the rate is a brief spike. How much of what fits to take. A smallest fill. |
| Borrow Order close | A close trigger is met when the close starts. The repayment is within what the order owes. The withdrawal is within the payment, or the collateral sold is within the max slippage. The account meets maintenance health. | Whether the close repaid all it could. |
| Auto-rebalance | The destination pays more than the source by the order's minimum improvement, before and after the move. No listed bank with room pays more. No debt's premium rises. No token is lost. The account meets maintenance health. The cooldown has passed. | Whether the move went on to earn more. |
| Interest trigger | The pair's carry is negative past the order's margin when the Order executes. The unwind costs no more than the exit budget. | Whether the carry was negative for long. |

## The Keeper Toolkit

A Keeper's calculations live in two modules. Both are compiled only off chain, so neither is part
of the deployed program.

| Module | Crate | What it holds |
|---|---|---|
| `marginfi_type_crate::keeper` | type crate | Every calculation and check. They work on account data and plain numbers. |
| `marginfi::keeper` | program crate | The readers: the functions that get a number out of the rate curve, the risk engine, an oracle or a venue account. |

A reader exists only where the type crate cannot produce the number itself. A Keeper that has
its own source for a rate, a price or an account's health calls the type crate alone. A Rust
Keeper that wants the readers depends on the program crate the way the CLI does:

```toml
marginfi = { path = "programs/marginfi", features = ["client", "no-entrypoint"] }
```

A few checks are methods on `BorrowOrder`, `RebalanceOrder` and `Order` themselves. The program
runs those same methods on chain, so a size they accept is a size the program accepts.

In the tables below, `keeper::` is short for `marginfi_type_crate::keeper::`. A reader is written
with its full path, `marginfi::keeper::`.

The CLI's `marginfi_account_fill_borrow_order` and `marginfi_account_repay_borrow_order`
(`p0-cli/src/processor/account.rs`) are worked examples of the open and the close below.

### What a Reader Takes

A reader takes accounts as the Keeper fetched them, and a `Clock`.

| Type | What it holds |
|---|---|
| `FetchedAccount` | One account: its key, owner, lamports and data. |
| `FetchedBank` | A bank and the accounts that price it: `bank`, `oracles` (the bank's oracle accounts, in the order its config lists them), `token_reserve` (JupLend's `TokenReserve`, for a JupLend bank) and `rewards`. |

`rewards` are the accounts only a venue's supply rate is read with. A Kamino bank lists its
lending market. A JupLend bank lists its rewards model, its fToken mint and its rate model. Every
other reader leaves `rewards` empty. These are the same accounts, in the same order, that the
bank's block lists in an order's or a rebalance's instruction.

A reader works for a native bank and for a bank on Kamino, Drift or JupLend. It refuses a venue
account that is stale at the `Clock` it is given, as the program does. Refresh the venue first, or
read at the slot of its last refresh.

Fetch what one sizing reads in a single `getMultipleAccounts` call, the clock sysvar with it. The
banks, the oracles and the time are then those of one slot, as a transaction sees them.

The program accrues a native bank's interest before it reads the bank. The readers that size an
execution accrue the banks that execution accrues, to the `Clock` they are given: `open_rates_at`,
the four readers of an account after an open (`health_after_open`, `room_after_open`,
`premium_apr_after_open`, `open_keeps_other_premiums`) and `order_rates`. Every other reader, and
every type crate function that takes a `Bank`, reads the bank as it is given.

| Function | What it returns |
|---|---|
| `marginfi::keeper::accrued` | A bank account as a transaction at the `Clock` reads it: a native bank's interest accrued to the `Clock`, any other bank as it is. |
| `marginfi::keeper::bank_state` | The `Bank` an account holds, for the functions that take one. |

```
A bank charging 6% was last accrued 30 days ago. Its borrowers owe 30 days of interest, so its
utilization, and its rate, are higher than its stored totals say. The order opens under 10%.
 * Read as stored, the rate admits an open of 333.333316 USDC.
 * Accrued to the clock, as the borrow leg accrues it, it admits 331.073042 USDC. The program
   refuses an open of one atom more.
```

Interest keeps accruing until the transaction lands. With time a bank's borrow rate with a given
fill in rises, and what the bank can still lend or take shrinks. A fill sized against a level and
the banks' limits at a `Clock` a few seconds ahead still fits when the transaction lands sooner.

### Opening a Borrow Order

An open borrows from the order's bank and, for an order that deposits, deposits the same amount
into the destination bank. The program accepts it when the rates the fill leaves behind still meet
an open trigger. Borrowing pushes the bank's rate up, so the largest fill is the one that leaves
the rate just under the user's level.

| Step | Function | What it returns |
|---|---|---|
| 1 | `marginfi::keeper::deposit_room` (reader) | The destination's deposit room: under its own limit, and under its venue's for a bank on a venue. `has_room` tells whether it takes a given amount. |
| 2 | `keeper::bank::open_cap` | The most the banks let through: the least of the bank's unlent liquidity (`available_liquidity`), what is left under its borrow limit (`remaining_borrow_capacity`) and the destination's deposit room. |
| 3 | `marginfi::keeper::open_rates_at` (reader) | The rates a fill of a given size leaves: the bank's borrow rate with it borrowed and, for an order with a spread, the destination's supply rate with it deposited (`supply_rate_at`). |
| 4 | `marginfi::keeper::account_for_open` (reader) | The account as the first fill leaves it, with a balance in the order's bank and in the destination. Fetch the health accounts of that account, in its balance order. The readers of steps 5, 7 and 8 take both. |
| 5 | `marginfi::keeper::premium_apr_after_open` (reader) | The premium the debt pays once a fill of a given size lands. A fill that deposits changes the account's collateral mix, and with it the premium. The mix is priced at the oracles, as the end of the open prices it. |
| 6 | `keeper::borrow_order::largest_open_by_triggers` | The largest fill up to the cap that the order's triggers admit, from steps 3 and 5. |
| 7 | `marginfi::keeper::health_after_open` (reader) | The account's weighted assets and liabilities at initial health once the fill lands. The program refuses a fill that leaves the assets under the liabilities. An order that fills to health is held to more, see the next section. |
| 8 | `marginfi::keeper::open_keeps_other_premiums` (reader) | Whether the deposit leaves every other debt's premium no higher, which the program requires. |

The readers of steps 5, 7 and 8 read the order's bank and the destination from those health
accounts. They also take the destination's key and the asset shares the deposit books there. For a
native bank that is `BankImpl::get_asset_shares` of the fill, on the bank accrued.

```
The order opens under 5% and sends the funds to the wallet. The bank charges 3% and has 500,000
USDC unlent. The account holds SOL that counts for $30,000 at initial health.
 * open_cap returns 500,000.
 * largest_open_by_triggers returns 20,000: that fill leaves the bank at 4.9%, and 20,001 does not
   leave it under 5%.
 * health_after_open(20,000) returns assets of $30,000 and liabilities of $20,000: the fill passes.
 * The Keeper sends 20,000.
```

`keeper::borrow_order::largest_open_within_health` sizes a fill that health stops. It takes the
fill the triggers admit and a rule, here `assets >= liabilities` from `health_after_open`. When the
rule stops the fill, it returns 0.5% under the most the rule admits, so a small price move before
the transaction lands does not get the fill refused.

#### Premiums from one health pass, or none

`premium_apr_after_open` runs the health check for each size it is asked. These price the
collateral mix once, or read it off the banks' cached prices:

| Function | What it returns |
|---|---|
| `marginfi::keeper::premium_scratch` (reader) | The collateral mix the program prices the account's premium on: each collateral's USD value and premium tag, from the Initial health check at the oracle prices as of the `Clock`. Refused when a collateral cannot be priced while a debt pays a premium, as the open is. |
| `marginfi::keeper::rate_with_collateral_grown` | The premium rate a debt with a given premium tag would pay if one collateral in the mix grew by a fraction of its value. |
| `marginfi::keeper::premium_apr_after_one_more` | The premium APR the order's debt would pay once a given amount more is deposited into the destination: the destination's collateral grown by `amount / what the account holds there`. A destination the account holds nothing in has no collateral to grow. |
| `keeper::borrow_order::premium_apr_after_fill` | The premium after a fill of a given size, with the mix priced at each bank's cached price. It needs no reader. A cached price is the oracle's as of the last instruction that priced the bank, so the result can differ from what the program charges. |
| `keeper::borrow_order::fill_keeps_other_premiums` | Whether the deposit leaves every other debt's premium no higher, at the cached prices. |

```
The account holds $1,000 of SOL, which prices USDC debt at 1%, and $1,000 in the destination,
which prices it at 5%. Its USDC debt pays (1,000 * 1% + 1,000 * 5%) / 2,000 = 3%.
 * premium_apr_after_one_more(1,000 USDC) grows the destination by 1,000 / 1,000 = 100%.
 * The debt then pays (1,000 * 1% + 2,000 * 5%) / 3,000 = 3.67%.
```

#### Checks the program runs

The program's own open checks are methods a Keeper can call ahead of time:

| Check | Function |
|---|---|
| The rates a fill leaves meet an open trigger and no close trigger | `BorrowOrder::may_open` |
| Which open trigger they meet: the level, the spread | `BorrowOrder::open_triggers_met` |
| The deposit equals the borrow, to the rounding its legs may leave | `BorrowOrder::within_dust`, with `marginfi::keeper::deposit_held` and `fill_dust` (readers) |

The program no longer checks these. They are here for a Keeper that wants to hold itself to them:

| Function | What it returns |
|---|---|
| `keeper::borrow_order::min_fill` | The smallest fill worth sending: 1% of the total a fill is measured against, never under one unit. |
| `keeper::borrow_order::open_floor` | The least an open borrows: one minimum fill, or all that an order with an amount has left. |
| `keeper::borrow_order::open_is_maximal` | Whether an open took all that fit: under one minimum fill is left of the total, the banks let no more through, or the rates one more minimum fill would leave shut the order. |
| `keeper::borrow_order::cooldown_elapsed` | Whether a wait the Keeper sets itself has passed since the order's last fill. |
| `keeper::borrow_order::largest_fit` | The search the sizing functions use: the largest size up to a top that a rule accepts. |

### Filling to the Account's Health

An order with `fill_to_health` has no amount. A fill may borrow until the account would no longer
pass health with all it owes counted 10% larger. The program refuses one atom past that.

```
room = health left / what one more borrowed token costs in health
```

| Step | Function | What it returns |
|---|---|---|
| 1 | `marginfi::keeper::room_after_open` (reader) | The room a fill of a given size leaves, or `None` when the fill goes past the buffer. It runs the function `EndBorrowOrderOpen` runs, and takes what `health_after_open` takes. |
| 2 | `keeper::borrow_order::largest_open_within_health` | The largest fill that holds the buffer, with `room_after_open` returning a room as its rule. When the buffer stops the fill, it returns 0.5% under the most. |

A Keeper with its own health numbers skips the readers: `BorrowOrder::room_from_totals` takes the
account's weighted assets and liabilities after the open and with one more open counted, and
`keeper::borrow_order::holds_health_buffer` tells whether a pair of totals keeps the buffer. Take
the smaller of the rooms at initial and at maintenance health.

`marginfi::keeper::health_totals` gives an account's weighted assets and liabilities as it stands,
at initial or at maintenance health.

```
The account holds $1,000 of SOL at a weight of 1 and owes nothing. USDC also counts at 1.
 * The triggers admit 20,000 USDC.
 * room_after_open(20,000) is None: the buffer admits 1,000 / 1.10 = 909.09.
 * largest_open_within_health returns 904.55, which is 909.09 less 0.5%.
 * room_after_open(904.55) is 4.54, the part of the 909.09 left unborrowed.
```

### Closing a Borrow Order

A close withdraws from the bank that holds the order's deposit, or sells a wallet order's
collateral, and repays the order's bank.

| Check the program runs | Function |
|---|---|
| A close trigger is met when the close starts | `BorrowOrder::close_trigger_met`, built from `over_close_level` and `under_close_spread`. `marginfi::keeper::open_rates_at` with a size of zero gives the rates as they stand, and `Balance::premium_apr` the premium the debt pays. |
| The repayment is within what the order owes | `BorrowOrder::closable_shares` |
| The withdrawal is within the payment | `BorrowOrder::withdrawal_within_payment` |
| A collateral sale is within the max slippage | `BorrowOrder::sale_within_slippage`, from `collateral_allowance` |
| The account meets maintenance health | `marginfi::keeper::health_totals` (reader) gives the account's assets and liabilities as it stands |

The program does not check that a close repaid all it could. These find that amount. A close's
legs accrue both banks before they read them, so give these the banks accrued:

| Function | What it returns |
|---|---|
| `marginfi::keeper::deposit_held` (reader) | What the account holds in a bank, in tokens of the asset, through the exchange rate of a bank on a venue. |
| `marginfi::keeper::payable` (reader) | What a bank could pay out before a withdrawal of a given amount: what it can pay out now, plus that amount. Zero withdrawn gives what it can pay out now: its own unlent liquidity, or its venue's for a bank on a venue. A venue's own withdrawal caps are not read. |
| `marginfi::keeper::venue_available_liquidity` (reader) | What a bank's venue can pay out now. `None` for a native bank. |
| `keeper::borrow_order::reachable_from_deposit` | The most a close can repay from the deposit: the least of what the order owes, what the account holds in the bank, and what the bank can pay out. |
| `marginfi::keeper::value_at` (reader) | The USD worth of an amount of a bank's token at one end of its oracle price band. The program prices the collateral a close sells at the high end and the debt it repays at the low end. |
| `keeper::borrow_order::sellable_value` | The part of the collateral's worth its bank can pay out. |
| `keeper::borrow_order::reachable_by_sale`, `collateral_cover` | The debt a sale of collateral worth a given value repays at the order's max slippage. |
| `marginfi::keeper::fill_dust` (reader) | The rounding the program allows a fill's or a close's leg through a bank. |
| `keeper::borrow_order::close_floor`, `close_is_complete` | The least a careful Keeper repays, and whether a close reached it: all that is reachable, less at most one `min_fill` of the order's amount. |

```
The order owes 5,000 USDC. The account holds 6,000 in the destination bank, which has 3,200 unlent.
 * reachable_from_deposit(5,000, 6,000, 3,200) is 3,200.
 * The Keeper repays 3,200 now and the rest once the bank has liquidity.
```

### Auto-Rebalance

A rebalance moves a deposit to a listed bank that pays more. `EndRebalance` pays the Keeper's tip
in the same transaction. The program judges the move on the rates at that moment. `StartRebalance`
accrues every listed native bank before it reads its rate, so give `supply_rate_at` each bank
accrued.

| Function | What it returns |
|---|---|
| `marginfi::keeper::supply_rate_at` (reader) | The supply rate a bank pays once a given amount more is deposited into it. Zero more gives the rate it pays now. |
| `RebalanceOrder::improves` | Whether a destination's rate beats a source's by the order's minimum improvement. The program runs it before and after the move. |
| `MarginfiGroup::move_cannot_raise_premium` | Whether a move between two banks' premium tags leaves the premium of every debt the account pays one on no higher. The program runs it for each move. |
| `marginfi::keeper::health_totals` (reader) | The account's weighted assets and liabilities at maintenance health, which the program checks after the move when the account borrows. |
| `marginfi::keeper::deposit_room` (reader) | What a destination can still take. |
| `marginfi::keeper::venue_multiplier` (reader) | What one accounting token of a bank on a venue is worth in tokens of its asset. One for a native bank. |
| `keeper::rate::yield_index` | A bank's supply index: what one share is worth, times the venue multiplier. |
| `keeper::rebalance::move_earned_more` | Whether a move paid off: from the two banks' supply indexes at the move and at a later time, whether the destination's grew by more. The program does not check this. |

### Interest Triggers

`StartExecuteOrder` accrues the pair's two banks and reads their rates when the Order executes.
A Keeper works out the same numbers ahead of the transaction.

| Function | What it returns |
|---|---|
| `marginfi::keeper::order_rates` (reader) | What `StartExecuteOrder` reads: the asset bank's supply APR, the liability bank's borrow APR and the debt's premium APR (`OrderRates`), and the equity-weighted assets and liabilities of the pair. It takes the asset bank with its `rewards`, and the account's health accounts. |
| `Order::net_carry` | The pair's carry in USD a year: `assets * supply APR - liabilities * (borrow APR + premium APR)`. |
| `Order::interest_condition_met` | Whether the carry is negative past the order's margin. |
| `Order::interest_allowed_cost` | What the unwind may cost: the loss the carry makes over the order's exit budget. |

### Rates and APRs

The program judges every execution on rates as they stand. A Keeper that wants to know whether a
rate is a brief spike measures what the bank paid over a span from its own samples.

| Function | What it returns |
|---|---|
| `marginfi::keeper::supply_rate_at` (reader) | The supply APR a bank pays once a given amount more is deposited into it, off its curve or its venue. |
| `marginfi::keeper::native_rates_at` (reader) | The borrow APR and the supply APR of a native bank once given amounts more are deposited into it and borrowed from it, as the program reads a bank after its legs book them. It takes the `Bank`, accrued. |
| `marginfi::state::rate::borrow_rate_at` | The borrow APR of a native bank once a given amount more is borrowed. |
| `keeper::rate::yield_index`, `debt_index` | What one asset share, or one liability share, of a bank is worth, times the venue multiplier. |
| `keeper::rate::realized_apr` | The APR an index grew at between two samples: `(current / anchor - 1) * SECONDS_PER_YEAR / seconds between them`. |

```
A Keeper samples a bank's debt index at 1.0000 and, six hours later, at 1.0001.
 * realized_apr(1.0000, 1.0001, 21,600) = 0.0001 * 31,536,000 / 21,600 = 14.6%.
 * The bank charges 40% now. The rate is a spike that has lasted under six hours.
```

### Tips

Every tip is paid in the transaction that earns it, out of the account's fee pool. A pool that
runs short pays what it has above its rent-exempt minimum.

| Execution | Tip | Function |
|---|---|---|
| Borrow Order open | `keeper_tip * opened / order amount` | `BorrowOrder::tip_for(opened, order.open_total(opened, room), spendable)` |
| Open of an order that fills to health | `keeper_tip * opened / (held before + opened + room)` | the same call, with the room `room_after_open` returned |
| Borrow Order close | `keeper_tip * paid / order amount` | `BorrowOrder::tip_for(paid, order.amount, spendable)` |
| Auto-rebalance | `keeper_tip * moved / target`, at most one tip | `RebalanceOrder::tip_for(moved, target, spendable)` |

A rebalance's `target` is the order's amount, or the whole position in the banks the move names
when the order has no amount or the position is smaller.
