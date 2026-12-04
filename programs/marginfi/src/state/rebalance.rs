use crate::{
    check,
    errors::MarginfiError,
    events::{
        AccountEventHeader, MarginfiAccountPlaceRebalanceOrderEvent,
        MarginfiAccountUpdateRebalanceOrderEvent,
    },
    math_error,
    prelude::MarginfiResult,
    state::{
        bank::BankImpl,
        marginfi_account::{get_remaining_accounts_per_bank, MarginfiAccountImpl},
        order::{snapshot_balances_outside, verify_balances_outside_unchanged},
        rate::RewardsAccounts,
    },
    utils::is_integration_asset_tag,
};
use anchor_lang::{
    prelude::*,
    solana_program::{program::invoke_signed, system_instruction},
};
use fixed::types::I80F48;
use marginfi_type_crate::constants::{
    ASSET_TAG_JUPLEND, ASSET_TAG_KAMINO, EXP_10_I80F48, INTEREST_MAX_WINDOW_SECONDS,
    INTEREST_MIN_WINDOW_SECONDS, REBALANCE_CONSERVATION_DUST_ATOMS,
    REBALANCE_DEFAULT_COOLDOWN_SECONDS, REBALANCE_DEFAULT_MIN_IMPROVEMENT, REBALANCE_FEE_POOL_SEED,
    REBALANCE_SETTLE_DELAY_MAX_SECONDS, REBALANCE_SETTLE_DELAY_MIN_SECONDS,
};
use marginfi_type_crate::pdas::derive_juplend_rate_model;
use marginfi_type_crate::types::{
    Balance, Bank, MarginfiAccount, MarginfiGroup, RebalanceMove, RebalanceOrder, RebalanceRecord,
    RebalanceRefBank, WrappedI80F48, MAX_ALLOWED_BANKS, MAX_REBALANCE_BANKS, MAX_REBALANCE_MOVES,
};

pub trait RebalanceOrderImpl {
    #[allow(clippy::too_many_arguments)]
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        authority: Pubkey,
        mint: Pubkey,
        allowed_banks: &[Pubkey],
        min_improvement: WrappedI80F48,
        cooldown_seconds: u64,
        amount: u64,
        keeper_tip: u64,
        reverse: bool,
        bump: u8,
    ) -> MarginfiResult;

    /// Replace the venue allowlist, validating the count and zeroing unused slots.
    fn set_allowed_banks(&mut self, allowed_banks: &[Pubkey]) -> MarginfiResult;

    /// Seconds of history a move's realized rates are measured over: the cooldown, held to the
    /// spans the bank rate readings serve.
    fn rate_window(&self) -> u32;

    /// Seconds a keeper tip stays escrowed before it can be settled: the cooldown, held to the
    /// settle delay bounds.
    fn settle_delay(&self) -> u64;
}

impl RebalanceOrderImpl for RebalanceOrder {
    fn initialize(
        &mut self,
        marginfi_account: Pubkey,
        authority: Pubkey,
        mint: Pubkey,
        allowed_banks: &[Pubkey],
        min_improvement: WrappedI80F48,
        cooldown_seconds: u64,
        amount: u64,
        keeper_tip: u64,
        reverse: bool,
        bump: u8,
    ) -> MarginfiResult {
        check!(
            I80F48::from(min_improvement) >= I80F48::ZERO,
            MarginfiError::RebalanceInvalidMinImprovement
        );
        self.marginfi_account = marginfi_account;
        self.authority = authority;
        self.mint = mint;
        self.set_allowed_banks(allowed_banks)?;
        self.min_improvement = min_improvement;
        self.cooldown_seconds = cooldown_seconds;
        self.amount = amount;
        self.keeper_tip = keeper_tip;
        self.last_exec_timestamp = 0;
        self.flags = if reverse { RebalanceOrder::REVERSE } else { 0 };
        self.bump = bump;
        Ok(())
    }

    fn set_allowed_banks(&mut self, allowed_banks: &[Pubkey]) -> MarginfiResult {
        check!(
            (2..=MAX_ALLOWED_BANKS).contains(&allowed_banks.len()),
            MarginfiError::InvalidBalanceCount
        );
        self.allowed_banks = [Pubkey::default(); MAX_ALLOWED_BANKS];
        self.allowed_bank_count = allowed_banks.len() as u8;
        for (slot, bank) in self.allowed_banks.iter_mut().zip(allowed_banks.iter()) {
            *slot = *bank;
        }
        Ok(())
    }

