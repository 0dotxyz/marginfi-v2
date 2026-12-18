# Summary

An `Order` is a stop-loss and/or take-profit trigger that a `Keeper` can permissionlessly execute.
When creating an Order, users choose an asset pair (a lending asset and a borrowing asset), a
trigger point to execute the order, and the type of order (Stop Loss, Take Profit, or Both).

- A `Stop Loss` executes when the pair of assets falls below a certain value.
- A `Take Profit` executes when the pair of assets goes above a certain value.
- `Both` allows the user to set a Stop Loss and Take profit threshold in the same Order. (F1)

### Order Execution

The borrow-side position of an Order is always closed in full. The lending balance slot remains open,
although its assets may be withdrawn down to zero if the execution checks allow it (F2). This means
if you have a \$200 SOL lend and \$100 USDC borrow, and you would like to close
just half of your net LONG position with an order, you will have to create two accounts with \$100
SOL and \$50 USDC each!

An Order values both positions at the oracle's EMA price. On a Pyth feed the spot price can be
on the Keeper's side of the EMA: lend-side spot above its EMA (the Keeper sells the collateral it
withdraws at spot, but it counts at the EMA), or borrow-side spot below its EMA (the Keeper repays
the debt at spot, but it counts at the EMA). The Keeper keeps that difference on top of what the
Order allows. On the borrow side this counts the debt's accrued premium as well as its principal,
since the Keeper repays both.

Each Order sets `max_spread`, the most the Keeper may gain this way, as a share of the Order's net
value at the EMA. It uses the same encoding as `max_slippage` (a u32 fraction, `u32::MAX` = 100%),
is capped at about 10% (`MAX_ORDER_SPREAD`), and 0 uses the default of about 2%
(`DEFAULT_ORDER_MAX_SPREAD`), as do Orders created before this setting existed. Execution fails
with `OracleMaxSpotEmaSpreadExceeded` while the gain would be larger. The Order stays open and can
execute once the prices come back closer.

Because the limit is a share of net value, a leveraged pair tolerates a smaller gap than an
unleveraged one. 10 SOL against \$60 of debt at a \$12 EMA nets \$60, so a 5% `max_spread` allows
a \$3 gain: SOL spot up to \$12.30. 10 SOL against \$100 of debt nets \$20, so the same setting
allows \$1: SOL spot up to \$12.10.

A gap on the user's side of the EMA, such as lend-side spot below its EMA during a crash, never
stops an Order, so a Stop Loss still executes in a falling market. A low `max_spread` keeps more of
a fast move for the user, but a Take Profit may then wait until the EMA catches up, and may not
execute at all if spot turns back first.

A Keeper can post a newer Pyth price between the start and end of an execution. The end of the
execution checks again, but by then the debt is closed, so it only limits the gap on the
collateral left in the Order, as a share of that collateral's value.

`max_spread` limits only the gap between spot and the EMA. The Order's values also take off the
oracle's confidence band, as the risk engine does: lend-side positions count at the EMA minus
2.12 times its confidence, and borrow-side positions at the EMA plus it (each capped at 5% of the
price). The Keeper can also keep up to that band on what it withdraws and repays, on top of
`max_slippage`, the execution fee and `max_spread`, even when spot equals the EMA. For example,
with spot and EMA both \$100 and a \$1 confidence on each, 1 token of collateral counts at
\$97.88 and 0.9 tokens of debt at \$91.91, so the Order nets \$5.97 where a trade at \$100 would
net \$10. In practice the band pays for the Keeper's trading costs: Keepers trade at market prices,
which in volatile markets sit closer to the EMA and its band than to the spot price, and the band
widens exactly when trading costs more. On most feeds the band is a fraction of a percent of the
price.

### Example

```
A user is lending $100 in SOL and borrowing $50 in BONK. They set a take-profit at $70.
 * SOL goes to $120, the Keeper can execute, closing their BONK position and leaving them with $70 in SOL.
 * Alternatively, a Keeper can also execute if BONK falls to $30, likewise leaving the user with $70 in SOL.
 * Any combination of SOL going up or BONK going down that leads to a net-value of $70 can make the Order eligible to execute!
```

### Fees, and Who Keeps the Keepers

Project Zero will run Keepers initially upon feature public launch (ETA Q2/Q3 2026), but any
third-party can run a Keeper. Users configure their max slippage tolerance when setting the order,
Keepers are permitted to keep whatever is leftover after completing the order execution as profit,
and they also get to keep the rent from the Order (currently worth about $0.25). Keepers can expect
to claim a small profit, especially when executing a Take Profit. 

