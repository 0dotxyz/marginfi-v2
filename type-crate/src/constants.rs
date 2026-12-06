use fixed::types::I80F48;
use fixed_macro::types::I80F48;

pub const LIQUIDITY_VAULT_AUTHORITY_SEED: &str = "liquidity_vault_auth";
pub const INSURANCE_VAULT_AUTHORITY_SEED: &str = "insurance_vault_auth";
pub const FEE_VAULT_AUTHORITY_SEED: &str = "fee_vault_auth";

pub const LIQUIDITY_VAULT_SEED: &str = "liquidity_vault";
pub const INSURANCE_VAULT_SEED: &str = "insurance_vault";
pub const FEE_VAULT_SEED: &str = "fee_vault";
pub const DRIFT_USER_SEED: &str = "user";
pub const DRIFT_USER_STATS_SEED: &str = "user_stats";
pub const SOLEND_OBLIGATION_SEED: &str = "solend_obligation";
pub const JUPLEND_F_TOKEN_VAULT_SEED: &str = "f_token_vault";

pub const FEE_STATE_SEED: &str = "feestate";
pub const STAKED_SETTINGS_SEED: &str = "staked_settings";
pub const SAME_ASSET_EMODE_REGISTRY_SEED: &str = "same_asset_emode_registry";

pub const EMISSIONS_TOKEN_ACCOUNT_SEED: &str = "emissions_token_account_seed";

pub const LIQUIDATION_RECORD_SEED: &str = "liq_record";
pub const MARGINFI_ACCOUNT_SEED: &str = "marginfi_account";
pub const ORDER_SEED: &str = "order";
pub const EXECUTE_ORDER_SEED: &str = "execute_order";
pub const REBALANCE_ORDER_SEED: &str = "rebalance_order";
pub const REBALANCE_RECORD_SEED: &str = "rebalance_record";
pub const REBALANCE_FEE_POOL_SEED: &str = "rebalance_fee_pool";
pub const BORROW_ORDER_SEED: &str = "borrow_order";
pub const BORROW_ORDER_RECORD_SEED: &str = "borrow_order_record";

pub const METADATA_SEED: &str = "metadata";

/// Default liquidation fee as an I80F48 fraction (2.5%), used when a bank's
/// `liquidation_liquidator_fee` / `liquidation_insurance_fee` is 0. Matches the historical
/// hardcoded values.
pub const DEFAULT_LIQUIDATION_FEE: I80F48 = I80F48!(0.025);

/// Maximum per-fee liquidation fee an admin may configure, encoded like the fields it caps
/// (`u32_to_centi`, `u32::MAX` = 100%). Caps each of the two fees at ~50% so their sum stays below
/// 100% — otherwise the liquidatee's collateral credit (`final_discount`) would go negative.
pub const MAX_LIQUIDATION_FEE_U32: u32 = u32::MAX / 2;

pub const SECONDS_PER_YEAR: I80F48 = I80F48!(31_536_000);
pub const DAILY_RESET_INTERVAL: i64 = 24 * 60 * 60; // 24 hours
pub const HOURLY_RESET_DURATION: u64 = 60 * 60; // 1 hour in seconds

/// Due to real-world constraints, oracles using an age less than this value are typically too
/// unreliable, and we want to restrict pools from picking an oracle that is effectively unusable
/// Switchboard oracles are cranked on demand, so we can use a lower value (10 seconds)
pub const ORACLE_MIN_AGE: u16 = 10;
pub const MAX_PYTH_ORACLE_AGE: u64 = 60;
/// Number of active tags currently supported for orders.
pub const ORDER_ACTIVE_TAGS: usize = 2;
/// Compile-time guard to ensure ORDER_ACTIVE_TAGS stays 2 as assumed
/// in several places in the code for simplicity.
/// It can be removed when orders are extended to allow more balances.
const _: () = assert!(ORDER_ACTIVE_TAGS == 2);
/// Padding length (in bytes) to preserve `Order` layout when more balances are added.
pub const ORDER_TAG_PADDING: usize = 32;

/// Range that contains 95% price data distribution
///
/// https://docs.pyth.network/price-feeds/best-practices#confidence-intervals
pub const CONF_INTERVAL_MULTIPLE: I80F48 = I80F48!(2.12);
/// Maximum confidence interval allowed
pub const MAX_CONF_INTERVAL: I80F48 = I80F48!(0.05);

