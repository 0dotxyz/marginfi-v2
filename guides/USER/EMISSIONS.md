# Emissions/Incentives

Want to learn more about how emissions and incentives work? Read on!

## Summary

Some banks, including banks from other venues, might offer a token incentive to depositors, or even
to borrowers. We call a set of incentives over time a "Campaign".

For example, a Campaign might distribute 7 tokens of A to lenders per week (one per day). Each
lender's share is determined on a pro-rata basis in real time. If there are two lenders, each
depositing the same amount, then each will be 3.5 tokens per week.

Now let's say there are two users, the first one has \$1 in deposits. User 2 deposits \$1 on
Thursday, and \$5 more on Saturday. This means User 1 and 2 both get 0.5 tokens/day on Thursday and
Friday. On Saturday and beyond, User 1 gets $1/(1+6)= 0.143$ tokens, and User 2 gets $6/(1+6)=0.857$
tokens/day.

Emissions/incentives are delivered by airdrop to the Account's authority, typically on Wednesday, in
no particular order. In the above example, User 1 would get $0.5 + 0.5 * 0.143 * 5 = 1.715$ tokens
and User 2 would get $0.5 + 0.5 + 0.857 * 5 = 5.285$ tokens

## Paired Emissions

In some Campaigns, users must BOTH lend a particular asset AND borrow a particular asset. A common
campaign is to lend some LST and borrow SOL. An Account only earns an airdrop if they perform both
tasks. For example, if the Campaign is to lend LST_A and borrow SOL, and a user is lending \$70 in A
and borrowing \$50 in SOL, they will earn rewards on \$50, i.e. min(lending_lst_a, borrowing_sol).

## Changing Emissions Destination

Want your emissions delivered somewhere specific? Set up an `emissions_destination_account` with
`marginfi_account_update_emissions_destination_account`.

This is highly recommended for PDA account authorities.

## Emissions Paid Through The Bank

Emissions in a bank's own token can also be paid on-chain, with no airdrop. The tokens are deposited
into the bank's liquidity vault and raise the value of every lender's deposit, the way interest
does. Lenders claim nothing: the tokens are part of what they withdraw.

Anyone can make such a deposit into a native bank, in one of three ways:

- **At once** (`lending_pool_emissions_deposit`): the whole amount is shared pro-rata by the
  lenders in the bank at that moment.
- **Streamed** (`lending_pool_emissions_deposit_streamed`): the amount is paid evenly over a period
  the depositor picks, from 1 to 30 days. Each second's part is shared pro-rata by the lenders in
  the bank during that second. A deposit into a running stream joins it: the time left becomes the
  average of the stream's time left and the deposit's period, weighted by their amounts.
- **At a target APR** (`lending_pool_emissions_deposit_targeted`): the amount joins a budget that
  pays every lender a set yearly rate on their deposit until it runs out.

### Target APR

A target suits a token whose backing earns yield off-chain: the issuer can pay that yield to the
token's lenders at a steady rate. The rate is set by the bank's emissions target funder, a key the
group's emissions admin names for that bank, typically the issuer. Only the funder sets the rate.
Anyone can add to the budget, and a deposit never changes the rate.

For example, a bank holds 1,000,000 tokens and its funder sets a 5% target. Lenders earn 5% a year
on top of the lending rate, and the budget pays out about 137 tokens a day. If deposits double,
lenders still earn 5%, and the budget pays out twice as fast.

When the budget runs out the payments stop. The rate stays set, so the next deposit resumes them.
The budget cannot be withdrawn.

The funder decides how fast the budget is paid, and it is paid on every deposit in the bank, the
funder's own included. A funder that holds most of a bank's deposits can raise the rate and collect
most of the budget. Add to a target's budget only if you trust its funder and the group's emissions
admin, which can replace the funder. If the admin clears the funder, the rate goes to zero and what
is left of the budget stays in the bank until a new funder sets a rate.

### How Orders Read These Emissions

Interest triggers and rebalance orders measure a bank's yield from the growth of its share value
over a window. Streamed and targeted emissions are part of that growth and count as they are paid.
Emissions paid at once are left out: one payment says nothing about the rate ahead. A bank that
pays lenders only through at-once deposits reads as paying its lending rate alone, so an issuer
that wants its yield to count should stream it or pay it at a target.

A rebalance order also prices each bank it could move into, by what the bank is paying at that
moment:

- A stream counts at its pace and a target at its rate.
- Neither counts for more than what is left of it would pay over one day. A stream in its last
  hours, or a budget that is nearly spent, counts for less.
- Emissions that are paused (see Limits) count for nothing until the bank pays them again.

### Limits

- No emissions deposit is accepted while a bank holds under 2^20 shares (about one token for a
  6-decimal mint), and streamed and targeted emissions are paused while it does.
- Emissions cannot lift a bank's share value to 1000 or more. A deposit that would is refused, and
  streamed and targeted emissions are paused while paying them all would cross that line.
- Streamed and targeted emissions do not accrue while a bank's circuit breaker has it halted.
- A target set to a rate of zero pays nothing and keeps its budget.
- A bank cannot be closed while it holds streamed or targeted emissions that are not yet paid.
  They are paid only to lenders, so the bank must hold deposits until they are: a stream for the
  time it has left, and a target for as long as its budget lasts at a rate above zero.
- Mints with a transfer fee or an active transfer hook are not supported.


## FAQ

<details>
<summary> I didn't get any tokens, what's up?</summary>

We set a minimum threshold to get a drop in a given week, typically the value is just a little above
what it costs us to open an ATA (typically less than a dollar). If the airdrop you earned in a given
week is below that threshold, you might not get anything, though what you did earn will be
accumulated into the following week, where it will be dropped if you meet the threshold.

At the end of campaign, we typically do one final drop of any accumulated dust amounts, within
reason (don't try to spam accounts to get the ATA rent, it won't work!)

Contact support if you think you should have gotten a drop and didn't!
</details>

<details>
<summary> Do emissions always come in the same token as the Bank?</summary>

No, airdropped emissions could be in any asset, or even several! Emissions paid through the bank
are always in the bank's own token.
</details>


<details>
<summary> Is there a set time emissions are dropped on Wednesday?</summary>

No, we vary the time slightly each week to avoid gamesmanship. It's usually during ET business
hours.
</details>

<details>
<summary> Can I earn multiple incentives at the same time?</summary>

Sure! If there is a paired incentive to lend LST_A or LST_B and borrow SOL, you can even count the
same SOL borrow towards both campaigns! For example, if you lend \$50 LST_A, and \$70 LST_B, then
borrow \$60 SOL, you would earn \$50 towards the LST_A Campaign and \$60 towards the LST_B Campaign.
</details>