If you are an integrator expecting to use this feature, you are strongly recommended to run your own
Keepers. Keepers are permissionless, any wallet can be a Keeper.

There is no guarantee that any given Keeper, or any Keeper at all, will execute an Order. Users who
spam Orders or otherwise misuse the Order system may be excluded by Keepers without notice. No
Keeper assumes liability for failing to execute an Order in time. Users should be aware of the tax
implications of using this feature in their respective jurisdiction, Keepers are not obligated (nor
expected to) provide any tax information, receipts of transactions, etc.

## Using Orders With Multiple Positions

Although orders apply to an asset and liability pair, the user can also have other positions on
their account. For example, if a user has lending positions A, B, C, and borrowing positions D, E,
F, the user might have orders on A/D, A/E, and C/F at the same time.

Using orders with more than two positions is an advanced feature with many financial nuances! If a
user sets a take-profit on A/D and a stop loss on A/E, executing A/D may leave too little A to
execute A/E. If A remains nonempty, depositing more A may make A/E executable again.

If executing A/D empties A, the A/E order is **orphaned**: it remains on the books but cannot
execute, even if A is later deposited again. A withdrawal that empties A clears the shared order tag,
even when A's balance slot remains open. The user or a keeper can close the orphaned order; the user
can then place a new order on the replenished position. Users should account for how their orders
interact when choosing their positions.

### Proof of Maximum Possible Orders

The theoretical maximum number of Orders is 64, the simple Cartesian Product:

```
* Let A = number of asset balances, L = number of liability balances, with A + L = 16
* An Order is defined as exactly one asset and one liability, (a, l) where a ∈ A and l ∈ L
* No pair {a, l} can repeat
* Thus, for each {a, _}, we can pick every l. i.e. for each |A| we can pair every |L| choice
* The maximum is achieved when |A| * |L| is maximized
* Maximizing A * L leads to A = 8, L = 8, and max = 64.
```
You may also frame this problem as counting ordered pairs `{a, l}` picked from the two sets.

Opening this many orders would be a silly idea, but the program supports it. Do what you like!


## Footnotes

(F1) Already have a Stop Loss on some pair and want to open a Take Profit? The correct flow is to
close the Stop Loss and open an Order for Both. Send this in an atomic transaction to avoid being
unprotected between the close of the Stop Loss and the open of the Both order.

(F2) During order execution, the lending balance slot must remain open. The keeper may withdraw its
assets down to zero only if the order's slippage and health checks permit it. Emptying the balance
clears its order tag, so any other orders sharing that balance become orphaned.

Outside order execution, a withdrawal that empties the lending balance also clears its order tag,
even if the balance slot remains open. Closing the balance with `withdraw_all` has the same effect.
Depositing the asset again does not restore the old tag or revive those orders. Likewise, fully
repaying or closing a borrowing position or changing a balance's side can orphan its orders. The user
or a keeper can close an orphaned order; the user can place a new one after restoring the position.
An authorized whole-balance rebalance can carry an order tag to the destination balance.



# Program Level Information (for Developers and Integrators)

## Accounts

- `Order` - tracks information about a single take-profit and/or stop-loss order for an
  asset/liability pair on the user's account.
- `ExecuteOrderRecord` - an ephemeral account that is always closed in the same TX it is opened in,
  used to pass information between the start and end of order execution. None of these should exist
  in production. Note that the Keeper must have enough SOL to pay rent to open this account, even
  though it's returned at the end of the tx.

## Instructions

- `PlaceOrder` (user) - Place a new Stop Loss, Take Profit, or Both type Order on a pair of balances
  the user currently holds.
- `StartExecuteOrder` (Keeper) - Keepers run this to begin the execution of an Order. Must be at the
  start of the tx. Withdraw/Repay of the involved balances typically follows this ix.
  Requires a risk check of just the balances involved in the Order.
- `EndExecuteOrder` (Keeper) - Must be the last tx in executing an Order. Requires a risk check of
  just the balances involved in the Order.
- `CloseOrder` (user) - Clear an unwanted Order, user gets their rent back.
- `SetKeeperCloseFlags` (user) - Enables the Keeper to close Orders via `KeeperCloseOrder`,
  typically use `CloseOrder` instead.
- `KeeperCloseOrder` (Keeper) - Close an Order when either original balance no longer has its order
  tag, including when its balance was closed or its tag was cleared.