pub const U32_MAX: I80F48 = I80F48!(4_294_967_295);
pub const U32_MAX_DIV_10: I80F48 = I80F48!(429_496_730);

pub const USDC_EXPONENT: i32 = 6;

pub const MAX_ORACLE_KEYS: usize = 5;

/// Any balance below 1 SPL token unit is treated as empty.
/// This is to account for any artifacts resulting from binary fraction arithmetic.
pub const EMPTY_BALANCE_THRESHOLD: I80F48 = I80F48!(1);

/// Any account with assets below this threshold is considered bankrupt.
/// The account also needs to have more liabilities than assets.
///
/// This is USD denominated, so 0.001 = $0.1
pub const BANKRUPT_THRESHOLD: I80F48 = I80F48!(0.1);

/// Comparison threshold used to account for arithmetic artifacts on balances
pub const ZERO_AMOUNT_THRESHOLD: I80F48 = I80F48!(0.0001);

/// Tolerance per declared move by which an auto-rebalance may reduce the position's underlying-token
/// count, in raw native units, scaled at use by the venue exchange multiplier. A same-mint move has
/// no swap cost, so this covers only the rounding of a venue withdraw/deposit round trip.
pub const REBALANCE_CONSERVATION_DUST_ATOMS: I80F48 = I80F48!(3);

/// Default minimum APR improvement (dst - src) an order requires to rebalance, used when the user
/// does not set one. I80F48, 1.0 == 100%.
pub const REBALANCE_DEFAULT_MIN_IMPROVEMENT: I80F48 = I80F48!(0.05);

/// Default seconds between executions, used when the user does not set a cooldown (24 hours).
pub const REBALANCE_DEFAULT_COOLDOWN_SECONDS: u64 = 86_400;

/// Delay before a rebalance keeper tip can be settled, derived per order as
/// `cooldown_seconds.clamp(MIN, MAX)`. The tip is not paid at `end_rebalance`; a later
/// `settle_rebalance_tip` pays it only if the destinations actually out-yielded the sources over
/// this window (realized yield, from each bank's share value times venue multiplier), so a purely
/// transient cross-transaction (bundle) spike earns nothing. Tracking the cooldown means the record is
/// settleable by the time the cooldown allows the next rebalance, so a pending settlement never
/// blocks re-rebalancing for any `cooldown >= MIN`. `MIN` keeps the window well above a single-slot
/// spike; `MAX` bounds how long a keeper waits for the tip on long-cooldown orders.
pub const REBALANCE_SETTLE_DELAY_MIN_SECONDS: u64 = 600; // 10 minutes
pub const REBALANCE_SETTLE_DELAY_MAX_SECONDS: u64 = 3_600; // 1 hour

/// Default span an interest-trigger order measures its realized rates over.
pub const INTEREST_DEFAULT_WINDOW_SECONDS: u32 = 86_400; // 24 hours

/// Shortest span an order measures its realized rates over. A rate pushed up for less than the span
/// counts only for the yield it paid in that time.
pub const INTEREST_MIN_WINDOW_SECONDS: u32 = 21_600; // 6 hours

/// Longest span an order measures its realized rates over: the history a full bank reading ring is
/// guaranteed to hold.
pub const INTEREST_MAX_WINDOW_SECONDS: u32 = 172_800; // 48 hours

/// Minimum age of a bank's newest rate reading before another is taken.
pub const BANK_RATE_READING_SPACING_SECONDS: i64 = 10_800; // 3 hours

/// Rate readings a bank keeps: the spacings in `INTEREST_MAX_WINDOW_SECONDS` plus one, the count at
/// which a bank priced every spacing still holds a reading a full max window old.
pub const BANK_RATE_READINGS: usize = 17;
const _: () = assert!(
    (BANK_RATE_READINGS as i64 - 1) * BANK_RATE_READING_SPACING_SECONDS
        >= INTEREST_MAX_WINDOW_SECONDS as i64
);

