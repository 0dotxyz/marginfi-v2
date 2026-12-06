# Permissions and Roles Guide

## Glossary

- **MarginfiGroup** - The top-level account that contains all admin role assignments. Every bank
  and user account belongs to a group.
- **Authority** - The owner of a user's `MarginfiAccount`. This is the keypair that can deposit,
  withdraw, borrow, and repay on that account.
- **PDA** - Program Derived Address. Used for vault authorities and other system-controlled
  accounts. These are not human-controlled keys.
- **FeeState** - A global singleton account that stores protocol-level fee configuration and the
  global fee admin.

## Admin Roles

The `MarginfiGroup` account defines nine distinct group-level admin roles. Each role is a single
`Pubkey` that can be set to an address, including a multisig program. `admin` is the fast
operational authority; `governance_admin` is the slow, timelocked authority for changes that can
materially affect user funds. A legacy group has a zero `governance_admin` after its account is
resized, so slow-authority operations fail closed until `admin` bootstraps it once with the
`marginfi_group_set_governance_admin` instruction. After that, only
`governance_admin` can rotate the role. It cannot be set to the zero pubkey.

### Governance Admin (Slow / Timelocked)

The governance admin is the safety-critical authority and should be a timelocked Squads wallet.

**Can do:**
- Rotate `governance_admin` after the fast admin's one-time legacy bootstrap
- Create native, Kamino, Drift, Solend, and JupLend banks (and clone a bank on non-mainnet)
- Configure a bank's oracle, Scope feed, or fixed price
- Apply governance-class bank configuration: asset and liability weights, risk tier, asset tag,
  oracle age/confidence bounds, `TOKENLESS_REPAYMENTS_ALLOWED`, and `FREEZE_SETTINGS`
- Transition a bank from Paused, ReduceOnly, or ReduceOnlyWithBorrowingPower to Operational
- Set the stored `emode_admin` and `risk_admin`, and group-wide e-mode / same-asset e-mode
  leverage limits
- Perform all e-mode configuration, including same-asset registry initialization, eligibility,
  and cloning. The stored `emode_admin` does not independently authorize an instruction.
- Initialize, edit, and transition staked-collateral settings
- Operate a frozen user account for remediation or seizure, including withdrawals
- Remove a user account from the frozen state

**Cannot do:**
- Fast emergency actions such as freezing a user account, pausing/reducing a bank, or changing
  circuit-breaker settings, unless it also holds the fast `admin` role

### Admin (Group Admin)

The fast operational authority. This role is intentionally able to stop or constrain activity
quickly, but it cannot make the risk-sensitive changes listed under `governance_admin`.

**Can do:**
- Configure fast-admin bank settings: deposit/borrow/init-value limits, interest curves,
  permissionless bad-debt settlement, liquidation fees, and circuit breakers
- Configure bank/group rate limits and the deleverage withdrawal limit (also delegable to the
  limit admin)
- Make only risk-reducing bank-state transitions: Operational → Paused, ReduceOnly, or
  ReduceOnlyWithBorrowingPower; ReduceOnlyWithBorrowingPower → ReduceOnly; and any supported
  state → Paused
- Clear a tripped circuit breaker (also allowed for `risk_admin`)
- Set fast operational roles (`admin`, curve, limit, flow, emissions, and metadata delegates)
- Freeze individual user accounts
- Handle bankruptcy (in addition to `risk_admin`)
- Close banks (when `CLOSE_ENABLED` flag is set)
- Withdraw group or insurance fees and set a bank's permissionless fee-withdrawal destination
- Use the staging/localnet-only `super_admin_deposit` and `super_admin_withdraw` recovery tools;
  both instructions panic on mainnet
- Configure bank and group variable-borrow premiums

