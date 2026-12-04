import { BN } from "@coral-xyz/anchor";
import {
  PublicKey,
  Transaction,
  TransactionInstruction,
} from "@solana/web3.js";
import { assert } from "chai";
import {
  bankrunContext,
  bankrunProgram,
  bankRunProvider,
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
  endBorrowOrderCloseIx,
  placeWalletBorrowOrderIx,
  repayIx,
  startBorrowOrderCloseIx,
  withdrawIx,
} from "../../utils/user-instructions";
import { deriveBorrowOrderPda } from "../../utils/pdas";
import { LST_ATA } from "../../utils/mocks";
import { refreshPullOraclesBankrun } from "../../utils/bankrun-oracles";
import {
  advanceBankrunClock,
  processBankrunTransaction,
} from "../../utils/tools";
import { createThrowawayMarginfiAccount } from "../../utils/drift-utils";
import { INTEREST_MIN_WINDOW_SECONDS } from "../../utils/rate-readings";
import { aprToU32, u32_MAX, u64MAX_BN, utilToU32 } from "../../utils/types";
import {
  bnToBigIntSafe,
  divI80,
  I80F48_SCALE,
  mulI80,
  nativeToI80Scaled,
  toI80Scaled,
} from "../../utils/bn-utils";
import {
  assertBankrunTxFailed,
  getTokenBalance,
} from "../../utils/genericTests";

/**
 * `validate_asset_tags` pairs a staked bank with nothing but SOL, so a SOL borrow against an LST
 * deposit is the one shape in which a borrow order's close sells a staked deposit.
 */