    fn rate_window(&self) -> u32 {
        u32::try_from(self.cooldown_seconds)
            .unwrap_or(u32::MAX)
            .clamp(INTEREST_MIN_WINDOW_SECONDS, INTEREST_MAX_WINDOW_SECONDS)
    }

    fn settle_delay(&self) -> u64 {
        self.cooldown_seconds.clamp(
            REBALANCE_SETTLE_DELAY_MIN_SECONDS,
            REBALANCE_SETTLE_DELAY_MAX_SECONDS,
        )
    }
}

pub trait RebalanceRecordImpl {
    /// Record every referenced bank's start underlying-token amount and order tag + the declared
    /// moves, and snapshot every non-empty active balance NOT in the referenced set, so
    /// `end_rebalance` can reconcile the moves against real token deltas, prove conservation, and
    /// prove untouched balances kept side and shares. The referenced set is the order's whole
    /// allowlist, so a bank no move touches is still recorded and must return a zero net delta.
    fn initialize(
        &mut self,
        order: Pubkey,
        marginfi_account_key: Pubkey,
        executor: Pubkey,
        ref_banks: &[RebalanceRefBank],
        pre_rates: &[I80F48],
        moves: &[RebalanceMove],
        marginfi_account: &MarginfiAccount,
    ) -> MarginfiResult;

    /// The declared moves, sliced to `move_count`.
    fn active_moves(&self) -> &[RebalanceMove];

    /// The tolerance for this rebalance's conservation checks, in whole-token UI units:
    /// `REBALANCE_CONSERVATION_DUST_ATOMS` per declared move, scaled by the widest venue multiplier
    /// (venues settle in whole accounting tokens, each worth `multiplier` native units).
    fn conservation_dust(
        &self,
        mint_decimals: u8,
        venue_multiplier: I80F48,
    ) -> MarginfiResult<I80F48>;

    /// Reconcile the declared moves against the observed per-bank underlying-token deltas.
    /// `post_underlying[i]` is the end token amount of `ref_banks[i]`. For every referenced bank the net
    /// declared flow (incoming amounts minus outgoing) must equal `post - pre` within the conservation
    /// dust. Returns `(total_moved, total_ref_pre, dust)`: the tokens moved (the smaller of the tokens
    /// that left banks and the tokens that landed in banks), the start token amount summed across ALL
    /// referenced banks (the tip denominator, stable against how the keeper splits the move across
    /// banks), and the tolerance applied (reused by the caller's budget-cap cushion).
    fn reconcile(
        &self,
        post_underlying: &[I80F48],
        mint_decimals: u8,
        venue_multiplier: I80F48,
    ) -> MarginfiResult<(I80F48, I80F48, I80F48)>;

    /// Verify the non-referenced balance set is exactly what it was at start: every snapshotted
    /// balance still holds its side, order tag, and shares, and no non-empty balance outside the
    /// referenced set was added.
    fn verify_others_unchanged(&self, marginfi_account: &MarginfiAccount) -> MarginfiResult;

    /// Carry each drained tagged source's order tag onto its destination balance, and verify every
    /// other tagged referenced balance still holds its tag.
    fn carry_tags(&self, marginfi_account: &mut MarginfiAccount) -> MarginfiResult;

    /// The bank the balance in `source` moved into: every declared move leaves `source` for that
    /// one bank, and the account holds nothing in `source` after them.
    fn whole_move_from(
        &self,
        source: &Pubkey,
        marginfi_account: &MarginfiAccount,
    ) -> MarginfiResult<Pubkey>;
}

