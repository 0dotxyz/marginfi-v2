import { BN, Program } from "@coral-xyz/anchor";
import {
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
} from "@solana/web3.js";
import {
  createMintToInstruction,
  createInitializeMint2Instruction,
  createAssociatedTokenAccountInstruction,
  getAssociatedTokenAddressSync,
  getMintLen,
  ExtensionType,
  createInitializeTransferFeeConfigInstruction,
  createInitializeTransferHookInstruction,
  TOKEN_PROGRAM_ID,
  TOKEN_2022_PROGRAM_ID,
} from "@solana/spl-token";
import { Marginfi } from "../../../target/types/marginfi";
import {
  bankKeypairA,
  bankrunContext,
  bankrunProgram,
  bankRunProvider,
  ecosystem,
  globalProgramAdmin,
  groupAdmin,
  marginfiGroup,
  users,
} from "../../rootHooks";
import { assert } from "chai";
import {
  assertBNEqual,
  assertKeysEqual,
  getTokenBalance,
  expectFailedTxWithError,
} from "../../utils/genericTests";
import { deriveLiquidityVault } from "../../utils/pdas";
import {
  configureBank,
  configureBankOracle,
  lendingPoolEmissionsDepositStreamed,
  lendingPoolSetEmissionsTargetApr,
  lendingPoolSetEmissionsTargetFunder,
  panicPause,
  panicUnpause,
  propagateFeeState,
} from "../../utils/group-instructions";
import {
  setEmissionsDirect,
  processBankrunTransaction,
} from "../../utils/tools";
import {
  blankBankConfigOptRaw,
  defaultBankConfig,
  EMISSIONS_STREAM_MAX_SECONDS,
  EMISSIONS_STREAM_MIN_SECONDS,
  ORACLE_CONF_INTERVAL,
  ORACLE_SETUP_PYTH_PUSH,
  u32_MAX,
} from "../../utils/types";
import { BankrunProvider } from "../../utils/litesvm";
import { createMintBankrun } from "../../utils/mocks";
import {
  createBankrunPythFeedAccount,
  createBankrunPythOracleAccount,
  setPythPullOraclePrice,
  PYTH_RECEIVER_PROGRAM_ID,
} from "../../utils/bankrun-oracles";
import { accountInit } from "../../utils/user-instructions";
import { dummyIx } from "../../utils/bankrunConnection";
import { nativeToI80Scaled, toI80Scaled } from "../../utils/bn-utils";
import { nameEmissionsTargetFunder } from "../../utils/emissions-target";

