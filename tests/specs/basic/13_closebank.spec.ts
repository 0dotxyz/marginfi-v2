import { BN, Program } from "@coral-xyz/anchor";
import { BankrunProvider } from "../../utils/litesvm";
import { AccountMeta, PublicKey, Transaction } from "@solana/web3.js";
import { Marginfi } from "../../../target/types/marginfi";
import {
  bankKeypairA,
  bankKeypairUsdc,
  bankrunContext,
  bankrunProgram,
  bankRunProvider,
  ecosystem,
  globalFeeWallet,
  groupAdmin,
  marginfiGroup,
  oracles,
  users,
} from "../../rootHooks";
import {
  CLOSE_ENABLED_FLAG,
  defaultBankConfig,
  ORACLE_SETUP_PYTH_PUSH,
} from "../../utils/types";
import {
  addBankWithSeed,
  collectBankFees,
} from "../../utils/group-instructions";
import {
  composeRemainingAccounts,
  depositIx,
  withdrawIx,
} from "../../utils/user-instructions";
import {
  deriveBankWithSeed,
  deriveFeeVault,
  deriveInsuranceVault,
  deriveLiquidityVault,
} from "../../utils/pdas";
import {
  createAssociatedTokenAccountIdempotentInstruction,
  createTransferInstruction,
  getAssociatedTokenAddressSync,
} from "@solana/spl-token";
import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import { bnToBigIntSafe } from "../../utils/bn-utils";
import { assert } from "chai";
import {
  assertBNEqual,
  expectFailedTxWithError,
  expectFailedTxWithMessage,
  getTokenBalance,
} from "../../utils/genericTests";
import { closeBank } from "../../utils/group-instructions";
import { USER_ACCOUNT } from "../../utils/mocks";
import { dumpAccBalances } from "../../utils/tools";
import { setBankAssetShares } from "../../utils/bank-share-fixtures";

let program: Program<Marginfi>;
let provider: BankrunProvider;

// Byte offsets in the bank account, discriminator included.
const FLAGS_OFFSET = 840;
const TOTAL_ASSET_SHARES_OFFSET = 272;
const PROGRAM_FEES_OUTSTANDING_OFFSET = 904;
const PREMIUM_OUTSTANDING_OFFSET = 1736;

const addTokenABank = async (seed: BN) => {
  await groupAdmin.mrgnProgram.provider.sendAndConfirm(
    new Transaction().add(
      await addBankWithSeed(groupAdmin.mrgnProgram, {
        marginfiGroup: marginfiGroup.publicKey,
        feePayer: groupAdmin.wallet.publicKey,
        bankMint: ecosystem.tokenAMint.publicKey,
        config: defaultBankConfig(),
        seed,
      })
    )
  );
  return deriveBankWithSeed(
    program.programId,
    marginfiGroup.publicKey,
    ecosystem.tokenAMint.publicKey,
    seed
  )[0];
};

/** Overwrites bank bytes at `offset` (the coder can't re-encode a bank). */
const patchBank = async (
  bank: PublicKey,
  offset: number,
  bytes: Uint8Array
) => {
  const info = await provider.connection.getAccountInfo(bank);
  const data = Buffer.from(info.data);
  data.set(bytes, offset);
  bankrunContext.setAccount(bank, { ...info, data });
};

const closeBankTx = async (bank: PublicKey, forceClose?: boolean) =>
  new Transaction().add(
    await closeBank(groupAdmin.mrgnProgram, {
      marginfiGroup: marginfiGroup.publicKey,
      bank,
      forceClose,
      admin: groupAdmin.wallet.publicKey,
      mint: ecosystem.tokenAMint.publicKey,
      adminTokenAccount: groupAdmin.tokenAAccount,
    })
  );

const donate = (vault: PublicKey, amount: number) =>
  users[0].mrgnProgram.provider.sendAndConfirm(
    new Transaction().add(
      createTransferInstruction(
        users[0].tokenAAccount,
        vault,
        users[0].wallet.publicKey,
        amount
      )
    )
  );