/// Shortest period a streamed emissions deposit can be paid over.
pub const EMISSIONS_STREAM_MIN_SECONDS: u64 = 86_400; // 1 day
/// Longest period a streamed emissions deposit can be paid over.
pub const EMISSIONS_STREAM_MAX_SECONDS: u64 = 2_592_000; // 30 days
/// Shortest runway at which rate checks count streamed and targeted emissions at their whole rate.
pub const EMISSIONS_MIN_RUNWAY_SECONDS: u64 = 86_400; // 1 day

/// Default seconds between fills on a borrow order, used when the user does not set one.
pub const BORROW_ORDER_DEFAULT_COOLDOWN_SECONDS: u32 = 3_600; // 1 hour

/// Native units a borrow-order fill's booked debt may differ from the authorized amount plus its
/// origination fee: the share round-trip rounds by a unit either way.
pub const BORROW_ORDER_FILL_DUST_ATOMS: u64 = 2;

/// A borrow-order fill's granule, in basis points of the order's `amount`: an open may leave at most
/// this much room under the level, and a close may stop this short of what the destination covers.
pub const BORROW_ORDER_FILL_GRANULE_BPS: u64 = 100;

/// Default span of carry loss an interest-trigger order will spend to exit: the realized unwind
/// cost must not exceed what the position would lose to interest over this long.
pub const INTEREST_DEFAULT_EXIT_BUDGET_SECONDS: u32 = 1_209_600; // 14 days

/// Longest exit budget an interest-trigger order may configure. Bounds how far the allowance can
/// widen before `MAX_ORDER_SLIPPAGE` is the only remaining bound.
pub const INTEREST_MAX_EXIT_BUDGET_SECONDS: u32 = 31_536_000; // 1 year

pub const EMISSIONS_FLAG_BORROW_ACTIVE: u64 = 1 << 0;
pub const EMISSIONS_FLAG_LENDING_ACTIVE: u64 = 1 << 1;
pub const PERMISSIONLESS_BAD_DEBT_SETTLEMENT_FLAG: u64 = 1 << 2;
pub const FREEZE_SETTINGS: u64 = 1 << 3;
pub const CLOSE_ENABLED_FLAG: u64 = 1 << 4;
pub const TOKENLESS_REPAYMENTS_ALLOWED: u64 = 1 << 5;
pub const TOKENLESS_REPAYMENTS_COMPLETE: u64 = 1 << 6;
pub const IS_T22: u64 = 1 << 7;
/// Bank provenance bit: set when the bank is known to be seed-derived (PDA).
pub const BANK_SEED_KNOWN: u64 = 1 << 8;
/// True if bank created in 0.1.4 or later, or if migrated to the new oracle setup from a prior
/// version. False otherwise.
pub const PYTH_PUSH_MIGRATED_DEPRECATED: u8 = 1 << 0;

/// Staked-collateral oracle transition flags stored on `Bank.flags` and copied from
/// `StakedSettings.flags` during staked-settings propagation.
/// To be removed once SVSP update is rolled out (likely in 1.10)
pub const STAKED_ORACLE_DISABLED: u64 = 1 << 9;
pub const STAKED_ORACLE_PRICE_USES_ONRAMP: u64 = 1 << 10;
pub const STAKED_ORACLE_FLAGS: u64 = STAKED_ORACLE_DISABLED | STAKED_ORACLE_PRICE_USES_ONRAMP;
/// Enables the per-bank oracle circuit breaker.
pub const CIRCUIT_BREAKER_ENABLED: u64 = 1 << 11;
/// Bank opt-in bit: set when same-asset e-mode may use this bank.
pub const BANK_SAME_ASSET_EMODE_ELIGIBLE: u64 = 1 << 12;

/// Liability-bank flag: balances borrowing from this bank accrue the pairwise variable-borrow
/// premium and project it in health checks.
pub const PREMIUM_ACTIVE: u64 = 1 << 13;

/// Kamino-bank flag: the reserve's lending market is in emergency mode. Cached here because the
/// market account is not passed on the health path, and refreshed permissionlessly by
/// `propagate_kamino_market_emergency`. Worth zero for Initial margin, exactly like a reserve in
/// emergency mode.
pub const KAMINO_MARKET_EMERGENCY: u64 = 1 << 14;

/// JupLend's global liquidity, token reserve, or Earn supply position is halted. Refreshed by
/// `propagate_juplend_emergency`; Initial collateral value is zero until the next refresh clears it.
pub const JUPLEND_EMERGENCY: u64 = 1 << 15;

