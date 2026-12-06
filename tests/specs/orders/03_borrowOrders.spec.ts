import { BN, Program } from "@coral-xyz/anchor";
import {
  ComputeBudgetProgram,
  Keypair,
  PublicKey,
  SYSVAR_INSTRUCTIONS_PUBKEY,
  Transaction,
} from "@solana/web3.js";
import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import { createMintToInstruction } from "@solana/spl-token";
import { assert } from "chai";
import { Marginfi } from "../../../target/types/marginfi";
import {
  bankrunContext,
  bankrunProgram,
  ecosystem,
  groupAdmin,
  oracles,
  users,
} from "../../rootHooks";
import {
  borrowIx,
  cancelBorrowOrderIx,
  closeBorrowOrderIx,
  composeRemainingAccounts,
  depositIx,
  endBorrowOrderCloseIx,
  endBorrowOrderOpenIx,
  placeBorrowOrderIx,
  placeReverseBorrowOrderIx,
  placeWalletBorrowOrderIx,
  PricedBank,
  pricedBankMetas,
  repayIx,
  startBorrowOrderCloseIx,
  startBorrowOrderOpenIx,
  updateBorrowOrderIx,
  withdrawIx,
} from "../../utils/user-instructions";
import { groupInitialize } from "../../utils/group-instructions";
import {
  addBankWithSeedAndOracle,
  advanceBankrunClock,
  buildHealthRemainingAccounts,
} from "../../utils/tools";
import { createThrowawayMarginfiAccount } from "../../utils/drift-utils";
import {
  deriveBankWithSeed,
  deriveBorrowOrderPda,
  deriveRebalanceFeePool,
  deriveRebalanceOrder,
  deriveRebalanceRecord,
} from "../../utils/pdas";
import {
  INTEREST_MAX_WINDOW_SECONDS,
  INTEREST_MIN_WINDOW_SECONDS,
  seedRateHistory,
} from "../../utils/rate-readings";
import {
  aprToU32,
  expectFailedTxWithError,
  getTokenBalance,
} from "../../utils/genericTests";
import {
  bnToBigIntSafe,
  divI80,
  I80F48_SCALE,
  mulI80,
  nativeToI80Scaled,
  toI80Scaled,
} from "../../utils/bn-utils";
import {
  defaultInterestRateConfigRaw,
  I80F48_ZERO,
  u64MAX_BN,
  utilToU32,
} from "../../utils/types";

/**
 * Steps the shared clock past a rate window, so this lives in the orders mocha process (see the
 * `all-tests` note in Anchor.toml) with its own group and banks.
 */
