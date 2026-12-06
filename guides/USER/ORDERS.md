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

## Interest Triggers

An Order can also carry an **interest trigger**: exit when the position's carry has been negative on
average over a window you choose. This is aimed at strategies, where the point of the position is
the spread between what the lending position earns and what the borrowing position costs.

```
A user lends $1,000 USDC earning 5% and borrows $900 PYUSD costing 3%, keeping the 2% spread.
 * If the USDC lend rate falls or the PYUSD borrow rate climbs, the spread can flip negative
   and the position bleeds every day it stays open.
 * An interest trigger closes it for them.
```

Two things make this more than "exit when the spread goes negative".

**A blip is not a signal.** Rates are measured as the growth of each bank's share value across a
window you choose (`window_seconds`, 6 to 48 hours, 24 hours by default). That growth is the average
rate actually realized over the window. A brief move counts only for the interest it actually
charged. The longer the window, the more it takes to move the average. A longer window is steadier;
a shorter one reacts sooner.

**Leaving costs money.** Losing 1% a year does not justify paying 1% slippage today to escape. You
set `exit_budget_seconds` (14 days by default). A Keeper may only execute when the unwind costs less
than what the position would lose to interest over that span. It is a spending limit priced in days
of loss, not a delay: nothing waits for it. A Keeper who finds a route with no slippage can exit the
moment carry turns. On an expensive route they must wait for the rate to worsen or find a better
route. Your `max_slippage` still caps the exit regardless.

`min_negative_apr` optionally requires the loss to reach a given annual rate, measured against your
lending position, before the trigger fires at all. Left unset, any negative carry qualifies.

The lend side counts only what the bank pays its lenders. Yield a token earns through its own
price, such as a liquid staking token's staking yield or a PT accruing to par, is not measured.
Set `min_negative_apr` to that yield. With a 5% staking yield, a setting of 5% fires the trigger
once the loss measured here is deeper than what the token earns. Native staked collateral is the
exception: its pool value is part of the measurement.

These settings are yours to choose. Together they decide how much it takes to trigger an exit and
what one can cost. A longer `window_seconds` and a higher `min_negative_apr` ask for more before the
Order fires. `exit_budget_seconds` and `max_slippage` cap what a Keeper may spend.

The variable-borrow premium you pay counts toward the cost side, since it is a real charge that
pushes the spread negative.

### How the Measurement Stays Honest

Every bank keeps its own rolling history of where its share value stood. The protocol's ordinary
pricing activity writes it: borrows, withdrawals, liquidations, and a permissionless pulse anyone
can run. Readings are at least three hours apart and reach back at least 48 hours once the bank has
been live that long. Your Order records nothing of its own. When a Keeper tries to execute it, each
position's rate is read from its bank's history. The reading used is the one closest to your window
that is at least a window old.

Three things follow.

- **It works from the moment you place it.** If the banks already hold a window of history, the
  Order can execute right away. There is no priming step, and nothing for you or a Keeper to keep
  alive.
- **The history is the bank's, not the Order's.** It is shared by every Order on the bank. A Keeper
  cannot shorten your window, reset it, or pick a flattering starting point.
- **The measurement is exact.** It reads accrued share value, not a rate at an instant. Whatever the
  bank actually charged or paid over the window is what the Order sees.

If a bank has been quiet for longer than your window, the nearest older reading is used, so the
measured span can be longer than you asked for, never shorter.

An auto-rebalance does not move a balance an interest trigger was placed on. The bank your lending
position is measured in stays the one you chose. The balance is held this way until its Order tag is
cleared, with `SetKeeperCloseFlags` or by emptying the balance, including after the Order has
executed or been closed.

### Interest and Price Triggers Together

The interest trigger is independent of the Stop Loss / Take Profit threshold on the same Order, so
one Order can carry both. That matters for a leveraged staking loop: lend an LST and borrow SOL. A
depeg is a price problem, which a Stop Loss handles. A borrow rate climbing above the staking yield
is a carry problem, which this trigger handles with `min_negative_apr` set to that yield. Either
condition can execute the Order, and each is bound by its own cost rule.

Before the banks hold a full window of history, your Stop Loss still works normally.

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

## Borrow Orders

A **Borrow Order** borrows on your behalf while a bank's rate has been cheap. It can also repay that
borrow once the rate turns expensive. You name the bank, how much you want in total, and the rate
you are willing to pay. A Keeper fills the order whenever the rate the bank has actually charged
over your window sits under that level. The order is persistent. It fills a piece at a time, keeps
count of what is left, and stays open until it has borrowed everything you asked for or you remove
it. Give it a second, higher level and the same order closes the position once the rate has risen
over it. The repayment comes from the bank the borrowed funds were deposited into, or from
collateral the order sells when the funds went to your wallet. An order that deposits what it
borrows can also open and close on the spread between what the deposit earns and what the borrow
costs (see "Opening and Closing on a Spread").