impl RebalanceRecordImpl for RebalanceRecord {
    fn initialize(
        &mut self,
        order: Pubkey,
        marginfi_account_key: Pubkey,
        executor: Pubkey,
        ref_banks: &[RebalanceRefBank],
        pre_rates: &[I80F48],
        moves: &[RebalanceMove],
        marginfi_account: &MarginfiAccount,
    ) -> MarginfiResult {
        check!(
            pre_rates.len() == ref_banks.len(),
            MarginfiError::IllegalBalanceState
        );
        check!(
            !ref_banks.is_empty()
                && ref_banks.len() <= MAX_REBALANCE_BANKS
                && !moves.is_empty()
                && moves.len() <= MAX_REBALANCE_MOVES,
            MarginfiError::IllegalBalanceState
        );
        // Every move must reference distinct in-range banks and carry a positive amount.
        for m in moves {
            check!(
                (m.src_index as usize) < ref_banks.len()
                    && (m.dst_index as usize) < ref_banks.len()
                    && m.src_index != m.dst_index
                    && I80F48::from(m.amount) > I80F48::ZERO,
                MarginfiError::IllegalBalanceState
            );
        }
        self.order = order;
        self.marginfi_account = marginfi_account_key;
        self.executor = executor;
        self.ref_banks = [RebalanceRefBank::default(); MAX_REBALANCE_BANKS];
        self.ref_banks[..ref_banks.len()].copy_from_slice(ref_banks);
        self.ref_bank_count = ref_banks.len() as u8;
        self.pre_rate = [WrappedI80F48::default(); MAX_REBALANCE_BANKS];
        for (slot, rate) in self.pre_rate.iter_mut().zip(pre_rates.iter()) {
            *slot = (*rate).into();
        }
        self.moves = [RebalanceMove::default(); MAX_REBALANCE_MOVES];
        self.moves[..moves.len()].copy_from_slice(moves);
        self.move_count = moves.len() as u8;

        self.active_balance_count =
            snapshot_balances_outside(&mut self.balance_states, marginfi_account, |balance| {
                ref_banks.iter().any(|r| r.bank == balance.bank_pk)
            })?;
        Ok(())
    }

    fn active_moves(&self) -> &[RebalanceMove] {
        &self.moves[..self.move_count as usize]
    }

    fn conservation_dust(
        &self,
        mint_decimals: u8,
        venue_multiplier: I80F48,
    ) -> MarginfiResult<I80F48> {
        REBALANCE_CONSERVATION_DUST_ATOMS
            .checked_mul(I80F48::from_num(self.move_count))
            .ok_or_else(math_error!())?
            .checked_mul(venue_multiplier)
            .ok_or_else(math_error!())?
            .checked_div(EXP_10_I80F48[mint_decimals as usize])
            .ok_or_else(math_error!())
            .map_err(Into::into)
    }

    fn reconcile(
        &self,
        post_underlying: &[I80F48],
        mint_decimals: u8,
        venue_multiplier: I80F48,
    ) -> MarginfiResult<(I80F48, I80F48, I80F48)> {
        let n = self.ref_bank_count as usize;
        check!(
            post_underlying.len() == n,
            MarginfiError::IllegalBalanceState
        );
        let dust = self.conservation_dust(mint_decimals, venue_multiplier)?;
        let mut total_in = I80F48::ZERO;
        let mut total_ref_pre = I80F48::ZERO;
        let mut total_actual = I80F48::ZERO;
        for (i, post) in post_underlying.iter().enumerate().take(n) {
            let mut declared_net = I80F48::ZERO;
            for m in self.active_moves() {
                let amt = I80F48::from(m.amount);
                if m.dst_index as usize == i {
                    declared_net = declared_net.checked_add(amt).ok_or_else(math_error!())?;
                }
                if m.src_index as usize == i {
                    declared_net = declared_net.checked_sub(amt).ok_or_else(math_error!())?;
                }
            }
            let pre = I80F48::from(self.ref_banks[i].pre_underlying);
            let actual = post.checked_sub(pre).ok_or_else(math_error!())?;
            check!(
                (declared_net.checked_sub(actual).ok_or_else(math_error!())?).abs() <= dust,
                MarginfiError::RebalanceValueLeak
            );
            total_actual = total_actual.checked_add(actual).ok_or_else(math_error!())?;
            total_ref_pre = total_ref_pre.checked_add(pre).ok_or_else(math_error!())?;
            if actual > I80F48::ZERO {
                total_in = total_in.checked_add(actual).ok_or_else(math_error!())?;
            }
        }

        check!(total_actual >= -dust, MarginfiError::RebalanceValueLeak);
        // `total_actual` is what landed minus what left, so this is what left.
        let total_out = total_in
            .checked_sub(total_actual)
            .ok_or_else(math_error!())?;
        Ok((total_in.min(total_out), total_ref_pre, dust))
    }