describe("Close bank", () => {
  let bankKey: PublicKey;
  const seed = new BN(987613);

  before(async () => {
    provider = bankRunProvider;
    program = bankrunProgram;
    const config = defaultBankConfig();
    [bankKey] = deriveBankWithSeed(
      program.programId,
      marginfiGroup.publicKey,
      ecosystem.tokenAMint.publicKey,
      seed
    );
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await addBankWithSeed(groupAdmin.mrgnProgram, {
          marginfiGroup: marginfiGroup.publicKey,
          feePayer: groupAdmin.wallet.publicKey,
          bankMint: ecosystem.tokenAMint.publicKey,
          config: config,
          seed: seed,
        }),
        await program.methods
          .lendingPoolConfigureBankOracle(
            ORACLE_SETUP_PYTH_PUSH,
            oracles.tokenAOracle.publicKey
          )
          .accountsPartial({
            group: marginfiGroup.publicKey,
            bank: bankKey,
            governanceAdmin: groupAdmin.wallet.publicKey,
          })
          .remainingAccounts([
            {
              pubkey: oracles.tokenAOracle.publicKey,
              isSigner: false,
              isWritable: false,
            } as AccountMeta,
          ])
          .instruction()
      )
    );

    const bank = await program.account.bank.fetch(bankKey);
    assertBNEqual(bank.bankSeed, seed);
  });

  it("bank cannot close with open positions", async () => {
    const userAcc = users[0].accounts.get(USER_ACCOUNT);
    const amount = new BN(1 * 10 ** ecosystem.tokenADecimals);
    await users[0].mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await depositIx(users[0].mrgnProgram, {
          marginfiAccount: userAcc,
          bank: bankKey,
          tokenAccount: users[0].tokenAAccount,
          amount: amount,
          depositUpToLimit: false,
        })
      )
    );

    const bankAfterDeposit = await program.account.bank.fetch(bankKey);
    assert.equal(bankAfterDeposit.lendingPositionCount, 1);

    await expectFailedTxWithError(
      async () => {
        await groupAdmin.mrgnProgram.provider.sendAndConfirm(
          new Transaction().add(
            await closeBank(groupAdmin.mrgnProgram, {
              marginfiGroup: marginfiGroup.publicKey,
              bank: bankKey,
              admin: groupAdmin.wallet.publicKey,
              mint: ecosystem.tokenAMint.publicKey,
              adminTokenAccount: groupAdmin.tokenAAccount,
            })
          )
        );
      },
      "BankCannotClose",
      6078
    );
  });

  it("bank can be closed after the last user withdraws", async () => {
    const userAcc = users[0].accounts.get(USER_ACCOUNT);
    const acc = await users[0].mrgnProgram.account.marginfiAccount.fetch(
      userAcc
    );
    dumpAccBalances(acc);

    // For withdrawAll, include all active balances, including the closing bank.
    const remaining = composeRemainingAccounts(
      [
        [bankKey, oracles.tokenAOracle.publicKey],
        [bankKeypairUsdc.publicKey, oracles.usdcOracle.publicKey],
        [bankKeypairA.publicKey, oracles.tokenAOracle.publicKey],
      ].filter((group) => !group[0].equals(bankKey))
    );
    await users[0].mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await withdrawIx(users[0].mrgnProgram, {
          marginfiAccount: userAcc,
          bank: bankKey,
          tokenAccount: users[0].tokenAAccount,
          remaining,
          amount: new BN(0),
          withdrawAll: true,
        })
      )
    );

    const bankAfterWithdraw = await program.account.bank.fetch(bankKey);
    assert.equal(bankAfterWithdraw.lendingPositionCount, 0);

    const groupBefore = await program.account.marginfiGroup.fetch(
      marginfiGroup.publicKey
    );
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await closeBank(groupAdmin.mrgnProgram, {
          marginfiGroup: marginfiGroup.publicKey,
          bank: bankKey,
          admin: groupAdmin.wallet.publicKey,
          mint: ecosystem.tokenAMint.publicKey,
          adminTokenAccount: groupAdmin.tokenAAccount,
        })
      )
    );
    const groupAfter = await program.account.marginfiGroup.fetch(
      marginfiGroup.publicKey
    );
    assert.equal(groupAfter.banks, groupBefore.banks - 1);

    const info = await provider.connection.getAccountInfo(bankKey);
    assert.isNull(info);
  });

  // A legacy (pre-0.1.4) bank: CLOSE_ENABLED_FLAG unset, so a normal close is rejected, but it holds
  // zero shares/emissions, so it can be force-closed. Simulated by clearing the flag on a new bank.
  describe("force_close", () => {
    let FORCE_BANK: PublicKey;

    before(async () => {
      FORCE_BANK = await addTokenABank(new BN(987614));
      const { flags } = await program.account.bank.fetch(FORCE_BANK);
      const cleared = Buffer.alloc(8);
      cleared.writeBigUInt64LE(
        bnToBigIntSafe(flags) & ~BigInt(CLOSE_ENABLED_FLAG)
      );
      await patchBank(FORCE_BANK, FLAGS_OFFSET, cleared);
    });

    it("rejects a normal close (CLOSE_ENABLED_FLAG unset)", async () => {
      const bank = await program.account.bank.fetch(FORCE_BANK);
      assert.equal(bank.flags.toNumber() & CLOSE_ENABLED_FLAG, 0);

      await expectFailedTxWithError(
        async () => {
          await groupAdmin.mrgnProgram.provider.sendAndConfirm(
            await closeBankTx(FORCE_BANK)
          );
        },
        "BankCannotClose",
        6078
      );

      assert.isNotNull(await provider.connection.getAccountInfo(FORCE_BANK));
    });

    it("rejects force_close while the bank has shares", async () => {
      const shares = (n: number) => bigNumberToWrappedI80F48(n).value;
      await patchBank(FORCE_BANK, TOTAL_ASSET_SHARES_OFFSET, shares(1));
      await expectFailedTxWithError(
        async () => {
          await groupAdmin.mrgnProgram.provider.sendAndConfirm(
            await closeBankTx(FORCE_BANK, true)
          );
        },
        "BankCannotClose",
        6078
      );
      await patchBank(FORCE_BANK, TOTAL_ASSET_SHARES_OFFSET, shares(0));
    });

    it("closes with force_close = true", async () => {
      const groupBefore = await program.account.marginfiGroup.fetch(
        marginfiGroup.publicKey
      );
      await groupAdmin.mrgnProgram.provider.sendAndConfirm(
        await closeBankTx(FORCE_BANK, true)
      );
      const groupAfter = await program.account.marginfiGroup.fetch(
        marginfiGroup.publicKey
      );
      assert.equal(groupAfter.banks, groupBefore.banks - 1);
      assert.isNull(await provider.connection.getAccountInfo(FORCE_BANK));
    });
  });

  it("sweeps the vaults to the admin and closes them", async () => {
    const bank = await addTokenABank(new BN(987615));
    const vaults = [
      deriveLiquidityVault,
      deriveInsuranceVault,
      deriveFeeVault,
    ].map((derive) => derive(program.programId, bank)[0]);
    for (const [i, vault] of vaults.entries()) {
      await donate(vault, i + 1);
    }
    const accounts = [bank, ...vaults];
    const rent = (
      await Promise.all(
        accounts.map((k) => provider.connection.getAccountInfo(k))
      )
    ).reduce((sum, info) => sum + info.lamports, 0);
    const lamportsBefore = await provider.connection.getBalance(
      groupAdmin.wallet.publicKey
    );
    const tokensBefore = await getTokenBalance(
      provider,
      groupAdmin.tokenAAccount
    );

    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      await closeBankTx(bank)
    );

    for (const k of accounts) {
      assert.isNull(await provider.connection.getAccountInfo(k));
    }
    const tokensAfter = await getTokenBalance(
      provider,
      groupAdmin.tokenAAccount
    );
    assert.equal(tokensAfter - tokensBefore, 1 + 2 + 3);
    const lamportsAfter = await provider.connection.getBalance(
      groupAdmin.wallet.publicKey
    );
    // Minus the tx fee.
    assert.isAtLeast(lamportsAfter - lamportsBefore, rent - 10_000);
  });

  it("preserves owned shares and sweeps backing for destroyed shares before closing", async () => {
    const bank = await addTokenABank(new BN(987617));
    const vaults = [deriveLiquidityVault, deriveInsuranceVault, deriveFeeVault].map(
      (derive) => derive(program.programId, bank)[0]
    );
    for (const [i, vault] of vaults.entries()) await donate(vault, i + 1);
    await setBankAssetShares(bankrunContext, bank, 10, 9);
    for (const force of [false, true]) {
      await expectFailedTxWithError(
        async () => groupAdmin.mrgnProgram.provider.sendAndConfirm(await closeBankTx(bank, force)),
        "BankCannotClose",
        6078
      );
    }
    assert.equal(await getTokenBalance(provider, vaults[0]), 1);
    await setBankAssetShares(bankrunContext, bank, 10, 10);
    const before = await getTokenBalance(provider, groupAdmin.tokenAAccount);
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(await closeBankTx(bank));
    assert.equal(await getTokenBalance(provider, groupAdmin.tokenAAccount) - before, 6);
    for (const account of [bank, ...vaults]) {
      assert.isNull(await provider.connection.getAccountInfo(account));
    }
  });

  it("owed program fees or premium block the close until the liquidity vault is empty", async () => {
    const bank = await addTokenABank(new BN(987616));
    const [liquidityVault] = deriveLiquidityVault(program.programId, bank);
    const owed = (n: number) => bigNumberToWrappedI80F48(n).value;
    const expectBlocked = () =>
      expectFailedTxWithMessage(async () => {
        await groupAdmin.mrgnProgram.provider.sendAndConfirm(
          await closeBankTx(bank)
        );
      }, "collect the program fees and premium before closing the bank");
    await donate(liquidityVault, 3);

    await patchBank(bank, PREMIUM_OUTSTANDING_OFFSET, owed(5));
    await expectBlocked();
    await patchBank(bank, PREMIUM_OUTSTANDING_OFFSET, owed(0));
    await patchBank(bank, PROGRAM_FEES_OUTSTANDING_OFFSET, owed(5));
    await expectBlocked();

    // Collect pays min(owed, vault): 3 of the 5, emptying the vault.
    const feeAta = getAssociatedTokenAddressSync(
      ecosystem.tokenAMint.publicKey,
      globalFeeWallet
    );
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        createAssociatedTokenAccountIdempotentInstruction(
          groupAdmin.wallet.publicKey,
          feeAta,
          globalFeeWallet,
          ecosystem.tokenAMint.publicKey
        ),
        await collectBankFees(groupAdmin.mrgnProgram, { bank, feeAta })
      )
    );
    assert.equal(await getTokenBalance(provider, liquidityVault), 0);

    // 2 is still owed, but nothing is left to pay it with.
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      await closeBankTx(bank)
    );
    assert.isNull(await provider.connection.getAccountInfo(bank));
  });
});
