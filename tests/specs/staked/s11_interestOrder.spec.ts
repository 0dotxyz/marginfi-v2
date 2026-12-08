import { BN } from "@coral-xyz/anchor";
import {
  ComputeBudgetProgram,
  PublicKey,
  Transaction,
} from "@solana/web3.js";
import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import { assert } from "chai";
import {
  bankrunContext,
  bankrunProgram,
  banksClient,
  ecosystem,
  oracles,
  stakedBankKeypairSol,
  stakedMarginfiGroup,
  users,
  validators,
} from "../../rootHooks";
import {
  borrowIx,
  composeRemainingAccounts,
  depositIx,
  endExecuteOrderIx,
  placeInterestOrderIx,
  pulseBankPrice,
  repayIx,
  startExecuteOrderIx,
  withdrawIx,
} from "../../utils/user-instructions";
import { deriveExecuteOrderPda, deriveOrderPda } from "../../utils/pdas";
import { LST_ATA } from "../../utils/mocks";
import { refreshPullOraclesBankrun } from "../../utils/bankrun-oracles";
import { getBankrunBlockhash, setGroupKeeper } from "../../utils/tools";
import { createThrowawayMarginfiAccount } from "../../utils/drift-utils";
import {
  bigIntToBnSafe,
  bnToBigIntSafe,
  divI80,
  I80F48_SCALE,
  nativeToI80Scaled,
  toI80Scaled,
} from "../../utils/bn-utils";

/**
 * An LST lend against a SOL borrow, the one pair `validate_asset_tags` admits for a staked bank.
 * A staked bank pays its lenders no rate, and the pair's carry is what the SOL borrow costs.
 */