Both levels are optional, and an order needs at least one:

- **An open level only.** The order borrows while the rate is low and leaves the borrow open for as
  long as you like.
- **Both levels.** The order borrows while the rate is low and repays once it is high, again and
  again.
- **A close level only.** The order never borrows. It takes over a borrow your account already has
  and repays it once the rate is high (see "An Order That Only Closes").

```
A user wants to short SOL, but only if the borrow costs under 4% a year.
 * They place a wallet borrow order on the SOL bank for 100 SOL, open-below 4%, and will sell
   the SOL as it arrives.
 * The SOL bank's rate has sat at 6% for days. Nothing happens.
 * Utilization drops and the rate holds at 3% for the user's window. A Keeper fills what fits.
 * If only 40 SOL fits under 4% before the rate would climb back over it, the Keeper fills 40 and
   the order stays open for the other 60.

A looper wants USDC leverage only while it is cheap.
 * They place an order on the USDC bank for 50,000 USDC, open-below 5%, close-above 12%, listing two
   other USDC banks (a reverse order).
 * The rate holds at 4% for a day: a Keeper borrows, and the USDC lands in whichever of the two
   pays more, earning.
 * A week later the other bank has been paying more: a Keeper moves the USDC there.
 * Weeks later the rate spikes and holds at 15%: a Keeper pulls the USDC back out of the bank it
   sits in and repays the borrow. The order stays, ready to open again when the rate falls.

A trader borrowed 5,000 USDC by hand against SOL, and wants out if the borrow gets expensive.
 * They place a wallet borrow order on the USDC bank with close-above 12% and no open level,
   naming their SOL bank as the collateral to sell and a max slippage of 1%.
 * The order takes over the 5,000 USDC borrow. No Keeper borrows more for it.
 * The rate spikes and holds at 15%: a Keeper sells SOL worth what it repays, plus at most 1%,
   and the borrow is gone. The rest of the SOL stays on the account.
```

This is aimed at strict shorts and basis trades that are sensitive to the borrow rate, and at
loopers who want to hold leverage only while it is cheap enough to be worth it.

Borrow orders open only on banks that charge no origination fee, the one-off fee some banks add to
your debt on every borrow. An order that opens and closes many times would pay it each time. You
cannot place an order with an open level on a bank that charges one. If a bank turns the fee on
after you placed your order, the order stops opening until the fee is back to zero. Closing still
works, and an order that only closes can be placed on such a bank.

### What Counts as the Rate

Your levels are compared against what the borrow costs you: the bank's rate plus your account's
variable borrow premium on that debt, when the bank charges one. The premium depends on the collateral you hold, so two users can see different costs on the same bank.

The bank's rate is measured over your window. The premium is not averaged. It is read as it stands
at the fill:

- An open counts the premium the finished position will pay. A fill's deposit is part of your
  collateral, so it is part of that premium.
- A close counts the premium your debt is being charged when the close starts.

```
The SOL bank has charged 3% over your window, and your collateral carries a 2% premium on SOL debt.
 * Your cost is 5%. An order with open-below 4% does not fill.
 * An order with open-below 6% fills, as far as the bank's rate plus 2% stays under 6%.
```

A level prices the order's own debt. If you hold other debt that pays a premium, a fill's deposit
joins the collateral behind that debt too. A fill whose deposit would raise the premium on another
debt is refused, whatever its size. A close takes the deposit back out, so those
premiums move back toward what the rest of your collateral pays.

### Partial Fills

Borrowing pushes a bank's rate up. A fill is only allowed if the rate it leaves behind is still
under your level. It must also take all that fits. A fill that leaves more than a granule (1% of the
order) of room under the level is refused. So is one smaller than a granule, unless that is all the
order had left. A Keeper therefore takes what fits, no more and no less. That is the whole
partial-fill mechanism; there is no separate "partial" mode. If the bank has plenty of room, one
fill takes everything. If it has a little, the order fills in pieces as room appears. A bank's
borrow limit, its liquidity, and the destination's deposit limit each count as "nothing more to
give". A fill they cap is still the full one.

A fill that deposits moves its own premium, because its deposit joins your collateral. The room
under your level is measured with that counted: the next granule is priced at the premium it would
bring. When the deposit carries a lower premium than the rest of your collateral, a larger fill
costs less per token, so a fill may only fit from some size up. It still has to take all that fits.

