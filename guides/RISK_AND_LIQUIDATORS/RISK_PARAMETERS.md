# Risk Parameters Reference

Want a comprehensive understanding of all the risk parameters available and how they interact?
Read on. This guide complements the [Risk Introduction](GETTING_STARTED_RISK.md) with specific
parameter details.

## Glossary

- **I80F48** - A 128-bit fixed-point number used throughout the protocol for precise decimal math.
- **WrappedI80F48** - The serialized form of I80F48 stored on-chain.
- **Asset Weight** - A discount factor (0 to 1 for init, 0 to 2 for maint) applied to collateral
  value. Lower weight = less borrowing power.
- **Liability Weight** - A markup factor (>= 1) applied to borrow value. Higher weight = more
  collateral needed.

## Risk Weights

Every bank has four weight parameters:

| Parameter | Range | Purpose |
|-----------|-------|---------|
| `asset_weight_init` | 0 to 1 | Discounts collateral for new borrows |
| `asset_weight_maint` | 0 to 2 (must be >= init) | Discounts collateral for liquidation threshold |
| `liability_weight_init` | >= 1 | Marks up debt for new borrows |
| `liability_weight_maint` | >= 1 (must be <= init) | Marks up debt for liquidation threshold |

The gap between initial and maintenance weights creates the "health buffer" or "liquidation
buffer": the range where a position is not borrowable-against but also not yet liquidatable.

### How Weights Affect Health

```
Initial Health  = sum(asset_value * asset_weight_init)  - sum(debt_value * liability_weight_init)
Maint Health    = sum(asset_value * asset_weight_maint) - sum(debt_value * liability_weight_maint)
Equity          = sum(asset_value)                      - sum(debt_value)  [no weights]
```

- **Initial Health >= 0**: Required to open new borrows or withdraw collateral.
- **Maint Health < 0**: Account is eligible for liquidation.
- **Equity < $0.10**: Account is eligible for bankruptcy handling.

### Confidence Adjustments

The protocol also adjusts asset prices based on oracle confidence intervals:

- **Assets**: Valued using `price * (1 - confidence_adjustment)` (conservative lower bound)
- **Liabilities**: Valued using `price * (1 + confidence_adjustment)` (conservative upper bound)

This means volatile assets with wide confidence intervals will have less borrowing power, even with
the same weights. The `oracle_max_confidence` parameter sets the maximum tolerated confidence
width.

## Oracle Configuration

Each bank has an oracle configuration that controls how prices are sourced.

### Oracle Types

| Type | Value | Description |
|------|-------|-------------|
| `None` | 0 | No oracle (disabled) |
| `PythLegacy` | 1 | Deprecated, do not use |
| `SwitchboardV2` | 2 | Deprecated, do not use |
| `PythPushOracle` | 3 | Pyth pull/push oracle (recommended for standard assets) |
| `SwitchboardPull` | 4 | Switchboard pull oracle |
| `StakedWithPythPush` | 5 | For staked assets using Pyth |
| `KaminoPythPush` | 6 | For Kamino vault positions using Pyth |
| `KaminoSwitchboardPull` | 7 | For Kamino vault positions using Switchboard |
| `Fixed` | 8 | Admin-set fixed price (no oracle needed) |
| `DriftPythPull` | 9 | For Drift integration positions using Pyth |
| `DriftSwitchboardPull` | 10 | For Drift integration positions using Switchboard |
| `SolendPythPull` | 11 | For Solend integration positions using Pyth |
| `SolendSwitchboardPull` | 12 | For Solend integration positions using Switchboard |

### Oracle Parameters

- **`oracle_keys`**: Up to 5 oracle account pubkeys. For Pyth, this is the price feed account. For
  wrapped assets (Kamino, Drift, Solend), additional oracle keys may be needed for the underlying
  asset.
- **`oracle_max_age`**: Maximum age (in seconds) of an oracle price before it's considered stale.
  Minimum enforced value is 10 seconds. Stale prices will cause transactions to fail.
- **`oracle_max_confidence`**: Meaning depends on the oracle family.
  - Pyth: maximum allowed confidence interval width. If set to 0, defaults to 10% (0.10). If the
    oracle's confidence exceeds this threshold, the price is rejected.
  - Scope (including ScopeKamino/ScopeJuplend): these publish no usable
    confidence, so the value is a static band applied as the confidence interval
    (`price * oracle_max_confidence / u32::MAX`), capped at 5% of price. 0 disables it.

### Price Bias

For health calculations, the protocol applies a price bias:
- Assets use a **Low** bias (lower bound of confidence interval), reducing their value.
- Liabilities use a **High** bias (upper bound), increasing their value.

This ensures health calculations are conservative even when oracle prices are uncertain.

### Spot and EMA Spread

Pyth feeds publish a spot price and an EMA, a slower average of the spot price. Initial Health
uses the EMA and Maint Health uses the spot price. While the two are far apart, a borrow that
Initial Health allows at the EMA could be liquidatable at spot straight away. These actions fail
with `OracleMaxSpotEmaSpreadExceeded` to prevent that:

- **Borrow, withdraw and the end of a flashloan**, when the account has debt afterwards. They fail
  while any position counts for more in Initial Health than in Maint Health:
  - collateral, when spot × its Maintenance weight is below EMA × its Initial weight
  - debt, when spot × its Maintenance weight is above EMA × its Initial weight

  Both sides move each price by its confidence band the way the risk engine does (price minus
  2.12 times the confidence for collateral, plus for debt, capped at 5% of the price). Unlike a
  Maint Health read, the check does not reject a spot confidence past the bank's
  `oracle_max_confidence`: it takes it at the full 5% band, the most pessimistic value any valid
  Maint Health read could give, so the check is at least as strict. Initial Health has never
  required a valid spot price, so a borrow can still go through while a Maint Health read of the
  same position would fail. Weights include e-mode,
  same-asset e-mode and the `total_asset_value_init_limit` discount. The gap must also be past a
  floor, on the side that values the position worse, so banks whose two weights are equal or
  nearly equal don't fail on every small move. Either is enough:
  - the raw prices are more than 1% of the EMA apart (`SPOT_EMA_SPREAD_FLOOR_BPS`)
  - the confidence-adjusted prices are more than 3% of the EMA apart
    (`SPOT_EMA_ADJUSTED_SPREAD_FLOOR_BPS`). This catches a spot confidence much wider than the
    EMA's, which Pyth's averaged EMA confidence lags behind, while ignoring routine widening.

  Within both floors a position can still count for slightly more in Initial Health than in Maint
  Health, by up to about 3% of its price. For example, collateral with weights 0.95 and 0.97 and
  spot equal to its EMA, whose spot confidence adjusts it by 2.968% while the EMA's adjusts it by
  nothing, passes the check while Maint Health counts it below its Initial Health value. That is
  accepted in exchange for liveness: it costs the user a liquidation premium, not the protocol
  bad debt.
- **Rebalance** checks Maint Health at spot. It fails while collateral spot is more than 5% above
  its EMA, or debt spot is more than 5% below its EMA (`MAX_SPOT_EMA_SPREAD_BPS`). A keeper only
  earns the rebalance tip, so this fixed limit is enough.
- **Order execution** limits what the executor gains beyond EMA values to the order's own
  tolerance. See [Orders](../USER/ORDERS.md).

For example, take collateral with weights 0.8 (Initial) and 0.9 (Maintenance) and an EMA of $100,
with no confidence. Initial Health counts it at $80, and Maint Health counts it at less than that
once spot falls below $88.89 (8/9 of the EMA). An account with debt that holds it cannot borrow or
withdraw while spot is under $88.89. Debt with weights 1.25 and 1.1 blocks the account once its
spot rises above $113.64. At its limit, an account borrowed up to its Initial Health has Maint
Health at spot no lower than its Initial Health at the EMA.

Each position is checked on its own, so one position past its limit blocks borrows and withdraws
for the whole account, even when other collateral would cover the debt. This includes hedged
positions on the same feed, such as LST collateral against SOL debt.

Repaying and depositing still work. An account with no debt can still withdraw and be rebalanced.
Collateral that Initial Health counts as zero is not checked: zero Initial weight, Paused or
ReduceOnly banks, Isolated banks, and stale oracles that Initial Health skips. Banks on other
oracles have a single price and are not affected.

Liquidation intentionally uses spot and does not run this check. During a genuine price move the
EMA lags, and liquidations must still proceed at spot to clear risk before it becomes bad debt.
Receivership liquidation and deleverage do not run it, and `lending_account_liquidate` skips it
for the liquidator's account. A liquidator left with debt is checked on a later borrow or withdraw.

Liquidators with cash in hand operate independently of the spread. Liquidators that depend on a
flashloan are subject to it: the end of the flashloan runs the check on the liquidator's own
account if it still has debt then, and fails while any of its positions is past its limit,
including collateral just seized. Repay all flashloaned debt before the flashloan ends, or
liquidate from an account that holds no other debt.

`lending_account_pulse_health` does not fail on this check. It sets `SPOT_EMA_SPREAD_EXCEEDED` (512)
in the health cache flags when any position is past its limit, for an account with or without
debt. While that flag is set, a borrow, or a withdraw or the end of a flashloan that leaves the
account with debt, fails even when Initial Health is positive.

## Risk Tiers

| Tier | Value | Effect |
|------|-------|--------|
| `Collateral` | 0 | Normal asset. Can be borrowed alongside other assets. |
| `Isolated` | 1 | Can only be borrowed in isolation. If an account borrows an isolated asset, it cannot have any other borrow positions. |

Isolated tier is used for higher-risk assets where cross-collateralization would be dangerous.
Isolated assets **must** have asset weights of 0 (both init and maint), meaning they contribute
no collateral value. They can be deposited but provide no borrowing power. Borrowing an isolated
asset requires dedicating the entire account to that single borrow (no other borrow positions
allowed). Emode may override isolated asset weights in the future, but this is not yet implemented.

## Capacity Limits

