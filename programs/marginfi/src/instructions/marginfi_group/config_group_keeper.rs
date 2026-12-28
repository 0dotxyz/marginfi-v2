use crate::check;
use crate::events::{GroupEventHeader, LendingPoolGroupKeeperConfigureEvent};
use crate::ix_utils;
use crate::MarginfiError;
use crate::MarginfiResult;
use anchor_lang::prelude::*;
use marginfi_type_crate::types::{MarginfiGroup, MAX_GROUP_KEEPERS};

/// (fast group admin only) Put `keeper` in slot `index` of the group's keeper whitelist, in place
/// of a key the slot holds only with `replace`. With `allowed` false, clear `keeper` from the slot.
pub fn lending_pool_configure_group_keeper(
    ctx: Context<LendingPoolConfigureGroupKeeper>,
    keeper: Pubkey,
    allowed: bool,
    index: u8,
    replace: Option<bool>,
) -> MarginfiResult {
    ix_utils::check_no_durable_nonce(&ctx.accounts.instruction_sysvar)?;

    check!(
        keeper != Pubkey::default(),
        MarginfiError::KeeperEntryInvalid
    );
    let slot = index as usize;
    check!(slot < MAX_GROUP_KEEPERS, MarginfiError::KeeperEntryInvalid);
    let replace = replace.unwrap_or(false);

    let mut group = ctx.accounts.group.load_mut()?;
    let held = group.keepers[slot];
    if allowed {
        check!(
            !group.keepers.contains(&keeper),
            MarginfiError::KeeperEntryInvalid
        );
        if replace {
            check!(
                held != Pubkey::default(),
                MarginfiError::KeeperEntryNotFound
            );
        } else {
            check!(held == Pubkey::default(), MarginfiError::KeeperSlotOccupied);
        }
        group.keepers[slot] = keeper;
    } else {
        check!(!replace, MarginfiError::KeeperEntryInvalid);
        check!(held == keeper, MarginfiError::KeeperEntryNotFound);
        group.keepers[slot] = Pubkey::default();
    }

    msg!(
        "keeper slot {:?}: {:?} allowed: {:?} replace: {:?}",
        index,
        keeper,
        allowed,
        replace
    );

    emit!(LendingPoolGroupKeeperConfigureEvent {
        header: GroupEventHeader {
            marginfi_group: ctx.accounts.group.key(),
            signer: Some(ctx.accounts.admin.key()),
        },
        keeper,
        allowed,
        index,
        old_keeper: held,
    });

    Ok(())
}

#[derive(Accounts)]
pub struct LendingPoolConfigureGroupKeeper<'info> {
    #[account(mut, has_one = admin @ MarginfiError::Unauthorized)]
    pub group: AccountLoader<'info, MarginfiGroup>,

    pub admin: Signer<'info>,

    /// CHECK: instruction sysvar
    #[account(address = solana_instructions_sysvar::id())]
    pub instruction_sysvar: UncheckedAccount<'info>,
}