One thing the fill rule does not see is your collateral. A fill your account cannot carry is refused
by the health check. A smaller fill is not accepted in its place. Size `amount` to what your
collateral can support, or add collateral before the rate comes down. Or let the order size itself
(see "Filling to Your Health").

Consecutive fills are spaced by a `cooldown_seconds` you choose (1 hour by default). That keeps an
order from chasing the rate up in a burst of small fills. Opens and closes share the one cooldown,
which also keeps an order from flipping back and forth when the rate hovers around a level. Because
every fill has to be the full one and at least a granule, nobody can start your cooldown with a
token-sized fill.

### Filling to Your Health

Place an order with `fill_to_health` and the `amount` you give is ignored. A Keeper borrows as
much as your account's health can carry, as far as the order's triggers allow. At each fill the
program checks two things: the fill did not go past what your health can carry, and it left no
more than a granule of it unborrowed. The order stays open. As your collateral gains value, or you
add more, a later fill takes more.

Such an order does not borrow right up to your account's borrow limit. It stops a health buffer
short of it. The buffer is 10%, fixed by the protocol. A fill may go as far as both of these still
hold with all you owe counted 10% larger:

```
your account would pass the ordinary borrow check
your account could not be liquidated
```

All you owe is every debt on your account, in every bank, and not only what the order borrowed.
Your collateral is counted as it is, the deposit an order makes included. The first line is:

```
weighted collateral >= weighted debt * 1.10
```

Both sides are the values an ordinary borrow is checked on: every deposit and every debt on your
account, each at its bank's weight for new borrows. The second line is the same sum at the weights
and the live prices a liquidation uses. The borrow check is the stricter one in a calm market. It
reads an averaged price, though, so just after a fast drop the live price is the lower one, and
the second line is what stops the fill.

```
You hold 100 SOL at $10, counted at a weight of 1, so $1,000. You owe nothing. Your wallet borrow
order fills to your health, on a USDC bank that also counts at a weight of 1.
 * The rate is low. The most a fill may take is 1,000 / 1.10 = 909.09 USDC.
 * A Keeper fills 909.09. One atom more is refused.
 * SOL rises to $10.50. Your $1,050 carries 1,050 / 1.10 = 954.54, so a Keeper fills 45.45 more.
```

The buffer is there for what happens after a fill. With none, a fill would leave your account at
its borrow limit, the closest to liquidation a borrow can put it. A quick dip in your collateral
could then get part of your position liquidated. When the price came back, the order would borrow
up to the limit again, ready for the next dip. Each round costs you a liquidation fee. The buffer
keeps a small move from starting that:

```
The same account, just filled: 909.09 USDC of debt against $1,000 of SOL.
 * SOL dips 5% to $9.50. Your $950 still covers your debt, so nothing can be liquidated. Filled
   to the limit you would owe 1,000 against $950, and a liquidator could act.
 * The order does not fill at $9.50: 950 / 1.10 = 863.63 is less than you already owe.
 * SOL returns to $10. You are where the fill left you, with no room, so nothing fills.
```

In that example liquidation starts once SOL has fallen 9.09%, to 1 / 1.10 of its price, because
every weight is 1. Most banks count collateral for less when you borrow than when you are
liquidated, and that gap is distance on top of the buffer. The buffer only limits what the order
borrows. It repays nothing when your health falls, and a move larger than the buffer can still get
you liquidated. A reverse order's move between its listed banks is not held to the buffer either.
Like any auto-rebalance it only has to leave your account out of liquidation, so a move into a
bank that counts your deposit for less can use the buffer up.

A few things follow:

- A fill is judged as on any order. In place of an amount it is measured against a total: what
  the order holds after the fill, plus what your health can still carry. A fill your health stops
  must leave no more than a granule, 1% of that total, unborrowed.
- Every fill is at least a granule, also one the rate stops short. A Keeper cannot pass a few
  tokens off as your fill and start your cooldown. After its first fill the order opens again once
  your account can carry about 1% more, and not before.
- Debt you already owe takes its part of the buffer. With $300 owed in another bank, the $1,000
  of SOL above carries 909.09 - 300 = 609.09 USDC more. With $950 owed, more than 909.09, the
  order does not fill at all, though your account is still under its borrow limit.
- For an order that deposits, the deposit counts against the debt it backs. Borrowed USDC that
  counts at a weight of 1, deposited where it counts at 0.9, costs your health 1.10 - 0.90 = 0.20
  a token with the buffer on. $1,000 of collateral then carries 1,000 / 0.20 = 5,000 USDC of it.
- A fill to your health is judged on all your collateral. While the price of one of your
  collateral banks is stale, the fill is refused, and goes through once the price is refreshed.
