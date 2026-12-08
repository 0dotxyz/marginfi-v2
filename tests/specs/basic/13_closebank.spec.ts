import { BN, Program } from "@coral-xyz/anchor";
import { BankrunProvider } from "../../utils/litesvm";
import {
  AccountMeta,
  PublicKey,
  Transaction,
  TransactionInstruction,
} from "@solana/web3.js";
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
import { addBankWithSeed, collectBankFees } from "../../utils/group-instructions";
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
import { bnToBigIntSafe } from "../../utils/bn-utils";
import { assert } from "chai";
import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import {
  assertBNEqual,
  assertI80F48Equal,
  expectFailedTxWithError,
  expectFailedTxWithMessage,
  getTokenBalance,
} from "../../utils/genericTests";
import { closeBank } from "../../utils/group-instructions";
import { USER_ACCOUNT } from "../../utils/mocks";
import { dumpAccBalances } from "../../utils/tools";

let program: Program<Marginfi>;
let provider: BankrunProvider;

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

  const closeIx = (
    bank: PublicKey,
    opts: { adminTokenAccount?: PublicKey; forceClose?: boolean } = {}
  ) =>
    closeBank(groupAdmin.mrgnProgram, {
      marginfiGroup: marginfiGroup.publicKey,
      bank,
      admin: groupAdmin.wallet.publicKey,
      mint: ecosystem.tokenAMint.publicKey,
      adminTokenAccount: opts.adminTokenAccount ?? groupAdmin.tokenAAccount,
      forceClose: opts.forceClose,
    });
  const send = async (ix: TransactionInstruction) =>
    groupAdmin.mrgnProgram.provider.sendAndConfirm(new Transaction().add(ix));
  const addTokenABank = async (bankSeed: BN) => {
    const [bank] = deriveBankWithSeed(
      program.programId,
      marginfiGroup.publicKey,
      ecosystem.tokenAMint.publicKey,
      bankSeed
    );
    await send(
      await addBankWithSeed(groupAdmin.mrgnProgram, {
        marginfiGroup: marginfiGroup.publicKey,
        feePayer: groupAdmin.wallet.publicKey,
        bankMint: ecosystem.tokenAMint.publicKey,
        config: defaultBankConfig(),
        seed: bankSeed,
      })
    );
    return bank;
  };
  /** Overwrites `len` bytes of the bank at `offset` (the coder can't re-encode a bank). */
  const patchBank = async (bank: PublicKey, offset: number, bytes: Uint8Array) => {
    const original = await provider.connection.getAccountInfo(bank);
    const data = Buffer.from(original.data);
    data.set(bytes, offset);
    bankrunContext.setAccount(bank, { ...original, data });
    return () => bankrunContext.setAccount(bank, original);
  };
  // Byte offsets in the bank account, discriminator included.
  const FLAGS_OFFSET = 840;
  const owedToProtocol = [
    { name: "program fees", field: "collectedProgramFeesOutstanding", offset: 904 },
    { name: "premium", field: "collectedPremiumOutstanding", offset: 1736 },
  ] as const;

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
      async () => send(await closeIx(bankKey)),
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
    await send(await closeIx(bankKey));
    const groupAfter = await program.account.marginfiGroup.fetch(
      marginfiGroup.publicKey
    );
    assert.equal(groupAfter.banks, groupBefore.banks - 1);

    for (const k of [
      bankKey,
      ...[deriveLiquidityVault, deriveInsuranceVault, deriveFeeVault].map(
        (derive) => derive(program.programId, bankKey)[0]
      ),
    ]) {
      assert.isNull(await provider.connection.getAccountInfo(k));
    }
  });

  describe("closing the vaults", () => {
    let vaultBank: PublicKey;
    let vaults: PublicKey[];

    before(async () => {
      vaultBank = await addTokenABank(new BN(987614));
      vaults = [deriveLiquidityVault, deriveInsuranceVault, deriveFeeVault].map(
        (derive) => derive(program.programId, vaultBank)[0]
      );
    });

    it("rejects an admin token account the admin doesn't own", async () => {
      await expectFailedTxWithError(
        async () =>
          send(
            await closeIx(vaultBank, {
              adminTokenAccount: users[0].tokenAAccount,
            })
          ),
        "ConstraintTokenOwner",
        2015
      );
    });

    for (const { name, field, offset } of owedToProtocol) {
      it(`rejects while ${name} are owed and the liquidity vault holds funds`, async () => {
        await users[0].mrgnProgram.provider.sendAndConfirm(
          new Transaction().add(
            createTransferInstruction(
              users[0].tokenAAccount,
              vaults[0],
              users[0].wallet.publicKey,
              1
            )
          )
        );
        const restore = await patchBank(
          vaultBank,
          offset,
          bigNumberToWrappedI80F48(1).value
        );
        try {
          const bank = await program.account.bank.fetch(vaultBank);
          assertI80F48Equal(bank[field], 1);
          await expectFailedTxWithMessage(
            async () => send(await closeIx(vaultBank)),
            "collect the program fees and premium before closing the bank"
          );
        } finally {
          restore();
        }
      });
    }

    it("sweeps donations to the admin, closes the bank and all three vaults", async () => {
      const donations = [1, 2, 3];
      await users[0].mrgnProgram.provider.sendAndConfirm(
        new Transaction().add(
          ...vaults.map((vault, i) =>
            createTransferInstruction(
              users[0].tokenAAccount,
              vault,
              users[0].wallet.publicKey,
              donations[i]
            )
          )
        )
      );

      const accounts = [vaultBank, ...vaults];
      const rent = (
        await Promise.all(
          accounts.map((k) => provider.connection.getAccountInfo(k))
        )
      ).reduce((sum, info) => sum + info.lamports, 0);
      const held = (
        await Promise.all(vaults.map((v) => getTokenBalance(provider, v)))
      ).reduce((sum, b) => sum + b, 0);
      // The two tests above each left 1 in the liquidity vault.
      assert.equal(held, 6 + owedToProtocol.length);
      const [adminBefore, tokensBefore] = await Promise.all([
        provider.connection.getBalance(groupAdmin.wallet.publicKey),
        getTokenBalance(provider, groupAdmin.tokenAAccount),
      ]);

      await send(await closeIx(vaultBank));

      for (const k of accounts) {
        assert.isNull(await provider.connection.getAccountInfo(k));
      }
      const [adminAfter, tokensAfter] = await Promise.all([
        provider.connection.getBalance(groupAdmin.wallet.publicKey),
        getTokenBalance(provider, groupAdmin.tokenAAccount),
      ]);
      assert.equal(tokensAfter - tokensBefore, held);
      // Minus the tx fee.
      assert.isAtLeast(adminAfter - adminBefore, rent - 10_000);
    });

    it("closes with fees still owed once the liquidity vault is empty", async () => {
      // e.g. after a bankruptcy: nothing is left to pay the protocol with.
      const bank = await addTokenABank(new BN(987615));
      for (const { field, offset } of owedToProtocol) {
        await patchBank(bank, offset, bigNumberToWrappedI80F48(5).value);
        assertI80F48Equal((await program.account.bank.fetch(bank))[field], 5);
      }
      const [liquidityVault] = deriveLiquidityVault(program.programId, bank);
      assert.equal(await getTokenBalance(provider, liquidityVault), 0);

      await send(await closeIx(bank));
      assert.isNull(await provider.connection.getAccountInfo(bank));
    });

    it("closes once collecting program fees empties the liquidity vault", async () => {
      const bank = await addTokenABank(new BN(987617));
      const [liquidityVault] = deriveLiquidityVault(program.programId, bank);
      await users[0].mrgnProgram.provider.sendAndConfirm(
        new Transaction().add(
          createTransferInstruction(
            users[0].tokenAAccount,
            liquidityVault,
            users[0].wallet.publicKey,
            3
          )
        )
      );
      const { offset } = owedToProtocol[0];
      await patchBank(bank, offset, bigNumberToWrappedI80F48(5).value);
      await expectFailedTxWithMessage(
        async () => send(await closeIx(bank)),
        "collect the program fees and premium before closing the bank"
      );

      const feeAta = getAssociatedTokenAddressSync(
        ecosystem.tokenAMint.publicKey,
        globalFeeWallet
      );
      await send(
        createAssociatedTokenAccountIdempotentInstruction(
          groupAdmin.wallet.publicKey,
          feeAta,
          globalFeeWallet,
          ecosystem.tokenAMint.publicKey
        )
      );
      const feeBefore = await getTokenBalance(provider, feeAta);
      await send(await collectBankFees(groupAdmin.mrgnProgram, { bank, feeAta }));
      // Collect pays min(owed, vault): all 3, leaving 2 owed and the vault empty.
      assert.equal(await getTokenBalance(provider, feeAta), feeBefore + 3);
      assert.equal(await getTokenBalance(provider, liquidityVault), 0);

      await send(await closeIx(bank));
      assert.isNull(await provider.connection.getAccountInfo(bank));
    });
  });

  // Legacy (pre-0.1.4) banks lack CLOSE_ENABLED_FLAG; simulated by clearing it on a new bank.
  describe("force_close", () => {
    let legacyBank: PublicKey;

    before(async () => {
      legacyBank = await addTokenABank(new BN(987616));
      const info = await provider.connection.getAccountInfo(legacyBank);
      const flags = info.data.readBigUInt64LE(FLAGS_OFFSET);
      const bank = await program.account.bank.fetch(legacyBank);
      assert.equal(flags, bnToBigIntSafe(bank.flags));
      const cleared = Buffer.alloc(8);
      cleared.writeBigUInt64LE(flags & ~BigInt(CLOSE_ENABLED_FLAG));
      await patchBank(legacyBank, FLAGS_OFFSET, cleared);
    });

    it("rejects a normal close (CLOSE_ENABLED_FLAG unset)", async () => {
      const bank = await program.account.bank.fetch(legacyBank);
      assert.equal(bank.flags.toNumber() & CLOSE_ENABLED_FLAG, 0);

      await expectFailedTxWithError(
        async () => send(await closeIx(legacyBank)),
        "BankCannotClose",
        6078
      );
      assert.isNotNull(await provider.connection.getAccountInfo(legacyBank));
    });

    it("closes with force_close = true", async () => {
      const groupBefore = await program.account.marginfiGroup.fetch(
        marginfiGroup.publicKey
      );
      await send(await closeIx(legacyBank, { forceClose: true }));
      const groupAfter = await program.account.marginfiGroup.fetch(
        marginfiGroup.publicKey
      );
      assert.equal(groupAfter.banks, groupBefore.banks - 1);
      assert.isNull(await provider.connection.getAccountInfo(legacyBank));
    });
  });
});