**Cannot do:**
- Set a bank to `KilledByBankruptcy` (only happens programmatically)
- Change global fee state (that's the `global_fee_admin`)
- Set `risk_admin` or `emode_admin`, change e-mode settings, create/configure bank oracle or
  fixed-price feeds, change governance-class bank risk parameters, enable tokenless repayments,
  freeze bank settings, restore a bank to Operational, or edit staked settings

### Risk Admin

Responsible for risk management operations.

**Can do:**
- Handle bankruptcy / settle bad debt (for banks without `PERMISSIONLESS_BAD_DEBT_SETTLEMENT`)
- Start forced deleverage (`StartLiquidation` with deleverage mode)
- Force tokenless repayment completion

The risk admin is the day-to-day risk operations role, handling bad debt and liquidation scenarios
that require manual intervention.

### Emode Admin

Retained configuration role; e-mode changes now require the slow `governance_admin`.

The role is retained in the group layout for compatibility, but no current instruction authorizes
it independently.

For more details see the [Emode Guide](../RISK_AND_LIQUIDATORS/EMODE_ADMIN.md).
  ### Delegate Flow Admin

  A scoped admin that posts the off-chain aggregated flow totals behind group rate limits and the deleverage withdraw limit. User transactions only emit flow events, so a worker batches them and writes the totals back to the group with this role.

  **Can do:**
  - Settle group rate limiter batches (via `update_group_rate_limiter`)
  - Settle deleverage withdraw batches (via `update_deleverage_withdrawals`)

  It cannot configure the limits themselves; that stays with `admin` or `delegate_limit_admin`. See [RATE_LIMITS_AND_DELEVERAGE_WITHDRAW_LIMITS.md](./RATE_LIMITS_AND_DELEVERAGE_WITHDRAW_LIMITS.md).
### Delegate Curve Admin

A scoped admin that can modify interest rate configuration, including both curve parameters and
fee parameters within the interest rate config.

**Can do:**
- Modify curve parameters (`zero_util_rate`, `hundred_util_rate`, `points`) on any bank
- Modify interest rate fee parameters (`insurance_ir_fee`, `insurance_fee_fixed_apr`,
  `protocol_ir_fee`, `protocol_fixed_fee_apr`, `protocol_origination_fee`)
- All via `ConfigureBankLiteCurve` (which takes `InterestRateConfigOpt`)

Note: any update through this path forces the bank to the seven-point curve type. Changes are
blocked if the bank has `FREEZE_SETTINGS` enabled.

This role allows interest rate management to be delegated to a separate party (e.g. a rate
committee) without giving them access to weights, oracle config, or other bank settings.

### Delegate Limit Admin

A scoped admin that can only modify capacity limits.

**Can do:**
- Modify `deposit_limit`, `borrow_limit`, and `total_asset_value_init_limit` on any bank
  (via `ConfigureBankLiteLimit`)

Note: if the bank has `FREEZE_SETTINGS` enabled, only `deposit_limit` and `borrow_limit` can be
changed. The `total_asset_value_init_limit` is treated as a frozen field because reducing it can
affect the value of existing deposited assets.

This is useful for dynamically managing bank capacity, for example adjusting limits based on
demand, without exposing other configuration.

### Delegate Emissions Admin

A scoped admin that names who sets a bank's emissions target APR.

**Can do:**
- Name the `emissions_target_funder` of any native bank, or clear it (via
  `lending_pool_set_emissions_target_funder`). Clearing it sets the bank's target APR to zero.

No instruction lets it set a target APR above zero, but it can name any key as funder, its own
included. Treat it as holding the funder's powers over every native bank in the group. See
[Emissions Target Funder](#emissions-target-funder).

### Metadata Admin

A scoped admin for bank metadata only.

**Can do:**
- Write and update metadata for any bank in the group (via `WriteBankMetadata`)

Metadata is informational only and does not affect the behavior of the protocol. This role allows
a separate party (e.g. a front-end team) to manage display names, descriptions, and similar data.

## Global Fee Admin

The `global_fee_admin` is separate from the group-level admin roles. It is stored on the `FeeState`
account (a global singleton).

**Can do:**
- Edit global fee parameters (program fee rates, origination fee shares, init fees)
- Change the global fee wallet
- Set or clear the dedicated pause delegate admin
- Panic-pause the entire protocol (with rate limiting: max 4 consecutive pauses, max 3 per day,
  each lasting 6 hours)

This role is intended for the protocol operator (e.g. the foundation) and controls protocol-level
economics and emergency pause functionality.

## Pause Delegate Admin

The `pause_delegate_admin` is stored on the global `FeeState` account and can be set or cleared by
the `global_fee_admin`.

**Can do:**
- Panic-pause the entire protocol

**Cannot do:**
- Edit fee parameters
- Change the global fee wallet
- Set or clear other admins
- Manually unpause before the pause auto-expires

## Emissions Target Funder

The `emissions_target_funder` is stored on each native `Bank` and named by the group's
`delegate_emissions_admin`. It is intended for the party that pays the bank's emissions target,
such as the token's issuer.

**Can do:**
- Set the bank's `emissions_target_apr`, from 0 to 1000% (via
  `lending_pool_set_emissions_target_apr`). Durable-nonce transactions are accepted.

**Cannot do:**
- Move the target's budget anywhere but to the bank's depositors. No instruction withdraws it.

The funder decides how fast the budget is paid, and it is paid on every deposit in the bank, the
funder's own included. A funder that holds most of a bank's deposits can raise the APR and collect
most of the budget, whoever funded it. For example, a bank holds 1,000,000 tokens and a budget of
100,000. A funder that deposits 9,000,000 and sets 1000% is paid 90% of that budget in under nine
hours. Anyone adding to a budget relies on the bank's funder, and on the group's
`delegate_emissions_admin`, which can replace the funder.

A new funder takes over the APR as it is set. A bank with no funder has no target: clearing the
funder sets the APR to zero, and targeted deposits are refused while it is zero. A budget left
unpaid stays in the bank until a funder sets an APR again.
See the [Emissions Guide](../USER/EMISSIONS.md).

## Protocol Panic-Pause

When the `global_fee_admin` or `pause_delegate_admin` invokes `panic_pause`, the protocol enters a
group-wide paused state. The pause auto-expires (see `PanicState::PAUSE_DURATION_SECONDS`) and is
rate-limited (max consecutive pauses per window, max per day) so it cannot be held indefinitely.

### Blocked while paused

All normal user flows are disabled:

- Deposit, Borrow, Withdraw, Repay (both native banks and integration banks — Kamino, Drift,
  Juplend, Solend)
- Order placement / order flows
- Account transfer
- Classic liquidation (`LendingAccountLiquidate`)
- Permissionless bank-fee collection
- Permissionless bad-debt settlement (`HandleBankruptcy` when called by a non-admin, even on banks
  with the `PERMISSIONLESS_BAD_DEBT_SETTLEMENT` flag)
- Bank configuration changes (`LendingPoolConfigureBank` and
  `LendingPoolConfigureBankGov`)
- Same-bank emissions deposits, emissions target APR changes and naming a bank's emissions target
  funder

### Permitted while paused (admin exceptions)

A narrow set of actions remain available so the admin/risk_admin can actually resolve the
incident the pause was called for:

- **Forced deleverage** — `risk_admin` can run the full deleverage flow (`StartLiquidation` in
  deleverage mode, plus the withdraw/repay instructions that execute while
  `ACCOUNT_IN_DELEVERAGE` is set). The pause checks on withdraw/repay (including integration
  withdrawals on Kamino, Drift, Juplend, Solend) are bypassed when the account carries this flag,
  so a deleverage can be completed end-to-end.
- **Handle bankruptcy by admin** — `admin` or `risk_admin` can call `HandleBankruptcy` while
  paused. This is needed because a forced deleverage often terminates in a bankruptcy, and
  blocking bankruptcy would leave the bank in a half-resolved state. Non-admin callers (even on
  banks with `PERMISSIONLESS_BAD_DEBT_SETTLEMENT`) remain blocked until the pause expires.
- **Unpause** — `global_fee_admin` can always end the pause early via `panic_unpause`, and anyone
  can permissionlessly clear an expired pause via `panic_unpause_permissionless`.

### Emergency-only instructions (mainnet-disabled)

Two instructions are compiled into the program but guarded to `panic!` if invoked on the mainnet
deployment, following the same pattern as `lending_pool_clone_bank`:

- `super_admin_deposit` — transfers tokens from the admin's account into a bank's liquidity
  vault and raises `asset_share_value`, crediting the gain proportionally to existing depositors.
  Intended for crediting recovered funds back to affected depositors after an incident.
- `super_admin_withdraw` — the inverse: pulls tokens from a bank's liquidity vault (to a
  hard-coded recovery wallet on live networks) and lowers `asset_share_value`. Additionally
  refuses to run if the resulting share value would drop to ≤ `0.8`, as a safety rail.