- Each fill sets the order's amount to what it then holds. `UpdateBorrowOrder` turns
  `fill_to_health` on or off. Turned off, the order keeps that amount, unless the update gives
  another, which cannot be below what it holds. An order placed with `fill_to_health` has no
  amount until its first fill, so turning it off before then needs one.
- An order with no open level and no open spread never borrows, so it cannot fill to your health.
- A wallet fill still counts against the bank's and the group's outflow limits. A fill a limit
  stops short is not the full one, so the order waits until the limit has room for it.

### Where the Money Goes

You choose one of three kinds of order when you place it:

- **A borrow order** (`PlaceBorrowOrder`) deposits the funds into one bank you name, holding the
  same asset, and leaves them there. They are deposited in the same transaction, so they earn from
  the moment they arrive. Borrow USDC from one bank and lend it to another whose rate is higher,
  or use it as collateral for the next leg of a loop.
- **A wallet borrow order** (`PlaceWalletBorrowOrder`) sends the funds to your wallet. They land in
  your own token account for the asset (your associated token account, created for you if it does
  not exist yet). A Keeper cannot direct them anywhere else: a fill that tries is refused before it
  borrows. The order never reaches into your wallet again. If you give it a close level, it repays
  by selling collateral you name (see "Closing a Wallet Order").
- **A reverse borrow order** (`PlaceReverseBorrowOrder`) lists two to eight banks its deposit may
  sit in. You choose where fills deposit: the first bank you list. A fill deposits there whenever
  the order holds no deposit, and later fills join the same deposit, so the order keeps one balance
  however many times it fills. While the order holds a deposit, a Keeper moves it to whichever
  listed bank has come to pay more (see "A Reverse Order Moves Its Deposit"), and fills follow it
  there. Once a close has repaid everything the order borrowed, the next open deposits into the
  first listed bank again. So does the next open once your account holds nothing in the deposit's
  bank: you withdrew the deposit yourself, or a liquidation seized it. If the first listed bank
  cannot take the deposit (it is paused, or has no room), the order does not fill until you list
  another bank first with `UpdateBorrowOrder`.

The bank an order deposits into is its destination bank. It cannot be the bank you
borrowed from, since one balance cannot hold both sides of the same bank. A destination bank is a
native marginfi bank, or a Kamino, Drift or JupLend bank. The bank you borrow from is always a
native one.

### A Reverse Order Moves Its Deposit

Placing a reverse order also places an auto-rebalance order for the same asset, over the same
banks. An auto-rebalance order lets a Keeper move a deposit to whichever of the banks it lists pays
the most. A fill does not compare the banks. It deposits into the first one you list, and the
rebalance order moves the deposit on from there. The two orders belong together:

- The rebalance order moves only the reverse order's deposit, and only whole. It does nothing
  before the first fill, and nothing after a close has repaid the whole borrow, until the order
  opens again. Funds of your own in a listed bank stay where they are.
- A move follows the auto-rebalance rules. The bank it moves into must pay more than the bank it
  leaves by `min_improvement` (5% by default), now and over the rebalance window, and moves are
  spaced by `rebalance_cooldown_seconds` (24 hours by default). You set both when you place the
  reverse order and can change them later with `UpdateRebalanceOrder`.
- After a move the reverse order deposits into, and repays from, the bank the deposit moved to.
- You hold one rebalance order per asset. So you can place one reverse order per asset, and none
  while you already hold a rebalance order for that asset.
- The banks are the reverse order's to choose. `UpdateBorrowOrder` takes a new list of two to
  eight banks, which must keep the bank holding the deposit. Both lists change together.
- Cancelling or closing the reverse order closes the rebalance order with it. It cannot be closed
  on its own. Its `min_improvement` and cooldown stay yours to change.

```
A reverse order borrowed 50,000 USDC and deposited it into bank A, which paid 6%.
 * Bank B, also listed, has paid 13% over the last day and still pays over 11% with 50,000 more in.
 * 13% is more than 6% + 5%, so a Keeper moves the whole 50,000 from A to B.
 * The order now holds its deposit in B. Its next fill deposits into B. Its close repays from B.
```

### Closing Again