describe("Same-bank deposit", () => {
  let program: Program<Marginfi>;
  let provider: BankrunProvider;
  let depositor: PublicKey;
  let emissionsMint: PublicKey;
  let operationalState;

  before(async () => {
    program = bankrunProgram;
    provider = bankRunProvider;
    depositor = bankrunContext.payer.publicKey;

    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);
    operationalState = bank.config.operationalState; // Expects that the operational state != killedByBankruptcy.
    emissionsMint = await setEmissionsDirect(
      provider,
      bankKeypairA.publicKey,
      bank.mint
    );
  });

  after(async () => {
    await setBankState(operationalState);
    await setEmissionsDirect(provider, bankKeypairA.publicKey, emissionsMint);
  });

  const setBankState = async (
    state:
      | { paused: undefined }
      | { operational: undefined }
      | { reduceOnly: undefined }
  ) => {
    const instructions = [
      // Governance alone may restore a paused/reduce-only bank to Operational.
      // This normalizes the predecessor test's state before a fast state change.
      await configureBank(groupAdmin.mrgnProgram, {
        bank: bankKeypairA.publicKey,
        bankConfigOpt: {
          ...blankBankConfigOptRaw(),
          operationalState: { operational: undefined },
        },
      }),
    ];

    if (!("operational" in state)) {
      instructions.push(
        await configureBank(groupAdmin.mrgnProgram, {
          bank: bankKeypairA.publicKey,
          bankConfigOpt: {
            ...blankBankConfigOptRaw(),
            operationalState: state,
          },
        })
      );
    }

    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        dummyIx(groupAdmin.wallet.publicKey, users[0].wallet.publicKey),
        ...instructions
      )
    );
  };

  const setProtocolPaused = async (paused: boolean) => {
    const controlIx = paused
      ? await panicPause(globalProgramAdmin.mrgnProgram, {})
      : await panicUnpause(globalProgramAdmin.mrgnProgram, {});
    const tx = new Transaction().add(
      dummyIx(globalProgramAdmin.wallet.publicKey, users[0].wallet.publicKey),
      controlIx,
      await propagateFeeState(globalProgramAdmin.mrgnProgram, {
        group: marginfiGroup.publicKey,
      })
    );
    await globalProgramAdmin.mrgnProgram.provider.sendAndConfirm(tx);
  };

  it("emissions deposit fails when bank is paused", async () => {
    await setBankState({ paused: undefined });
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);

    const ix = await lendingPoolEmissionsDepositStreamed(program, {
      bank: bankKeypairA.publicKey,
      mint: bank.mint,
      fundingAccount: getAssociatedTokenAddressSync(
        ecosystem.tokenAMint.publicKey,
        depositor
      ),
      depositor,
      liquidityVault: bank.liquidityVault,
      amount: new BN(2),
      seconds: new BN(EMISSIONS_STREAM_MIN_SECONDS),
    });

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(
          new Transaction().add(
            ix,
            dummyIx(provider.wallet.publicKey, users[0].wallet.publicKey)
          )
        );
      },
      "BankPaused",
      6016
    );
  });

  it("emissions deposit fails when bank is reduce-only", async () => {
    await setBankState({ reduceOnly: undefined });
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);

    const ix = await lendingPoolEmissionsDepositStreamed(program, {
      bank: bankKeypairA.publicKey,
      mint: bank.mint,
      fundingAccount: getAssociatedTokenAddressSync(
        ecosystem.tokenAMint.publicKey,
        depositor
      ),
      depositor,
      liquidityVault: bank.liquidityVault,
      amount: new BN(3),
      seconds: new BN(EMISSIONS_STREAM_MIN_SECONDS),
    });
    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(
          new Transaction().add(
            ix,
            dummyIx(provider.wallet.publicKey, users[0].wallet.publicKey)
          )
        );
      },
      "BankReduceOnly",
      6017
    );
  });

  it("emissions deposit with mismatched mint fails", async () => {
    const emissionsMint = Keypair.generate();
    await createMintBankrun(
      provider.context,
      provider.wallet.payer,
      9,
      emissionsMint
    );
    await setEmissionsDirect(
      provider,
      bankKeypairA.publicKey,
      emissionsMint.publicKey
    );

    await setBankState({ operational: undefined });
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);

    const ix = await program.methods
      .lendingPoolEmissionsDepositStreamed(
        new BN(4),
        new BN(EMISSIONS_STREAM_MIN_SECONDS)
      )
      .accountsStrict({
        group: marginfiGroup.publicKey,
        bank: bankKeypairA.publicKey,
        mint: bank.emissionsMint,
        emissionsFundingAccount: getAssociatedTokenAddressSync(
          emissionsMint.publicKey,
          depositor
        ),
        depositor,
        liquidityVault: bank.liquidityVault,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(
          new Transaction().add(
            ix,
            dummyIx(provider.wallet.publicKey, users[0].wallet.publicKey)
          )
        );
      },
      "InvalidEmissionsMint",
      6097
    );
  });

  it("emissions deposit fails with wrong liquidity vault", async () => {
    await setBankState({ operational: undefined });
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);

    const ix = await program.methods
      .lendingPoolEmissionsDepositStreamed(
        new BN(6),
        new BN(EMISSIONS_STREAM_MIN_SECONDS)
      )
      .accountsStrict({
        group: marginfiGroup.publicKey,
        bank: bankKeypairA.publicKey,
        mint: bank.mint,
        emissionsFundingAccount: bank.feeVault,
        depositor,
        liquidityVault: bank.feeVault,
        tokenProgram: TOKEN_PROGRAM_ID,
      })
      .instruction();

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(
          new Transaction().add(
            ix,
            dummyIx(provider.wallet.publicKey, users[0].wallet.publicKey)
          )
        );
      },
      "InvalidLiquidityVault",
      6094
    );
  });

  it("emissions deposit fails when protocol is paused", async () => {
    await setBankState({ operational: undefined });
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);
    const ix = await lendingPoolEmissionsDepositStreamed(program, {
      bank: bankKeypairA.publicKey,
      mint: bank.mint,
      fundingAccount: bank.feeVault,
      depositor,
      liquidityVault: bank.liquidityVault,
      amount: new BN(7),
      seconds: new BN(EMISSIONS_STREAM_MIN_SECONDS),
    });

    await setProtocolPaused(true);
    try {
      await expectFailedTxWithError(
        async () => {
          await provider.sendAndConfirm(
            new Transaction().add(
              ix,
              dummyIx(provider.wallet.publicKey, users[0].wallet.publicKey)
            )
          );
        },
        "ProtocolPaused",
        6080
      );
    } finally {
      await setProtocolPaused(false);
    }
  });

  it("streamed emissions deposit fails with a period out of range", async () => {
    const bank = await program.account.bank.fetch(bankKeypairA.publicKey);
    for (const seconds of [
      EMISSIONS_STREAM_MIN_SECONDS - 1,
      EMISSIONS_STREAM_MAX_SECONDS + 1,
    ]) {
      const ix = await lendingPoolEmissionsDepositStreamed(program, {
        bank: bankKeypairA.publicKey,
        mint: bank.mint,
        fundingAccount: getAssociatedTokenAddressSync(
          ecosystem.tokenAMint.publicKey,
          depositor
        ),
        depositor,
        liquidityVault: bank.liquidityVault,
        amount: new BN(3),
        seconds: new BN(seconds),
      });

      await expectFailedTxWithError(
        async () => {
          await provider.sendAndConfirm(new Transaction().add(ix));
        },
        "EmissionsUpdateError",
        6034
      );
    }
  });
});

