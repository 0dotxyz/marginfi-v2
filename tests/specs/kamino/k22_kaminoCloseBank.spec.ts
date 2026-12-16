import { BN } from "@coral-xyz/anchor";
import {
  ComputeBudgetProgram,
  Keypair,
  PublicKey,
  Transaction,
} from "@solana/web3.js";
import { assert } from "chai";
import {
  A_FARM_STATE,
  bankrunContext,
  bankrunProgram,
  bankRunProvider,
  ecosystem,
  farmAccounts,
  groupAdmin,
  kaminoAccounts,
  kaminoGroup,
  MARKET,
  oracles,
  TOKEN_A_RESERVE,
  USDC_RESERVE,
} from "../../rootHooks";
import {
  assertBankrunTxFailed,
  getTokenBalance,
} from "../../utils/genericTests";
import { closeBank } from "../../utils/group-instructions";
import {
  closeBankKamino,
  makeAddKaminoBankIx,
  makeInitObligationIx,
} from "../../utils/kamino-instructions";
import { defaultKaminoBankConfig } from "../../utils/kamino-utils";
import {
  deriveBankWithSeed,
  deriveBaseObligation,
  deriveFeeVault,
  deriveInsuranceVault,
  deriveLiquidityVault,
  deriveLiquidityVaultAuthority,
  deriveUserState,
} from "../../utils/pdas";
import { processBankrunTransaction } from "../../utils/tools";
import { setBankAssetShares } from "../../utils/bank-share-fixtures";
import { FARMS_PROGRAM_ID } from "../../utils/types";

const SEED_AMOUNT = 500;
const BANK_CANNOT_CLOSE = 6078;
const INVALID_KAMINO_OBLIGATION = 6214;

/** Adds a Kamino bank, seeds its obligation, and returns what the close needs. */
const setupBank = async (
  seed: number,
  mint: PublicKey,
  oracle: PublicKey,
  reserve: PublicKey,
  adminTokenAccount: PublicKey,
  farmState: PublicKey | null
) => {
  const market = kaminoAccounts.get(MARKET);
  const [bank] = deriveBankWithSeed(
    bankrunProgram.programId,
    kaminoGroup.publicKey,
    mint,
    new BN(seed)
  );
  const [authority] = deriveLiquidityVaultAuthority(
    bankrunProgram.programId,
    bank
  );
  const [obligation] = deriveBaseObligation(authority, market);
  const obligationFarmUserState = farmState
    ? deriveUserState(FARMS_PROGRAM_ID, farmState, obligation)[0]
    : null;

  await processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      await makeAddKaminoBankIx(
        groupAdmin.mrgnBankrunProgram,
        {
          group: kaminoGroup.publicKey,
          feePayer: groupAdmin.wallet.publicKey,
          bankMint: mint,
          kaminoReserve: reserve,
          kaminoMarket: market,
          oracle,
        },
        { config: defaultKaminoBankConfig(oracle), seed: new BN(seed) }
      )
    ),
    [groupAdmin.wallet]
  );
  await processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      ComputeBudgetProgram.setComputeUnitLimit({ units: 2_000_000 }),
      await makeInitObligationIx(
        groupAdmin.mrgnBankrunProgram,
        {
          feePayer: groupAdmin.wallet.publicKey,
          bank,
          signerTokenAccount: adminTokenAccount,
          lendingMarket: market,
          reserve,
          obligationFarmUserState,
          reserveFarmState: farmState,
        },
        new BN(SEED_AMOUNT)
      )
    ),
    [groupAdmin.wallet]
  );

  const closeTx = async (closeObligation?: PublicKey) =>
    new Transaction().add(
      ComputeBudgetProgram.setComputeUnitLimit({ units: 1_400_000 }),
      await closeBankKamino(groupAdmin.mrgnBankrunProgram, {
        bank,
        mint,
        adminTokenAccount,
        lendingMarket: market,
        reserve,
        obligation: closeObligation,
        obligationFarmUserState,
        reserveFarmState: farmState,
      })
    );
  return { bank, authority, obligation, closeTx };
};

const expectCloseFails = async (
  tx: Transaction,
  code: number,
  message?: string
) => {
  const result = await processBankrunTransaction(
    bankrunContext,
    tx,
    [groupAdmin.wallet],
    true
  );
  if (message) {
    assert.isTrue(
      "meta" in result &&
        result.meta.logMessages.some((log) => log.includes(message)),
      `expected log: ${message}`
    );
  }
  assertBankrunTxFailed(result, code);
};