    fn verify_others_unchanged(&self, marginfi_account: &MarginfiAccount) -> MarginfiResult {
        // A balance added mid-sandwich occupies no snapshot slot, so the loop below cannot see it.
        let ref_banks = &self.ref_banks[..self.ref_bank_count as usize];
        verify_balances_outside_unchanged(
            &self.balance_states[..self.active_balance_count as usize],
            marginfi_account,
            |balance| ref_banks.iter().any(|r| r.bank == balance.bank_pk),
            MarginfiError::RebalanceUntrackedBalance,
        )
    }

    fn carry_tags(&self, marginfi_account: &mut MarginfiAccount) -> MarginfiResult {
        let balances = &mut marginfi_account.lending_account.balances;
        let slot_of = |balances: &[Balance], bank: &Pubkey| {
            balances
                .iter()
                .position(|b| b.is_active() && b.bank_pk == *bank)
        };
        let n = self.ref_bank_count as usize;
        for (i, rb) in self.ref_banks[..n].iter().enumerate() {
            if rb.tag == 0 {
                continue;
            }
            match self
                .active_moves()
                .iter()
                .find(|m| m.src_index as usize == i)
            {
                None => {
                    let idx =
                        slot_of(balances, &rb.bank).ok_or(MarginfiError::IllegalBalanceState)?;
                    check!(
                        balances[idx].tag == rb.tag,
                        MarginfiError::IllegalBalanceState
                    );
                }
                Some(m) => {
                    check!(
                        slot_of(balances, &rb.bank).is_none(),
                        MarginfiError::RebalanceTaggedBalanceSplit
                    );
                    let dst = &self.ref_banks[m.dst_index as usize].bank;
                    let idx = slot_of(balances, dst).ok_or(MarginfiError::IllegalBalanceState)?;
                    check!(balances[idx].tag == 0, MarginfiError::IllegalBalanceState);
                    balances[idx].tag = rb.tag;
                }
            }
        }
        Ok(())
    }

    fn whole_move_from(
        &self,
        source: &Pubkey,
        marginfi_account: &MarginfiAccount,
    ) -> MarginfiResult<Pubkey> {
        let mut destination = None;
        for m in self.active_moves() {
            check!(
                self.ref_banks[m.src_index as usize].bank == *source,
                MarginfiError::RebalanceNotReverseDeposit
            );
            let landed_in = self.ref_banks[m.dst_index as usize].bank;
            check!(
                destination.is_none_or(|bank| bank == landed_in),
                MarginfiError::RebalanceNotReverseDeposit
            );
            destination = Some(landed_in);
        }
        check!(
            marginfi_account
                .lending_account
                .get_balance(source)
                .is_none(),
            MarginfiError::RebalanceNotReverseDeposit
        );
        destination.ok_or_else(|| error!(MarginfiError::RebalanceNotReverseDeposit))
    }
}