Give the order a `close_above_apr` higher than its open level and it gains a close side. A Keeper
may close once the rate the bank has realized over your window has risen over that level, and the
rate right now is still over it. The close of an order that deposits withdraws from the destination
bank and repays the borrow with it, in one transaction. A close must repay all the destination can
cover. That is the whole debt when the deposit covers it. Otherwise it is everything the deposit
holds or the destination bank can pay out at the time, to within a granule (all of it once less
than a granule is left). A close can only repay what the order holds, interest included: what its
own fills borrowed, or the borrow it took over. A Keeper can never take more out of the destination
bank than it pays. Whatever is repaid comes off the order's count in proportion. A fully closed
order is back to its original amount and opens again when the rate falls, if it has an open level.
If you repay some of the borrow yourself, a close still clears the rest and leaves the order empty.
A Kamino, Drift or JupLend bank pays out of the venue's own liquidity: what the venue holds less
what it has lent out. A close repays what that can cover. A venue also has withdrawal limits of its
own, which the close does not read. While one of those stops the withdrawal, the close does not go
through.

Setting the close level and the close spread to zero removes the close side. The order counts the
borrow it holds. Repaying some of that yourself does not shrink the count. Update or close the
order if you no longer want a Keeper closing the rest.

An auto-rebalance does not move the deposit of an order with one destination bank. A close
therefore finds it there. Once an order holds a borrow, its balance in the borrow bank is tagged,
and with it that deposit, or the collateral a wallet order sells. A tagged balance stays held
until its Order tag is cleared, with `SetKeeperCloseFlags` or by emptying the balance, including
after the order is gone. A reverse order's deposit carries no such tag: its own rebalance order
moves it, and the order follows.

### Closing a Wallet Order

A wallet order has no deposit to repay from, and it never takes funds back out of your wallet. Its
close sells collateral instead. With the close level you name one bank you hold a deposit in, the
collateral bank, and a `max_slippage`. A close then runs like this:

1. The Keeper withdraws some of that deposit.
2. The Keeper swaps it, in the same transaction or with funds of its own, and repays the borrow.
3. The program checks what the Keeper took against what it paid, at oracle prices:

```
worth of the collateral taken <= worth of the debt repaid * (1 + max_slippage)
```

The collateral is valued at the high end of its oracle price band and the debt at the low end, so
a doubtful price counts against the Keeper, never against you. The collateral bank is a native
marginfi bank, a staked collateral bank, or a Kamino, Drift or JupLend bank.

```
You hold 100 SOL, an order borrowed 5,000 USDC to your wallet, and max_slippage is 1%.
SOL is $150 and USDC is $1.
 * The rate holds over your close level. A Keeper repays the 5,000 USDC.
 * It may take SOL worth at most 5,000 * 1.01 = $5,050, which is 33.67 SOL.
 * One lamport more and the close is refused. You keep at least 66.33 SOL.
```

A close must repay all the collateral can cover, to within a granule, the same as any close. When
the deposit is worth less than the debt, that is the whole deposit sold at your max slippage:

```
Your collateral bank holds $1,000 and the order owes 1,200 USDC, with max_slippage 1%.
 * The whole deposit covers 1,000 / 1.01 = 990.09 USDC. A close repays at least that, less a
   granule, and the order keeps the rest of the debt with nothing left to sell.
```

A sale trades at oracle prices, so it is refused while either bank's price sits past its circuit
breaker. The collateral leaves the protocol, so the withdrawal counts against the collateral bank's
outflow limits like any withdrawal. A sale that would leave your account under its maintenance
health is refused.

Set `max_slippage` to what a swap of your size really costs, and pay the Keeper with the tip. Too
tight and no Keeper can close. Too loose and you give the difference away on every close. It also
invites a Keeper to bring a close about: someone who borrows enough from the bank to hold its rate
over your close level for your whole window makes the close due, and collects the slippage. That
costs them a window of interest, so it only pays when your order is large and its slippage loose.

```
A 1,000,000 USDC order with max_slippage 1%, on a swap that really costs 0.2%.
 * A close leaves the Keeper 0.8%, or $8,000.
 * Holding a $20M bank over a 12% close level for a day costs about $2,600 in interest.
 * With max_slippage 0.25% the same close leaves $500, and nobody pays $2,600 for it.
```

### An Order That Only Closes

An order with no open level and no open spread never borrows. When you place it, it takes over the
borrow your account already has in that bank, up to the `amount` you give, and that becomes what
it holds. From then on a Keeper only watches its close triggers.

- **A borrow order** takes over the debt and repays from a deposit you already hold in its bank.
- **A wallet order** takes over the debt and sells the collateral bank's deposit to repay it.
- **A reverse order** takes over the debt and the deposit in the first bank it lists that you hold
  one in. Its rebalance order moves that deposit from the start.

```
You owe 5,000 USDC and place an order on that bank with amount 3,000 and only a close level.
 * The order holds 3,000 of the debt. A close repays up to that, interest included.
 * The other 2,000 stays yours to manage.
Give an amount of 5,000 or more and it takes over all of it.
```

