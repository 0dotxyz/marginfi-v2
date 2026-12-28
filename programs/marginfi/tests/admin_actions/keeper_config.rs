use fixtures::{assert_custom_error, prelude::*};
use marginfi::errors::MarginfiError;
use marginfi_type_crate::types::MAX_GROUP_KEEPERS;
use pretty_assertions::assert_eq;
use solana_program_test::*;
use solana_sdk::{pubkey::Pubkey, signature::Keypair};

/// The admin names the slot of every change. An add needs an empty slot, a replacement a slot
/// that holds another key, and a removal the slot that holds the keeper.
#[tokio::test]
async fn the_group_admin_adds_replaces_and_removes_keepers_by_slot() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let group_f = &test_f.marginfi_group;
    let (first, second, third) = (
        Pubkey::new_unique(),
        Pubkey::new_unique(),
        Pubkey::new_unique(),
    );
    assert!(!group_f.load().await.is_keeper(&first));

    group_f
        .try_configure_group_keeper(first, true, 0, None)
        .await?;
    group_f
        .try_configure_group_keeper(second, true, 5, None)
        .await?;
    let mut expected = [Pubkey::default(); MAX_GROUP_KEEPERS];
    expected[0] = first;
    expected[5] = second;
    let group = group_f.load().await;
    assert_eq!(group.keepers, expected);
    assert!(group.is_keeper(&first) && group.is_keeper(&second));

    // A slot that holds a key is not written without `replace`, omitted or false.
    for replace in [None, Some(false)] {
        let res = group_f
            .try_configure_group_keeper(third, true, 0, replace)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperSlotOccupied);
    }
    // An empty slot refuses `replace`.
    let res = group_f
        .try_configure_group_keeper(third, true, 1, Some(true))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryNotFound);
    assert_eq!(group_f.load().await.keepers, expected);

    group_f
        .try_configure_group_keeper(third, true, 0, Some(true))
        .await?;
    expected[0] = third;
    let group = group_f.load().await;
    assert_eq!(group.keepers, expected);
    assert!(!group.is_keeper(&first) && group.is_keeper(&third));

    // A removal names the slot that holds the keeper, and takes no `replace`.
    let res = group_f
        .try_configure_group_keeper(third, false, 5, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryNotFound);
    let res = group_f
        .try_configure_group_keeper(second, false, 5, Some(true))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryInvalid);
    group_f
        .try_configure_group_keeper(second, false, 5, None)
        .await?;
    expected[5] = Pubkey::default();
    let group = group_f.load().await;
    assert_eq!(group.keepers, expected);
    assert!(!group.is_keeper(&second) && group.is_keeper(&third));
    Ok(())
}

#[tokio::test]
async fn the_keeper_whitelist_holds_distinct_keys_in_each_of_its_slots() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings::all_banks_payer_not_admin())).await;
    let group_f = &test_f.marginfi_group;
    let last = (MAX_GROUP_KEEPERS - 1) as u8;

    // The default key marks an unused slot and is never a keeper.
    for allowed in [true, false] {
        let res = group_f
            .try_configure_group_keeper(Pubkey::default(), allowed, 0, None)
            .await;
        assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryInvalid);
    }
    assert!(!group_f.load().await.is_keeper(&Pubkey::default()));

    let keepers: Vec<Pubkey> = (0..MAX_GROUP_KEEPERS)
        .map(|_| Pubkey::new_unique())
        .collect();
    // An index past the last slot is refused.
    let res = group_f
        .try_configure_group_keeper(keepers[0], true, last + 1, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryInvalid);
    group_f
        .try_configure_group_keeper(keepers[0], true, 0, None)
        .await?;
    // A key already listed takes no second slot, and does not replace itself.
    let res = group_f
        .try_configure_group_keeper(keepers[0], true, 1, None)
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryInvalid);
    let res = group_f
        .try_configure_group_keeper(keepers[0], true, 0, Some(true))
        .await;
    assert_custom_error!(res.unwrap_err(), MarginfiError::KeeperEntryInvalid);

    for (index, keeper) in keepers.iter().enumerate().skip(1) {
        group_f
            .try_configure_group_keeper(*keeper, true, index as u8, None)
            .await?;
    }
    let group = group_f.load().await;
    assert_eq!(group.keepers[..], keepers[..]);
    assert!(keepers.iter().all(|keeper| group.is_keeper(keeper)));

    // A full list still takes a new keeper in place of one it holds.
    let late = Pubkey::new_unique();
    group_f
        .try_configure_group_keeper(late, true, last, Some(true))
        .await?;
    let group = group_f.load().await;
    assert_eq!(group.keepers[last as usize], late);
    assert!(!group.is_keeper(&keepers[last as usize]));
    Ok(())
}

#[tokio::test]
async fn only_the_fast_group_admin_edits_the_keeper_whitelist() -> anyhow::Result<()> {
    let test_f = TestFixture::new(Some(TestSettings {
        banks: vec![TestBankSetting {
            mint: BankMint::Usdc,
            ..Default::default()
        }],
        ..Default::default()
    }))
    .await;
    let group_f = &test_f.marginfi_group;
    let (intruder, slow_admin) = (Keypair::new(), Keypair::new());
    let keeper = Pubkey::new_unique();
    group_f.try_set_governance_admin(&slow_admin).await?;

    for signer in [&intruder, &slow_admin] {
        let err = group_f
            .try_configure_group_keeper_with_signer(keeper, true, 0, None, signer)
            .await
            .unwrap_err();
        assert_custom_error!(err, MarginfiError::Unauthorized);
    }
    assert!(!group_f.load().await.is_keeper(&keeper));

    group_f
        .try_configure_group_keeper(keeper, true, 0, None)
        .await?;
    assert!(group_f.load().await.is_keeper(&keeper));
    Ok(())
}