They live in source, not on a separate branch, so that they keep compiling against current types
in CI and remain ready to enable via a targeted deployment if a future incident genuinely
requires them. On mainnet they are inert. On staging/localnet they are available for reproducing
specific bank states during testing.

See the module-level doc comments on these instructions for the full rationale.

## User-Level Access

### Account Authority

Every `MarginfiAccount` has an `authority` field: the keypair that controls it.

**Can do:**
- Deposit into the account
- Withdraw from the account
- Borrow against the account
- Repay debts on the account
- Perform flash loans
- Transfer the account to a new authority
- Close the account

### Permissionless Operations

Some instructions can be called by anyone:

- **`LendingPoolCollectBankFees`** - Moves accrued fees from the liquidity vault to the appropriate
  fee vaults. Anyone can call this.
- **`LendingPoolWithdrawFeesPermissionless`** - Sends fees to the admin's pre-configured
  destination account, if one has been set.
- **`LendingAccountLiquidate`** (classic liquidation) - Any signer can liquidate an unhealthy
  account.
- **`StartLiquidation`** (receivership liquidation) - Any signer can initiate receivership
  liquidation of an unhealthy account.
- **`HandleBankruptcy`** - Only permissionless if the bank has the
  `PERMISSIONLESS_BAD_DEBT_SETTLEMENT` flag set.