| Parameter | Description |
|-----------|-------------|
| `deposit_limit` | Maximum total deposits in native token units |
| `borrow_limit` | Maximum total borrows in native token units |
| `total_asset_value_init_limit` | Maximum USD value (in init-weight terms) of deposits across all accounts. This is an "oracle attack" mitigation: even if an oracle is manipulated to show a very high price, the total collateral value from this bank is capped. Set to 0 to disable. |

These limits are enforced at deposit/borrow time. Existing positions that exceed limits (due to
price movements) are not affected.

## Asset Tags

Banks can be tagged to identify their asset category. This is primarily used by the staked
collateral system and integration modules:

| Tag | Value | Meaning |
|-----|-------|---------|
| `ASSET_TAG_DEFAULT` | 0 | Standard asset |
| `ASSET_TAG_SOL` | 1 | SOL or native stake |
| `ASSET_TAG_STAKED` | 2 | Staked collateral (e.g. LSTs via staked settings) |
| `ASSET_TAG_KAMINO` | 3 | Kamino vault position |
| `ASSET_TAG_DRIFT` | 4 | Drift protocol position |
| `ASSET_TAG_SOLEND` | 5 | Solend protocol position |
| `ASSET_TAG_JUPLEND` | 6 | JupLend protocol position |

## Liquidation Parameters

The protocol has two liquidation mechanisms, each with their own fee structure:

### Classic Liquidation

- **Liquidator fee**: liquidator's profit, configured per bank via
  `BankConfig.liquidation_liquidator_fee_bps` (default 2.5% when unset)
- **Insurance fee**: goes to the bank's insurance fund, configured per bank via
  `BankConfig.liquidation_insurance_fee_bps` (default 2.5% when unset)
- Total discount to the liquidatee: liquidator fee + insurance fee (~5% at the defaults)

Both fees are read from the **liability bank** being repaid, expressed in basis points, and each is
capped at `MAX_LIQUIDATION_FEE_BPS` (50%). A stored value of `0` falls back to
`DEFAULT_LIQUIDATION_FEE_BPS` (250 bps = 2.5%), so banks created before these were configurable keep
the historical 2.5% / 2.5% behavior with no migration.

The liquidator chooses an asset to seize and a liability to repay. The exchange rate is the oracle
price adjusted by these fees. A liquidation cannot make an account healthy; the liquidator can only
bring maintenance health up to zero.

### Receivership Liquidation

- **Max fee**: Configurable via `FeeState.liquidation_max_fee` (historically ~10%)
- **Flat SOL fee**: A small SOL fee charged per liquidation

The receiver gets temporary control of the account and can withdraw collateral / repay debts. The
protocol enforces that the receiver does not extract more than the max fee as profit.

## Key Constants

| Constant | Value | Description |
|----------|-------|-------------|
| `BankConfig.liquidation_liquidator_fee_bps` | per-bank, bps | Classic liquidation: liquidator's share on the liability bank (0 ⇒ default) |
| `BankConfig.liquidation_insurance_fee_bps` | per-bank, bps | Classic liquidation: insurance fund's share on the liability bank (0 ⇒ default) |
| `DEFAULT_LIQUIDATION_FEE_BPS` | 250 (2.5%) | Fallback for either fee when its bank value is `0` |
| `MAX_LIQUIDATION_FEE_BPS` | 5000 (50%) | Per-fee cap enforced in `BankConfig::validate` |
| `BANKRUPT_THRESHOLD` | $0.10 | Equity below this triggers bankruptcy |
| `EMPTY_BALANCE_THRESHOLD` | 1 (native unit) | Balances below this are considered empty |
| `ZERO_AMOUNT_THRESHOLD` | 0.0001 | Amounts below this are treated as zero |
| `CONF_INTERVAL_MULTIPLE` | 2.12 | Multiplier for oracle confidence intervals |
| `MAX_CONF_INTERVAL` | 5% | Default maximum confidence interval |
| `SPOT_EMA_SPREAD_FLOOR_BPS` | 100 (1%) | Smallest gap between a Pyth spot price and its EMA at which a borrow, withdraw or the end of a flashloan fails on a position past its weights |
| `SPOT_EMA_ADJUSTED_SPREAD_FLOOR_BPS` | 300 (3%) | As `SPOT_EMA_SPREAD_FLOOR_BPS`, for the gap between the confidence-adjusted prices; either floor is enough |
| `MAX_SPOT_EMA_SPREAD_BPS` | 500 (5%) | Largest gap between a Pyth spot price and its EMA that a rebalance of an account with debt accepts |
| `MAX_PYTH_ORACLE_AGE` | 60s | Maximum Pyth oracle age |
| `ORACLE_MIN_AGE` | 10s | Minimum allowed `oracle_max_age` setting |

## Emode Parameters

Emode (Efficiency Mode) allows overriding asset weights for specific borrowing pairs. See the
[Emode Guide](EMODE_ADMIN.md) for configuration details.

Group-level emode limits:
- **`emode_max_init_leverage`**: Maximum initial leverage allowed via emode (default: 15x)
- **`emode_max_maint_leverage`**: Maximum maintenance leverage allowed via emode (default: 20x,
  must be > init)

These prevent emode configurations from creating excessively leveraged positions.