describe("Same-bank deposit - T22", () => {
  let program: Program<Marginfi>;
  let provider: BankrunProvider;
  let depositor: PublicKey;

  const T22_DECIMALS = 6;
  const t22Mint = Keypair.generate();
  const t22BankKeypair = Keypair.generate();
  const t22Oracle = Keypair.generate();
  const t22Feed = Keypair.generate();

  const createT22MintWithExtensions = async (
    mintKeypair: Keypair,
    decimals: number,
    opts?: {
      transferFee?: { feeBasisPoints: number; maxFee: bigint };
      transferHook?: { hookProgramId: PublicKey };
      freezeAuthority?: PublicKey;
    }
  ) => {
    const extensions: ExtensionType[] = [];
    if (opts?.transferFee) extensions.push(ExtensionType.TransferFeeConfig);
    if (opts?.transferHook) extensions.push(ExtensionType.TransferHook);

    const mintLen = getMintLen(extensions);
    const rent = await provider.connection.getMinimumBalanceForRentExemption(
      mintLen
    );
    const payer = bankrunContext.payer.publicKey;

    const tx = new Transaction();
    tx.add(
      SystemProgram.createAccount({
        fromPubkey: payer,
        newAccountPubkey: mintKeypair.publicKey,
        space: mintLen,
        lamports: rent,
        programId: TOKEN_2022_PROGRAM_ID,
      })
    );
    if (opts?.transferFee) {
      tx.add(
        createInitializeTransferFeeConfigInstruction(
          mintKeypair.publicKey,
          payer,
          payer,
          opts.transferFee.feeBasisPoints,
          opts.transferFee.maxFee,
          TOKEN_2022_PROGRAM_ID
        )
      );
    }
    if (opts?.transferHook) {
      tx.add(
        createInitializeTransferHookInstruction(
          mintKeypair.publicKey,
          payer,
          opts.transferHook.hookProgramId,
          TOKEN_2022_PROGRAM_ID
        )
      );
    }
    tx.add(
      createInitializeMint2Instruction(
        mintKeypair.publicKey,
        decimals,
        payer,
        opts?.freezeAuthority ?? null,
        TOKEN_2022_PROGRAM_ID
      )
    );

    await processBankrunTransaction(bankrunContext, tx, [
      bankrunContext.payer,
      mintKeypair,
    ]);
  };

  const addT22Bank = async (mint: Keypair, bank: Keypair) => {
    const bankConfig = defaultBankConfig();
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await groupAdmin.mrgnProgram.methods
          .lendingPoolAddBank({
            ...bankConfig,
            liabilityWeightMaint: bankConfig.liabilityWeightMain,
            pad0: [0, 0, 0, 0, 0, 0],
          })
          .accounts({
            marginfiGroup: marginfiGroup.publicKey,
            feePayer: groupAdmin.wallet.publicKey,
            bankMint: mint.publicKey,
            bank: bank.publicKey,
            governanceAdmin: groupAdmin.wallet.publicKey,
            tokenProgram: TOKEN_2022_PROGRAM_ID,
          })
          .instruction()
      ),
      [bank]
    );
  };

  const targetBudget = new BN(10 * 10 ** T22_DECIMALS);

  const t22FundingAccount = () =>
    getAssociatedTokenAddressSync(
      t22Mint.publicKey,
      depositor,
      false,
      TOKEN_2022_PROGRAM_ID
    );

  const depositT22Targeted = (amount: BN) =>
    program.methods
      .lendingPoolEmissionsDepositTargeted(amount)
      .accounts({
        bank: t22BankKeypair.publicKey,
        depositor,
        emissionsFundingAccount: t22FundingAccount(),
        tokenProgram: TOKEN_2022_PROGRAM_ID,
      })
      .instruction();

  before(async () => {
    program = bankrunProgram;
    provider = bankRunProvider;
    depositor = bankrunContext.payer.publicKey;
  });

  it("streamed emissions deposit with inactive T22 extensions (fee=0, hook=null) waits to be paid out", async () => {
    await createT22MintWithExtensions(t22Mint, T22_DECIMALS, {
      transferFee: { feeBasisPoints: 0, maxFee: BigInt(0) },
      transferHook: { hookProgramId: PublicKey.default },
      freezeAuthority: depositor,
    });

    const banksClient = bankrunContext.banksClient;
    await createBankrunPythFeedAccount(
      bankrunContext,
      banksClient,
      t22Feed,
      PYTH_RECEIVER_PROGRAM_ID
    );
    await createBankrunPythOracleAccount(
      bankrunContext,
      banksClient,
      t22Oracle,
      PYTH_RECEIVER_PROGRAM_ID
    );
    await setPythPullOraclePrice(
      bankrunContext,
      banksClient,
      t22Oracle.publicKey,
      t22Feed.publicKey,
      1.0,
      T22_DECIMALS,
      ORACLE_CONF_INTERVAL,
      PYTH_RECEIVER_PROGRAM_ID
    );
    await addT22Bank(t22Mint, t22BankKeypair);
    await groupAdmin.mrgnProgram.provider.sendAndConfirm(
      new Transaction().add(
        await configureBankOracle(groupAdmin.mrgnProgram, {
          bank: t22BankKeypair.publicKey,
          type: ORACLE_SETUP_PYTH_PUSH,
          oracle: t22Oracle.publicKey,
        })
      )
    );

    const ata = t22FundingAccount();
    await provider.sendAndConfirm(
      new Transaction().add(
        createAssociatedTokenAccountInstruction(
          depositor,
          ata,
          depositor,
          t22Mint.publicKey,
          TOKEN_2022_PROGRAM_ID
        ),
        createMintToInstruction(
          t22Mint.publicKey,
          ata,
          depositor,
          BigInt(150 * 10 ** T22_DECIMALS),
          [],
          TOKEN_2022_PROGRAM_ID
        )
      )
    );

    const userAccountKeypair = Keypair.generate();
    await provider.sendAndConfirm(
      new Transaction().add(
        await accountInit(program, {
          marginfiGroup: marginfiGroup.publicKey,
          marginfiAccount: userAccountKeypair.publicKey,
          authority: depositor,
          feePayer: depositor,
        })
      ),
      [userAccountKeypair]
    );
    await provider.sendAndConfirm(
      new Transaction().add(
        await program.methods
          .lendingAccountDeposit(new BN(100 * 10 ** T22_DECIMALS), false)
          .accounts({
            marginfiAccount: userAccountKeypair.publicKey,
            bank: t22BankKeypair.publicKey,
            signerTokenAccount: ata,
            tokenProgram: TOKEN_2022_PROGRAM_ID,
          })
          .remainingAccounts([
            { pubkey: t22Mint.publicKey, isSigner: false, isWritable: false },
          ])
          .instruction()
      )
    );
    await setEmissionsDirect(
      provider,
      t22BankKeypair.publicKey,
      t22Mint.publicKey
    );

    const bankKey = t22BankKeypair.publicKey;
    const [liquidityVault] = deriveLiquidityVault(program.programId, bankKey);
    const bankBefore = await program.account.bank.fetch(bankKey);
    const liquidityVaultBefore = await getTokenBalance(
      provider,
      liquidityVault
    );

    const amount = new BN(50 * 10 ** T22_DECIMALS);
    await provider.sendAndConfirm(
      new Transaction().add(
        await program.methods
          .lendingPoolEmissionsDepositStreamed(
            amount,
            new BN(EMISSIONS_STREAM_MIN_SECONDS)
          )
          .accounts({
            bank: bankKey,
            depositor,
            emissionsFundingAccount: t22FundingAccount(),
            tokenProgram: TOKEN_2022_PROGRAM_ID,
          })
          .instruction()
      )
    );

    const bankAfter = await program.account.bank.fetch(bankKey);
    assert.equal(
      (await getTokenBalance(provider, liquidityVault)) - liquidityVaultBefore,
      amount.toNumber()
    );
    assert.equal(
      toI80Scaled(bankAfter.assetShareValue),
      toI80Scaled(bankBefore.assetShareValue)
    );
    assert.equal(
      toI80Scaled(bankAfter.emissionsStreamPending),
      nativeToI80Scaled(amount)
    );
    assertBNEqual(
      bankAfter.emissionsStreamSeconds,
      EMISSIONS_STREAM_MIN_SECONDS
    );
  });

  it("emissions deposit succeeds even if legacy emissions_mint differs", async () => {
    const bankKey = t22BankKeypair.publicKey;
    const previousEmissionsMint = await setEmissionsDirect(
      provider,
      bankKey,
      Keypair.generate().publicKey
    );

    try {
      const amount = new BN(5);
      await provider.sendAndConfirm(
        new Transaction().add(
          createMintToInstruction(
            t22Mint.publicKey,
            t22FundingAccount(),
            depositor,
            BigInt(amount.toNumber()),
            [],
            TOKEN_2022_PROGRAM_ID
          ),
          await program.methods
            .lendingPoolEmissionsDepositStreamed(
              amount,
              new BN(EMISSIONS_STREAM_MIN_SECONDS)
            )
            .accounts({
              bank: bankKey,
              depositor,
              emissionsFundingAccount: t22FundingAccount(),
              tokenProgram: TOKEN_2022_PROGRAM_ID,
            })
            .instruction()
        )
      );
    } finally {
      await setEmissionsDirect(provider, bankKey, previousEmissionsMint);
    }
  });

  it("targeted emissions deposit fails while the bank has no target APR", async () => {
    // The deposits above spent the depositor's balance.
    await provider.sendAndConfirm(
      new Transaction().add(
        createMintToInstruction(
          t22Mint.publicKey,
          t22FundingAccount(),
          depositor,
          BigInt(targetBudget.toNumber()),
          [],
          TOKEN_2022_PROGRAM_ID
        )
      )
    );
    const ix = await depositT22Targeted(targetBudget);

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(new Transaction().add(ix));
      },
      "EmissionsUpdateError",
      6034
    );
  });

  it("(user) names the emissions target funder - should fail", async () => {
    await expectFailedTxWithError(
      async () => {
        await users[0].mrgnProgram.provider.sendAndConfirm(
          new Transaction().add(
            await lendingPoolSetEmissionsTargetFunder(users[0].mrgnProgram, {
              bank: t22BankKeypair.publicKey,
              funder: users[0].wallet.publicKey,
            })
          )
        );
      },
      "Unauthorized",
      6042
    );
  });

  it("only the funder the emissions admin names sets the target APR", async () => {
    const bankKey = t22BankKeypair.publicKey;
    await nameEmissionsTargetFunder(bankKey, depositor);

    await expectFailedTxWithError(
      async () => {
        await users[0].mrgnProgram.provider.sendAndConfirm(
          new Transaction().add(
            await lendingPoolSetEmissionsTargetApr(users[0].mrgnProgram, {
              bank: bankKey,
              apr: u32_MAX,
            })
          )
        );
      },
      "Unauthorized",
      6042
    );

    await provider.sendAndConfirm(
      new Transaction().add(
        await lendingPoolSetEmissionsTargetApr(program, {
          bank: bankKey,
          apr: u32_MAX,
        })
      )
    );
    const bank = await program.account.bank.fetch(bankKey);
    assertKeysEqual(bank.emissionsTargetFunder, depositor);
    assert.equal(bank.emissionsTargetApr, u32_MAX);
  });

  it("targeted emissions deposit waits to be paid at the target APR", async () => {
    const bankKey = t22BankKeypair.publicKey;
    const [liquidityVault] = deriveLiquidityVault(program.programId, bankKey);
    const bankBefore = await program.account.bank.fetch(bankKey);
    const liquidityVaultBefore = await getTokenBalance(
      provider,
      liquidityVault
    );

    await provider.sendAndConfirm(
      new Transaction().add(await depositT22Targeted(targetBudget))
    );

    const bankAfter = await program.account.bank.fetch(bankKey);
    assert.equal(
      (await getTokenBalance(provider, liquidityVault)) - liquidityVaultBefore,
      targetBudget.toNumber()
    );
    assert.equal(
      toI80Scaled(bankAfter.assetShareValue),
      toI80Scaled(bankBefore.assetShareValue)
    );
    assert.equal(
      toI80Scaled(bankAfter.emissionsTargetPending),
      nativeToI80Scaled(targetBudget)
    );
    assert.equal(bankAfter.emissionsTargetApr, u32_MAX);
  });

  it("clearing the emissions target funder sets the target APR to zero", async () => {
    const bankKey = t22BankKeypair.publicKey;
    await nameEmissionsTargetFunder(bankKey, PublicKey.default);

    const bank = await program.account.bank.fetch(bankKey);
    assertKeysEqual(bank.emissionsTargetFunder, PublicKey.default);
    assert.equal(bank.emissionsTargetApr, 0);
    assert.equal(
      toI80Scaled(bank.emissionsTargetPending),
      nativeToI80Scaled(targetBudget)
    );
  });

  it("emissions deposit fails with nonzero transfer fee", async () => {
    const [feeMint, feeBank] = [Keypair.generate(), Keypair.generate()];

    await createT22MintWithExtensions(feeMint, T22_DECIMALS, {
      transferFee: { feeBasisPoints: 100, maxFee: BigInt(1_000_000) },
    });
    await addT22Bank(feeMint, feeBank);
    await setEmissionsDirect(provider, feeBank.publicKey, feeMint.publicKey);

    const ix = await program.methods
      .lendingPoolEmissionsDepositStreamed(
        new BN(8),
        new BN(EMISSIONS_STREAM_MIN_SECONDS)
      )
      .accounts({
        bank: feeBank.publicKey,
        depositor,
        emissionsFundingAccount: getAssociatedTokenAddressSync(
          feeMint.publicKey,
          depositor,
          false,
          TOKEN_2022_PROGRAM_ID
        ),
        tokenProgram: TOKEN_2022_PROGRAM_ID,
      })
      .instruction();

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(new Transaction().add(ix));
      },
      "InvalidTransfer",
      6004
    );
  });

  it("emissions deposit fails with active transfer hook", async () => {
    const [hookMint, hookBank] = [Keypair.generate(), Keypair.generate()];

    await createT22MintWithExtensions(hookMint, T22_DECIMALS, {
      transferHook: { hookProgramId: Keypair.generate().publicKey },
    });
    await addT22Bank(hookMint, hookBank);
    await setEmissionsDirect(provider, hookBank.publicKey, hookMint.publicKey);

    const ix = await program.methods
      .lendingPoolEmissionsDepositStreamed(
        new BN(9),
        new BN(EMISSIONS_STREAM_MIN_SECONDS)
      )
      .accounts({
        bank: hookBank.publicKey,
        depositor,
        emissionsFundingAccount: getAssociatedTokenAddressSync(
          hookMint.publicKey,
          depositor,
          false,
          TOKEN_2022_PROGRAM_ID
        ),
        tokenProgram: TOKEN_2022_PROGRAM_ID,
      })
      .instruction();

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(new Transaction().add(ix));
      },
      "InvalidTransfer",
      6004
    );
  });

  it("emissions deposit fails when bank has no depositors", async () => {
    const [emptyMint, emptyBank] = [Keypair.generate(), Keypair.generate()];

    await createT22MintWithExtensions(emptyMint, T22_DECIMALS);
    await addT22Bank(emptyMint, emptyBank);

    const emptyFundingAta = getAssociatedTokenAddressSync(
      emptyMint.publicKey,
      depositor,
      false,
      TOKEN_2022_PROGRAM_ID
    );
    await provider.sendAndConfirm(
      new Transaction().add(
        createAssociatedTokenAccountInstruction(
          depositor,
          emptyFundingAta,
          depositor,
          emptyMint.publicKey,
          TOKEN_2022_PROGRAM_ID
        ),
        createMintToInstruction(
          emptyMint.publicKey,
          emptyFundingAta,
          depositor,
          BigInt(1),
          [],
          TOKEN_2022_PROGRAM_ID
        )
      )
    );

    const ix = await program.methods
      .lendingPoolEmissionsDepositStreamed(
        new BN(10),
        new BN(EMISSIONS_STREAM_MIN_SECONDS)
      )
      .accounts({
        bank: emptyBank.publicKey,
        depositor,
        emissionsFundingAccount: emptyFundingAta,
        tokenProgram: TOKEN_2022_PROGRAM_ID,
      })
      .instruction();

    await expectFailedTxWithError(
      async () => {
        await provider.sendAndConfirm(new Transaction().add(ix));
      },
      "EmissionsUpdateError",
      6034
    );
  });
});