- **`LendingPoolEmissionsDepositStreamed`** and **`LendingPoolEmissionsDepositTargeted`** - Anyone
  can deposit emissions in a native bank's own token: streamed over 1 to 30 days, or added to the
  budget of the bank's emissions target.
- **Interest accrual** - Happens automatically when any user interacts with a bank.

## Special Account States

### Frozen Accounts

The fast group admin can freeze any individual user account. When frozen:
- The account's authority is blocked from all operations.
- Only the slow `governance_admin` can operate on the account (e.g. to withdraw or rebalance).
- The account remains frozen until explicitly unfrozen by `governance_admin`; the fast `admin`
  cannot clear the state.

This is used for compliance, investigations, or protecting accounts in unusual situations.

### Receivership

When an account enters receivership liquidation:
- The designated `liquidation_receiver` gets temporary authority over the account.
- The original authority is temporarily locked out.
- Operations like withdraw become permissionless during receivership (anyone with
  `ALLOW_RECEIVERSHIP` authorization can act).

For more details see the [Receivership Liquidation Guide](../RISK_AND_LIQUIDATORS/RECEIVERSHIP_LIQUIDATION.md).

## Access Control Matrix

| Instruction | Required Role |
|-------------|---------------|
| Configure fast group roles | `admin` |
| Configure governance group roles, the fast admin, and e-mode limits | `governance_admin` |
| Bootstrap/rotate governance admin | `admin` only while zero; then `governance_admin` (`marginfi_group_set_governance_admin`) |
| Add bank (native, Kamino, Drift, Solend, JupLend) | `governance_admin` |
| Configure bank — fast fields | `admin` |
| Configure bank — governance fields / tokenless repayments / settings freeze / restore Operational | `governance_admin` |
| Configure bank oracle / Scope feed | `governance_admin` |
| Set fixed oracle price | `governance_admin` |
| Configure interest rate config | `admin` or `delegate_curve_admin` |
| Configure bank deposit/borrow/init limits | `admin` or `delegate_limit_admin` |
| Configure bank/group rate limits | `admin` or `delegate_limit_admin` |
| Configure deleverage withdraw daily limit | `admin` or `delegate_limit_admin` |
| Settle group rate limiter batches | `delegate_flow_admin` |
| Settle deleverage withdraw batches | `delegate_flow_admin` |
| Name a bank's emissions target funder | `delegate_emissions_admin` |
| Set a bank's emissions target APR | The bank's `emissions_target_funder` |
| Deposit same-bank emissions (streamed or targeted) | Anyone |
| Configure e-mode / same-asset e-mode | `governance_admin` |
| Configure variable-borrow premiums | `admin` |
| Clear a tripped circuit breaker | `admin` or `risk_admin` |
| Withdraw group fees / insurance; set fee destination | `admin` |
| Collect bank fees / withdraw preconfigured fees | Anyone |
| Write bank metadata | `metadata_admin` |
| Freeze account | `admin` |
| Unfreeze account | `governance_admin` |
| Operate a frozen account | `governance_admin` |
| Initialize/edit/transition staked settings | `governance_admin` |
| Handle bankruptcy | `risk_admin` or `admin` (or permissionless if flag set) |
| Start forced deleverage | `risk_admin` |
| Force tokenless repay complete | `risk_admin` |
| Edit global fee state | `global_fee_admin` |
| Set pause delegate admin | `global_fee_admin` |
| Panic-pause protocol | `global_fee_admin` or `pause_delegate_admin` |
| Unpause protocol (early) | `global_fee_admin` or `pause_delegate_admin` |
| Unpause protocol (after expiry) | Anyone |
| Forced deleverage during pause | `risk_admin` |
| Handle bankruptcy during pause | `admin` or `risk_admin` |
| `super_admin_deposit` / `super_admin_withdraw` | `admin` (staging/localnet only — panics on mainnet) |
| Collect bank fees | Anyone |
| Classic liquidation | Anyone (if account unhealthy) |
| Receivership liquidation | Anyone (if account unhealthy) |
| Deposit/Withdraw/Borrow/Repay | Account `authority` |

For the off-chain aggregation flow behind group rate limits and deleverage withdraw limits, see [RATE_LIMITS_AND_DELEVERAGE_WITHDRAW_LIMITS.md](./RATE_LIMITS_AND_DELEVERAGE_WITHDRAW_LIMITS.md).