/// Initialize `order_loader` as `account`'s rebalance order over `allowed_banks`, count it on the
/// account and emit its placement. `reverse` marks the order a reverse borrow order is placed with.
#[allow(clippy::too_many_arguments)]
pub fn init_rebalance_order<'info>(
    order_loader: &AccountLoader<'info, RebalanceOrder>,
    bump: u8,
    account_key: Pubkey,
    account: &mut MarginfiAccount,
    mint: Pubkey,
    allowed_banks: Vec<Pubkey>,
    min_improvement: Option<WrappedI80F48>,
    cooldown_seconds: Option<u64>,
    amount: u64,
    keeper_tip: u64,
    reverse: bool,
) -> MarginfiResult {
    let min_improvement =
        min_improvement.unwrap_or_else(|| WrappedI80F48::from(REBALANCE_DEFAULT_MIN_IMPROVEMENT));
    let cooldown_seconds = cooldown_seconds.unwrap_or(REBALANCE_DEFAULT_COOLDOWN_SECONDS);
    order_loader.load_init()?.initialize(
        account_key,
        account.authority,
        mint,
        &allowed_banks,
        min_improvement,
        cooldown_seconds,
        amount,
        keeper_tip,
        reverse,
        bump,
    )?;
    account.increment_active_orders()?;

    emit!(MarginfiAccountPlaceRebalanceOrderEvent {
        header: AccountEventHeader {
            signer: Some(account.authority),
            marginfi_account: account_key,
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        rebalance_order: order_loader.key(),
        mint,
        allowed_banks,
        min_improvement,
        cooldown_seconds,
        amount,
        keeper_tip,
    });
    Ok(())
}

/// Emit `order`'s policy as it stands after an edit by the account's authority.
pub fn emit_rebalance_order_updated(
    account_key: Pubkey,
    account: &MarginfiAccount,
    order_key: Pubkey,
    order: &RebalanceOrder,
) {
    emit!(MarginfiAccountUpdateRebalanceOrderEvent {
        header: AccountEventHeader {
            signer: Some(account.authority),
            marginfi_account: account_key,
            marginfi_account_authority: account.authority,
            marginfi_group: account.group,
        },
        rebalance_order: order_key,
        allowed_banks: order.allowed_banks[..order.allowed_bank_count as usize].to_vec(),
        min_improvement: order.min_improvement,
        cooldown_seconds: order.cooldown_seconds,
        amount: order.amount,
        keeper_tip: order.keeper_tip,
    });
}

/// Lamports a fee pool can pay out without dipping into its rent-exempt reserve.
pub fn fee_pool_spendable(fee_pool: &SystemAccount) -> MarginfiResult<u64> {
    Ok(fee_pool
        .lamports()
        .saturating_sub(Rent::get()?.minimum_balance(0)))
}

/// Transfer `amount` lamports out of a marginfi account's fee-pool PDA, which signs via its seeds.
/// No-op for a zero amount.
pub fn pay_from_fee_pool<'info>(
    fee_pool: &SystemAccount<'info>,
    to: &AccountInfo<'info>,
    system_program: &Program<'info, System>,
    marginfi_account: &Pubkey,
    bump: u8,
    amount: u64,
) -> MarginfiResult {
    if amount == 0 {
        return Ok(());
    }
    let ix = system_instruction::transfer(&fee_pool.key(), to.key, amount);
    invoke_signed(
        &ix,
        &[
            fee_pool.to_account_info(),
            to.clone(),
            system_program.to_account_info(),
        ],
        &[&[
            REBALANCE_FEE_POOL_SEED.as_bytes(),
            marginfi_account.as_ref(),
            &[bump],
        ]],
    )?;
    Ok(())
}

/// A bank parsed from the rebalance remaining-accounts stream, with its pricing accounts.
pub struct ParsedBank<'info> {
    pub key: Pubkey,
    pub loader: AccountLoader<'info, Bank>,
    pub token_reserve: Option<&'info AccountInfo<'info>>,
    pub rewards: RewardsAccounts<'info>,
    pub oracles: &'info [AccountInfo<'info>],
}

