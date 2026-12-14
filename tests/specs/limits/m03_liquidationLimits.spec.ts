import { BN } from "@coral-xyz/anchor";
import {
  createAssociatedTokenAccountIdempotentInstruction,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import {
  ComputeBudgetProgram,
  Keypair,
  PublicKey,
  Transaction,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";
import { assert } from "chai";
import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import {
  bankrunContext,
  bankrunProgram,
  banksClient,
  globalProgramAdmin,
  ecosystem,
  groupAdmin,
  klendBankrunProgram,
  oracles,
  users,
} from "../../rootHooks";
import {
  configureBank,
  configureBankOracle,
  setFixedPrice,
} from "../../utils/group-instructions";
import {
  BankConfigOptRaw,
  blankBankConfigOptRaw,
  CIRCUIT_BREAKER_ENABLED,
  MAX_BALANCES,
  ORACLE_SETUP_JUPLEND_LST,
  ORACLE_SETUP_JUPLEND_MSOL,
  ORACLE_SETUP_KAMINO_LST,
  ORACLE_SETUP_KAMINO_MSOL,
  ORACLE_SETUP_PYTH_LST,
  ORACLE_SETUP_PYTH_MSOL,
  ORACLE_SETUP_PT_PYTH,
} from "../../utils/types";
import {
  borrowIx,
  composeRemainingAccounts,
  composeRemainingAccountsMetaBanksOnly,
  composeRemainingAccountsWriteableMeta,
  depositIx,
  endLiquidationIx,
  initLiquidationRecordIx,
  liquidateIx,
  pulseBankPrice,
  repayIx,
  startLiquidationIx,
  withdrawIx,
} from "../../utils/user-instructions";
import {
  countTxAccountLocks,
  createLookupTableForInstructions,
  getBankrunBlockhash,
  getBankrunTime,
  mintToTokenAccount,
  processBankrunTransaction,
  processBankrunV0Transaction,
  quiet,
  TX_ACCOUNT_LOCK_LIMIT,
} from "../../utils/tools";
import { genericMultiBankTestSetup } from "../../genericSetups";
import { refreshPullOraclesBankrun } from "../../utils/bankrun-oracles";
import { createMintBankrun } from "../../utils/mocks";
import {
  defaultKaminoBankConfig,
  simpleRefreshObligation,
  simpleRefreshReserve,
} from "../../utils/kamino-utils";
import {
  createKaminoMarket,
  createReserve,
} from "../../utils/kamino-reserve-setup";
import {
  makeAddKaminoBankIx,
  makeInitObligationIx,
  makeKaminoDepositIx,
} from "../../utils/kamino-instructions";
import {
  configureJuplendProtocolPermissions,
  initJuplendGlobals,
  initJuplendPool,
} from "../../utils/juplend/jlr-pool-setup";
import {
  addJuplendBankIx,
  makeJuplendInitPositionIx,
} from "../../utils/juplend/group-instructions";
import { makeJuplendDepositIx } from "../../utils/juplend/user-instructions";
import { refreshJupSimple } from "../../utils/juplend/shorthand-instructions";
import { getJuplendPrograms } from "../../utils/juplend/programs";
import {
  defaultJuplendBankConfig,
  DEFAULT_BORROW_CONFIG_MIN,
  JuplendPoolKeys,
} from "../../utils/juplend/types";
import { deriveJuplendGlobalKeys } from "../../utils/juplend/juplend-pdas";
import { toI80Scaled } from "../../utils/bn-utils";
import {
  deriveBankWithSeed,
  deriveBaseObligation,
  deriveLiquidityVaultAuthority,
} from "../../utils/pdas";

/** Mirrors the program's `MAX_COSTLY_POSITIONS`. */
const CAP = 4;
/** Swept past the cap so the log still shows where each path actually tops out. */
const PROBE = 8;
const DECIMALS = 9;
const TOKENS = (n: number) => new BN(n * 10 ** DECIMALS);

/** Real mainnet pricing accounts loaded at genesis; cloned with the bank's mint patched in. */
const SANCTUM_SPL_POOL = new PublicKey(
  "9mhGNSPArRMHpLDMSmxAvuoizBqtBGqYdT8WGuqgxNdn",
);
const MSOL_STATE = new PublicKey(
  "8szGkuLTAux9XMgZ2vtY39jVSowEcpBfFfD8hXSEqdGC",
);

const EXPONENT_PROGRAM = new PublicKey(
  "ExponentnaRg3CQbW6dqQNZKXp7gtZ9DGMp1cwC4HAS7",
);
const VAULT_DISCRIMINATOR = Buffer.from([211, 8, 232, 43, 2, 152, 117, 119]);
const RATE_PRECISION = 1_000_000_000_000n;

type Venue = "kamino" | "juplend" | "native";
type NativeOracle = "mixed" | "lst" | "pt";

const SCENARIOS: Array<{
  venue: Venue;
  oracle: NativeOracle;
  groupSeed: string;
}> = [
  {
    venue: "juplend",
    oracle: "mixed",
    groupSeed: "MARGINFI_GROUP_SEED_12340000M300",
  },
  {
    venue: "kamino",
    oracle: "mixed",
    groupSeed: "MARGINFI_GROUP_SEED_12340000M301",
  },
  {
    venue: "kamino",
    oracle: "lst",
    groupSeed: "MARGINFI_GROUP_SEED_12340000M302",
  },
  {
    venue: "native",
    oracle: "lst",
    groupSeed: "MARGINFI_GROUP_SEED_12340000M303",
  },
  {
    venue: "native",
    oracle: "pt",
    groupSeed: "MARGINFI_GROUP_SEED_12340000M304",
  },
];

type VenueBank = {
  bank: PublicKey;
  mint: PublicKey;
  reserve?: PublicKey;
  pool?: JuplendPoolKeys;
  /** bank, SOL/USD feed, venue state, LST/mSOL pricing account. */
  group: PublicKey[];
};

SCENARIOS.forEach(({ venue, oracle, groupSeed }) => {
  describe(`m03: Liquidation limits, ${venue} collateral + ${oracle} native oracles`, () => {
    const cap = venue === "native" ? 0 : CAP;
    const ACCOUNT = `throwaway_account_m3_${venue}_${oracle}`;
    const venueBanks: VenueBank[] = [];
    let debtBank: PublicKey;
    let debtGroup: PublicKey[];
    /** The seized position, held in a native Pyth-priced bank. */
    let nativeBank: PublicKey;
    let nativeGroup: PublicKey[];
    let market: PublicKey;

    const liquidatee = () => users[0];
    const liquidator = () => groupAdmin;
    const ata = (mint: PublicKey, owner: PublicKey) =>
      getAssociatedTokenAddressSync(mint, owner);
    const wsolOracle = () => oracles.wsolOracle.publicKey;
    const active = (n: number) => venueBanks.slice(0, n);
    let padGroups: PublicKey[][] = [];
    const realPadGroups: PublicKey[][] = [];
    const feedCopies: PublicKey[] = [];
    const refreshFeeds = async () => {
      await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);
      const source = (await banksClient.getAccount(wsolOracle()))!;
      for (const key of feedCopies) bankrunContext.setAccount(key, source);
    };
    const copyFeed = async () => {
      const key = Keypair.generate().publicKey;
      bankrunContext.setAccount(
        key,
        (await banksClient.getAccount(wsolOracle()))!,
      );
      feedCopies.push(key);
      return key;
    };
    const liquidateeGroups = (n: number) => [
      ...active(n).map((b) => b.group),
      nativeGroup,
      ...padGroups,
      debtGroup,
    ];
    /** Model a full account, with a unique Pyth feed and multiplier for each native bank. */
    const padToFullAccount = (n: number) => {
      padGroups = Array.from(
        { length: MAX_BALANCES - 2 - n },
        (_, i) =>
          realPadGroups[i] ?? [
            PublicKey.unique(),
            PublicKey.unique(),
            PublicKey.unique(),
          ],
      );
    };
    const obligationOf = (b: VenueBank) =>
      deriveBaseObligation(
        deriveLiquidityVaultAuthority(bankrunProgram.programId, b.bank)[0],
        market,
      )[0];

    /** Venue state the health check reads must be fresh in the same slot. */
    const refreshIxs = async (n: number): Promise<TransactionInstruction[]> =>
      venue === "native"
        ? []
        : venue === "kamino"
        ? [
            await klendBankrunProgram.methods
              .refreshReservesBatch(true)
              .remainingAccounts(
                active(n).flatMap((b) => [
                  { pubkey: b.reserve!, isSigner: false, isWritable: true },
                  { pubkey: market, isSigner: false, isWritable: false },
                ]),
              )
              .instruction(),
          ]
        : Promise.all(
            active(n).map((b) =>
              refreshJupSimple(getJuplendPrograms().lending, { pool: b.pool! }),
            ),
          );

    const classicIxs = async (n: number, bundled = true) => {
      const liquidateeAccounts = composeRemainingAccounts(liquidateeGroups(n));
      const liquidatorAccounts = composeRemainingAccounts([
        debtGroup,
        nativeGroup,
      ]);
      return [
        ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
        ...(bundled ? await refreshIxs(n) : []),
        await liquidateIx(liquidator().mrgnBankrunProgram, {
          assetBankKey: nativeBank,
          liabilityBankKey: debtBank,
          liquidatorMarginfiAccount: liquidator().accounts.get(ACCOUNT),
          liquidateeMarginfiAccount: liquidatee().accounts.get(ACCOUNT),
          remaining: [
            ...nativeGroup.slice(1),
            ...debtGroup.slice(1),
            ...liquidatorAccounts,
            ...liquidateeAccounts,
          ],
          amount: TOKENS(0.1),
          liquidateeAccounts: liquidateeAccounts.length,
          liquidatorAccounts: liquidatorAccounts.length,
        }),
      ];
    };

    const receivershipIxs = async (n: number, bundled = true) => {
      const program = liquidator().mrgnBankrunProgram;
      const marginfiAccount = liquidatee().accounts.get(ACCOUNT);
      const groups = liquidateeGroups(n);
      return [
        ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
        ...(bundled ? await refreshIxs(n) : []),
        await startLiquidationIx(program, {
          marginfiAccount,
          liquidationReceiver: liquidator().wallet.publicKey,
          remaining: composeRemainingAccountsWriteableMeta(groups),
        }),
        await withdrawIx(program, {
          marginfiAccount,
          bank: nativeBank,
          tokenAccount: liquidator().lstAlphaAccount,
          remaining: nativeGroup,
          amount: TOKENS(0.01),
        }),
        await repayIx(program, {
          marginfiAccount,
          bank: debtBank,
          tokenAccount: liquidator().lstAlphaAccount,
          amount: TOKENS(0.01),
        }),
        await endLiquidationIx(program, {
          marginfiAccount,
          remaining: composeRemainingAccountsMetaBanksOnly(groups),
        }),
      ];
    };

    /** Refresh in its own transaction, then liquidate. Both must land in the same slot, so the
     * lookup table (which warps to activate, and which the refresh needs for size) is built first. */
    const sendSplit = async (
      ixs: TransactionInstruction[],
      n: number,
      signer = liquidator().wallet,
      dumpLogOnFail = true,
    ) => {
      const refresh = await refreshIxs(n);
      const lut = await createLookupTableForInstructions(signer, [
        ...refresh,
        ...ixs,
      ]);
      await refreshFeeds();
      for (const batch of [refresh, ixs]) {
        if (batch.length === 0) continue;
        const message = new TransactionMessage({
          payerKey: signer.publicKey,
          recentBlockhash: await getBankrunBlockhash(bankrunContext),
          instructions: batch,
        }).compileToV0Message([lut]);
        const result = await processBankrunV0Transaction(
          bankrunContext,
          new VersionedTransaction(message),
          [signer],
          false,
          dumpLogOnFail,
        );
        console.log(
          `  ${batch === refresh ? "refresh" : "transaction"}: ${
            result.computeUnitsConsumed
          } CU`,
        );
      }
    };

    /** Copies a real pricing account, repointing the mint it validates against at `mint`. */
    const cloneWithMint = async (
      source: PublicKey,
      mintOffset: number,
      mint: PublicKey,
    ) => {
      const acc = (await banksClient.getAccount(source))!;
      const data = Buffer.from(acc.data);
      mint.toBuffer().copy(data, mintOffset);
      const key = Keypair.generate().publicKey;
      bankrunContext.setAccount(key, { ...acc, data });
      return key;
    };

    const addVenueState = async (
      group: PublicKey,
      seed: BN,
      mint: PublicKey,
      out: VenueBank,
    ) => {
      const admin = liquidator();
      if (venue === "kamino") {
        const reserve = Keypair.generate();
        await createReserve(
          reserve,
          market,
          mint,
          `m03_reserve_${seed}`,
          DECIMALS,
          wsolOracle(),
          ata(mint, admin.wallet.publicKey),
        );
        out.reserve = reserve.publicKey;
        await processBankrunTransaction(
          bankrunContext,
          new Transaction().add(
            await simpleRefreshReserve(
              klendBankrunProgram,
              out.reserve,
              market,
              wsolOracle(),
            ),
            await makeAddKaminoBankIx(
              admin.mrgnBankrunProgram,
              {
                group,
                feePayer: admin.wallet.publicKey,
                bankMint: mint,
                kaminoReserve: out.reserve,
                kaminoMarket: market,
                oracle: wsolOracle(),
              },
              { config: defaultKaminoBankConfig(wsolOracle()), seed },
            ),
          ),
          [admin.wallet],
        );
        await processBankrunTransaction(
          bankrunContext,
          new Transaction().add(
            ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
            await makeInitObligationIx(
              admin.mrgnBankrunProgram,
              {
                feePayer: admin.wallet.publicKey,
                bank: out.bank,
                signerTokenAccount: ata(mint, admin.wallet.publicKey),
                lendingMarket: market,
                reserve: out.reserve,
              },
              TOKENS(1),
            ),
          ),
          [admin.wallet],
        );
        return out.reserve;
      }

      const pool = await initJuplendPool({
        admin: admin.wallet,
        mint,
        symbol: `m03_${seed}`,
        decimals: DECIMALS,
      });
      await configureJuplendProtocolPermissions({
        admin: admin.wallet,
        mint,
        lending: pool.lending,
        rateModel: pool.rateModel,
        tokenReserve: pool.tokenReserve,
        supplyPositionOnLiquidity: pool.supplyPositionOnLiquidity,
        borrowPositionOnLiquidity: pool.borrowPositionOnLiquidity,
        tokenProgram: pool.tokenProgram,
        borrowConfig: DEFAULT_BORROW_CONFIG_MIN,
      });
      out.pool = pool;
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await addJuplendBankIx(admin.mrgnBankrunProgram, {
            group,
            feePayer: admin.wallet.publicKey,
            bankMint: mint,
            bankSeed: seed,
            oracle: wsolOracle(),
            jupLendingState: pool.lending,
            fTokenMint: pool.fTokenMint,
            config: defaultJuplendBankConfig(wsolOracle(), DECIMALS),
            tokenProgram: pool.tokenProgram,
          }),
        ),
        [admin.wallet],
      );
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          createAssociatedTokenAccountIdempotentInstruction(
            admin.wallet.publicKey,
            (
              await bankrunProgram.account.bank.fetch(out.bank)
            ).integrationAcc3,
            deriveLiquidityVaultAuthority(
              bankrunProgram.programId,
              out.bank,
            )[0],
            mint,
            pool.tokenProgram,
          ),
          await makeJuplendInitPositionIx(admin.mrgnBankrunProgram, {
            feePayer: admin.wallet.publicKey,
            signerTokenAccount: ata(mint, admin.wallet.publicKey),
            bank: out.bank,
            pool,
            seedDepositAmount: TOKENS(1),
            tokenProgram: pool.tokenProgram,
          }),
        ),
        [admin.wallet],
      );
      return pool.lending;
    };

    const addVenueBank = async (group: PublicKey, seed: BN, isLst: boolean) => {
      const admin = liquidator();
      const mintKp = Keypair.generate();
      const mint = mintKp.publicKey;
      await createMintBankrun(
        bankrunContext,
        globalProgramAdmin.wallet,
        DECIMALS,
        mintKp,
      );
      for (const owner of [
        admin.wallet.publicKey,
        liquidatee().wallet.publicKey,
      ]) {
        await processBankrunTransaction(
          bankrunContext,
          new Transaction().add(
            createAssociatedTokenAccountIdempotentInstruction(
              admin.wallet.publicKey,
              ata(mint, owner),
              owner,
              mint,
            ),
          ),
          [admin.wallet],
        );
        await mintToTokenAccount(mint, ata(mint, owner), TOKENS(1_000));
      }

      const [bank] = deriveBankWithSeed(
        bankrunProgram.programId,
        group,
        mint,
        seed,
      );
      const out: VenueBank = { bank, mint, group: [] };
      const venueState = await addVenueState(group, seed, mint, out);

      const feed = await copyFeed();
      const pricing = isLst
        ? await cloneWithMint(SANCTUM_SPL_POOL, 162, mint)
        : await cloneWithMint(MSOL_STATE, 8, mint);
      const type =
        venue === "kamino"
          ? isLst
            ? ORACLE_SETUP_KAMINO_LST
            : ORACLE_SETUP_KAMINO_MSOL
          : isLst
          ? ORACLE_SETUP_JUPLEND_LST
          : ORACLE_SETUP_JUPLEND_MSOL;
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await configureBankOracle(admin.mrgnBankrunProgram, {
            bank,
            type,
            oracle: feed,
            remaining: [venueState, pricing],
          }),
        ),
        [admin.wallet],
      );

      out.group = [bank, feed, venueState, pricing];
      venueBanks.push(out);
    };

    // Each native bank uses a separate feed and multiplier account. The three setups all
    // require [bank, Pyth feed, multiplier], even though their pricing math differs.
    const configureNativeBank = async (bank: PublicKey, index: number) => {
      const feed = await copyFeed();
      let multiplier: PublicKey;
      let ix: TransactionInstruction;
      const kind = oracle === "mixed" ? index % 3 : oracle === "lst" ? 0 : 2;
      if (kind === 2) {
        multiplier = Keypair.generate().publicKey;
        const data = Buffer.alloc(457);
        VAULT_DISCRIMINATOR.copy(data);
        ecosystem.lstAlphaMint.publicKey.toBuffer().copy(data, 104);
        const now = await getBankrunTime(bankrunContext);
        // An unmatured vault exercises interpolation instead of the maturity shortcut.
        data.writeUInt32LE(now - 5_000, 264);
        data.writeUInt32LE(10_000, 268);
        data.writeBigUInt64LE(2n * RATE_PRECISION, 337);
        data.writeBigUInt64LE(2n * RATE_PRECISION, 369);
        data.writeBigUInt64LE(RATE_PRECISION / 2n, 441);
        data.writeBigUInt64LE(RATE_PRECISION, 449);
        bankrunContext.setAccount(multiplier, {
          lamports: 1_000_000_000,
          data,
          owner: EXPONENT_PROGRAM,
          executable: false,
          rentEpoch: 0,
        });
        ix = await setFixedPrice(liquidator().mrgnBankrunProgram, {
          bank,
          price: 0.9,
          setup: ORACLE_SETUP_PT_PYTH,
          remaining: [feed, multiplier],
        });
      } else {
        multiplier = await cloneWithMint(
          kind === 0 ? SANCTUM_SPL_POOL : MSOL_STATE,
          kind === 0 ? 162 : 8,
          ecosystem.lstAlphaMint.publicKey,
        );
        ix = await configureBankOracle(liquidator().mrgnBankrunProgram, {
          bank,
          type: kind === 0 ? ORACLE_SETUP_PYTH_LST : ORACLE_SETUP_PYTH_MSOL,
          oracle: feed,
          remaining: [multiplier],
        });
      }
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(ix),
        [liquidator().wallet],
      );
      return [bank, feed, multiplier];
    };

    const venueDeposit = async (b: VenueBank, amount: BN) => {
      const user = liquidatee();
      const marginfiAccount = user.accounts.get(ACCOUNT);
      const source = ata(b.mint, user.wallet.publicKey);
      const ixs =
        venue === "kamino"
          ? [
              await simpleRefreshReserve(
                klendBankrunProgram,
                b.reserve!,
                market,
                wsolOracle(),
              ),
              await simpleRefreshObligation(
                klendBankrunProgram,
                market,
                obligationOf(b),
                [b.reserve!],
              ),
              await makeKaminoDepositIx(
                user.mrgnBankrunProgram,
                {
                  marginfiAccount,
                  bank: b.bank,
                  signerTokenAccount: source,
                  lendingMarket: market,
                  reserve: b.reserve!,
                },
                amount,
              ),
            ]
          : [
              await makeJuplendDepositIx(user.mrgnBankrunProgram, {
                marginfiAccount,
                signerTokenAccount: source,
                bank: b.bank,
                pool: b.pool!,
                amount,
              }),
            ];
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(...ixs),
        [user.wallet],
        false,
        true,
      );
    };

    // Seed both references so the measured price gates execute their full comparison paths.
    const enableBreaker = async (group: PublicKey[], venueBank?: VenueBank) => {
      const config: BankConfigOptRaw = {
        ...blankBankConfigOptRaw(),
        circuitBreakerEnabled: true,
        cbDeviationBpsTiers: [500, 1000, 2500],
        cbTierDurationsSeconds: [600, 3600, 14400],
        cbEscalationWindowMult: 2,
        cbEmaAlphaBps: 1000,
      };
      const refresh = !venueBank
        ? []
        : venue === "kamino"
        ? [
            await simpleRefreshReserve(
              klendBankrunProgram,
              venueBank.reserve!,
              market,
              wsolOracle(),
            ),
          ]
        : [
            await refreshJupSimple(getJuplendPrograms().lending, {
              pool: venueBank.pool!,
            }),
          ];
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          ...refresh,
          await configureBank(liquidator().mrgnBankrunProgram, {
            bank: group[0],
            bankConfigOpt: config,
          }),
          await pulseBankPrice(liquidator().mrgnBankrunProgram, {
            bank: group[0],
            remaining: group.slice(1),
          }),
        ),
        [liquidator().wallet],
      );
      const bank = await bankrunProgram.account.bank.fetch(group[0]);
      assert.isTrue((Number(bank.flags) & CIRCUIT_BREAKER_ENABLED) !== 0);
      // The gate skips references at or below CB_MIN_REF_PRICE (1 << 20 raw bits).
      assert.isTrue(toI80Scaled(bank.cbReferencePrice) > (1n << 20n));
      assert.isTrue(toI80Scaled(bank.cbWindowReferencePrice) > (1n << 20n));
    };

    before(async () => {
      if (venue === "native") return;
      market = await createKaminoMarket(Array(32).fill(0));
      const globals = deriveJuplendGlobalKeys();
      if (!(await banksClient.getAccount(globals.liquidity)))
        await initJuplendGlobals({ admin: groupAdmin.wallet });
    });

    it(`(admin) inits ${MAX_BALANCES - cap} ${oracle} native banks and ${
      venue === "native" ? 0 : PROBE
    } ${venue} banks`, async () => {
      await refreshPullOraclesBankrun(oracles, bankrunContext, banksClient);
      const admin = liquidator();
      const { banks, throwawayGroup } = await quiet(() =>
        genericMultiBankTestSetup(
          MAX_BALANCES - cap,
          ACCOUNT,
          Buffer.from(groupSeed),
          1_000,
        ),
      );
      debtBank = banks[0];
      nativeBank = banks[1];
      debtGroup = await configureNativeBank(debtBank, 0);
      nativeGroup = await configureNativeBank(nativeBank, 1);
      for (let i = 2; i < banks.length; i++)
        realPadGroups.push(await configureNativeBank(banks[i], i));
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await depositIx(admin.mrgnBankrunProgram, {
            marginfiAccount: admin.accounts.get(ACCOUNT),
            bank: debtBank,
            tokenAccount: admin.lstAlphaAccount,
            amount: TOKENS(10),
          }),
        ),
        [admin.wallet],
      );

      await quiet(async () => {
        for (let i = 0; venue !== "native" && i < PROBE; i++)
          await addVenueBank(
            throwawayGroup.publicKey,
            new BN(1_001 + i),
            oracle === "lst" || i % 2 === 0,
          );
      });
    });

    it("(user 0) fills the account to the venue cap and borrows the debt", async () => {
      const user = liquidatee();
      for (const b of active(cap)) await venueDeposit(b, TOKENS(10));
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await depositIx(user.mrgnBankrunProgram, {
            marginfiAccount: user.accounts.get(ACCOUNT),
            bank: nativeBank,
            tokenAccount: user.lstAlphaAccount,
            amount: TOKENS(10),
          }),
        ),
        [user.wallet],
      );
      for (const group of realPadGroups) {
        await processBankrunTransaction(
          bankrunContext,
          new Transaction().add(
            await depositIx(user.mrgnBankrunProgram, {
              marginfiAccount: user.accounts.get(ACCOUNT),
              bank: group[0],
              tokenAccount: user.lstAlphaAccount,
              amount: TOKENS(1),
            }),
          ),
          [user.wallet],
        );
      }
      padGroups = realPadGroups;
      await refreshFeeds();
      for (const group of [debtGroup, nativeGroup, ...realPadGroups])
        await enableBreaker(group);
      for (const bank of venueBanks) await enableBreaker(bank.group, bank);
      await sendSplit(
        [
          ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
          await borrowIx(user.mrgnBankrunProgram, {
            marginfiAccount: user.accounts.get(ACCOUNT),
            bank: debtBank,
            tokenAccount: user.lstAlphaAccount,
            remaining: composeRemainingAccounts(liquidateeGroups(cap)),
            amount: TOKENS(1),
          }),
        ],
        cap,
        user.wallet,
      );
      const account = await bankrunProgram.account.marginfiAccount.fetch(
        user.accounts.get(ACCOUNT),
      );
      assert.equal(
        account.lendingAccount.balances.filter((balance) => balance.active)
          .length,
        MAX_BALANCES,
      );

      const config = blankBankConfigOptRaw();
      config.liabilityWeightInit = bigNumberToWrappedI80F48(210);
      config.liabilityWeightMaint = bigNumberToWrappedI80F48(200);
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await configureBank(liquidator().mrgnBankrunProgram, {
            bank: debtBank,
            bankConfigOpt: config,
          }),
        ),
        [liquidator().wallet],
      );
    });

    if (venue !== "native")
      it("reports how many positions each liquidation path covers on a full account", async () => {
        const payer = liquidator().wallet.publicKey;
        const locks = async (ixs: TransactionInstruction[]) =>
          countTxAccountLocks(payer, ixs);
        const fits = { classic: 0, recv: 0, classicSplit: 0, recvSplit: 0 };
        let refreshAtCap = 0;
        console.log(
          `\n${venue} + native, ${MAX_BALANCES} balances, limit ${TX_ACCOUNT_LOCK_LIMIT} locks:`,
        );
        for (let n = 1; n <= PROBE; n++) {
          padToFullAccount(n);
          const row = {
            classic: await locks(await classicIxs(n)),
            recv: await locks(await receivershipIxs(n)),
            classicSplit: await locks(await classicIxs(n, false)),
            recvSplit: await locks(await receivershipIxs(n, false)),
          };
          const refresh = await locks(await refreshIxs(n));
          if (n === CAP) refreshAtCap = refresh;
          console.log(
            `  ${String(n).padStart(2)} + ${MAX_BALANCES - n}: classic ${String(
              row.classic,
            ).padStart(2)} (${String(row.classicSplit).padStart(
              2,
            )} split), receivership ${String(row.recv).padStart(2)} (${String(
              row.recvSplit,
            ).padStart(2)} split), refresh tx ${refresh}`,
          );
          for (const k of Object.keys(fits) as Array<keyof typeof fits>)
            if (fits[k] === n - 1 && row[k] <= TX_ACCOUNT_LOCK_LIMIT)
              fits[k] = n;
        }
        padGroups = realPadGroups;
        console.log(
          `  covers: classic ${fits.classic}, receivership ${fits.recv}; with the refresh split out ${fits.classicSplit} and ${fits.recvSplit} (cap ${CAP})`,
        );
        assert.lengthOf(realPadGroups, MAX_BALANCES - CAP - 2);
        assert.isAtLeast(
          fits.classicSplit,
          CAP,
          "split classic liquidation must fit at the cap",
        );
        assert.isBelow(
          fits.recvSplit,
          CAP,
          "split receivership should exceed the lock limit at the cap",
        );
        assert.isAtMost(
          refreshAtCap,
          TX_ACCOUNT_LOCK_LIMIT,
          "the refresh no longer fits one transaction",
        );
      });

    it("(admin) classic liquidation, refresh in its own transaction", async () => {
      await sendSplit(await classicIxs(cap, false), cap);
    });

    it("(admin) checks receivership with a separate refresh", async () => {
      await processBankrunTransaction(
        bankrunContext,
        new Transaction().add(
          await initLiquidationRecordIx(liquidator().mrgnBankrunProgram, {
            marginfiAccount: liquidatee().accounts.get(ACCOUNT),
            feePayer: liquidator().wallet.publicKey,
          }),
        ),
        [liquidator().wallet],
      );
      const ixs = await receivershipIxs(cap, false);
      const locks = countTxAccountLocks(liquidator().wallet.publicKey, ixs);
      console.log(`  receivership: ${locks} account locks`);
      if (venue === "native") {
        assert.isAtMost(locks, TX_ACCOUNT_LOCK_LIMIT);
        await sendSplit(ixs, cap);
        return;
      }
      assert.isAbove(locks, TX_ACCOUNT_LOCK_LIMIT);
      let failure: unknown;
      try {
        await sendSplit(ixs, cap, liquidator().wallet, false);
      } catch (error) {
        failure = error;
      }
      assert.instanceOf(failure, Error);
      assert.include((failure as Error).message, "TooManyAccountLocks");
    });
  });
});