There has to be something to take over: a borrow in the bank, and for an order that deposits, a
deposit to repay from. Once a close has repaid everything, the order holds nothing and does nothing
more. Cancel it to get your rent back. A borrow you take after placing the order is not added to
it.

### Opening and Closing on a Spread

An order that deposits can also act on what the position earns. The spread is what the deposit
is paid, less what the borrow costs:

```
spread = supply rate of the bank the borrowed funds are deposited into
         - (borrow rate of the bank borrowed from + your variable borrow premium)
```

- `open_above_spread` opens the order while the spread is over it.
- `close_below_spread` closes the position once the spread has fallen under it.

Each is one more trigger beside the level on its side. The order opens when the borrow costs less
than `open_below_apr` or when the spread is over `open_above_spread`, whichever happens first. It
closes when the borrow costs more than `close_above_apr` or when the spread is under
`close_below_spread`, whichever happens first. Set a level, a spread, or both, on either side. An
order needs at least one trigger. Zero means "not set", and `close_below_spread` has to be under
`open_above_spread`. A wallet order makes no deposit, so it has no spread.

Like a level, a spread is judged twice. The rates both banks realized over your window have to
clear it, and so do the rates the fill leaves behind: borrowing raises the rate you pay and the
deposit lowers the rate you are paid, so a fill narrows its own spread. A fill takes all that fits
and no more, as with a level. A destination bank whose history does not yet reach back a window
has no realized rate, and the spread does not act until it does.

```
You borrow USDC from bank A and park it in bank B, with open_above_spread 2% and
close_below_spread 0.5%. Your premium on USDC debt is 1%.
 * A has charged 3% and B has paid 5%. The spread is 5% - (3% + 1%) = 1%. Nothing happens.
 * B comes to pay 8% and holds it for your window. The spread is 8% - 4% = 4%, over 2%.
   A Keeper fills as much as keeps the spread over 2% once the fill is in both banks.
 * Later A charges 7%. The spread is 8% - (7% + 1%) = 0%, under 0.5%. A Keeper closes.
```

An order can open on one kind of trigger and close on the other: a level to open and a spread to
close, or the other way round. Both could then be met at the same moment. An order never opens
while one of its close triggers is met. Both readings count, the rates realized over your window
and the rates the fill leaves behind. If either one is over `close_above_apr`, or leaves a spread
under `close_below_spread`, the open is refused. A fill that would push the rates into a close
trigger takes less instead: all that still fits, and no more.

```
You park USDC from bank A in bank B, with open_below_apr 5% and close_below_spread 1%. You pay
no premium.
 * A charges 3% and B pays 3.5%. The borrow costs less than 5%, but the spread is
   3.5% - 3% = 0.5%, under 1%. The order stays shut: a position opened here would meet its own
   close at once.
 * B comes to pay 6% and holds it for your window. The spread is 6% - 3% = 3%.
   A Keeper fills as much as leaves the spread at 1% or more once the fill is in both banks.
```

### What a Keeper Can and Cannot Do

While a fill is running, the Keeper holds borrow authority on your account (withdraw and repay
authority for a close). That authority is fenced in on every side:

- The only instructions allowed in the transaction are the fill's start and end and its two legs. An
  open's legs are a borrow from the order's bank and, for an order that deposits, a deposit into
  the destination bank. A close's legs are a withdraw from the destination bank, or from a wallet
  order's collateral bank, and a repay on the order's bank. A bank on Kamino, Drift or JupLend
  uses that venue's own deposit or withdraw instruction, and the venue's refresh instructions may
  run beside it. A close that sells collateral may also carry a swap on Jupiter, Titan or DFlow.
  Nothing else may.
- Every other balance on your account is proven untouched before the fill is accepted.
- An open is proven to have left the rate under your level, or the spread over yours, with no more
  than a granule to spare, and to have left neither close trigger met. For an order that fills to
  your health, an open is proven to have stayed within all your health can carry under the health
  buffer, and, if it took less, to have left no more than a granule of it. A fill that deposits
  is proven to have deposited all it borrowed, counted in the asset's own units whatever units the
  venue keeps.
- A close's repayment is proven to cover what the destination or the collateral could pay and to
  stay within what the order owes. A withdrawal from the destination is proven to stay within what
  the Keeper paid. A sale of collateral is proven to stay within the worth of what the Keeper
  paid plus your `max_slippage`.

On a bank charging a variable borrow premium, the premium a repayment settles counts as paid.

Your account's health is checked once, over the finished position. For an order that deposits, the
deposit counts as collateral for the borrow that funded it. That is what lets a loop lever up in a
single fill. An order that fills to your health also has to leave the health buffer in place. A
close only shrinks the position, so it is held to the maintenance requirement rather than the
initial one.