pub const GROUP_FLAGS: u64 = PERMISSIONLESS_BAD_DEBT_SETTLEMENT_FLAG
    | FREEZE_SETTINGS
    | TOKENLESS_REPAYMENTS_ALLOWED
    | TOKENLESS_REPAYMENTS_COMPLETE
    | CIRCUIT_BREAKER_ENABLED
    | BANK_SAME_ASSET_EMODE_ELIGIBLE;

pub const MAX_EXP_10_I80F48: usize = 24;
pub const EXP_10_I80F48: [I80F48; MAX_EXP_10_I80F48] = [
    I80F48!(1),                        // 10^0
    I80F48!(10),                       // 10^1
    I80F48!(100),                      // 10^2
    I80F48!(1000),                     // 10^3
    I80F48!(10000),                    // 10^4
    I80F48!(100000),                   // 10^5
    I80F48!(1000000),                  // 10^6
    I80F48!(10000000),                 // 10^7
    I80F48!(100000000),                // 10^8
    I80F48!(1000000000),               // 10^9
    I80F48!(10000000000),              // 10^10
    I80F48!(100000000000),             // 10^11
    I80F48!(1000000000000),            // 10^12
    I80F48!(10000000000000),           // 10^13
    I80F48!(100000000000000),          // 10^14
    I80F48!(1000000000000000),         // 10^15
    I80F48!(10000000000000000),        // 10^16
    I80F48!(100000000000000000),       // 10^17
    I80F48!(1000000000000000000),      // 10^18
    I80F48!(10000000000000000000),     // 10^19
    I80F48!(100000000000000000000),    // 10^20
    I80F48!(1000000000000000000000),   // 10^21
    I80F48!(10000000000000000000000),  // 10^22
    I80F48!(100000000000000000000000), // 10^23
];

pub const MAX_EXP_10: usize = 21;
pub const EXP_10: [i128; MAX_EXP_10] = [
    1,                     // 10^0
    10,                    // 10^1
    100,                   // 10^2
    1000,                  // 10^3
    10000,                 // 10^4
    100000,                // 10^5
    1000000,               // 10^6
    10000000,              // 10^7
    100000000,             // 10^8
    1000000000,            // 10^9
    10000000000,           // 10^10
    100000000000,          // 10^11
    1000000000000,         // 10^12
    10000000000000,        // 10^13
    100000000000000,       // 10^14
    1000000000000000,      // 10^15
    10000000000000000,     // 10^16
    100000000000000000,    // 10^17
    1000000000000000000,   // 10^18
    10000000000000000000,  // 10^19
    100000000000000000000, // 10^20
];

/// Value where total_asset_value_init_limit is considered inactive
pub const TOTAL_ASSET_VALUE_INIT_LIMIT_INACTIVE: u64 = 0;

/// For testing, this is a typical program fee.
pub const PROTOCOL_FEE_RATE_DEFAULT: I80F48 = I80F48!(0.025);
/// For testing, this is a typical program fee.
pub const PROTOCOL_FEE_FIXED_DEFAULT: I80F48 = I80F48!(0.01);

/// Pyth Pull Oracles sponsored by Pyth use this shard ID.
pub const PYTH_SPONSORED_SHARD_ID: u16 = 0;
/// Pyth Pull Oracles sponsored by Marginfi use this shard ID.
pub const MARGINFI_SPONSORED_SHARD_ID: u16 = 3301;

/// A regular asset that can be comingled with any other regular asset or with `ASSET_TAG_SOL`
pub const ASSET_TAG_DEFAULT: u8 = 0;
/// Accounts with a SOL position can comingle with **either** `ASSET_TAG_DEFAULT` or
///   `ASSET_TAG_STAKED` positions, but not both
pub const ASSET_TAG_SOL: u8 = 1;
/// Staked SOL assets. Accounts with a STAKED position can only deposit other STAKED assets or SOL
///   (`ASSET_TAG_SOL`) and can only borrow SOL (`ASSET_TAG_SOL`)
pub const ASSET_TAG_STAKED: u8 = 2;
/// Kamino assets. Accounts with a KAMINO position can only deposit other KAMINO assets or regular
///   assets (`ASSET_TAG_DEFAULT`).
pub const ASSET_TAG_KAMINO: u8 = 3;
/// Drift assets. Accounts with a DRIFT position can only deposit other DRIFT assets or regular
///   assets (`ASSET_TAG_DEFAULT`).
pub const ASSET_TAG_DRIFT: u8 = 4;
/// Solend assets. Accounts with a SOLEND position can only deposit other SOLEND assets or regular
///   assets (`ASSET_TAG_DEFAULT`).
pub const ASSET_TAG_SOLEND: u8 = 5;
/// JupLend assets. Accounts with a JUPLEND position can only deposit other JUPLEND assets or regular
///   assets (`ASSET_TAG_DEFAULT`).
pub const ASSET_TAG_JUPLEND: u8 = 6;