/// Parse the referenced-bank prefix of the rebalance remaining-accounts stream: exactly `bank_count`
/// blocks, each `[bank] [token_reserve (JupLend only)] [rewards] [oracles]`, deduped (each bank
/// appears once and moves reference it by index). Returns the parsed banks and the untouched tail
/// (empty for `start`; the post-move health observation set for `end`). JupLend's `RateModel` is
/// bound to the bank's mint and returned only `with_rate_model`; otherwise it is skipped.
pub fn parse_rebalance_banks<'info>(
    remaining: &'info [AccountInfo<'info>],
    group: &Pubkey,
    bank_count: usize,
    with_rewards: bool,
    with_rate_model: bool,
) -> MarginfiResult<(Vec<ParsedBank<'info>>, &'info [AccountInfo<'info>])> {
    let mut cursor = 0usize;
    let mut banks: Vec<ParsedBank> = Vec::with_capacity(bank_count);
    while banks.len() < bank_count {
        require_gt!(
            remaining.len(),
            cursor,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let bank_ai = &remaining[cursor];
        // Reject a bank appearing more than once: indices must be unambiguous.
        check!(
            !banks.iter().any(|b| b.key == bank_ai.key()),
            MarginfiError::SameAssetAndLiabilityBanks
        );
        let loader = AccountLoader::<Bank>::try_from(bank_ai)
            .map_err(|_| error!(MarginfiError::InvalidBankAccount))?;
        cursor += 1;
        let (tag, oracle_n, mint) = {
            let b = loader.load()?;
            require_keys_eq!(b.group, *group, MarginfiError::InvalidGroup);
            (
                b.config.asset_tag,
                get_remaining_accounts_per_bank(&b)?.saturating_sub(1),
                b.mint,
            )
        };
        // Venue extras precede the oracles: JupLend's `TokenReserve`, then the accounts each venue
        // needs to price a deposit and its emissions (omitted when only yield indices are read).
        let take = |cursor: &mut usize| -> MarginfiResult<&'info AccountInfo<'info>> {
            require_gt!(
                remaining.len(),
                *cursor,
                MarginfiError::WrongNumberOfOracleAccounts
            );
            let ai = &remaining[*cursor];
            *cursor += 1;
            Ok(ai)
        };
        let token_reserve = if tag == ASSET_TAG_JUPLEND {
            Some(take(&mut cursor)?)
        } else {
            None
        };
        let rewards = if with_rewards {
            match tag {
                ASSET_TAG_KAMINO => RewardsAccounts {
                    lending_market: Some(take(&mut cursor)?),
                    ..Default::default()
                },
                ASSET_TAG_JUPLEND => {
                    let rewards_model = Some(take(&mut cursor)?);
                    let ftoken_mint = Some(take(&mut cursor)?);
                    let rate_model = take(&mut cursor)?;
                    if with_rate_model {
                        require_keys_eq!(
                            *rate_model.key,
                            derive_juplend_rate_model(&mint).0,
                            MarginfiError::JuplendLendingValidationFailed
                        );
                    }
                    RewardsAccounts {
                        rewards_model,
                        ftoken_mint,
                        rate_model: with_rate_model.then_some(rate_model),
                        ..Default::default()
                    }
                }
                _ => RewardsAccounts::default(),
            }
        } else {
            RewardsAccounts::default()
        };
        require_gte!(
            remaining.len(),
            cursor + oracle_n,
            MarginfiError::WrongNumberOfOracleAccounts
        );
        let oracles = &remaining[cursor..cursor + oracle_n];
        cursor += oracle_n;
        banks.push(ParsedBank {
            key: bank_ai.key(),
            loader,
            token_reserve,
            rewards,
            oracles,
        });
    }
    Ok((banks, &remaining[cursor..]))
}

/// Freshen a native bank's cached supply rate in place (accrue interest + recompute cache), so the
/// improvement gate reads a current rate rather than a lagged one. No-op for integration banks, whose
/// rate comes from the venue reserve (refreshed by the keeper's crank + the staleness check).
pub fn accrue_native_bank(
    parsed: &ParsedBank,
    group: &AccountLoader<MarginfiGroup>,
    clock: &Clock,
) -> MarginfiResult {
    let is_integration = { is_integration_asset_tag(parsed.loader.load()?.config.asset_tag) };
    if is_integration {
        return Ok(());
    }
    let group = group.load()?;
    let mut bank = parsed.loader.load_mut()?;
    bank.accrue_interest(
        clock.unix_timestamp,
        &group,
        #[cfg(not(feature = "client"))]
        parsed.key,
    )?;
    bank.update_bank_cache(&group)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{RebalanceOrderImpl, RebalanceRecordImpl};
    use crate::errors::MarginfiError;
    use anchor_lang::prelude::Pubkey;
    use bytemuck::Zeroable;
    use fixed::types::I80F48;
    use marginfi_type_crate::constants::{
        EXP_10_I80F48, INTEREST_MAX_WINDOW_SECONDS, INTEREST_MIN_WINDOW_SECONDS,
        REBALANCE_SETTLE_DELAY_MAX_SECONDS, REBALANCE_SETTLE_DELAY_MIN_SECONDS,
    };
    use marginfi_type_crate::types::{
        Balance, MarginfiAccount, RebalanceMove, RebalanceOrder, RebalanceRecord, RebalanceRefBank,
    };

    fn dust(move_count: u8, mint_decimals: u8, multiplier: f64) -> I80F48 {
        let mut record = RebalanceRecord::zeroed();
        record.move_count = move_count;
        record
            .conservation_dust(mint_decimals, I80F48::from_num(multiplier))
            .unwrap()
    }

    /// `native_units` of a mint, in the whole-token units `conservation_dust` returns.
    fn units(native_units: f64, mint_decimals: u8) -> I80F48 {
        I80F48::from_num(native_units) / EXP_10_I80F48[mint_decimals as usize]
    }

    /// The tolerance is `REBALANCE_CONSERVATION_DUST_ATOMS` native units per move, scaled by the
    /// venue's accounting-token size: a venue whose multiplier has grown rounds by proportionally
    /// more native units per leg.
    #[test]
    fn conservation_dust_scales_with_moves_and_multiplier() {
        // A native bank's multiplier of 1 leaves the raw per-move allowance.
        assert_eq!(dust(1, 6, 1.0), units(3.0, 6));
        assert_eq!(dust(4, 6, 1.0), units(12.0, 6));
        // A venue settling in tokens worth 2.5 native units rounds by 2.5x as much per leg.
        assert_eq!(dust(1, 6, 2.5), units(7.5, 6));
        assert_eq!(dust(4, 9, 2.5), units(30.0, 9));
    }

    #[test]
    fn the_rate_window_is_the_cooldown_held_to_the_reading_spans() {
        let mut order = RebalanceOrder::zeroed();
        for (cooldown, window) in [
            (0, INTEREST_MIN_WINDOW_SECONDS),
            (86_400, 86_400),
            (u64::MAX, INTEREST_MAX_WINDOW_SECONDS),
        ] {
            order.cooldown_seconds = cooldown;
            assert_eq!(order.rate_window(), window);
        }
    }

    #[test]
    fn the_settle_delay_is_the_cooldown_held_to_its_bounds() {
        let mut order = RebalanceOrder::zeroed();
        for (cooldown, delay) in [
            (0, REBALANCE_SETTLE_DELAY_MIN_SECONDS),
            (1_800, 1_800),
            (u64::MAX, REBALANCE_SETTLE_DELAY_MAX_SECONDS),
        ] {
            order.cooldown_seconds = cooldown;
            assert_eq!(order.settle_delay(), delay);
        }
    }

    fn balance(bank: Pubkey, tag: u16) -> Balance {
        let mut balance = Balance::zeroed();
        balance.active = 1;
        balance.bank_pk = bank;
        balance.tag = tag;
        balance.asset_shares = I80F48::ONE.into();
        balance
    }

    fn ref_bank(bank: Pubkey, tag: u16) -> RebalanceRefBank {
        RebalanceRefBank {
            bank,
            pre_underlying: I80F48::ONE.into(),
            tag,
            _pad0: [0; 6],
        }
    }

    /// A record over `ref_banks` with a single whole move from bank 0 to bank 1.
    fn record_for(account: &MarginfiAccount, ref_banks: &[RebalanceRefBank]) -> RebalanceRecord {
        record_moving(account, ref_banks, &[(0, 1)])
    }

    /// A record over `ref_banks` with one move per `(source, destination)` pair of their indices.
    fn record_moving(
        account: &MarginfiAccount,
        ref_banks: &[RebalanceRefBank],
        moves: &[(u8, u8)],
    ) -> RebalanceRecord {
        let moves: Vec<RebalanceMove> = moves
            .iter()
            .map(|&(src_index, dst_index)| RebalanceMove {
                src_index,
                dst_index,
                _pad0: [0; 6],
                amount: I80F48::ONE.into(),
            })
            .collect();
        let mut record = RebalanceRecord::zeroed();
        record
            .initialize(
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                Pubkey::new_unique(),
                ref_banks,
                &vec![I80F48::ZERO; ref_banks.len()],
                &moves,
                account,
            )
            .unwrap();
        record
    }

    /// A reverse order's deposit moves whole: every move leaves its bank for the same other bank,
    /// and the account holds nothing there after them.
    #[test]
    fn whole_move_from_takes_a_move_of_all_the_source_holds_into_one_bank() {
        let [src, dst, third] = [0; 3].map(|_| Pubkey::new_unique());
        let refs = [ref_bank(src, 0), ref_bank(dst, 0), ref_bank(third, 0)];
        let refused = |record: &RebalanceRecord, source: &Pubkey, account: &MarginfiAccount| {
            let err = record.whole_move_from(source, account).unwrap_err();
            assert_eq!(err, MarginfiError::RebalanceNotReverseDeposit.into());
        };
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(src, 0);
        let whole = record_moving(&account, &refs, &[(0, 1)]);
        let split = record_moving(&account, &refs, &[(0, 1), (0, 2)]);
        let twice = record_moving(&account, &refs, &[(0, 1), (0, 1)]);

        // Part of the deposit is still in the source.
        refused(&whole, &src, &account);

        account.lending_account.balances[0] = balance(dst, 0);
        assert_eq!(whole.whole_move_from(&src, &account).unwrap(), dst);
        assert_eq!(twice.whole_move_from(&src, &account).unwrap(), dst);
        // The deposit landed in two banks, or the moves left a bank other than the source.
        refused(&split, &src, &account);
        refused(&whole, &third, &account);
    }

    /// The snapshot pins each non-referenced balance's order tag alongside its side and shares.
    #[test]
    fn verify_others_unchanged_rejects_a_cleared_tag() {
        let src = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(src, 0);
        account.lending_account.balances[1] = balance(Pubkey::new_unique(), 7);
        let record = record_for(
            &account,
            &[ref_bank(src, 0), ref_bank(Pubkey::new_unique(), 0)],
        );
        assert!(record.verify_others_unchanged(&account).is_ok());

        account.lending_account.balances[1].tag = 0;
        let err = record.verify_others_unchanged(&account).unwrap_err();
        assert_eq!(err, MarginfiError::IllegalBalanceState.into());
    }

    /// A drained tagged source hands its tag to the balance its move opened.
    #[test]
    fn carry_tags_moves_the_tag_of_a_drained_source() {
        let src = Pubkey::new_unique();
        let dst = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(src, 7);
        let record = record_for(&account, &[ref_bank(src, 7), ref_bank(dst, 0)]);

        let err = record.carry_tags(&mut account).unwrap_err();
        assert_eq!(err, MarginfiError::RebalanceTaggedBalanceSplit.into());

        account.lending_account.balances[0] = balance(dst, 0);
        record.carry_tags(&mut account).unwrap();
        assert_eq!(account.lending_account.balances[0].tag, 7);
    }

    #[test]
    fn carry_tags_after_balance_mutations_clear_the_drained_source() {
        use crate::state::marginfi_account::BankAccountWrapper;
        use marginfi_type_crate::types::Bank;

        let src = Pubkey::new_unique();
        let dst = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(src, 7);
        let record = record_for(&account, &[ref_bank(src, 7), ref_bank(dst, 0)]);

        let mut bank = Bank::zeroed();
        bank.asset_share_value = I80F48::ONE.into();
        bank.liability_share_value = I80F48::ONE.into();
        bank.total_asset_shares = I80F48::from_num(100).into();
        bank.config.deposit_limit = u64::MAX;
        {
            let mut source = BankAccountWrapper {
                bank: &mut bank,
                balance: &mut account.lending_account.balances[0],
            };
            source.withdraw(I80F48::ONE).unwrap();
            assert_eq!(source.balance.tag, 0);
            source.close_balance(false).unwrap();
        }
        account.lending_account.balances[1] = balance(dst, 0);
        record.carry_tags(&mut account).unwrap();
        assert_eq!(account.lending_account.balances[1].tag, 7);
    }

    /// An active slot below `EMPTY_BALANCE_THRESHOLD` is left out of the snapshot on both sides.
    #[test]
    fn record_ignores_an_empty_slot() {
        let src = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(src, 0);
        let mut empty = balance(Pubkey::new_unique(), 0);
        empty.asset_shares = I80F48::from_num(0.5).into();
        account.lending_account.balances[1] = empty;
        let record = record_for(
            &account,
            &[ref_bank(src, 0), ref_bank(Pubkey::new_unique(), 0)],
        );
        assert_eq!(record.active_balance_count, 0);
        assert!(record.verify_others_unchanged(&account).is_ok());
    }

    /// A tagged referenced bank no move drains must still hold its tag at end.
    #[test]
    fn carry_tags_rejects_a_cleared_tag_on_an_untouched_bank() {
        let src = Pubkey::new_unique();
        let other = Pubkey::new_unique();
        let mut account = MarginfiAccount::zeroed();
        account.lending_account.balances[0] = balance(other, 7);
        account.lending_account.balances[1] = balance(src, 0);
        let record = record_for(
            &account,
            &[
                ref_bank(src, 0),
                ref_bank(Pubkey::new_unique(), 0),
                ref_bank(other, 7),
            ],
        );
        assert!(record.carry_tags(&mut account).is_ok());

        account.lending_account.balances[0].tag = 0;
        let err = record.carry_tags(&mut account).unwrap_err();
        assert_eq!(err, MarginfiError::IllegalBalanceState.into());
    }
}