A fill that moves funds from one marginfi bank to another of the same asset (an open that
deposits, and its close) does not count against either bank's outflow limits. Nothing leaves the
protocol, the same as with an auto-rebalance. A wallet open is a real outflow and counts like any
borrow, and so does the collateral a wallet order's close sells.

### Paying the Keeper

Placing an order charges the same flat SOL fee as any other order. Each successful open and close
also pays the Keeper the order's `keeper_tip`, in lamports, from your account's fee pool. That is
the pool auto-rebalance orders use; top it up with `TopUpRebalanceFeePool`. The tip scales with how
much of the order's amount the fill moved: a fill of half the order earns half the tip. For an
order that fills to your health, an open is measured against the most your health can carry: a
fill of half of it earns half the tip. A close is measured against what the order held after its
last fill. A pool that runs short pays what it has. A tip of zero is allowed, but an order that
pays nothing depends on someone running a Keeper for free. A reverse order's tip is also what a
Keeper earns for moving its whole deposit. That tip is held back and paid only if the move turns
out to have earned more, as for any auto-rebalance.

One residual risk is accepted, the same one auto-rebalance accepts. A Keeper who is also a lender in
the bank can lower its rate with a deposit just before the fill and withdraw it just after. The
window check confines that to banks which were genuinely cheap over your window. The damage is
bounded by your order's amount.

### The Rate Is the Bank's Own History

The rate the order watches is the same bank history that powers Interest Triggers. It reads how much
the bank's borrow index actually grew across your window (`window_seconds`, 6 hours to 48 hours, 24
hours by default), not a rate at an instant. A brief spike contributes only its own duration. An
hour at a punishing rate inside a day's window barely registers, while the same rate held all day is
exactly what the order sees. Nobody can reset or shorten that measurement, and there is nothing to
keep alive. Placing the order takes a reading of its own. The order can therefore fire one window
after placement at the latest, sooner on a bank that already has the history.

### Modifying, Cancelling and Closing

Because the order persists, it can be changed in place. `UpdateBorrowOrder` adjusts the amount,
either level, either spread, the window, the cooldown, the tip, or a wallet order's max slippage,
and turns filling to your health on or off. It also replaces the banks the order names: pass the
new ones with the update.

- A borrow order names one bank. It can take another while it holds no deposit there, for example
  when its bank stops taking deposits before the order has filled.
- A reverse order names two to eight. The new list must keep the bank holding the deposit.
- A wallet order names its collateral bank, which must be a bank you hold a deposit in.

Two rules apply to any update: the new amount cannot be below what the order already holds, and
every value has to stay inside the ranges above.

There are two ways to remove an order, and both return your rent:

- `CancelBorrowOrder` removes an order that holds no borrow: one that has not filled yet, or whose
  borrow has been repaid in full.
- `CloseBorrowOrder` removes an order whatever it holds. Your account keeps everything as it is:
  the borrow, your collateral, and the deposit in the bank it sits in. Nothing repays the borrow
  for you afterwards, and nothing moves a reverse order's deposit any more.

Both remove a reverse order's rebalance order with it. The Order tags on the balances stay until
you clear them (see "Closing Again"). To stop new borrows but keep the close side working, do not
remove the order: update its amount down to what it already holds.

### Knowing When a Keeper Acted

Every open emits an event carrying how much was borrowed, how much remains, the rate that justified
the fill, the rate it left behind, and the premium counted on top of both. Every close emits how
much was repaid, the bank it was repaid from, what the order still holds, the rate that justified
it, and the premium counted on top. Front ends read these to tell you a Keeper opened or closed
part of your position, the same way a Trigger notifies you of an exit.

### What Is Not Here Yet

Turning a filled borrow into a Stop Loss or Take Profit is to come.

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
- `BorrowOrder` - a persistent borrow order for one (account, bank) pair: the amount, what
  has filled so far and the debt shares it holds, the open and close levels and spreads, the
  window, the cooldown, the keeper tip, whether it fills to the account's health, the banks it may
  deposit into, the one holding its deposit, a reverse order's rebalance order, and a wallet
  order's collateral bank and max slippage.
- `BorrowOrderRecord` - the borrow-order fill's ephemeral counterpart to `ExecuteOrderRecord`: opened
  at `StartBorrowOrderOpen` / `StartBorrowOrderClose`, closed at the matching end, never present
  between transactions.

## Instructions

- `PlaceOrder` (user) - Place a new Stop Loss, Take Profit, or Both type Order on a pair of balances
  the user currently holds.
