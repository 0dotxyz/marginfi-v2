use {
    anyhow::{anyhow, bail, Result},
    solana_client::rpc_response::{RpcSimulateTransactionResult, UiTransactionTokenBalance},
    solana_sdk::pubkey::Pubkey,
    std::collections::{BTreeMap, BTreeSet, HashSet},
};

/// A balance the simulated transaction changes.
#[derive(Debug, PartialEq, Eq)]
pub struct BalanceChange {
    pub account: Pubkey,
    /// Token account owner, `None` for SOL.
    pub owner: Option<String>,
    /// Token mint, `None` for SOL.
    pub mint: Option<String>,
    pub decimals: u8,
    /// Balance after minus balance before, in native units.
    pub change: i128,
}

struct TokenBalance {
    mint: String,
    owner: Option<String>,
    decimals: u8,
    amount: u64,
}

/// SOL balance changes, in the order of `account_keys`. The fee is included in the fee payer's.
pub fn sol_changes(
    sim: &RpcSimulateTransactionResult,
    account_keys: &[Pubkey],
) -> Result<Vec<BalanceChange>> {
    let (Some(pre), Some(post)) = (&sim.pre_balances, &sim.post_balances) else {
        bail!("the RPC returned no SOL balances");
    };
    if pre.len() != account_keys.len() || post.len() != account_keys.len() {
        bail!("the RPC returned SOL balances for a different set of accounts");
    }
    Ok(account_keys
        .iter()
        .zip(pre.iter().zip(post))
        .filter(|(_, (pre, post))| pre != post)
        .map(|(account, (pre, post))| BalanceChange {
            account: *account,
            owner: None,
            mint: None,
            decimals: spl_token::native_mint::DECIMALS,
            change: i128::from(*post) - i128::from(*pre),
        })
        .collect())
}

/// Token balance changes, in the order of `account_keys`. A token account the transaction
/// creates has no balance before; one it closes has none after. Both count as zero.
pub fn token_changes(
    sim: &RpcSimulateTransactionResult,
    account_keys: &[Pubkey],
) -> Result<Vec<BalanceChange>> {
    let (Some(pre), Some(post)) = (&sim.pre_token_balances, &sim.post_token_balances) else {
        bail!("the RPC returned no token balances");
    };
    let pre = token_balances_by_index(pre)?;
    let post = token_balances_by_index(post)?;

    let indexes: BTreeSet<usize> = pre.keys().chain(post.keys()).copied().collect();
    indexes
        .into_iter()
        .filter_map(|index| {
            let before = pre.get(&index);
            let after = post.get(&index);
            let amount = |b: Option<&TokenBalance>| i128::from(b.map(|b| b.amount).unwrap_or(0));
            let change = amount(after) - amount(before);
            if change == 0 {
                return None;
            }
            let Some(account) = account_keys.get(index) else {
                return Some(Err(anyhow!("token balance for unknown account #{index}")));
            };
            let info = after.or(before)?;
            Some(Ok(BalanceChange {
                account: *account,
                owner: info.owner.clone(),
                mint: Some(info.mint.clone()),
                decimals: info.decimals,
                change,
            }))
        })
        .collect()
}

/// Token accounts in the transaction that are owned by one of `owners`, before or after it runs.
pub fn token_accounts_owned_by(
    sim: &RpcSimulateTransactionResult,
    account_keys: &[Pubkey],
    owners: &[Pubkey],
) -> HashSet<Pubkey> {
    let owner_names: Vec<String> = owners.iter().map(Pubkey::to_string).collect();
    sim.pre_token_balances
        .iter()
        .chain(&sim.post_token_balances)
        .flatten()
        .filter(|b| {
            let owner: Option<String> = b.owner.clone().into();
            owner.is_some_and(|owner| owner_names.contains(&owner))
        })
        .filter_map(|b| account_keys.get(usize::from(b.account_index)).copied())
        .collect()
}

fn token_balances_by_index(
    balances: &[UiTransactionTokenBalance],
) -> Result<BTreeMap<usize, TokenBalance>> {
    balances
        .iter()
        .map(|b| {
            let balance = TokenBalance {
                mint: b.mint.clone(),
                owner: b.owner.clone().into(),
                decimals: b.ui_token_amount.decimals,
                amount: b.ui_token_amount.amount.parse()?,
            };
            Ok((usize::from(b.account_index), balance))
        })
        .collect()
}

/// Formats a signed native amount in whole units, such as `-1.500000` for -1500000 at 6 decimals.
pub fn format_amount(change: i128, decimals: u8) -> String {
    let sign = if change < 0 { "-" } else { "+" };
    format!("{sign}{}", format_units(change.unsigned_abs(), decimals))
}

/// Formats a native amount in whole units, such as `1.500000` for 1500000 at 6 decimals.
pub fn format_units(amount: u128, decimals: u8) -> String {
    match 10u128.checked_pow(u32::from(decimals)) {
        Some(_) if decimals == 0 => amount.to_string(),
        Some(scale) => format!(
            "{}.{:0width$}",
            amount / scale,
            amount % scale,
            width = usize::from(decimals)
        ),
        None => format!("{amount} (native units, {decimals} decimals)"),
    }
}

#[cfg(test)]
mod tests {
    use {super::*, serde_json::json, std::str::FromStr};