describe("Borrow orders", () => {
  let program: Program<Marginfi>;

  const borrowGroup = Keypair.generate();
  const group = borrowGroup.publicKey;
  const usdcMint = ecosystem.usdcMint.publicKey;
  const wsolMint = ecosystem.wsolMint.publicKey;
  const SOL_SEED = new BN(9_101);
  const USDC_SEED = new BN(9_102);
  const USDC_DST_SEED = new BN(9_103);
  const USDC_ALT_SEED = new BN(9_104);
  const USDC_EXTRA_SEED = new BN(9_105);

  let solBank: PublicKey; // the borrower's collateral
  let usdcBank: PublicKey; // the bank borrowed from
  let usdcDstBank: PublicKey; // a second USDC bank an order deposits into
  let usdcAltBank: PublicKey; // a third USDC bank the reverse order also lists
  let usdcExtraBank: PublicKey; // a fourth USDC bank, listed and unlisted on a live order
  let owner: (typeof users)[number];
  let lender: (typeof users)[number];
  let keeper: (typeof users)[number];
  let ownerAcc: PublicKey;
  let keeperAcc: PublicKey; // doubles as the third-party borrower that moves the rate
  let lenderAcc: PublicKey;
  let order: PublicKey;

  const FLOAT = new BN(10_000 * 10 ** ecosystem.usdcDecimals);
  /** Lent into the third bank, and half of it borrowed back out: the bank then pays a supply rate. */
  const ALT_FLOAT = new BN(1_000 * 10 ** ecosystem.usdcDecimals);
  const ALT_BORROW = new BN(500 * 10 ** ecosystem.usdcDecimals);
  /** The whole order fills in one go, which is what a fill under an idle bank must take. */
  const AMOUNT = new BN(100 * 10 ** ecosystem.usdcDecimals);
  const PART = new BN(40 * 10 ** ecosystem.usdcDecimals);
  /** Lifts utilization past 70%, which the test curve prices at ~170%, over the close level. */
  const SPIKE = new BN(7_000 * 10 ** ecosystem.usdcDecimals);
  const CLOSE_LEVEL = aprToU32(1.2);
  /** A sale may take 5% over what it repays. */
  const MAX_SLIPPAGE = utilToU32(0.05);

  const oracleFor = (bank: PublicKey) =>
    bank.equals(solBank)
      ? oracles.wsolOracle.publicKey
      : oracles.usdcOracle.publicKey;

  /** The block that prices a native USDC bank: the bank, then its oracle. */
  const priced = (bank: PublicKey): PricedBank => ({
    bank,
    accounts: [oracleFor(bank)],
  });

  const rebalanceOrderOf = (account: PublicKey) =>
    deriveRebalanceOrder(program.programId, account, usdcMint)[0];

  /**
   * A wallet order, or with `destinationBanks` a borrow order (one) or a reverse order (more).
   * `openBelowApr: null` places an order that only closes the borrow it takes over.
   */
  const place = async (args: {
    bank?: PublicKey;
    amount?: BN;
    windowSeconds?: number | null;
    destinationBanks?: PublicKey[];
    openBelowApr?: number | null;
    closeAboveApr?: number;
    openAboveSpread?: number;
    closeBelowSpread?: number;
    collateralBank?: PublicKey;
    maxSlippage?: number;
  }) => {
    const bank = args.bank ?? usdcBank;
    const shared = {
      group,
      marginfiAccount: ownerAcc,
      authority: owner.wallet.publicKey,
      feePayer: owner.wallet.publicKey,
      bank,
      amount: args.amount ?? AMOUNT,
      openBelowApr:
        args.openBelowApr === undefined ? aprToU32(1) : args.openBelowApr,
      closeAboveApr: args.closeAboveApr,
      cooldownSeconds: 0,
      windowSeconds: args.windowSeconds,
    };
    const listed = args.destinationBanks ?? [];
    const ix =
      listed.length === 0
        ? await placeWalletBorrowOrderIx(program, {
            ...shared,
            collateralBank: args.collateralBank,
            maxSlippage: args.maxSlippage,
          })
        : listed.length === 1
          ? await placeBorrowOrderIx(program, {
              ...shared,
              openAboveSpread: args.openAboveSpread,
              closeBelowSpread: args.closeBelowSpread,
              destinationBank: listed[0],
            })
          : await placeReverseBorrowOrderIx(program, {
              ...shared,
              mint: usdcMint,
              destinationBanks: listed,
            });
    await owner.mrgnProgram.provider.sendAndConfirm(new Transaction().add(ix));
    return deriveBorrowOrderPda(program.programId, ownerAcc, bank)[0];
  };

  /**
   * Cancel an order that holds no borrow, or with `cancel` unset close one whatever it holds. A
   * reverse order goes with the rebalance order it was placed with.
   */
  const remove = async (target: PublicKey, cancel: boolean) => {
    const fetched = await program.account.borrowOrder.fetch(target);
    const reverse = !fetched.rebalanceOrder.equals(PublicKey.default);
    const args = {
      marginfiAccount: ownerAcc,
      authority: owner.wallet.publicKey,
      order: target,
      rebalanceOrder: reverse ? fetched.rebalanceOrder : null,
      feeRecipient: owner.wallet.publicKey,
    };
    const ix = cancel
      ? await cancelBorrowOrderIx(program, args)
      : await closeBorrowOrderIx(program, args);
    await owner.mrgnProgram.provider.sendAndConfirm(new Transaction().add(ix));
  };
  const cancel = (target: PublicKey) => remove(target, true);
  const closeOrder = (target: PublicKey) => remove(target, false);

  /** An update of the order by its authority. `banks` replace the ones it names. */
  const update = async (
    args: Partial<Parameters<typeof updateBorrowOrderIx>[1]>,
  ) => {
    const fetched = await program.account.borrowOrder.fetch(order);
    const reverse = !fetched.rebalanceOrder.equals(PublicKey.default);
    const ix = await updateBorrowOrderIx(program, {
      marginfiAccount: ownerAcc,
      authority: owner.wallet.publicKey,
      order,
      bank: usdcBank,
      rebalanceOrder: reverse ? fetched.rebalanceOrder : null,
      ...args,
    });
    await owner.mrgnProgram.provider.sendAndConfirm(new Transaction().add(ix));
  };

  /** What the borrower holds in `bank`, in asset shares scaled by 2^48. */
  const assetSharesIn = async (bank: PublicKey): Promise<bigint> => {
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    const balance = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(bank),
    );
    return balance ? toI80Scaled(balance.assetShares) : 0n;
  };

  /**
   * The keeper's fill through the sandwich. An order that lists banks deposits into the one
   * holding its deposit, or into `into` while the account holds under one share there.
   */
  const fill = async (amount: BN, into: PublicKey = usdcDstBank) => {
    const fetched = await program.account.borrowOrder.fetch(order);
    const listed: PublicKey[] = fetched.destinationBanks.slice(
      0,
      fetched.destinationBankCount,
    );
    const deposits = listed.length > 0;
    const picked = (await assetSharesIn(fetched.depositBank)) >= I80F48_SCALE;
    const destination = picked ? fetched.depositBank : into;
    const opened = deposits ? [usdcBank, destination] : [usdcBank];
    // A fill that deposits prices its destination alone.
    const pricedBanks = (deposits ? [destination] : []).map(priced);

    const start = await startBorrowOrderOpenIx(program, {
      group,
      marginfiAccount: ownerAcc,
      order,
      bank: usdcBank,
      assetBank: deposits ? destination : null,
      executor: keeper.wallet.publicKey,
      feePayer: keeper.wallet.publicKey,
    });
    // A wallet fill is pinned to the authority's ATA; one that deposits flows through the keeper's.
    const borrow = await borrowIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcBank,
      tokenAccount: deposits ? keeper.usdcAccount : owner.usdcAccount,
      amount,
      remaining: await buildHealthRemainingAccounts(ownerAcc, {
        includedBankPks: [usdcBank],
      }),
    });
    const legs = [start, borrow];
    if (deposits) {
      legs.push(
        await depositIx(keeper.mrgnProgram, {
          marginfiAccount: ownerAcc,
          bank: destination,
          tokenAccount: keeper.usdcAccount,
          amount,
          depositUpToLimit: false,
        }),
      );
    }
    legs.push(
      await endBorrowOrderOpenIx(program, {
        group,
        marginfiAccount: ownerAcc,
        order,
        bank: usdcBank,
        assetBank: deposits ? destination : null,
        executor: keeper.wallet.publicKey,
        pricedBanks,
        remaining: await buildHealthRemainingAccounts(ownerAcc, {
          includedBankPks: opened,
        }),
      }),
    );
    await keeper.mrgnProgram.provider.sendAndConfirm!(
      new Transaction().add(...legs),
    );
  };

  /** The keeper's close through the sandwich: destination withdraw, repay, proof. */
  const close = async (amount: BN) => {
    const start = await startBorrowOrderCloseIx(program, {
      group,
      marginfiAccount: ownerAcc,
      order,
      bank: usdcBank,
      assetBank: usdcDstBank,
      executor: keeper.wallet.publicKey,
      feePayer: keeper.wallet.publicKey,
    });
    const withdraw = await withdrawIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcDstBank,
      tokenAccount: keeper.usdcAccount,
      amount,
      remaining: await buildHealthRemainingAccounts(ownerAcc),
    });
    const repay = await repayIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcBank,
      tokenAccount: keeper.usdcAccount,
      amount,
    });
    const end = await endBorrowOrderCloseIx(program, {
      group,
      marginfiAccount: ownerAcc,
      order,
      bank: usdcBank,
      assetBank: usdcDstBank,
      executor: keeper.wallet.publicKey,
      pricedBanks: [priced(usdcDstBank)],
      remaining: await buildHealthRemainingAccounts(ownerAcc),
    });
    await keeper.mrgnProgram.provider.sendAndConfirm!(
      new Transaction().add(start, withdraw, repay, end),
    );
  };

  /**
   * The keeper's close of a wallet order: withdraw `sold` lamports of the borrower's SOL to sell,
   * repay the whole USDC debt out of the keeper's own, proof.
   */
  const sellClose = async (sold: BN) => {
    const health = await buildHealthRemainingAccounts(ownerAcc);
    const start = await startBorrowOrderCloseIx(program, {
      group,
      marginfiAccount: ownerAcc,
      order,
      bank: usdcBank,
      assetBank: solBank,
      executor: keeper.wallet.publicKey,
      feePayer: keeper.wallet.publicKey,
      remaining: health,
    });
    const withdraw = await withdrawIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: solBank,
      tokenAccount: keeper.wsolAccount,
      amount: sold,
      remaining: health,
    });
    const repay = await repayIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcBank,
      tokenAccount: keeper.usdcAccount,
      amount: new BN(0),
      repayAll: true,
    });
    const end = await endBorrowOrderCloseIx(program, {
      group,
      marginfiAccount: ownerAcc,
      order,
      bank: usdcBank,
      assetBank: solBank,
      executor: keeper.wallet.publicKey,
      pricedBanks: [priced(solBank), priced(usdcBank)],
      remaining: await buildHealthRemainingAccounts(ownerAcc, {
        excludedBankPks: [usdcBank],
      }),
    });
    await keeper.mrgnProgram.provider.sendAndConfirm!(
      new Transaction().add(start, withdraw, repay, end),
    );
  };

  const liabilitySharesIn = async (bank: PublicKey): Promise<bigint> => {
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    const balance = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(bank),
    );
    return balance ? toI80Scaled(balance.liabilityShares) : 0n;
  };

  before(async () => {
    program = bankrunProgram;
    [owner, keeper, lender] = [users[0], users[1], users[2]];
    [solBank] = deriveBankWithSeed(
      program.programId,
      group,
      wsolMint,
      SOL_SEED,
    );
    [usdcBank] = deriveBankWithSeed(
      program.programId,
      group,
      usdcMint,
      USDC_SEED,
    );
    [usdcDstBank] = deriveBankWithSeed(
      program.programId,
      group,
      usdcMint,
      USDC_DST_SEED,
    );
    [usdcAltBank] = deriveBankWithSeed(
      program.programId,
      group,
      usdcMint,
      USDC_ALT_SEED,
    );
    [usdcExtraBank] = deriveBankWithSeed(
      program.programId,
      group,
      usdcMint,
      USDC_EXTRA_SEED,
    );

    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await groupInitialize(program, {
          marginfiGroup: group,
          admin: groupAdmin.wallet.publicKey,
        }),
      ),
      [borrowGroup],
    );

    const config = {
      // Room for the collateral the third-party borrower posts.
      depositLimit: new BN(1_000_000_000_000),
      // The u16 ceiling, ~18h, outlasts every clock step this spec takes.
      oracleMaxAge: 65_535,
    };
    // A borrow order needs a bank with no origination fee, and the third bank is borrowed from
    // and repaid in full below. The other banks keep the default 1%.
    const noOriginationFee = {
      ...defaultInterestRateConfigRaw(),
      protocolOriginationFee: I80F48_ZERO,
    };
    for (const [mint, seed, bank] of [
      [wsolMint, SOL_SEED, solBank],
      [usdcMint, USDC_SEED, usdcBank],
      [usdcMint, USDC_DST_SEED, usdcDstBank],
      [usdcMint, USDC_ALT_SEED, usdcAltBank],
      [usdcMint, USDC_EXTRA_SEED, usdcExtraBank],
    ] as [PublicKey, BN, PublicKey][]) {
      await addBankWithSeedAndOracle(
        group,
        mint,
        seed,
        bank,
        oracleFor(bank),
        bank.equals(usdcBank) || bank.equals(usdcAltBank)
          ? { ...config, interestRateConfig: noOriginationFee }
          : config,
      );
    }

    ownerAcc = await createThrowawayMarginfiAccount(owner, group);
    keeperAcc = await createThrowawayMarginfiAccount(keeper, group);
    lenderAcc = await createThrowawayMarginfiAccount(lender, group);

    const mintAuth = bankrunContext.payer.publicKey;
    await bankrunProgram.provider.sendAndConfirm!(
      new Transaction().add(
        createMintToInstruction(
          wsolMint,
          owner.wsolAccount,
          mintAuth,
          100 * 10 ** ecosystem.wsolDecimals,
        ),
        createMintToInstruction(
          wsolMint,
          keeper.wsolAccount,
          mintAuth,
          100 * 10 ** ecosystem.wsolDecimals,
        ),
        createMintToInstruction(
          usdcMint,
          lender.usdcAccount,
          mintAuth,
          bnToBigIntSafe(FLOAT.add(ALT_FLOAT)),
        ),
      ),
    );

    await lender.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await depositIx(lender.mrgnProgram, {
          marginfiAccount: lenderAcc,
          bank: usdcBank,
          tokenAccount: lender.usdcAccount,
          amount: FLOAT,
          depositUpToLimit: false,
        }),
      ),
    );
    await owner.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await depositIx(owner.mrgnProgram, {
          marginfiAccount: ownerAcc,
          bank: solBank,
          tokenAccount: owner.wsolAccount,
          amount: new BN(50 * 10 ** ecosystem.wsolDecimals),
          depositUpToLimit: false,
        }),
      ),
    );
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await depositIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: solBank,
          tokenAccount: keeper.wsolAccount,
          amount: new BN(100 * 10 ** ecosystem.wsolDecimals),
          depositUpToLimit: false,
        }),
      ),
    );
  });

  it("rejects a window outside the range the bank ring covers - BorrowOrderInvalidConfig", async () => {
    await expectFailedTxWithError(
      async () => {
        await place({ windowSeconds: INTEREST_MIN_WINDOW_SECONDS - 1 });
      },
      "BorrowOrderInvalidConfig",
      7000,
    );
    await expectFailedTxWithError(
      async () => {
        await place({ windowSeconds: INTEREST_MAX_WINDOW_SECONDS + 1 });
      },
      "BorrowOrderInvalidConfig",
      7000,
    );
  });

  it("rejects parking funds in the borrow bank itself - BorrowOrderInvalidConfig", async () => {
    await expectFailedTxWithError(
      async () => {
        await place({ destinationBanks: [usdcBank] });
      },
      "BorrowOrderInvalidConfig",
      7000,
    );
  });

  it("rejects a bank that charges an origination fee - BorrowOrderOriginationFee", async () => {
    await expectFailedTxWithError(
      async () => {
        await place({ bank: usdcDstBank });
      },
      "BorrowOrderOriginationFee",
      7019,
    );
  });

  it("places a wallet-destination order, live from placement", async () => {
    order = await place({ windowSeconds: INTEREST_MIN_WINDOW_SECONDS });
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.isTrue(fetched.bank.equals(usdcBank));
    assert.equal(bnToBigIntSafe(fetched.amount), bnToBigIntSafe(AMOUNT));
    assert.equal(bnToBigIntSafe(fetched.filled), 0n);
    assert.equal(fetched.windowSeconds, INTEREST_MIN_WINDOW_SECONDS);
    assert.equal(fetched.openBelowApr, aprToU32(1));
    assert.equal(fetched.flags, 1); // DESTINATION_WALLET
    assert.equal(fetched.destinationBankCount, 0);
    assert.isTrue(fetched.depositBank.equals(PublicKey.default));
    assert.isTrue(fetched.collateralBank.equals(PublicKey.default));
  });

  it("updates the order in place", async () => {
    await update({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS * 2,
      openBelowApr: aprToU32(0.5),
    });
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.windowSeconds, INTEREST_MIN_WINDOW_SECONDS * 2);
    assert.equal(fetched.openBelowApr, aprToU32(0.5));

    // Back to the minimum window for the fills below.
    await update({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      openBelowApr: aprToU32(1),
    });
  });

  it("an update cannot give a wallet order a close level with no bank to sell - BorrowOrderNoCloseSide", async () => {
    await expectFailedTxWithError(
      async () => {
        await update({ closeAboveApr: CLOSE_LEVEL });
      },
      "BorrowOrderNoCloseSide",
      7005,
    );
  });

  it("an update gives a wallet order a close level with its collateral bank, and takes it away", async () => {
    await update({
      closeAboveApr: CLOSE_LEVEL,
      maxSlippage: MAX_SLIPPAGE,
      banks: [solBank],
    });
    let fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.closeAboveApr, CLOSE_LEVEL);
    assert.equal(fetched.maxSlippage, MAX_SLIPPAGE);
    assert.isTrue(fetched.collateralBank.equals(solBank));

    await update({ closeAboveApr: 0 });
    fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.closeAboveApr, 0);
    assert.equal(fetched.maxSlippage, 0);
    assert.isTrue(fetched.collateralBank.equals(PublicKey.default));
  });

  it("cannot fill before the bank's reading is a window old - RateHistoryTooShort", async () => {
    await advanceBankrunClock(bankrunContext, INTEREST_MIN_WINDOW_SECONDS - 60);
    await expectFailedTxWithError(
      async () => {
        await fill(AMOUNT);
      },
      "RateHistoryTooShort",
      6145,
    );
  });

  it("refuses a wallet fill that delivers to the keeper - BorrowOrderWrongDestination", async () => {
    await advanceBankrunClock(bankrunContext, 120);
    await expectFailedTxWithError(
      async () => {
        const start = await startBorrowOrderOpenIx(program, {
          group,
          marginfiAccount: ownerAcc,
          order,
          bank: usdcBank,
          executor: keeper.wallet.publicKey,
          feePayer: keeper.wallet.publicKey,
        });
        const borrow = await borrowIx(keeper.mrgnProgram, {
          marginfiAccount: ownerAcc,
          bank: usdcBank,
          tokenAccount: keeper.usdcAccount,
          amount: AMOUNT,
          remaining: await buildHealthRemainingAccounts(ownerAcc, {
            includedBankPks: [usdcBank],
          }),
        });
        const end = await endBorrowOrderOpenIx(program, {
          group,
          marginfiAccount: ownerAcc,
          order,
          bank: usdcBank,
          assetBank: null,
          executor: keeper.wallet.publicKey,
          remaining: await buildHealthRemainingAccounts(ownerAcc, {
            includedBankPks: [usdcBank],
          }),
        });
        await keeper.mrgnProgram.provider.sendAndConfirm!(
          new Transaction().add(start, borrow, end),
        );
      },
      "BorrowOrderWrongDestination",
      7011,
    );
  });

  it("(keeper) an order that fills to health is not full at its amount - BorrowOrderFillNotMaximal", async () => {
    await update({ fillToHealth: true });
    let fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.flags, 3); // DESTINATION_WALLET | FILL_TO_HEALTH
    // The borrower's SOL carries far more than the 100 USDC the order names.
    await expectFailedTxWithError(
      async () => {
        await fill(AMOUNT);
      },
      "BorrowOrderFillNotMaximal",
      7015,
    );

    // Turned off before any fill, the order keeps the amount it was placed with.
    await update({ fillToHealth: false });
    fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.flags, 1);
    assert.equal(bnToBigIntSafe(fetched.amount), bnToBigIntSafe(AMOUNT));
  });

  it("fills through the keeper sandwich once the window has passed", async () => {
    const usdcBefore = await getTokenBalance(
      owner.mrgnProgram.provider as any,
      owner.usdcAccount,
    );
    await fill(AMOUNT);

    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(bnToBigIntSafe(fetched.filled), bnToBigIntSafe(AMOUNT));

    const usdcAfter = await getTokenBalance(
      owner.mrgnProgram.provider as any,
      owner.usdcAccount,
    );
    assert.equal(
      BigInt(usdcAfter) - BigInt(usdcBefore),
      bnToBigIntSafe(AMOUNT),
    );
    // At a share value of 1 the debt is the fill, with no origination fee on top.
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    const liab = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(usdcBank),
    );
    const bank = await program.account.bank.fetch(usdcBank);
    assert.equal(toI80Scaled(bank.liabilityShareValue), I80F48_SCALE);
    assert.equal(
      toI80Scaled(liab.liabilityShares),
      bnToBigIntSafe(AMOUNT) << 48n,
    );
  });

  it("cannot cancel an order that holds a borrow - BorrowOrderHoldsBorrow", async () => {
    await expectFailedTxWithError(
      async () => {
        await cancel(order);
      },
      "BorrowOrderHoldsBorrow",
      7023,
    );
  });

  it("closes the order and returns rent, leaving its borrow on the account", async () => {
    const owed = await liabilitySharesIn(usdcBank);
    await closeOrder(order);
    assert.isNull(await program.account.borrowOrder.fetchNullable(order));
    assert.equal(await liabilitySharesIn(usdcBank), owed);
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    assert.equal(acc.activeOrders, 0);
  });

  it("places a reverse order that lists two banks, with none picked yet", async () => {
    order = await place({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      destinationBanks: [usdcDstBank, usdcAltBank],
      closeAboveApr: CLOSE_LEVEL,
    });
    const placed = await program.account.borrowOrder.fetch(order);
    assert.equal(placed.destinationBankCount, 2);
    assert.isTrue(placed.destinationBanks[0].equals(usdcDstBank));
    assert.isTrue(placed.destinationBanks[1].equals(usdcAltBank));
    assert.isTrue(placed.depositBank.equals(PublicKey.default));
    assert.equal(placed.closeAboveApr, CLOSE_LEVEL);
    assert.equal(placed.flags, 0);

    // It is placed with the account's rebalance order for USDC, over the same banks.
    const rebalanceOrderKey = rebalanceOrderOf(ownerAcc);
    assert.isTrue(placed.rebalanceOrder.equals(rebalanceOrderKey));
    const rebalanceOrder =
      await program.account.rebalanceOrder.fetch(rebalanceOrderKey);
    assert.equal(rebalanceOrder.flags, 1); // REVERSE
    assert.equal(rebalanceOrder.allowedBankCount, 2);
    assert.isTrue(rebalanceOrder.allowedBanks[0].equals(usdcDstBank));
    assert.isTrue(rebalanceOrder.allowedBanks[1].equals(usdcAltBank));
    assert.isTrue(rebalanceOrder.mint.equals(usdcMint));
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    assert.equal(acc.activeOrders, 2);
  });

  it("(keeper) cannot fill into a listed bank other than the first, though it pays more - BorrowOrderLegBankMismatch", async () => {
    // The third bank is lent out, so it pays a supply rate while the second sits idle.
    await lender.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await depositIx(lender.mrgnProgram, {
          marginfiAccount: lenderAcc,
          bank: usdcAltBank,
          tokenAccount: lender.usdcAccount,
          amount: ALT_FLOAT,
          depositUpToLimit: false,
        }),
      ),
    );
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await borrowIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: usdcAltBank,
          tokenAccount: keeper.usdcAccount,
          amount: ALT_BORROW,
          remaining: composeRemainingAccounts([
            [solBank, oracleFor(solBank)],
            [usdcAltBank, oracleFor(usdcAltBank)],
          ]),
        }),
      ),
    );

    await expectFailedTxWithError(
      async () => {
        await fill(AMOUNT, usdcAltBank);
      },
      "BorrowOrderLegBankMismatch",
      7010,
    );

    // The loan is repaid in the same second it was taken, so both listed banks are idle again.
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await repayIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: usdcAltBank,
          tokenAccount: keeper.usdcAccount,
          amount: ALT_BORROW,
          repayAll: true,
        }),
      ),
    );
  });

  it("a reverse order deposits the borrowed funds into the first bank it lists", async () => {
    // The wallet fill above left its debt on the account; this fill adds to it.
    const sharesBefore = await liabilitySharesIn(usdcBank);
    await fill(AMOUNT, usdcDstBank);

    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    const deposit = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(usdcDstBank),
    );
    assert.isDefined(
      deposit,
      "the borrowed USDC should sit in the destination bank",
    );
    const dst = await program.account.bank.fetch(usdcDstBank);
    // A fresh bank's share value is exactly 1, so the shares are the native amount.
    assert.equal(toI80Scaled(dst.assetShareValue), 1n << 48n);
    assert.equal(
      toI80Scaled(deposit.assetShares) >> 48n,
      bnToBigIntSafe(AMOUNT),
    );
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.isTrue(fetched.depositBank.equals(usdcDstBank));
    assert.equal(
      toI80Scaled(fetched.liabilityShares),
      (await liabilitySharesIn(usdcBank)) - sharesBefore,
    );
  });

  it("cannot close while the rate sits under the close level - BorrowOrderRateNotHighEnough", async () => {
    await expectFailedTxWithError(
      async () => {
        await close(AMOUNT);
      },
      "BorrowOrderRateNotHighEnough",
      7013,
    );
  });

  it("closes from the destination once the rate has risen, taking all it holds", async () => {
    // A third party lifts utilization past 70% and holds it there for a window.
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await borrowIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: usdcBank,
          tokenAccount: keeper.usdcAccount,
          amount: SPIKE,
          remaining: composeRemainingAccounts([
            [solBank, oracleFor(solBank)],
            [usdcBank, oracleFor(usdcBank)],
          ]),
        }),
      ),
    );
    await advanceBankrunClock(bankrunContext, INTEREST_MIN_WINDOW_SECONDS);
    const sharesBefore = await liabilitySharesIn(usdcBank);
    const before = await program.account.borrowOrder.fetch(order);
    const orderSharesBefore = toI80Scaled(before.liabilityShares);

    // The destination holds the whole deposited amount, so a close must take all of it.
    await expectFailedTxWithError(
      async () => {
        await close(PART);
      },
      "BorrowOrderCloseIncomplete",
      7016,
    );
    await close(AMOUNT);

    const fetched = await program.account.borrowOrder.fetch(order);
    // The repay burns the closed amount's shares at the index the close accrued to; the principal
    // comes down by the same fraction.
    const bank = await program.account.bank.fetch(usdcBank);
    const burned = divI80(
      nativeToI80Scaled(AMOUNT),
      toI80Scaled(bank.liabilityShareValue),
    );
    assert.equal(await liabilitySharesIn(usdcBank), sharesBefore - burned);
    assert.equal(
      toI80Scaled(fetched.liabilityShares),
      orderSharesBefore - burned,
    );
    const leftScaled =
      (nativeToI80Scaled(before.filled) * (orderSharesBefore - burned)) /
      orderSharesBefore;
    assert.equal(
      bnToBigIntSafe(fetched.filled),
      (leftScaled + (1n << 47n)) >> 48n,
    );
    const acc = await program.account.marginfiAccount.fetch(ownerAcc);
    const deposit = acc.lendingAccount.balances.find(
      (b: any) => b.active !== 0 && b.bankPk.equals(usdcDstBank),
    );
    assert.equal(toI80Scaled(deposit.assetShares), 0n);

    // The order still holds the interest the close left, so it is closed, not cancelled. Its
    // rebalance order closes with it.
    await closeOrder(order);
    const closed = await bankrunContext.banksClient.getAccount(
      rebalanceOrderOf(ownerAcc),
    );
    assert.isNull(closed);
    const after = await program.account.marginfiAccount.fetch(ownerAcc);
    assert.equal(after.activeOrders, 0);
  });

  it("an order with no open level takes over the borrow the account already has", async () => {
    const owed = await liabilitySharesIn(usdcBank);
    order = await place({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      openBelowApr: null,
      closeAboveApr: CLOSE_LEVEL,
      amount: u64MAX_BN,
      collateralBank: solBank,
      maxSlippage: MAX_SLIPPAGE,
    });
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.openBelowApr, 0);
    assert.isTrue(fetched.collateralBank.equals(solBank));
    assert.equal(toI80Scaled(fetched.liabilityShares), owed);
    // Its amount is the debt it took over, to the nearest atom.
    const bank = await program.account.bank.fetch(usdcBank);
    const debt = mulI80(owed, toI80Scaled(bank.liabilityShareValue));
    const atoms = (debt + (1n << 47n)) >> 48n;
    assert.equal(bnToBigIntSafe(fetched.amount), atoms);
    assert.equal(bnToBigIntSafe(fetched.filled), atoms);
  });

  it("(keeper) cannot borrow for an order with no open level - BorrowOrderNoOpenSide", async () => {
    await expectFailedTxWithError(
      async () => {
        await fill(PART);
      },
      "BorrowOrderNoOpenSide",
      7022,
    );
  });

  /** The lamports of SOL worth `usdcAtoms` at the oracle prices. */
  const lamportsWorth = (usdcAtoms: bigint): bigint => {
    const solPrice = BigInt(Math.round(ecosystem.wsolPrice * 1e8));
    return (usdcAtoms * 10n ** 11n) / solPrice;
  };

  it("(keeper) cannot sell twice the collateral its payment is worth - BorrowOrderExcessCollateral", async () => {
    const fetched = await program.account.borrowOrder.fetch(order);
    const sold = lamportsWorth(bnToBigIntSafe(fetched.filled) * 2n);
    await expectFailedTxWithError(
      async () => {
        await sellClose(new BN(sold.toString()));
      },
      "BorrowOrderExcessCollateral",
      7025,
    );
  });

  it("(keeper) closes the order by selling collateral for what it repays", async () => {
    const fetched = await program.account.borrowOrder.fetch(order);
    const sold = lamportsWorth(bnToBigIntSafe(fetched.filled));
    const [heldBefore, keeperBefore] = [
      await assetSharesIn(solBank),
      await getTokenBalance(
        keeper.mrgnProgram.provider as any,
        keeper.wsolAccount,
      ),
    ];
    await sellClose(new BN(sold.toString()));

    assert.equal(await liabilitySharesIn(usdcBank), 0n);
    // No one borrows SOL here, so a share of the SOL bank is one lamport.
    assert.equal(heldBefore - (await assetSharesIn(solBank)), sold << 48n);
    const keeperAfter = await getTokenBalance(
      keeper.mrgnProgram.provider as any,
      keeper.wsolAccount,
    );
    assert.equal(BigInt(keeperAfter) - BigInt(keeperBefore), sold);
    const after = await program.account.borrowOrder.fetch(order);
    assert.equal(bnToBigIntSafe(after.filled), 0n);
    assert.equal(toI80Scaled(after.liabilityShares), 0n);

    // It holds nothing now, so a cancel takes it.
    await cancel(order);
    assert.isNull(await program.account.borrowOrder.fetchNullable(order));
  });

  it("places a borrow order that names one bank, a level and its spreads", async () => {
    order = await place({
      destinationBanks: [usdcDstBank],
      closeAboveApr: CLOSE_LEVEL,
      openAboveSpread: aprToU32(0.02),
      closeBelowSpread: aprToU32(0.01),
    });
    const placed = await program.account.borrowOrder.fetch(order);
    assert.equal(placed.flags, 0);
    assert.equal(placed.destinationBankCount, 1);
    assert.isTrue(placed.destinationBanks[0].equals(usdcDstBank));
    assert.isTrue(placed.depositBank.equals(PublicKey.default));
    assert.isTrue(placed.rebalanceOrder.equals(PublicKey.default));
    assert.equal(placed.openAboveSpread, aprToU32(0.02));
    assert.equal(placed.closeBelowSpread, aprToU32(0.01));
    await cancel(order);
  });

  it("a close spread at or over the open spread is refused - BorrowOrderInvalidConfig", async () => {
    await expectFailedTxWithError(
      async () => {
        await place({
          destinationBanks: [usdcDstBank],
          openAboveSpread: aprToU32(0.02),
          closeBelowSpread: aprToU32(0.02),
        });
      },
      "BorrowOrderInvalidConfig",
      7000,
    );
  });

  /** The third party borrows half of the third bank, which then pays a supply rate. */
  const lendOutAltBank = async () => {
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await borrowIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: usdcAltBank,
          tokenAccount: keeper.usdcAccount,
          amount: ALT_BORROW,
          remaining: composeRemainingAccounts([
            [solBank, oracleFor(solBank)],
            [usdcAltBank, oracleFor(usdcAltBank)],
          ]),
        }),
      ),
    );
  };

  /** Each bank's rate history reads as `aprBps` paid to depositors for a full window, and no
   * interest charged to borrowers. */
  const seedHistories = async (histories: [PublicKey, bigint][]) => {
    for (const [bank, aprBps] of histories) {
      await seedRateHistory(bank, [oracleFor(bank)], aprBps);
    }
  };

  it("(keeper) cannot open while the spread sits under the close spread - BorrowOrderRateNotLowEnough", async () => {
    // The third party repays its loan, with a little minted to cover the interest it accrued.
    await bankrunProgram.provider.sendAndConfirm!(
      new Transaction().add(
        createMintToInstruction(
          usdcMint,
          keeper.usdcAccount,
          bankrunContext.payer.publicKey,
          100 * 10 ** ecosystem.usdcDecimals,
        ),
      ),
    );
    await keeper.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await repayIx(keeper.mrgnProgram, {
          marginfiAccount: keeperAcc,
          bank: usdcBank,
          tokenAccount: keeper.usdcAccount,
          amount: SPIKE,
          repayAll: true,
        }),
      ),
    );
    await seedHistories([
      [usdcBank, 0n],
      [usdcDstBank, 0n],
      [usdcAltBank, 0n],
    ]);

    // The idle destination pays nothing, so the spread is under 1% while the borrow is under 100%.
    order = await place({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      destinationBanks: [usdcDstBank],
      closeBelowSpread: aprToU32(0.01),
    });
    await expectFailedTxWithError(
      async () => {
        await fill(AMOUNT);
      },
      "BorrowOrderRateNotLowEnough",
      7002,
    );
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(bnToBigIntSafe(fetched.filled), 0n);
    await cancel(order);
  });

  it("an unfilled order takes another bank on an update", async () => {
    order = await place({ destinationBanks: [usdcDstBank] });
    await update({ banks: [usdcExtraBank] });
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(fetched.destinationBankCount, 1);
    assert.isTrue(fetched.destinationBanks[0].equals(usdcExtraBank));

    // Only a reverse order names more than one bank.
    await expectFailedTxWithError(
      async () => {
        await update({ banks: [usdcDstBank, usdcExtraBank] });
      },
      "BorrowOrderInvalidConfig",
      7000,
    );
    await cancel(order);
  });

  it("an update replaces a reverse order's banks, on it and on its rebalance order", async () => {
    order = await place({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      destinationBanks: [usdcDstBank, usdcAltBank],
    });
    const rebalanceOrder = rebalanceOrderOf(ownerAcc);
    const lists = async () => {
      const borrowOrder = await program.account.borrowOrder.fetch(order);
      const rebalance =
        await program.account.rebalanceOrder.fetch(rebalanceOrder);
      return [
        borrowOrder.destinationBanks.slice(0, borrowOrder.destinationBankCount),
        rebalance.allowedBanks.slice(0, rebalance.allowedBankCount),
      ].map((banks) => banks.map((bank: PublicKey) => bank.toBase58()));
    };
    const keys = (banks: PublicKey[]) => banks.map((bank) => bank.toBase58());

    await update({ banks: [usdcDstBank, usdcAltBank, usdcExtraBank] });
    const three = keys([usdcDstBank, usdcAltBank, usdcExtraBank]);
    assert.deepEqual(await lists(), [three, three]);

    await update({ banks: [usdcDstBank, usdcAltBank] });
    const two = keys([usdcDstBank, usdcAltBank]);
    assert.deepEqual(await lists(), [two, two]);
  });

  it("a reverse order fills into its first listed bank again once the borrower has withdrawn the deposit", async () => {
    await fill(AMOUNT, usdcDstBank);
    let fetched = await program.account.borrowOrder.fetch(order);
    assert.isTrue(fetched.depositBank.equals(usdcDstBank));

    await owner.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await withdrawIx(owner.mrgnProgram, {
          marginfiAccount: ownerAcc,
          bank: usdcDstBank,
          tokenAccount: owner.usdcAccount,
          amount: new BN(0),
          withdrawAll: true,
          remaining: await buildHealthRemainingAccounts(ownerAcc, {
            excludedBankPks: [usdcDstBank],
          }),
        }),
        await updateBorrowOrderIx(program, {
          marginfiAccount: ownerAcc,
          authority: owner.wallet.publicKey,
          order,
          bank: usdcBank,
          rebalanceOrder: rebalanceOrderOf(ownerAcc),
          amount: AMOUNT.muln(2),
        }),
      ),
    );

    // The order holds no deposit, so a fill goes to the first listed bank and no other.
    await expectFailedTxWithError(
      async () => {
        await fill(AMOUNT, usdcAltBank);
      },
      "BorrowOrderLegBankMismatch",
      7010,
    );
    await fill(AMOUNT, usdcDstBank);
    fetched = await program.account.borrowOrder.fetch(order);
    assert.isTrue(fetched.depositBank.equals(usdcDstBank));
    assert.equal(
      await assetSharesIn(usdcDstBank),
      nativeToI80Scaled(AMOUNT),
    );
    assert.equal(await assetSharesIn(usdcAltBank), 0n);
  });

  it("(keeper) a rebalance moves the reverse order's deposit, and the order follows", async () => {
    // The third bank is lent out and has out-paid the second for a full window.
    await lendOutAltBank();
    await seedHistories([
      [usdcDstBank, 0n],
      [usdcAltBank, 3_000n],
    ]);

    const refBanks = pricedBankMetas([priced(usdcDstBank), priced(usdcAltBank)]);
    const seq = (await program.account.marginfiAccount.fetch(ownerAcc))
      .rebalanceExecutionSeq;
    const [rebalanceRecord] = deriveRebalanceRecord(
      program.programId,
      ownerAcc,
      bnToBigIntSafe(seq),
    );
    const shared = {
      group,
      marginfiAccount: ownerAcc,
      rebalanceOrder: rebalanceOrderOf(ownerAcc),
      rebalanceRecord,
      executor: keeper.wallet.publicKey,
    };
    const whole = {
      srcIndex: 0,
      dstIndex: 1,
      pad0: Array(6).fill(0),
      amount: bigNumberToWrappedI80F48(100),
    };
    const start = await program.methods
      .marginfiAccountStartRebalance([whole], seq)
      .accountsPartial({
        ...shared,
        feePayer: keeper.wallet.publicKey,
        instructionSysvar: SYSVAR_INSTRUCTIONS_PUBKEY,
      })
      .remainingAccounts(refBanks)
      .instruction();
    const withdraw = await withdrawIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcDstBank,
      tokenAccount: keeper.usdcAccount,
      amount: new BN(0),
      withdrawAll: true,
      remaining: await buildHealthRemainingAccounts(ownerAcc),
    });
    const deposit = await depositIx(keeper.mrgnProgram, {
      marginfiAccount: ownerAcc,
      bank: usdcAltBank,
      tokenAccount: keeper.usdcAccount,
      amount: AMOUNT,
      depositUpToLimit: false,
    });
    const postMove = await buildHealthRemainingAccounts(ownerAcc, {
      excludedBankPks: [usdcDstBank],
      includedBankPks: [usdcAltBank],
    });
    const end = await program.methods
      .marginfiAccountEndRebalance()
      .accountsPartial({
        ...shared,
        borrowOrder: order,
        feePool: deriveRebalanceFeePool(program.programId, ownerAcc)[0],
      })
      .remainingAccounts([
        ...refBanks,
        ...postMove.map((pubkey) => ({
          pubkey,
          isSigner: false,
          isWritable: false,
        })),
      ])
      .instruction();
    await keeper.mrgnProgram.provider.sendAndConfirm!(
      new Transaction().add(
        ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
        start,
        withdraw,
        deposit,
        end,
      ),
    );

    const fetched = await program.account.borrowOrder.fetch(order);
    assert.isTrue(fetched.depositBank.equals(usdcAltBank));
    assert.equal(bnToBigIntSafe(fetched.filled), bnToBigIntSafe(AMOUNT.muln(2)));
    assert.equal(await assetSharesIn(usdcDstBank), 0n);
    // The deposit buys shares at the third bank's index, which its borrower's interest has moved.
    const alt = await program.account.bank.fetch(usdcAltBank);
    assert.equal(
      await assetSharesIn(usdcAltBank),
      divI80(nativeToI80Scaled(AMOUNT), toI80Scaled(alt.assetShareValue)),
    );
    await closeOrder(order);
  });

  it("(keeper) opens a borrow order on its spread alone", async () => {
    // The third bank has paid 30% for a window and still pays well over the idle bank's cost.
    order = await place({
      windowSeconds: INTEREST_MIN_WINDOW_SECONDS,
      destinationBanks: [usdcAltBank],
      openBelowApr: 0,
      openAboveSpread: aprToU32(0.05),
      closeBelowSpread: aprToU32(0.01),
    });
    await fill(AMOUNT, usdcAltBank);
    const fetched = await program.account.borrowOrder.fetch(order);
    assert.equal(bnToBigIntSafe(fetched.filled), bnToBigIntSafe(AMOUNT));
    assert.isTrue(fetched.depositBank.equals(usdcAltBank));
    await closeOrder(order);
  });
});