describe("Interest trigger on a staked asset balance", () => {
  const solBank = stakedBankKeypairSol.publicKey;
  const BORROWED = new BN(0.05 * 10 ** ecosystem.wsolDecimals);

  /** The staked bank needs its LST mint, SOL pool and on-ramp alongside the oracle. */
  const stakedLegAccounts = () => [
    validators[0].bank,
    oracles.wsolOracle.publicKey, // the staked bank prices off the wsol oracle too
    validators[0].splMint,
    validators[0].splSolPool,
    validators[0].splOnRampPool,
  ];

  // rootHooks populates `users` in its own hook, so these cannot be read at module load.
  let user: (typeof users)[number];
  let keeper: (typeof users)[number];
  let userAccount: PublicKey;
  let order: PublicKey;

  before(async () => {
    [user, keeper] = [users[3], users[1]];
    await setGroupKeeper(stakedMarginfiGroup.publicKey, keeper.wallet.publicKey);
    await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);

    // A fresh account, so the health check here depends only on the LST position this spec opens
    // and not on what s01-s10 left on this user.
    userAccount = await createThrowawayMarginfiAccount(
      user,
      stakedMarginfiGroup.publicKey,
    );
  });

  it("(user 3) re-opens an LST lend against a SOL borrow", async () => {
    const depositTx = new Transaction().add(
      await depositIx(user.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: validators[0].bank,
        tokenAccount: user.accounts.get(LST_ATA),
        amount: new BN(1 * 10 ** ecosystem.wsolDecimals),
      }),
    );
    depositTx.recentBlockhash = await getBankrunBlockhash(bankrunContext);
    depositTx.sign(user.wallet);
    await banksClient.processTransaction(depositTx);

    const borrowTx = new Transaction().add(
      await borrowIx(user.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: solBank,
        tokenAccount: user.wsolAccount,
        remaining: composeRemainingAccounts([
          stakedLegAccounts(),
          [solBank, oracles.wsolOracle.publicKey],
        ]),
        amount: BORROWED,
      }),
    );
    borrowTx.recentBlockhash = await getBankrunBlockhash(bankrunContext);
    borrowTx.sign(user.wallet);
    await banksClient.processTransaction(borrowTx);
  });

  it("places an interest order on the staked pair with no accounts beyond a plain order", async () => {
    const bankKeys = [validators[0].bank, solBank];
    const placeTx = new Transaction().add(
      await placeInterestOrderIx(bankrunProgram, {
        marginfiAccount: userAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bankKeys,
        trigger: {
          stopLoss: { threshold: bigNumberToWrappedI80F48(1), maxSlippage: 0 },
        },
        interest: {
          exitBudgetSeconds: null,
          minNegativeApr: null,
        },
      }),
    );
    placeTx.recentBlockhash = await getBankrunBlockhash(bankrunContext);
    placeTx.sign(user.wallet);
    await banksClient.processTransaction(placeTx);

    [order] = deriveOrderPda(bankrunProgram.programId, userAccount, bankKeys);
    const fetched = await bankrunProgram.account.order.fetch(order);
    assert.equal(fetched.interestFlags, 1);
  });

  it("(keeper) unwinds the staked pair on what the SOL borrow costs", async () => {
    await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);
    const lstShares = async () => {
      const acc =
        await bankrunProgram.account.marginfiAccount.fetch(userAccount);
      const balance = acc.lendingAccount.balances.find(
        (b: any) => b.active !== 0 && b.bankPk.equals(validators[0].bank),
      );
      return toI80Scaled(balance.assetShares);
    };
    const heldBefore = await lstShares();
    // Pricing the staked bank records the pool's value per LST on it.
    const pulseTx = new Transaction().add(
      await pulseBankPrice(bankrunProgram, {
        bank: validators[0].bank,
        remaining: stakedLegAccounts().slice(1),
      }),
    );
    pulseTx.recentBlockhash = await getBankrunBlockhash(bankrunContext);
    pulseTx.sign(keeper.wallet);
    await banksClient.processTransaction(pulseTx);
    const staked = await bankrunProgram.account.bank.fetch(validators[0].bank);
    const nav = toI80Scaled(staked.cache.priceMultiplier);
    // Nine tenths of the LST the repaid SOL is worth, so the unwind costs the position nothing.
    const repaidLamports = bnToBigIntSafe(BORROWED);
    const worth = divI80(repaidLamports * I80F48_SCALE, nav) / I80F48_SCALE;
    const taken = bigIntToBnSafe((worth * 9n) / 10n);

    const group = stakedMarginfiGroup.publicKey;
    const [executeRecord] = deriveExecuteOrderPda(
      bankrunProgram.programId,
      order,
    );
    const start = await startExecuteOrderIx(bankrunProgram, {
      group,
      marginfiAccount: userAccount,
      feePayer: keeper.wallet.publicKey,
      executor: keeper.wallet.publicKey,
      order,
      // The staked bank's block leads the account's health accounts.
      remaining: [
        ...stakedLegAccounts(),
        ...composeRemainingAccounts([
          stakedLegAccounts(),
          [solBank, oracles.wsolOracle.publicKey],
        ]),
      ],
      bankWritable: [validators[0].bank, solBank],
    });
    const repay = await repayIx(keeper.mrgnBankrunProgram, {
      marginfiAccount: userAccount,
      bank: solBank,
      tokenAccount: keeper.wsolAccount,
      amount: new BN(0),
      repayAll: true,
    });
    // The repay closes the SOL balance, which leaves the LST alone on the account.
    const withdraw = await withdrawIx(keeper.mrgnBankrunProgram, {
      marginfiAccount: userAccount,
      bank: validators[0].bank,
      tokenAccount: keeper.accounts.get(LST_ATA),
      amount: taken,
      remaining: stakedLegAccounts(),
    });
    const end = await endExecuteOrderIx(bankrunProgram, {
      group,
      marginfiAccount: userAccount,
      executor: keeper.wallet.publicKey,
      order,
      executeRecord,
      feeRecipient: keeper.wallet.publicKey,
      remaining: stakedLegAccounts(),
    });
    const tx = new Transaction().add(
      ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
      start,
      repay,
      withdraw,
      end,
    );
    tx.recentBlockhash = await getBankrunBlockhash(bankrunContext);
    tx.sign(keeper.wallet);
    await banksClient.processTransaction(tx);

    assert.isNull(await bankrunProgram.account.order.fetchNullable(order));
    const acc = await bankrunProgram.account.marginfiAccount.fetch(userAccount);
    assert.isUndefined(
      acc.lendingAccount.balances.find(
        (b: any) => b.active !== 0 && b.bankPk.equals(solBank),
      ),
      "the SOL borrow is closed",
    );
    // A staked bank lends nothing out, so a share of it is one atom of the LST.
    assert.equal(heldBefore - (await lstShares()), nativeToI80Scaled(taken));
  });
});