    const MINT: &str = "BXsxxKM5Jywt3W4PuHmvUdQfCS4Sm2z1Ng3ZUN9o2Spq";
    const PAYER: &str = "6dGEsz7yEpJERWCPUnH3ixPz4qSnTaKDB2sSD2UHoRUT";
    const RECIPIENT: &str = "7Q3b3VQwVbgoLYdDttCe4jz6zuHVamA8Gh3MHQDXKPmW";

    /// A simulateTransaction result from Agave 4.1.2 for an unsigned transaction that creates the
    /// recipient's token account, sends it 1.5 tokens, and sends the recipient 1 SOL.
    fn agave_simulation() -> RpcSimulateTransactionResult {
        let token_balance = |index: u8, owner: &str, amount: &str| {
            json!({
                "accountIndex": index,
                "mint": MINT,
                "owner": owner,
                "programId": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
                "uiTokenAmount": { "amount": amount, "decimals": 6, "uiAmount": null, "uiAmountString": "" }
            })
        };
        serde_json::from_value(json!({
            "err": null,
            "logs": [],
            "accounts": null,
            "unitsConsumed": 13742,
            "returnData": null,
            "fee": 5000,
            "preBalances": [1996479120u64, 0, 0, 2039280, 731913600, 1461600, 1, 1141440],
            "postBalances": [994434840u64, 2039280, 1000000000, 2039280, 731913600, 1461600, 1, 1141440],
            "preTokenBalances": [token_balance(3, PAYER, "5000000")],
            "postTokenBalances": [
                token_balance(1, RECIPIENT, "1500000"),
                token_balance(3, PAYER, "3500000")
            ],
            "loadedAddresses": { "readonly": [], "writable": [] }
        }))
        .unwrap()
    }

    fn keys() -> Vec<Pubkey> {
        (0..8).map(|_| Pubkey::new_unique()).collect()
    }

    #[test]
    fn sol_changes_list_each_account_whose_balance_moved() {
        let keys = keys();

        let changes = sol_changes(&agave_simulation(), &keys).unwrap();

        let sol = |account: Pubkey, change: i128| BalanceChange {
            account,
            owner: None,
            mint: None,
            decimals: spl_token::native_mint::DECIMALS,
            change,
        };
        assert_eq!(
            changes,
            [
                sol(keys[0], 994_434_840 - 1_996_479_120),
                sol(keys[1], 2_039_280),
                sol(keys[2], 1_000_000_000),
            ]
        );
    }

    #[test]
    fn token_changes_count_a_new_account_from_zero() {
        let keys = keys();

        let changes = token_changes(&agave_simulation(), &keys).unwrap();

        let token = |account: Pubkey, owner: &str, change: i128| BalanceChange {
            account,
            owner: Some(owner.to_string()),
            mint: Some(MINT.to_string()),
            decimals: 6,
            change,
        };
        assert_eq!(
            changes,
            [
                token(keys[1], RECIPIENT, 1_500_000),
                token(keys[3], PAYER, -1_500_000),
            ]
        );
    }

    #[test]
    fn token_changes_count_a_closed_account_to_zero() {
        let keys = keys();
        let mut sim = agave_simulation();
        sim.post_token_balances = Some(vec![]);

        let changes = token_changes(&sim, &keys).unwrap();

        assert_eq!(
            changes,
            [BalanceChange {
                account: keys[3],
                owner: Some(PAYER.to_string()),
                mint: Some(MINT.to_string()),
                decimals: 6,
                change: -5_000_000,
            }]
        );
    }

    #[test]
    fn changes_are_unavailable_when_the_rpc_returns_no_balances() {
        let mut sim = agave_simulation();
        sim.pre_balances = None;
        sim.post_token_balances = None;

        assert_eq!(
            sol_changes(&sim, &keys()).unwrap_err().to_string(),
            "the RPC returned no SOL balances"
        );
        assert_eq!(
            token_changes(&sim, &keys()).unwrap_err().to_string(),
            "the RPC returned no token balances"
        );
    }

    #[test]
    fn sol_changes_reject_a_different_account_count() {
        let keys: Vec<Pubkey> = keys().into_iter().take(7).collect();

        assert_eq!(
            sol_changes(&agave_simulation(), &keys)
                .unwrap_err()
                .to_string(),
            "the RPC returned SOL balances for a different set of accounts"
        );
    }

    #[test]
    fn finds_the_token_accounts_a_signer_owns() {
        let keys = keys();
        let payer = Pubkey::from_str(PAYER).unwrap();

        let owned = token_accounts_owned_by(&agave_simulation(), &keys, &[payer]);

        assert_eq!(owned, HashSet::from([keys[3]]));
    }

    #[test]
    fn formats_amounts() {
        assert_eq!(format_amount(-1_500_000, 6), "-1.500000");
        assert_eq!(
            format_amount(2_039_280, spl_token::native_mint::DECIMALS),
            "+0.002039280"
        );
        assert_eq!(format_amount(-7, 0), "-7");
        assert_eq!(
            format_units(5_000, spl_token::native_mint::DECIMALS),
            "0.000005000"
        );
        assert_eq!(
            format_amount(i128::MIN, 38),
            "-1.70141183460469231731687303715884105728"
        );
        assert_eq!(format_units(12, 39), "12 (native units, 39 decimals)");
    }
}
