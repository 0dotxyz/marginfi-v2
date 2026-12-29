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

### Example

```
A user is lending $100 in SOL and borrowing $50 in BONK. They set a take-profit at $70.
 * SOL goes to $120, the Keeper can execute, closing their BONK position and leaving them with $70 in SOL.
 * Alternatively, a Keeper can also execute if BONK falls to $30, likewise leaving the user with $70 in SOL.
 * Any combination of SOL going up or BONK going down that leads to a net-value of $70 can make the Order eligible to execute!
```

### Spot and EMA Prices

An Order values its pair the way the risk engine does: at the oracle's EMA price, with each price
moved against the user by its confidence band. Collateral counts at its price minus 2.12 times the
oracle's confidence, and debt at its price plus that much, each capped at 5% of the price. The max
slippage (or, for a Take Profit, the execution fee cap) sets the share of that value the Keeper may
keep.

On a Pyth feed the spot price can be on the Keeper's side of the EMA: collateral spot above its EMA
(the Keeper sells what it withdraws at spot, but it counts at the EMA), or debt spot below its EMA
(the Keeper repays at spot, but the debt counts at the EMA). The Keeper's real take is then larger
than the EMA shows. So execution also values the pair at spot, with the same confidence bands, and
the Keeper may keep no larger share of the spot value than of the EMA value. A Keeper can always
meet this by withdrawing less, so an Order a Keeper would fill at a fair price still executes; only
the extra profit from the gap is removed. A pair already underwater at spot leaves the Keeper
nothing to keep. Execution that breaks either limit fails with `OrderExecutionOverWithdrawal`.

When the gap is on the user's side, such as collateral spot below its EMA during a crash, the EMA
measurement is the larger one and binds, as before. A Stop Loss may then be impossible to fill
without the Keeper losing money until spot and the EMA come closer, more so with leverage: roughly,
while `(EMA / spot - 1) × debt / net value` exceeds the slippage. A wider slippage, lower leverage,
or an earlier trigger leaves more room.

#### The confidence band is part of the Keeper's pay

Because the Order counts collateral low and debt high, the Keeper also keeps the confidence band on
everything it trades: the collateral it withdraws and the debt it repays. Measured at the oracle's
plain price, the Keeper can therefore take more than the slippage or fee share. This pays for
execution: the Keeper trades at market prices, which cost more to trade at when prices are
uncertain, and that is when the band widens.

For example, take \$200 of collateral and \$100 of debt, both at \$1 at spot and EMA, a 5% band on
both (an extreme band, for round numbers), and a Take Profit that lets the Keeper keep 5%:

- The Order values the pair at \$190 - \$105 = \$85.
- The Keeper repays the \$100 of debt and withdraws \$115 of collateral. The user keeps \$85 of
  collateral, which the Order values at \$80.75.
- The Order counts the Keeper's take as \$85 - \$80.75 = \$4.25, which is 5% of \$85, so it is allowed.
- At the plain \$1 price the Keeper received \$115 for repaying \$100: \$15, or 15% of the user's \$100.
  The extra \$10.75 is the 5% band on the \$215 the Keeper traded.

The Keeper repays all of the debt and withdraws about as much collateral, so the extra is roughly
the band times twice the debt (5% of \$200 in the example, plus 5% of the \$15 the Keeper keeps).
It grows with leverage, because a leveraged position carries a lot of debt for its value. On most
feeds the band is 0.1% to 0.2% of the price: at 5x leverage (\$500 of collateral, \$400 of debt per
\$100 of value) the extra is about 0.8% to 1.6% of the user's value, on top of the slippage or fee
share. When markets are volatile the band can widen several times over. A tighter slippage does not
reduce this part of the Keeper's pay; lower leverage does.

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