- `PlaceInterestOrder` (user) - The same, carrying an `InterestTriggerConfig`. Takes the same
  accounts; the rates are read from the banks' own history, so the order is live from placement.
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
- `PlaceBorrowOrder` (user) - Place a borrow order on a bank that deposits what it borrows into
  the one same-mint bank passed as a remaining account, with a keeper tip. Charges the flat
  order-init fee and takes a rate reading of the bank. The open and close levels and the open and
  close spreads are all optional, and one trigger is required. With no open trigger it takes over
  the account's borrow in the bank, and the account must already hold a deposit in the bank it
  names. An order with an open trigger refuses a bank that charges an origination fee. With
  `fill_to_health` the amount is ignored, and opens borrow all the account's health admits, less
  the health buffer.
- `PlaceWalletBorrowOrder` (user) - The same, for an order that pays what it borrows to the
  wallet. It has no spreads. With a close level it takes the collateral bank as its one remaining
  account, and a max slippage.
- `PlaceReverseBorrowOrder` (user) - The same, for an order that lists two to eight same-mint banks,
  passed as remaining accounts, and deposits into the first of them. Also places the account's
  rebalance order for the asset over those banks, with its `min_improvement` and cooldown.
- `UpdateBorrowOrder` (user) - Change a live order's amount, levels, spreads, window, cooldown, tip
  or max slippage, and turn `fill_to_health` on or off. Remaining accounts, when passed, replace
  the banks the order names: its destination banks, or a wallet order's collateral bank. A
  reverse order passes its rebalance order, which takes the new tip and banks.
- `CancelBorrowOrder` (user) - Remove a borrow order that holds no borrow and reclaim rent. A
  reverse order passes its rebalance order, which closes with it.
- `CloseBorrowOrder` (user) - Remove a borrow order whatever it holds and reclaim rent. The
  account's balances stay as they are. Takes the same accounts as `CancelBorrowOrder`.
- `StartBorrowOrderOpen` (Keeper) - Begin an open. Refuses an order with no open trigger, and a
  bank that charges an origination fee. Checks the bank's realized rate against the open level
  unless the order has an open spread (`EndBorrowOrderOpen` adds the premium and judges the
  spread), then grants the Keeper borrow authority for the transaction. A fill that deposits
  names the bank it deposits into as `asset_bank`: the bank holding the order's deposit, or the
  first listed bank while the order holds none. Must be followed by the ordinary
  `LendingAccountBorrow`, and when it deposits by the destination's own deposit instruction
  (`LendingAccountDeposit`, `KaminoDeposit`, `DriftDeposit` or `JuplendDeposit`).
- `EndBorrowOrderOpen` (Keeper) - Must be last. Proves the rates the banks realized over the window
  clear the open level or the open spread, premium included, and meet no close trigger. Proves the
  borrow was at least a granule and left the rates clearing the same open trigger and no close
  trigger, with no more than a granule to spare, or exhausted the order, the bank's liquidity or a
  bank limit. The spare granule is priced at the premium it would bring. Also proves that an order
  with a destination bank deposited what was borrowed, that the deposit raised the premium on no
  other debt, that no other balance changed, and that the account is healthy over the finished
  position. For an order that fills to the account's health, proves the fill within all the
  account's health admits, and maximal against it: the most the order may hold with all the
  account owes a health buffer larger still passing initial and maintenance health. The bank it
  prices, its destination, leads the remaining accounts, ahead of the health accounts. Records
  the fill and pays the tip.
- `StartBorrowOrderClose` (Keeper) - Begin a close. Checks the bank's realized and current rates,
  each plus the premium the debt pays, against the close level, or the spread both leave against
  the close spread, and that the order holds debt. Then grants the Keeper withdraw and repay
  authority for the transaction. `asset_bank` is the bank the close withdraws from: the one
  holding the order's deposit, or a wallet order's collateral bank. Must be followed by that
  bank's own withdraw instruction and `LendingAccountRepay` on the order's bank. A wallet order's
  close passes the account's health accounts, which the price breaker reads, and may carry a
  Jupiter, Titan or DFlow swap.
- `EndBorrowOrderClose` (Keeper) - Must be last. Proves the repayment covered what the destination
  or the collateral held and could pay out (less a granule) and stayed within what the order
  owes. Proves that a withdrawal from the destination stayed within what was paid (premium settled
  included), or that a sale of collateral took no more than the worth of what was paid plus the
  order's max slippage, pricing the collateral high and the debt low. Also proves that no other
  balance changed and that the account meets maintenance health. A wallet order's close prices the
  collateral bank and then the borrow bank, ahead of the health accounts. Records the repayment
  and pays the tip.
