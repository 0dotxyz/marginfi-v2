import { BN, Program, Wallet } from "@coral-xyz/anchor";
import {
  bigNumberToWrappedI80F48,
  TOKEN_PROGRAM_ID,
  wrappedI80F48toBigNumber,
} from "@mrgnlabs/mrgn-common";
import {
  CONF_INTERVAL_MULTIPLE,
  ORACLE_CONF_INTERVAL,
  blankBankConfigOptRaw,
} from "../../utils/types";
import {
  createMintToInstruction,
  createAssociatedTokenAccountIdempotentInstruction,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import { Keypair, PublicKey, Transaction } from "@solana/web3.js";
import { assert, expect } from "chai";
import { Marginfi } from "../../../target/types/marginfi";
import {
  placeOrderIx,
  OrderTriggerArgs,
  composeRemainingAccounts,
  startExecuteOrderIx,
  endExecuteOrderIx,
  closeOrderIx,
  keeperCloseOrderIx,
  setKeeperCloseFlagsIx,
  accountInit,
  accountCloseIx,
  depositIx,
  borrowIx,
  repayIx,
  withdrawIx,
} from "../../utils/user-instructions";
import { deriveOrderPda, deriveExecuteOrderPda } from "../../utils/pdas";
import { refreshOracles as refreshPullOracles } from "../../utils/pyth-pull-mocks";
import {
  users,
  marginfiGroup,
  bankKeypairA,
  bankKeypairSol,
  bankKeypairUsdc,
  bankrunProgram,
  bankRunProvider,
  ecosystem,
  oracles,
  globalFeeWallet,
  groupAdmin,
  INIT_POOL_ORIGINATION_FEE,
  LIQUIDATION_FLAT_FEE,
  ORDER_INIT_FLAT_FEE_DEFAULT,
  PROGRAM_FEE_FIXED,
  PROGRAM_FEE_RATE,
  LIQUIDATION_MAX_FEE,
  ORDER_EXECUTION_MAX_FEE,
} from "../../rootHooks";
import { MockUser, USER_ACCOUNT } from "../../utils/mocks";
import {
  expectFailedTxWithError,
  expectFailedTxWithMessage,
} from "../../utils/genericTests";
import {
  configureBank,
  configureGroupKeeper,
  editGlobalFeeState,
} from "../../utils/group-instructions";
import { BankrunProvider } from "../../utils/litesvm";
import { dummyIx } from "../../utils/bankrunConnection";

let program: Program<Marginfi>;
let provider: BankrunProvider;
let wallet: Wallet;
let keeperUser: MockUser;
let keeperProgram: Program<Marginfi>;
let keeperMarginfiAccount: PublicKey;
let oracleBaseline: {
  tokenAPrice: number;
  wsolPrice: number;
  usdcPrice: number;
};

describe("orders", () => {
  let user: MockUser;
  let userProgram: Program<Marginfi>;
  let userMarginfiAccount: PublicKey;

  const bankA = bankKeypairA.publicKey; // asset
  const bankSol = bankKeypairSol.publicKey; // asset
  const bankUsdc = bankKeypairUsdc.publicKey; // liability

  const depositA = new BN(5 * 10 ** ecosystem.tokenADecimals);
  const depositSol = new BN(0.5 * 10 ** ecosystem.wsolDecimals);
  const borrowUsdc = new BN(9 * 10 ** ecosystem.usdcDecimals);

  const captureOracleSnapshot = () => {
    oracleBaseline = {
      tokenAPrice: oracles.tokenAPrice,
      wsolPrice: oracles.wsolPrice,
      usdcPrice: oracles.usdcPrice,
    };
  };

  const restoreOracles = async () => {
    if (!oracleBaseline) return;

    oracles.tokenAPrice = oracleBaseline.tokenAPrice;
    oracles.wsolPrice = oracleBaseline.wsolPrice;
    oracles.usdcPrice = oracleBaseline.usdcPrice;

    const now = Math.floor(Date.now() / 1000);
    const slot = new BN(now);
    await refreshPullOracles(oracles, wallet.payer, slot, now);
  };

  const stopLossThreshold = bigNumberToWrappedI80F48(100);
  const takeProfitThreshold = bigNumberToWrappedI80F48(250);
  const highTakeProfit = bigNumberToWrappedI80F48(50);
  const U32_MAX = 0xffff_ffff;
  const bpsToU32 = (bps: number) => Math.floor((bps / 10_000) * U32_MAX);
  const maxSlippage = bpsToU32(100);
  /** Lazy shorthand to fetch account and read the orders count */
  const getActiveOrders = async (accountPk: PublicKey) => {
    return (await program.account.marginfiAccount.fetch(accountPk))
      .activeOrders;
  };

  before(async () => {
    // We make changes to the oracle so we need to revert the changes after.
    captureOracleSnapshot();

    provider = bankRunProvider;
    program = bankrunProgram;
    wallet = provider.wallet as Wallet;
    keeperUser = users[1];
    keeperProgram = keeperUser.mrgnProgram as Program<Marginfi>;
    keeperMarginfiAccount = keeperUser.accounts.get(USER_ACCOUNT);
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await configureGroupKeeper(
          groupAdmin.mrgnProgram, marginfiGroup.publicKey, groupAdmin.wallet.publicKey,
          keeperUser.wallet.publicKey, true, 0,
        ),
      ),
    );

    user = users[0];
    userProgram = user.mrgnProgram as Program<Marginfi>;
    userMarginfiAccount = user.accounts.get(USER_ACCOUNT);

    const fundTx = new Transaction();
    fundTx.add(
      createMintToInstruction(
        ecosystem.tokenAMint.publicKey,
        user.tokenAAccount,
        wallet.publicKey,
        50 * 10 ** ecosystem.tokenADecimals,
      ),
    );
    fundTx.add(
      createMintToInstruction(
        ecosystem.wsolMint.publicKey,
        user.wsolAccount,
        wallet.publicKey,
        10 * 10 ** ecosystem.wsolDecimals,
      ),
    );

    await provider.sendAndConfirm(fundTx, [wallet.payer]);

    const depositSolIx = await depositIx(user.mrgnProgram, {
      marginfiAccount: userMarginfiAccount,
      bank: bankSol,
      tokenAccount: user.wsolAccount,
      amount: depositSol,
      depositUpToLimit: false,
    });

    await userProgram.provider.sendAndConfirm(
      new Transaction().add(depositSolIx),
    );

    const depositAIx = await depositIx(user.mrgnProgram, {
      marginfiAccount: userMarginfiAccount,
      bank: bankA,
      tokenAccount: user.tokenAAccount,
      amount: depositA,
      depositUpToLimit: false,
    });

    await userProgram.provider.sendAndConfirm(
      new Transaction().add(depositAIx),
    );

    const oracleMeta = composeRemainingAccounts([
      [bankUsdc, oracles.usdcOracle.publicKey],
      [bankA, oracles.tokenAOracle.publicKey],
      [bankSol, oracles.wsolOracle.publicKey],
    ]);

    const borrowUsdcIx = await borrowIx(user.mrgnProgram, {
      marginfiAccount: userMarginfiAccount,
      bank: bankUsdc,
      amount: borrowUsdc,
      tokenAccount: user.usdcAccount,
      remaining: oracleMeta,
    });

    await userProgram.provider.sendAndConfirm(
      new Transaction().add(borrowUsdcIx),
    );
  });

  after(async () => {
    // Revert the changes after the tests
    await restoreOracles();
  });

  describe("order placement", () => {
    it("places an order with one asset/one liability - happy path", async () => {
      const bankKeys = [bankA, bankUsdc];
      const trigger: OrderTriggerArgs = {
        stopLoss: { threshold: stopLossThreshold, maxSlippage },
      };

      const ix = await placeOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bankKeys,
        trigger,
      });

      await userProgram.provider.sendAndConfirm(new Transaction().add(ix));

      const [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );
      const orderAccount = await program.account.order.fetch(orderPk);
      const userAccount = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );

      expect(orderAccount.marginfiAccount.toBase58()).to.equal(
        userMarginfiAccount.toBase58(),
      );
      assert.isAbove(Number(orderAccount.createdAt), 0);
      expect(orderAccount.tags.length).to.equal(2);
      assert.isAbove(Number(orderAccount.tags[0]), 0);
      assert.isAbove(Number(orderAccount.tags[1]), 0);

      assert.notDeepEqual(
        Number(orderAccount.tags[0]),
        Number(orderAccount.tags[1]),
      );

      const index0 = userAccount.lendingAccount.balances.findIndex(
        (balance) => balance.tag == orderAccount.tags[0],
      );
      const index1 = userAccount.lendingAccount.balances.findIndex(
        (balance) => balance.tag == orderAccount.tags[1],
      );

      assert.notDeepEqual(index0, -1);
      assert.notDeepEqual(index1, -1);
      assert.equal(userAccount.activeOrders, 1);
    });

    it("rejects duplicate bank keys - should fail", async () => {
      await expectFailedTxWithError(
        async () => {
          const ix = await placeOrderIx(program, {
            marginfiAccount: userMarginfiAccount,
            authority: user.wallet.publicKey,
            feePayer: user.wallet.publicKey,
            bankKeys: [bankA, bankA],
            trigger: {
              stopLoss: { threshold: stopLossThreshold, maxSlippage },
            },
          });

          await userProgram.provider.sendAndConfirm(new Transaction().add(ix));
        },
        "DuplicateBalance",
        6103,
      );
    });

    it("rejects when both balances are assets - should fail", async () => {
      await expectFailedTxWithError(
        async () => {
          const ix = await placeOrderIx(program, {
            marginfiAccount: userMarginfiAccount,
            authority: user.wallet.publicKey,
            feePayer: user.wallet.publicKey,
            bankKeys: [bankA, bankSol],
            trigger: {
              stopLoss: { threshold: stopLossThreshold, maxSlippage },
            },
          });

          await userProgram.provider.sendAndConfirm(new Transaction().add(ix));
        },
        "InvalidAssetOrLiabilitiesCount",
        6110,
      );
    });

    it("rejects creating the same order twice - should fail", async () => {
      const bankKeys = [bankA, bankUsdc];

      await expectFailedTxWithMessage(async () => {
        const ix = await placeOrderIx(program, {
          marginfiAccount: userMarginfiAccount,
          authority: user.wallet.publicKey,
          feePayer: user.wallet.publicKey,
          bankKeys,
          trigger: {
            both: {
              stopLoss: stopLossThreshold,
              takeProfit: takeProfitThreshold,
              maxSlippage,
            },
          },
        });

        await userProgram.provider.sendAndConfirm(new Transaction().add(ix));
      }, "already in use");
    });
  });

  describe("order maintenance", () => {
    const placeTestOrder = async (
      bankKeys: PublicKey[] = [bankA, bankUsdc],
    ) => {
      const ix = await placeOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bankKeys,
        trigger: { stopLoss: { threshold: stopLossThreshold, maxSlippage } },
      });

      await userProgram.provider.sendAndConfirm(new Transaction().add(ix));
      const [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );
      return orderPk;
    };

    it("cannot close account while active orders exist - should fail", async () => {
      assert.isAbove(await getActiveOrders(userMarginfiAccount), 0);

      await expectFailedTxWithMessage(async () => {
        const closeIx = await accountCloseIx(userProgram, {
          marginfiAccount: userMarginfiAccount,
          authority: user.wallet.publicKey,
          feePayer: user.wallet.publicKey,
        });
        await userProgram.provider.sendAndConfirm(
          new Transaction().add(closeIx),
        );
      }, "Close all active orders before closing account");
    });

    it("closes an order as the authority - happy path", async () => {
      const bankKeys = [bankA, bankUsdc];
      const [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );

      const ix = await closeOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        order: orderPk,
        feeRecipient: user.wallet.publicKey,
      });

      await userProgram.provider.sendAndConfirm(new Transaction().add(ix));

      const closed = await program.provider.connection.getAccountInfo(orderPk);
      expect(closed).to.be.null;
      assert.equal(await getActiveOrders(userMarginfiAccount), 0);
    });

    it("keeper closes an order - happy path", async () => {
      const orderPk = await placeTestOrder();
      assert.equal(await getActiveOrders(userMarginfiAccount), 1);

      // Clear the liability, so at least one order tag has no active balance
      const repayRemaining = composeRemainingAccounts([
        [bankUsdc, oracles.usdcOracle.publicKey],
        [bankA, oracles.tokenAOracle.publicKey],
        [bankSol, oracles.wsolOracle.publicKey],
      ]).map((pubkey) => ({ pubkey, isSigner: false, isWritable: false }));

      const repayInstruction = await program.methods
        .lendingAccountRepay(borrowUsdc, true)
        .accountsPartial({
          marginfiAccount: userMarginfiAccount,
          authority: user.wallet.publicKey,
          bank: bankUsdc,
          signerTokenAccount: user.usdcAccount,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .remainingAccounts(repayRemaining)
        .instruction();

      await userProgram.provider.sendAndConfirm(
        new Transaction().add(repayInstruction),
      );

      const ix = await keeperCloseOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        order: orderPk,
        feeRecipient: keeperUser.wallet.publicKey,
      });

      await keeperProgram.provider.sendAndConfirm(new Transaction().add(ix));

      const closed = await program.provider.connection.getAccountInfo(orderPk);
      expect(closed).to.be.null;
      assert.equal(await getActiveOrders(userMarginfiAccount), 0);

      // Borrow the USDC again for other tests
      const oracleMeta = composeRemainingAccounts([
        [bankUsdc, oracles.usdcOracle.publicKey],
        [bankA, oracles.tokenAOracle.publicKey],
        [bankSol, oracles.wsolOracle.publicKey],
      ]).map((pubkey) => ({ pubkey, isSigner: false, isWritable: false }));

      const borrowIx = await program.methods
        .lendingAccountBorrow(borrowUsdc)
        .accountsPartial({
          marginfiAccount: userMarginfiAccount,
          authority: user.wallet.publicKey,
          bank: bankUsdc,
          destinationTokenAccount: user.usdcAccount,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .remainingAccounts(oracleMeta)
        .instruction();

      await userProgram.provider.sendAndConfirm(
        new Transaction().add(borrowIx),
      );
    });

    it("lets a keeper close an order after a fixed-amount withdrawal empties and refills its asset", async () => {
      const solBank = await program.account.bank.fetch(bankSol);
      const solConfig = blankBankConfigOptRaw();
      solConfig.assetWeightInit = bigNumberToWrappedI80F48(0.8);
      solConfig.assetWeightMaint = bigNumberToWrappedI80F48(0.9);
      solConfig.riskTier = { collateral: {} };
      const restoreConfig = blankBankConfigOptRaw();
      restoreConfig.assetWeightInit = solBank.config.assetWeightInit;
      restoreConfig.assetWeightMaint = solBank.config.assetWeightMaint;
      restoreConfig.riskTier = solBank.config.riskTier;
      await groupAdmin.mrgnProgram.provider.sendAndConfirm(
        new Transaction().add(
          await configureBank(groupAdmin.mrgnProgram, {
            bank: bankSol,
            bankConfigOpt: solConfig,
          })
        )
      );
      try {
        // Keep the account healthy while the ordered asset is temporarily absent.
        const extraSol = new BN(3 * 10 ** ecosystem.wsolDecimals);
        await userProgram.provider.sendAndConfirm(
          new Transaction().add(
            await depositIx(userProgram, {
              marginfiAccount: userMarginfiAccount,
              bank: bankSol,
              tokenAccount: user.wsolAccount,
              amount: extraSol,
              depositUpToLimit: false,
            })
          )
        );
        const orderPk = await placeTestOrder();
        const before = await program.account.marginfiAccount.fetch(
          userMarginfiAccount
        );
        const assetBefore = before.lendingAccount.balances.find(
          (balance) => balance.active && balance.bankPk.equals(bankA)
        );
        assert.isDefined(assetBefore);
        assert.isAbove(Number(assetBefore!.tag), 0);
        const bank = await program.account.bank.fetch(bankA);
        const withdrawAmount = new BN(
          wrappedI80F48toBigNumber(assetBefore!.assetShares)
            .times(wrappedI80F48toBigNumber(bank.assetShareValue))
            .integerValue(1)
            .toFixed(0)
        );

        const remaining = composeRemainingAccounts([
          [bankUsdc, oracles.usdcOracle.publicKey],
          [bankA, oracles.tokenAOracle.publicKey],
          [bankSol, oracles.wsolOracle.publicKey],
        ]);
        const withdraw = await withdrawIx(userProgram, {
          marginfiAccount: userMarginfiAccount,
          bank: bankA,
          tokenAccount: user.tokenAAccount,
          amount: withdrawAmount,
          withdrawAll: false,
          remaining,
        });
        await userProgram.provider.sendAndConfirm(
          new Transaction().add(withdraw)
        );

        const emptied = await program.account.marginfiAccount.fetch(
          userMarginfiAccount
        );
        const assetAfter = emptied.lendingAccount.balances.find(
          (balance) => balance.active && balance.bankPk.equals(bankA)
        );
        assert.isDefined(
          assetAfter,
          "fixed-amount withdrawal keeps the slot active"
        );
        assert.isTrue(wrappedI80F48toBigNumber(assetAfter!.assetShares).lt(1));
        assert.equal(Number(assetAfter!.tag), 0);

        const deposit = await depositIx(userProgram, {
          marginfiAccount: userMarginfiAccount,
          bank: bankA,
          tokenAccount: user.tokenAAccount,
          amount: withdrawAmount,
          depositUpToLimit: false,
        });
        await userProgram.provider.sendAndConfirm(
          new Transaction().add(deposit)
        );
        const refilled = await program.account.marginfiAccount.fetch(
          userMarginfiAccount
        );
        const assetRefilled = refilled.lendingAccount.balances.find(
          (balance) => balance.active && balance.bankPk.equals(bankA)
        );
        assert.isTrue(wrappedI80F48toBigNumber(assetRefilled!.assetShares).gt(1));
        assert.equal(Number(assetRefilled!.tag), 0);

        const close = await keeperCloseOrderIx(program, {
          marginfiAccount: userMarginfiAccount,
          order: orderPk,
          feeRecipient: keeperUser.wallet.publicKey,
        });
        await keeperProgram.provider.sendAndConfirm(
          new Transaction().add(close)
        );
        expect(await program.provider.connection.getAccountInfo(orderPk)).to.be
          .null;
        assert.equal(await getActiveOrders(userMarginfiAccount), 0);
        const restoreSol = await withdrawIx(userProgram, {
          marginfiAccount: userMarginfiAccount,
          bank: bankSol,
          tokenAccount: user.wsolAccount,
          amount: extraSol,
          withdrawAll: false,
          remaining,
        });
        await userProgram.provider.sendAndConfirm(
          new Transaction().add(restoreSol)
        );
      } finally {
        await groupAdmin.mrgnProgram.provider.sendAndConfirm(
          new Transaction().add(
            await configureBank(groupAdmin.mrgnProgram, {
              bank: bankSol,
              bankConfigOpt: restoreConfig,
            })
          )
        );
      }
    });

    it("keeper close fails when the condition is not satisfied - should fail", async () => {
      const orderPk = await placeTestOrder();
      assert.equal(await getActiveOrders(userMarginfiAccount), 1);
      const keeper = users[1];
      const keeperProgram = keeper.mrgnProgram as Program<Marginfi>;

      await expectFailedTxWithError(
        async () => {
          const ix = await keeperCloseOrderIx(program, {
            marginfiAccount: userMarginfiAccount,
            order: orderPk,
            feeRecipient: keeper.wallet.publicKey,
          });
          await keeperProgram.provider.sendAndConfirm(
            new Transaction().add(ix),
          );
        },
        "LiquidatorOrderCloseNotAllowed",
        6105,
      );
      assert.equal(await getActiveOrders(userMarginfiAccount), 1);
    });

    it("sets liquidator close flags - happy path", async () => {
      const ix = await setKeeperCloseFlagsIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        bankKeysOpt: [bankA],
      });

      await userProgram.provider.sendAndConfirm(new Transaction().add(ix));

      const acc = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );
      expect(acc).to.exist;
    });

    it("keeper closes order after setLiquidatorCloseFlags - happy path", async () => {
      const bankKeys = [bankA, bankUsdc];
      const [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );

      const keeper = users[1];
      const keeperProgram = keeper.mrgnProgram as Program<Marginfi>;

      const ix = await keeperCloseOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        order: orderPk,
        feeRecipient: keeper.wallet.publicKey,
      });

      await keeperProgram.provider.sendAndConfirm(
        new Transaction().add(
          dummyIx(keeper.wallet.publicKey, user.wallet.publicKey),
          ix,
        ),
      );

      const closed = await program.provider.connection.getAccountInfo(orderPk);
      expect(closed).to.be.null;
      assert.equal(await getActiveOrders(userMarginfiAccount), 0);
    });
  });

  describe("order execution", () => {
    const bankKeys = [bankA, bankUsdc];
    let orderPk: PublicKey;
    let keeper: MockUser;
    let keeperProgram: Program<Marginfi>;
    let keeperTokenAata: PublicKey;
    const confFactor = ORACLE_CONF_INTERVAL * CONF_INTERVAL_MULTIPLE;

    const buildRemaining = (
      includeUsdc = true,
      includeA = true,
      includeSol = true,
    ) => {
      const pairs: [PublicKey, PublicKey][] = [];

      if (includeUsdc) {
        pairs.push([bankUsdc, oracles.usdcOracle.publicKey]);
      }

      if (includeA) {
        pairs.push([bankA, oracles.tokenAOracle.publicKey]);
      }

      if (includeSol) {
        pairs.push([bankSol, oracles.wsolOracle.publicKey]);
      }

      return composeRemainingAccounts(pairs);
    };

    const fetchPricingInputs = async () => {
      const bankAAccount = await program.account.bank.fetch(bankA);
      const bankUsdcAccount = await program.account.bank.fetch(bankUsdc);
      const accBeforePricing = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );

      const balA = accBeforePricing.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.equals(bankA),
      );
      const balUsdc = accBeforePricing.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.equals(bankUsdc),
      );

      const assetShares = wrappedI80F48toBigNumber(balA.assetShares).toNumber();
      const assetShareValue = wrappedI80F48toBigNumber(
        bankAAccount.assetShareValue,
      ).toNumber();
      const assetNative =
        (assetShares * assetShareValue) / 10 ** bankAAccount.mintDecimals;

      const liabShares = wrappedI80F48toBigNumber(
        balUsdc.liabilityShares,
      ).toNumber();
      const liabShareValue = wrappedI80F48toBigNumber(
        bankUsdcAccount.liabilityShareValue,
      ).toNumber();
      const liabNative =
        (liabShares * liabShareValue) / 10 ** bankUsdcAccount.mintDecimals;

      return { assetNative, liabNative };
    };

    const computeBiasedPrice = (
      assetNative: number,
      liabNative: number,
      threshold: number,
      confFactor: number,
      offset: number,
    ) => {
      const biasedLiabValue =
        liabNative * (oracles.usdcPrice * (1 + confFactor));
      const targetBiased = threshold + offset + biasedLiabValue;
      const basePriceNeeded = targetBiased / assetNative;
      return basePriceNeeded / (1 - confFactor);
    };

    const calcWithdrawAmount = (assetPrice: number) => {
      const liabilityAmountFloat =
        Number(borrowUsdc) / 10 ** ecosystem.usdcDecimals;
      const liabilityValue = liabilityAmountFloat * oracles.usdcPrice;
      const assetAmountFloat = liabilityValue / assetPrice;
      const assetAmountUnits = Math.ceil(
        assetAmountFloat * 10 ** ecosystem.tokenADecimals,
      );
      return new BN(assetAmountUnits);
    };

    const buildExecutionIxs = async (
      startRemaining: PublicKey[],
      endRemaining: PublicKey[],
      withdrawAmount: BN,
    ) => {
      const [executeRecordPk] = deriveExecuteOrderPda(
        program.programId,
        orderPk,
      );

      const startIx = await startExecuteOrderIx(program, {
        group: marginfiGroup.publicKey,
        marginfiAccount: userMarginfiAccount,
        feePayer: keeper.wallet.publicKey,
        executor: keeper.wallet.publicKey,
        order: orderPk,
        remaining: startRemaining,
      });

      const repayInstruction = await program.methods
        .lendingAccountRepay(borrowUsdc, true)
        .accountsPartial({
          marginfiAccount: userMarginfiAccount,
          authority: keeper.wallet.publicKey,
          bank: bankUsdc,
          signerTokenAccount: keeper.usdcAccount,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .remainingAccounts(
          startRemaining.map((pubkey) => ({
            pubkey,
            isSigner: false,
            isWritable: false,
          })),
        )
        .instruction();

      const withdrawRemaining = composeRemainingAccounts([
        [bankA, oracles.tokenAOracle.publicKey],
      ]).map((pubkey) => ({ pubkey, isSigner: false, isWritable: false }));

      const withdrawInstruction = await program.methods
        .lendingAccountWithdraw(withdrawAmount, false)
        .accountsPartial({
          marginfiAccount: userMarginfiAccount,
          authority: keeper.wallet.publicKey,
          bank: bankA,
          destinationTokenAccount: keeperTokenAata,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .remainingAccounts(withdrawRemaining)
        .instruction();

      const endIx = await endExecuteOrderIx(program, {
        group: marginfiGroup.publicKey,
        marginfiAccount: userMarginfiAccount,
        executor: keeper.wallet.publicKey,
        order: orderPk,
        executeRecord: executeRecordPk,
        feeRecipient: keeper.wallet.publicKey,
        remaining: endRemaining,
      });

      return {
        startIx,
        repayInstruction,
        withdrawInstruction,
        endIx,
      };
    };

    const reBorrowAndPlaceOrder = async (trigger: OrderTriggerArgs) => {
      await restoreOracles();

      const remaining = buildRemaining();
      const reBorrowIx = await borrowIx(userProgram, {
        marginfiAccount: userMarginfiAccount,
        bank: bankUsdc,
        amount: borrowUsdc,
        tokenAccount: user.usdcAccount,
        remaining,
      });
      await userProgram.provider.sendAndConfirm(
        new Transaction().add(reBorrowIx),
      );

      const ixPlace = await placeOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bankKeys,
        trigger,
      });
      await userProgram.provider.sendAndConfirm(new Transaction().add(ixPlace));
      assert.equal(await getActiveOrders(userMarginfiAccount), 1);

      [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );
    };

    before(async () => {
      const ixPlace = await placeOrderIx(program, {
        marginfiAccount: userMarginfiAccount,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        bankKeys,
        trigger: { takeProfit: { threshold: highTakeProfit, maxSlippage } },
      });

      await userProgram.provider.sendAndConfirm(new Transaction().add(ixPlace));
      assert.equal(await getActiveOrders(userMarginfiAccount), 1);

      [orderPk] = deriveOrderPda(
        program.programId,
        userMarginfiAccount,
        bankKeys,
      );

      // Fund keeper with USDC so they can repay during execution
      keeper = users[1];
      keeperProgram = keeper.mrgnProgram as Program<Marginfi>;
      keeperMarginfiAccount = keeper.accounts.get(USER_ACCOUNT);

      const mintUsdcToKeeperTx = new Transaction().add(
        createMintToInstruction(
          ecosystem.usdcMint.publicKey,
          keeper.usdcAccount,
          wallet.publicKey,
          Number(borrowUsdc) * 10,
        ),
      );
      await program.provider.sendAndConfirm(mintUsdcToKeeperTx, [wallet.payer]);

      keeperTokenAata = getAssociatedTokenAddressSync(
        ecosystem.tokenAMint.publicKey,
        keeper.wallet.publicKey,
      );

      const ensureKeeperAta = createAssociatedTokenAccountIdempotentInstruction(
        keeper.wallet.publicKey,
        keeperTokenAata,
        keeper.wallet.publicKey,
        ecosystem.tokenAMint.publicKey,
      );
      await keeperProgram.provider.sendAndConfirm(
        new Transaction().add(ensureKeeperAta),
      );
    });

    it("fails when trigger not yet reached - should fail", async () => {
      const { assetNative, liabNative } = await fetchPricingInputs();
      const threshold = wrappedI80F48toBigNumber(highTakeProfit).toNumber();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        threshold,
        confFactor,
        -1,
      );

      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const remaining = buildRemaining();
      const withdrawAmount = calcWithdrawAmount(oracles.tokenAPrice);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(remaining, remaining, withdrawAmount);

      await expectFailedTxWithError(
        async () => {
          await keeperProgram.provider.sendAndConfirm(
            new Transaction()
              .add(startIx)

              .add(repayInstruction)
              .add(withdrawInstruction)
              .add(endIx),
          );
        },
        "OrderTriggerNotMet",
        6107,
      );

      oracles.tokenAPrice = 10; // Reset price for other tests
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );
    });

    it("fails when touching uninvolved balance - should fail", async () => {
      const { assetNative, liabNative } = await fetchPricingInputs();
      const threshold = wrappedI80F48toBigNumber(highTakeProfit).toNumber();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        threshold,
        confFactor,
        1,
      );

      // Place price above trigger
      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const startRemaining = buildRemaining();
      const endRemaining = buildRemaining(false, true, true);
      const withdrawAmount = calcWithdrawAmount(oracles.tokenAPrice);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(startRemaining, endRemaining, withdrawAmount);

      // Ensure the keeper has a wSOL ATA
      const keeperWsolAta = getAssociatedTokenAddressSync(
        ecosystem.wsolMint.publicKey,
        keeper.wallet.publicKey,
      );
      const ensureKeeperWsolAtaIx =
        createAssociatedTokenAccountIdempotentInstruction(
          keeper.wallet.publicKey,
          keeperWsolAta,
          keeper.wallet.publicKey,
          ecosystem.wsolMint.publicKey,
        );

      await keeperProgram.provider.sendAndConfirm(
        new Transaction().add(ensureKeeperWsolAtaIx),
      );
      keeper.wsolAccount = keeperWsolAta;

      const withdrawSolRemaining = composeRemainingAccounts([
        [bankSol, oracles.wsolOracle.publicKey],
      ]).map((pubkey) => ({ pubkey, isSigner: false, isWritable: false }));

      const withdrawSol = await program.methods
        .lendingAccountWithdraw(new BN(1000), false)
        .accountsPartial({
          marginfiAccount: userMarginfiAccount,
          authority: keeper.wallet.publicKey,
          bank: bankSol,
          destinationTokenAccount: keeper.wsolAccount,
          tokenProgram: TOKEN_PROGRAM_ID,
        })
        .remainingAccounts(withdrawSolRemaining)
        .instruction();

      await expectFailedTxWithError(
        async () => {
          await keeperProgram.provider.sendAndConfirm(
            new Transaction()
              .add(startIx)

              .add(repayInstruction)
              .add(withdrawInstruction)
              .add(withdrawSol) // This touches an uninvolved balance
              .add(endIx),
          );
        },
        "IllegalBalanceState",
        6040,
      );

      oracles.tokenAPrice = 10; // Reset price
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );
    });

    it("fails when slippage exceeded - should fail", async () => {
      const { assetNative, liabNative } = await fetchPricingInputs();
      const threshold = wrappedI80F48toBigNumber(highTakeProfit).toNumber();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        threshold,
        confFactor,
        1,
      );

      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const remaining = buildRemaining();
      const excessiveWithdraw = calcWithdrawAmount(oracles.tokenAPrice).muln(3);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(remaining, remaining, excessiveWithdraw);

      await expectFailedTxWithError(
        async () => {
          await keeperProgram.provider.sendAndConfirm(
            new Transaction()
              .add(startIx)

              .add(repayInstruction)
              .add(withdrawInstruction)
              .add(endIx),
          );
        },
        "OrderExecutionOverWithdrawal",
        6114,
      );

      oracles.tokenAPrice = 10;
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );
    });

    it("fails when max-fee exceeded - should fail", async () => {
      const tightMaxFee = 0.001; // 0.1%
      const editIx = await editGlobalFeeState(program, {
        admin: wallet.publicKey,
        wallet: globalFeeWallet,
        bankInitFlatSolFee: INIT_POOL_ORIGINATION_FEE,
        liquidationFlatSolFee: LIQUIDATION_FLAT_FEE,
        orderInitFlatFeeDefault: ORDER_INIT_FLAT_FEE_DEFAULT,
        programFeeFixed: bigNumberToWrappedI80F48(PROGRAM_FEE_FIXED),
        programFeeRate: bigNumberToWrappedI80F48(PROGRAM_FEE_RATE),
        liquidationMaxFee: bigNumberToWrappedI80F48(LIQUIDATION_MAX_FEE),
        orderExecutionMaxFee: bigNumberToWrappedI80F48(tightMaxFee),
      });
      await program.provider.sendAndConfirm(new Transaction().add(editIx));

      try {
        const { assetNative, liabNative } = await fetchPricingInputs();
        const threshold = wrappedI80F48toBigNumber(highTakeProfit).toNumber();
        const biasedPrice = computeBiasedPrice(
          assetNative,
          liabNative,
          threshold,
          confFactor,
          1,
        );

        oracles.tokenAPrice = biasedPrice;
        const slot = new BN(Math.floor(Date.now() / 1000));
        await refreshPullOracles(
          oracles,
          wallet.payer,
          slot,
          Math.floor(Date.now() / 1000),
        );

        const remaining = buildRemaining();
        const baseWithdraw = calcWithdrawAmount(oracles.tokenAPrice);
        const excessiveWithdraw = baseWithdraw.muln(2); // +100%
        const { startIx, repayInstruction, withdrawInstruction, endIx } =
          await buildExecutionIxs(remaining, remaining, excessiveWithdraw);

        await expectFailedTxWithError(
          async () => {
            await keeperProgram.provider.sendAndConfirm(
              new Transaction()
                .add(startIx)

                .add(repayInstruction)
                .add(withdrawInstruction)
                .add(endIx),
            );
          },
          "OrderExecutionOverWithdrawal",
          6114,
        );
      } finally {
        const resetIx = await editGlobalFeeState(program, {
          admin: wallet.publicKey,
          wallet: globalFeeWallet,
          bankInitFlatSolFee: INIT_POOL_ORIGINATION_FEE,
          liquidationFlatSolFee: LIQUIDATION_FLAT_FEE,
          orderInitFlatFeeDefault: ORDER_INIT_FLAT_FEE_DEFAULT,
          programFeeFixed: bigNumberToWrappedI80F48(PROGRAM_FEE_FIXED),
          programFeeRate: bigNumberToWrappedI80F48(PROGRAM_FEE_RATE),
          liquidationMaxFee: bigNumberToWrappedI80F48(LIQUIDATION_MAX_FEE),
          orderExecutionMaxFee: bigNumberToWrappedI80F48(
            ORDER_EXECUTION_MAX_FEE,
          ),
        });
        await program.provider.sendAndConfirm(new Transaction().add(resetIx));
        await restoreOracles();
      }
    });

    it("Take-profit!!! - happy path", async () => {
      const { assetNative, liabNative } = await fetchPricingInputs();
      const threshold = wrappedI80F48toBigNumber(highTakeProfit).toNumber();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        threshold,
        confFactor,
        1,
      );

      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const orderBefore = await program.account.order.fetch(orderPk);
      const accBefore = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );

      const startRemaining = buildRemaining();
      const endRemaining = buildRemaining(false, true, true);
      const withdrawAmount = calcWithdrawAmount(oracles.tokenAPrice);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(startRemaining, endRemaining, withdrawAmount);

      await keeperProgram.provider.sendAndConfirm(
        new Transaction()
          .add(startIx)
          .add(repayInstruction)
          .add(withdrawInstruction)
          .add(endIx),
      );

      // Verify the order account has been closed
      const orderInfo = await program.provider.connection.getAccountInfo(
        orderPk,
      );
      assert.isNull(
        orderInfo,
        "expected order account to be closed after execution",
      );

      // Fetch post-execution marginfi account
      const accAfter = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );
      assert.equal(accAfter.activeOrders, 0);

      // Determine bank PKs for the asset and liability balances from pre-exec state
      const assetTag = orderBefore.tags[0];
      const liabilityTag = orderBefore.tags[1];
      const preAsset = accBefore.lendingAccount.balances.find(
        (b: any) => Number(b.tag) === Number(assetTag),
      );
      const preLiability = accBefore.lendingAccount.balances.find(
        (b: any) => Number(b.tag) === Number(liabilityTag),
      );

      const assetBankPk = preAsset.bankPk.toString();
      const liabilityBankPk = preLiability.bankPk.toString();

      // Asset should still exist
      const postAsset = accAfter.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.toString() === assetBankPk,
      );
      assert.exists(
        postAsset,
        `expected asset balance for bank ${assetBankPk} to still exist after execution`,
      );

      // Liability should no longer exist
      const postLiability = accAfter.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.toString() === liabilityBankPk,
      );
      assert.isUndefined(
        postLiability,
        `expected liability balance for bank ${liabilityBankPk} to be removed after execution`,
      );

      // Balances not part of the order must remain unchanged
      const orderBankSet = new Set([assetBankPk, liabilityBankPk]);
      for (const preBal of accBefore.lendingAccount.balances) {
        const preBank = preBal.bankPk.toString();
        if (orderBankSet.has(preBank)) continue;

        const postBal = accAfter.lendingAccount.balances.find(
          (b: any) => b.bankPk && b.bankPk.toString() === preBank,
        );
        assert.exists(
          postBal,
          `expected other balance for bank ${preBank} to still exist after execution`,
        );
        assert.deepEqual(
          preBal,
          postBal,
          `pre balance to equal post balance ${preBank}`,
        );
      }

      // Compute asset-value estimate and assert it exceeds the trigger threshold.
      // We don't take advantage of the max-fee or slippage here, so we compare it
      // directly to the threshold.
      const singleAssetPrice = oracles.tokenAPrice;
      const singleAssetDecimals = ecosystem.tokenADecimals;

      const assetSharesPost = wrappedI80F48toBigNumber(
        postAsset.assetShares,
      ).toNumber();
      const assetNativeAmount = assetSharesPost / 10 ** singleAssetDecimals;
      const assetValue = assetNativeAmount * singleAssetPrice;

      assert.isAbove(
        assetValue,
        wrappedI80F48toBigNumber(highTakeProfit).toNumber(),
        `expected asset value (${assetValue}) to exceed 800`,
      );
    });

    it("Stop-loss execution - happy path", async () => {
      const slThreshold = 30;
      await reBorrowAndPlaceOrder({
        stopLoss: {
          threshold: bigNumberToWrappedI80F48(slThreshold),
          maxSlippage,
        },
      });

      const { assetNative, liabNative } = await fetchPricingInputs();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        slThreshold,
        confFactor,
        -1,
      );

      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const accBefore = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );

      const remaining = buildRemaining();
      const withdrawAmount = calcWithdrawAmount(oracles.tokenAPrice);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(remaining, remaining, withdrawAmount);

      await keeperProgram.provider.sendAndConfirm(
        new Transaction()
          .add(startIx)

          .add(repayInstruction)
          .add(withdrawInstruction)
          .add(endIx),
      );

      const orderInfo = await program.provider.connection.getAccountInfo(
        orderPk,
      );
      assert.isNull(
        orderInfo,
        "expected order to be closed after stop-loss execution",
      );

      const accAfter = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );
      assert.equal(accAfter.activeOrders, 0);

      const postLiability = accAfter.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.equals(bankUsdc),
      );
      assert.isUndefined(
        postLiability,
        "expected liability to be removed after stop-loss",
      );

      const postAsset = accAfter.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.equals(bankA),
      );
      assert.exists(
        postAsset,
        "expected asset balance to still exist after stop-loss",
      );

      for (const preBal of accBefore.lendingAccount.balances) {
        const preBank = preBal.bankPk.toString();
        if (preBank === bankA.toString() || preBank === bankUsdc.toString())
          continue;

        const postBal = accAfter.lendingAccount.balances.find(
          (b: any) => b.bankPk && b.bankPk.toString() === preBank,
        );
        assert.exists(
          postBal,
          `expected balance for bank ${preBank} to remain after stop-loss`,
        );
        assert.deepEqual(
          preBal,
          postBal,
          `balance ${preBank} should be unchanged after stop-loss`,
        );
      }
    });

    it("Both trigger (stop-loss path) execution - happy path", async () => {
      const bothSl = 25;
      const bothTp = 200;
      await reBorrowAndPlaceOrder({
        both: {
          stopLoss: bigNumberToWrappedI80F48(bothSl),
          takeProfit: bigNumberToWrappedI80F48(bothTp),
          maxSlippage,
        },
      });

      const { assetNative, liabNative } = await fetchPricingInputs();
      const biasedPrice = computeBiasedPrice(
        assetNative,
        liabNative,
        bothSl,
        confFactor,
        -1,
      );

      oracles.tokenAPrice = biasedPrice;
      const slot = new BN(Math.floor(Date.now() / 1000));
      await refreshPullOracles(
        oracles,
        wallet.payer,
        slot,
        Math.floor(Date.now() / 1000),
      );

      const accBefore = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );

      const remaining = buildRemaining();
      const withdrawAmount = calcWithdrawAmount(oracles.tokenAPrice);
      const { startIx, repayInstruction, withdrawInstruction, endIx } =
        await buildExecutionIxs(remaining, remaining, withdrawAmount);

      await keeperProgram.provider.sendAndConfirm(
        new Transaction()
          .add(startIx)

          .add(repayInstruction)
          .add(withdrawInstruction)
          .add(endIx),
      );

      const orderInfo = await program.provider.connection.getAccountInfo(
        orderPk,
      );
      assert.isNull(
        orderInfo,
        "expected order to be closed after both-trigger SL execution",
      );

      const accAfter = await program.account.marginfiAccount.fetch(
        userMarginfiAccount,
      );
      assert.equal(accAfter.activeOrders, 0);

      const postLiability = accAfter.lendingAccount.balances.find(
        (b: any) => b.bankPk && b.bankPk.equals(bankUsdc),
      );
      assert.isUndefined(
        postLiability,
        "expected liability to be removed after both-trigger SL",
      );

      for (const preBal of accBefore.lendingAccount.balances) {
        const preBank = preBal.bankPk.toString();
        if (preBank === bankA.toString() || preBank === bankUsdc.toString())
          continue;

        const postBal = accAfter.lendingAccount.balances.find(
          (b: any) => b.bankPk && b.bankPk.toString() === preBank,
        );
        assert.exists(
          postBal,
          `expected balance for bank ${preBank} to remain after both-trigger`,
        );
        assert.deepEqual(
          preBal,
          postBal,
          `balance ${preBank} should be unchanged after both-trigger`,
        );
      }
    });
  });
});