/** Closes the bank: its vaults and obligation are closed, the seed and rent go to the admin. */
const closeAndCheck = async (
  {
    bank,
    authority,
    obligation,
    closeTx,
  }: Awaited<ReturnType<typeof setupBank>>,
  adminTokenAccount: PublicKey
) => {
  const closed = [
    bank,
    obligation,
    ...[deriveLiquidityVault, deriveInsuranceVault, deriveFeeVault].map(
      (derive) => derive(bankrunProgram.programId, bank)[0]
    ),
  ];
  const infos = await Promise.all(
    closed.map((k) => bankRunProvider.connection.getAccountInfo(k))
  );
  infos.forEach((info) => assert.isNotNull(info));
  const rent = infos.reduce((sum, info) => sum + info.lamports, 0);
  const [lamportsBefore, tokensBefore] = await Promise.all([
    bankRunProvider.connection.getBalance(groupAdmin.wallet.publicKey),
    getTokenBalance(bankRunProvider, adminTokenAccount),
  ]);

  await processBankrunTransaction(bankrunContext, await closeTx(), [
    groupAdmin.wallet,
  ]);

  for (const k of closed) {
    assert.isNull(await bankRunProvider.connection.getAccountInfo(k));
  }
  assert.equal(
    await bankRunProvider.connection.getBalance(authority),
    0,
    "obligation rent forwarded to the admin"
  );
  const [lamportsAfter, tokensAfter] = await Promise.all([
    bankRunProvider.connection.getBalance(groupAdmin.wallet.publicKey),
    getTokenBalance(bankRunProvider, adminTokenAccount),
  ]);
  // Seed back, less Kamino rounding.
  assert.approximately(tokensAfter - tokensBefore, SEED_AMOUNT, 1);
  // Minus the tx fee.
  assert.isAtLeast(lamportsAfter - lamportsBefore, rent - 10_000);
};

describe("k22: Close Kamino bank with its obligation", () => {
  it("(admin) closes a USDC (no farm) bank, its vaults and obligation", async () => {
    const mint = ecosystem.usdcMint.publicKey;
    const setup = await setupBank(
      2201,
      mint,
      oracles.usdcOracle.publicKey,
      kaminoAccounts.get(USDC_RESERVE),
      groupAdmin.usdcAccount,
      null
    );
    // A failed close must roll back the venue withdrawal while any shares are still owned.
    await setBankAssetShares(bankrunContext, setup.bank, 10, 9);
    const obligationBefore = await bankRunProvider.connection.getAccountInfo(setup.obligation);
    await expectCloseFails(await setup.closeTx(), BANK_CANNOT_CLOSE);
    const obligationAfter = await bankRunProvider.connection.getAccountInfo(setup.obligation);
    assert.deepEqual(obligationAfter.data, obligationBefore.data);
    // The seeded position represents the backing for shares purged from a bankrupt account.
    await setBankAssetShares(bankrunContext, setup.bank, 10, 10);

    // Another obligation (not owned by Kamino) would skip the withdrawal and strand the seed.
    await expectCloseFails(
      await setup.closeTx(Keypair.generate().publicKey),
      INVALID_KAMINO_OBLIGATION
    );
    // The plain close must refuse Kamino banks: it would strand the seed position.
    await expectCloseFails(
      new Transaction().add(
        await closeBank(groupAdmin.mrgnBankrunProgram, {
          marginfiGroup: kaminoGroup.publicKey,
          bank: setup.bank,
          admin: groupAdmin.wallet.publicKey,
          mint,
          adminTokenAccount: groupAdmin.usdcAccount,
        })
      ),
      BANK_CANNOT_CLOSE,
      "use close_bank_kamino"
    );

    await closeAndCheck(setup, groupAdmin.usdcAccount);
  });

  it("(admin) closes a Token A (collateral farm) bank, its vaults and obligation", async () => {
    const setup = await setupBank(
      2202,
      ecosystem.tokenAMint.publicKey,
      oracles.tokenAOracle.publicKey,
      kaminoAccounts.get(TOKEN_A_RESERVE),
      groupAdmin.tokenAAccount,
      farmAccounts.get(A_FARM_STATE)
    );
    await closeAndCheck(setup, groupAdmin.tokenAAccount);
  });
});