/// Drift uses a fixed 9 decimal precision for all spot market scaled balances,
///   regardless of the underlying token's decimals
pub const DRIFT_SCALED_BALANCE_DECIMALS: u8 = 9;

/// Maximum number of costly positions per account. Integration (Kamino + Drift + Solend +
///   JupLend) and staked balances share this cap: they never mix on an account, and both cost 3-5
///   remaining accounts per position against the 64 accounts a transaction may lock.
///
/// At 4, classic liquidation covers a full 16-balance account in one transaction even in the worst
///   case (JupLend). Receivership covers 3 of the 4 in one transaction, and all 4 with the venue
///   refreshes moved to a separate same-slot transaction. See `m03`/`m05` for the measured
///   thresholds.
///
/// Note: it's disabled in local integration tests so that we can measure the performance and
///   eventually get rid of this limit altogether.
pub const MAX_COSTLY_POSITIONS: usize = 4;
// WARN: You can set anything here, including a discrim that's technically "wrong" for the struct
//   with that name, and prod will use that hash anyways. Don't change these hashes once a struct is
//   live in prod.
pub mod discriminators {
    pub const GROUP: [u8; 8] = [182, 23, 173, 240, 151, 206, 182, 67];
    pub const BANK: [u8; 8] = [142, 49, 166, 242, 50, 66, 97, 188];
    pub const ACCOUNT: [u8; 8] = [67, 178, 130, 109, 126, 114, 28, 42];
    pub const FEE_STATE: [u8; 8] = [63, 224, 16, 85, 193, 36, 235, 220];
    pub const STAKED_SETTINGS: [u8; 8] = [157, 140, 6, 77, 89, 173, 173, 125];
    pub const LIQUIDATION_RECORD: [u8; 8] = [95, 116, 23, 132, 89, 210, 245, 162];
    pub const ORDER: [u8; 8] = [134, 173, 223, 185, 77, 86, 28, 51];
    pub const EXECUTE_ORDER_RECORD: [u8; 8] = [6, 100, 107, 60, 164, 226, 56, 97];
    pub const HISTORY_ARCHIVE: [u8; 8] = [16, 196, 77, 220, 174, 253, 214, 94];
    pub const REBALANCE_ORDER: [u8; 8] = [51, 5, 186, 251, 144, 119, 75, 197];
    pub const REBALANCE_RECORD: [u8; 8] = [190, 69, 228, 114, 34, 217, 70, 102];
    pub const BORROW_ORDER: [u8; 8] = [42, 155, 26, 16, 5, 172, 213, 173];
    pub const BORROW_ORDER_RECORD: [u8; 8] = [66, 89, 121, 111, 193, 242, 142, 51];
    pub const BANK_METADATA: [u8; 8] = [49, 207, 31, 34, 67, 225, 169, 186];
    pub const SAME_ASSET_EMODE_REGISTRY: [u8; 8] = [222, 21, 195, 149, 193, 72, 219, 31];
}