describe("Borrow order that sells a staked deposit", () => {
  const group = stakedMarginfiGroup.publicKey;
  const solBank = stakedBankKeypairSol.publicKey;
  const BORROWED = new BN(0.05 * 10 ** ecosystem.wsolDecimals);
  const MAX_SLIPPAGE = 0.05;
  /** Under any rate the SOL bank charges, so the close is due once a window has passed. */
  const CLOSE_LEVEL = aprToU32(0.0001);

  /** The staked bank needs its LST mint, SOL pool and on-ramp alongside the oracle. */
  const stakedLegAccounts = () => [
    validators[0].bank,
    oracles.wsolOracle.publicKey,
    validators[0].splMint,
    validators[0].splSolPool,
    validators[0].splOnRampPool,
  ];
  const solLegAccounts = () => [solBank, oracles.wsolOracle.publicKey];

  // rootHooks populates `users` in its own hook, so these cannot be read at module load.
  let user: (typeof users)[number];
  let keeper: (typeof users)[number];
  let userAccount: PublicKey;
  let order: PublicKey;

  const send = (
    signer: (typeof users)[number],
    ixs: TransactionInstruction[],
    trySend = false,
  ) =>
    processBankrunTransaction(
      bankrunContext,
      new Transaction().add(...ixs),
      [signer.wallet],
      trySend,
    );

  const sharesIn = async (bank: PublicKey, side: "asset" | "liability") => {
    const acc = await bankrunProgram.account.marginfiAccount.fetch(userAccount);
    const balance = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(bank),
    );
    if (!balance) return 0n;
    return toI80Scaled(
      side === "asset" ? balance.assetShares : balance.liabilityShares,
    );
  };

  /** The atoms of the LST worth `lamports` of SOL at the pool's NAV per LST. */
  const lstWorth = async (lamports: bigint): Promise<bigint> => {
    const staked = await bankrunProgram.account.bank.fetch(validators[0].bank);
    const nav = toI80Scaled(staked.cache.priceMultiplier);
    return divI80(lamports * I80F48_SCALE, nav) / I80F48_SCALE;
  };

  /**
   * The keeper's close: withdraw `sold` atoms of the LST to sell, repay the whole SOL debt out of
   * the keeper's own, proof.
   */
  const sellCloseIxs = async (sold: bigint) => {
    const health = composeRemainingAccounts([
      stakedLegAccounts(),
      solLegAccounts(),
    ]);
    const fill = {
      group,
      marginfiAccount: userAccount,
      order,
      bank: solBank,
      assetBank: validators[0].bank,
      executor: keeper.wallet.publicKey,
    };
    return [
      await startBorrowOrderCloseIx(bankrunProgram, {
        ...fill,
        feePayer: keeper.wallet.publicKey,
        remaining: health,
      }),
      await withdrawIx(keeper.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: validators[0].bank,
        tokenAccount: keeper.accounts.get(LST_ATA),
        amount: new BN(sold.toString()),
        remaining: health,
      }),
      await repayIx(keeper.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: solBank,
        tokenAccount: keeper.wsolAccount,
        amount: new BN(0),
        repayAll: true,
      }),
      await endBorrowOrderCloseIx(bankrunProgram, {
        ...fill,
        pricedBanks: [
          { bank: validators[0].bank, accounts: stakedLegAccounts().slice(1) },
          { bank: solBank, accounts: solLegAccounts().slice(1) },
        ],
        // The repay closes the SOL balance, which leaves the LST alone on the account.
        remaining: stakedLegAccounts(),
      }),
    ];
  };

  before(async () => {
    [user, keeper] = [users[3], users[1]];
    await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);
    userAccount = await createThrowawayMarginfiAccount(user, group);
    [order] = deriveBorrowOrderPda(
      bankrunProgram.programId,
      userAccount,
      solBank,
    );
  });

  it("(user 3) lends LST and borrows SOL by hand", async () => {
    await send(user, [
      await depositIx(user.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: validators[0].bank,
        tokenAccount: user.accounts.get(LST_ATA),
        amount: new BN(1 * 10 ** ecosystem.wsolDecimals),
      }),
    ]);
    await send(user, [
      await borrowIx(user.mrgnBankrunProgram, {
        marginfiAccount: userAccount,
        bank: solBank,
        tokenAccount: user.wsolAccount,
        remaining: composeRemainingAccounts([
          stakedLegAccounts(),
          solLegAccounts(),
        ]),
        amount: BORROWED,
      }),
    ]);
  });

  it("places an order that only closes, with the staked bank as the collateral it sells", async () => {
    const owed = await sharesIn(solBank, "liability");
    await send(user, [
      await placeWalletBorrowOrderIx(bankrunProgram, {
        group,
        marginfiAccount: userAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bank: solBank,
        amount: u64MAX_BN,
        openBelowApr: null,
        closeAboveApr: CLOSE_LEVEL,
        windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
        collateralBank: validators[0].bank,
        maxSlippage: utilToU32(MAX_SLIPPAGE),
      }),
    ]);

    const placed = await bankrunProgram.account.borrowOrder.fetch(order);
    assert.isTrue(placed.collateralBank.equals(validators[0].bank));
    assert.equal(placed.maxSlippage, utilToU32(MAX_SLIPPAGE));
    assert.equal(toI80Scaled(placed.liabilityShares), owed);
    const bank = await bankrunProgram.account.bank.fetch(solBank);
    const debt = mulI80(owed, toI80Scaled(bank.liabilityShareValue));
    // `filled` is the debt taken over, rounded to the nearest atom.
    assert.equal(
      bnToBigIntSafe(placed.filled),
      (debt + I80F48_SCALE / 2n) / I80F48_SCALE,
    );
  });

  it("(keeper) cannot sell the whole max slippage at the pool's NAV - BorrowOrderExcessCollateral", async () => {
    // The placement's reading of the SOL bank is one window old after this step.
    await advanceBankrunClock(bankrunContext, INTEREST_MIN_WINDOW_SECONDS);
    await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);

    // A sale prices the LST at the top of the oracle's band and the SOL at the bottom, so the
    // unbiased NAV overstates what the payment allows.
    const placed = await bankrunProgram.account.borrowOrder.fetch(order);
    const worth = await lstWorth(bnToBigIntSafe(placed.filled));
    const allowed = (worth * BigInt(utilToU32(MAX_SLIPPAGE))) / BigInt(u32_MAX);
    const result = await send(
      keeper,
      await sellCloseIxs(worth + allowed),
      true,
    );
    assertBankrunTxFailed(result, 7026);
  });

  it("(keeper) closes the order by selling LST worth the SOL it repays", async () => {
    const placed = await bankrunProgram.account.borrowOrder.fetch(order);
    const sold = await lstWorth(bnToBigIntSafe(placed.filled));
    const keeperLst = () =>
      getTokenBalance(bankRunProvider, keeper.accounts.get(LST_ATA));
    const [heldBefore, keeperBefore] = [
      await sharesIn(validators[0].bank, "asset"),
      await keeperLst(),
    ];
    await send(keeper, await sellCloseIxs(sold));

    assert.equal(await sharesIn(solBank, "liability"), 0n);
    // A staked bank lends nothing out, so a share of it is one atom of the LST.
    const staked = await bankrunProgram.account.bank.fetch(validators[0].bank);
    assert.equal(toI80Scaled(staked.assetShareValue), I80F48_SCALE);
    assert.equal(
      heldBefore - (await sharesIn(validators[0].bank, "asset")),
      nativeToI80Scaled(new BN(sold.toString())),
    );
    assert.equal(BigInt((await keeperLst()) - keeperBefore), sold);
    const closed = await bankrunProgram.account.borrowOrder.fetch(order);
    assert.equal(bnToBigIntSafe(closed.filled), 0n);
    assert.equal(toI80Scaled(closed.liabilityShares), 0n);
  });
});