pub mod ix_discriminators {
    pub const INIT_LIQUIDATION_RECORD: [u8; 8] = [236, 213, 238, 126, 147, 251, 164, 8];
    pub const START_LIQUIDATION: [u8; 8] = [244, 93, 90, 214, 192, 166, 191, 21];
    pub const END_LIQUIDATION: [u8; 8] = [110, 11, 244, 54, 229, 181, 22, 184];
    pub const START_EXECUTE_ORDER: [u8; 8] = [1, 70, 140, 134, 183, 29, 208, 224];
    pub const END_EXECUTE_ORDER: [u8; 8] = [115, 42, 20, 93, 121, 84, 178, 83];
    pub const LENDING_ACCOUNT_WITHDRAW: [u8; 8] = [36, 72, 74, 19, 210, 210, 192, 192];
    pub const LENDING_ACCOUNT_REPAY: [u8; 8] = [79, 209, 172, 177, 222, 51, 173, 151];
    pub const KAMINO_WITHDRAW: [u8; 8] = [199, 101, 41, 45, 213, 98, 224, 200];
    pub const DRIFT_WITHDRAW: [u8; 8] = [86, 59, 186, 123, 183, 181, 234, 137];
    pub const JUPLEND_WITHDRAW: [u8; 8] = [245, 164, 253, 202, 53, 77, 251, 221];
    pub const START_FLASHLOAN: [u8; 8] = [14, 131, 33, 220, 81, 186, 180, 107];
    pub const END_FLASHLOAN: [u8; 8] = [105, 124, 201, 106, 153, 2, 8, 156];
    pub const START_DELEVERAGE: [u8; 8] = [10, 138, 10, 57, 40, 232, 182, 193];
    pub const END_DELEVERAGE: [u8; 8] = [114, 14, 250, 143, 252, 104, 214, 209];
    pub const START_REBALANCE: [u8; 8] = [251, 122, 91, 161, 219, 98, 5, 236];
    pub const END_REBALANCE: [u8; 8] = [47, 225, 163, 216, 213, 214, 225, 155];
    pub const LENDING_ACCOUNT_DEPOSIT: [u8; 8] = [171, 94, 235, 103, 82, 64, 212, 140];
    pub const LENDING_ACCOUNT_BORROW: [u8; 8] = [4, 126, 116, 53, 48, 5, 212, 31];
    pub const START_BORROW_ORDER_OPEN: [u8; 8] = [77, 122, 186, 1, 2, 151, 191, 109];
    pub const END_BORROW_ORDER_OPEN: [u8; 8] = [244, 179, 157, 192, 17, 101, 171, 74];
    pub const START_BORROW_ORDER_CLOSE: [u8; 8] = [129, 150, 75, 38, 92, 123, 16, 111];
    pub const END_BORROW_ORDER_CLOSE: [u8; 8] = [212, 211, 35, 44, 132, 210, 151, 101];
    pub const KAMINO_DEPOSIT: [u8; 8] = [237, 8, 188, 187, 115, 99, 49, 85];
    pub const DRIFT_DEPOSIT: [u8; 8] = [252, 63, 250, 201, 98, 55, 130, 12];
    pub const JUPLEND_DEPOSIT: [u8; 8] = [114, 11, 218, 81, 183, 165, 143, 255];

    // Foreign venue crank/refresh instructions that a keeper may include top-level inside a rebalance
    // sandwich. These recompute/accrue venue state at the CURRENT utilization (they do not change it),
    // so unlike the venues' deposit/borrow/withdraw ops they cannot be used to manipulate the supply
    // rate the rebalance gate reads. Anchor discriminators: `sha256("global:<fn>")[..8]` of the
    // respective venue program's instruction. NOTE: the per-venue sets are confirmed for Kamino/Drift;
    // the JupLend set should be re-confirmed when a JupLend-leg rebalance integration test exists.
    pub const KAMINO_REFRESH_RESERVE: [u8; 8] = [2, 218, 138, 235, 79, 201, 25, 102];
    pub const KAMINO_REFRESH_OBLIGATION: [u8; 8] = [33, 132, 147, 228, 151, 192, 72, 89];
    pub const DRIFT_UPDATE_SPOT_MARKET_CUMULATIVE_INTEREST: [u8; 8] =
        [39, 166, 139, 243, 158, 165, 155, 225];
    /// JupLend LENDING program: refreshes the `Lending` fToken account.
    pub const JUPLEND_UPDATE_RATE: [u8; 8] = [24, 225, 53, 189, 72, 212, 225, 178];
    /// JupLend LIQUIDITY program: refreshes the `TokenReserve` exchange prices, which is the
    /// account the supply-rate gate reads. This is the crank that clears `TokenReserve` staleness.
    pub const JUPLEND_UPDATE_EXCHANGE_PRICE: [u8; 8] = [239, 244, 10, 248, 116, 25, 53, 150];
}
