import { BN, Program } from "@coral-xyz/anchor";
import {
  AccountMeta,
  PublicKey,
  SYSVAR_INSTRUCTIONS_PUBKEY,
  TransactionInstruction,
} from "@solana/web3.js";
import { Marginfi } from "../../target/types/marginfi";
import { TOKEN_PROGRAM_ID } from "@solana/spl-token";
import {
  deriveBorrowOrderRecordPda,
  deriveBorrowOrderPda,
  deriveExecuteOrderPda,
  deriveGlobalFeeState,
  deriveLiquidationRecord,
  deriveOrderPda,
  deriveRebalanceFeePool,
  deriveRebalanceOrder,
} from "./pdas";
import { WrappedI80F48 } from "@mrgnlabs/mrgn-common";
import { createHash } from "crypto";

export type AccountInitArgs = {
  marginfiGroup: PublicKey;
  marginfiAccount: PublicKey;
  authority: PublicKey;
  feePayer: PublicKey;
};

/**
 * Init a user account for some group.
 * * fee payer and authority must both sign.
 * * account must be a fresh keypair and must also sign
 * @param program
 * @param args
 * @returns
 */
export const accountInit = (
  program: Program<Marginfi>,
  args: AccountInitArgs,
) => {
  const ix = program.methods
    .marginfiAccountInitialize()
    .accounts({
      marginfiGroup: args.marginfiGroup,
      marginfiAccount: args.marginfiAccount,
      authority: args.authority,
      feePayer: args.feePayer,
    })
    .instruction();

  return ix;
};

export type AccountCloseArgs = {
  marginfiAccount: PublicKey;
  feePayer: PublicKey;
};

export const accountCloseIx = (
  program: Program<Marginfi>,
  args: AccountCloseArgs,
) => {
  return program.methods
    .marginfiAccountClose()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      feePayer: args.feePayer,
    })
    .instruction();
};

export type TransferAccountAuthorityArgs = {
  oldAccount: PublicKey;
  newAccount: PublicKey;
  newAuthority: PublicKey;
  globalFeeWallet: PublicKey;
  feePayer?: PublicKey;
  authority?: PublicKey;
};

export const transferAccountAuthorityIx = (
  program: Program<Marginfi>,
  args: TransferAccountAuthorityArgs,
) => {
  const accounts: any = {
    oldMarginfiAccount: args.oldAccount,
    newMarginfiAccount: args.newAccount,
    // group: args.marginfiGroup,  // implied from oldMarginfiAccount
    newAuthority: args.newAuthority,
    globalFeeWallet: args.globalFeeWallet,
  };

  // Add authority if provided (otherwise implied from oldMarginfiAccount)
  if (args.authority) {
    accounts.authority = args.authority;
  }

  // Add fee payer if provided
  if (args.feePayer) {
    accounts.feePayer = args.feePayer;
  }

  const ix = program.methods
    .transferToNewAccount()
    .accounts(accounts)
    .instruction();

  return ix;
};

export type SetAccountFreezeArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  /** Fast admin when `frozen` is true; governance admin when it is false. */
  admin: PublicKey;
  frozen: boolean;
};

export const setAccountFreezeIx = (
  program: Program<Marginfi>,
  args: SetAccountFreezeArgs,
) => {
  return program.methods
    .marginfiAccountSetFreeze(args.frozen)
    .accounts({
      // group: args.group,
      marginfiAccount: args.marginfiAccount,
      admin: args.admin,
    })
    .instruction();
};

export type DepositArgs = {
  marginfiAccount: PublicKey;
  bank: PublicKey;
  tokenAccount: PublicKey;
  amount: BN;
  depositUpToLimit?: boolean;
};

/**
 * Deposit to a bank
 * * `authority`- MarginfiAccount's authority must sign and own the `tokenAccount`
 * @param program
 * @param args
 * @returns
 */
export const depositIx = (program: Program<Marginfi>, args: DepositArgs) => {
  const ix = program.methods
    .lendingAccountDeposit(args.amount, args.depositUpToLimit ?? false)
    .accounts({
      // marginfiGroup: args.marginfiGroup, // implied from bank
      marginfiAccount: args.marginfiAccount,
      // authority: args.authority, // implied from marginfiAccount
      bank: args.bank,
      signerTokenAccount: args.tokenAccount,
      // bankLiquidityVault:  deriveLiquidityVault(id, bank)
      tokenProgram: TOKEN_PROGRAM_ID,
    })
    .instruction();

  return ix;
};

export type BorrowIxArgs = {
  marginfiAccount: PublicKey;
  bank: PublicKey;
  tokenAccount: PublicKey;
  remaining: PublicKey[];
  amount: BN;
};

/**
 * Borrow from a bank
 * * `authority` - marginfiAccount's authority must sign, but does not have to own the `tokenAccount`
 * * `remaining` - pass bank/oracles for each bank the user is involved with, in the SAME ORDER they
 *   appear in userAcc.balances (e.g. `[bank0, oracle0, bank1, oracle1]`). For Token22 assets, pass
 *   the mint first, then the oracles/banks as described earlier.
 * @param program
 * @param args
 * @returns
 */
export const borrowIx = (program: Program<Marginfi>, args: BorrowIxArgs) => {
  const oracleMeta: AccountMeta[] = args.remaining.map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: false,
  }));
  const ix = program.methods
    .lendingAccountBorrow(args.amount)
    .accounts({
      // marginfiGroup: args.marginfiGroup, // implied from bank
      marginfiAccount: args.marginfiAccount,
      // authority: args.authority, // implied from account
      bank: args.bank,
      destinationTokenAccount: args.tokenAccount,
      tokenProgram: TOKEN_PROGRAM_ID,
    })
    .remainingAccounts(oracleMeta)
    .instruction();

  return ix;
};

export type WithdrawIxArgs = {
  marginfiAccount: PublicKey;
  bank: PublicKey;
  tokenAccount: PublicKey;
  remaining: PublicKey[];
  amount: BN;
  withdrawAll?: boolean;
};

/**
 * Withdraw from a bank
 * * `authority` - marginfiAccount's authority must sign, but does not have to own the `tokenAccount`
 * * `remaining` - pass bank/oracles for each bank the user is involved with, in the SAME ORDER they
 *   appear in userAcc.balances (e.g. `[bank0, oracle0, bank1, oracle1]`). For Token22 assets, pass
 *   the mint first, then the oracles/banks as described earlier.
 * @param program
 * @param args
 * @returns
 */
export const withdrawIx = (
  program: Program<Marginfi>,
  args: WithdrawIxArgs,
) => {
  const oracleMeta: AccountMeta[] = args.remaining.map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: false,
  }));
  // False is the same as null, so if false we'll just pass null
  const all = args.withdrawAll === true ? true : null;
  const ix = program.methods
    .lendingAccountWithdraw(args.amount, all)
    .accounts({
      // marginfiGroup: args.marginfiGroup, // implied from bank
      marginfiAccount: args.marginfiAccount,
      // authority: args.authority, // implied from account
      bank: args.bank,
      destinationTokenAccount: args.tokenAccount,
      // bankLiquidityVaultAuthority = deriveLiquidityVaultAuthority(id, bank);
      // bankLiquidityVault = deriveLiquidityVault(id, bank)
      tokenProgram: TOKEN_PROGRAM_ID,
    })
    .remainingAccounts(oracleMeta)
    .instruction();

  return ix;
};

export type CloseBalanceIxArgs = {
  marginfiAccount: PublicKey;
  bank: PublicKey;
};

/**
 * Close an empty balance, freeing its slot on the account.
 * * `authority` - MarginfiAccount's authority must sign
 */
export const closeBalanceIx = (
  program: Program<Marginfi>,
  args: CloseBalanceIxArgs,
) => {
  return program.methods
    .lendingAccountCloseBalance()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      bank: args.bank,
    })
    .instruction();
};

export type RepayIxArgs = {
  marginfiAccount: PublicKey;
  bank: PublicKey;
  tokenAccount: PublicKey;
  amount: BN;
  remaining?: PublicKey[];
  repayAll?: boolean;
};

/**
 * Repay debt to a bank
 * * `authority` - MarginfiAccount's authority must sign and own the `tokenAccount`
 * * `remaining` - pass bank/oracles for any balances that need risk/oracle context in this
 *   instruction. For Token22 assets, pass the mint first.
 * @param program
 * @param args
 * @returns
 */
export const repayIx = (program: Program<Marginfi>, args: RepayIxArgs) => {
  const oracleMeta: AccountMeta[] = (args.remaining || []).map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: false,
  }));
  // False is the same as null, so if false we'll just pass null
  const all = args.repayAll === true ? true : null;
  const ix = program.methods
    .lendingAccountRepay(args.amount, all)
    .accounts({
      // marginfiGroup: args.marginfiGroup, // implied from bank
      marginfiAccount: args.marginfiAccount,
      // authority: args.authority, // implied from account
      bank: args.bank,
      signerTokenAccount: args.tokenAccount,
      // bankLiquidityVaultAuthority = deriveLiquidityVaultAuthority(id, bank);
      // bankLiquidityVault = deriveLiquidityVault(id, bank)
      tokenProgram: TOKEN_PROGRAM_ID,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
  return ix;
};

export type InitLiquidationRecordArgs = {
  marginfiAccount: PublicKey;
  feePayer: PublicKey;
};

export const initLiquidationRecordIx = (
  program: Program<Marginfi>,
  args: InitLiquidationRecordArgs,
) => {
  return program.methods
    .marginfiAccountInitLiqRecord()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      feePayer: args.feePayer,
      // liquidationRecord: // derived from seeds
      // systemProgram: // hard coded key
    })
    .instruction();
};

export type CloseLiquidationRecordArgs = {
  marginfiAccount: PublicKey;
  recordPayer: PublicKey;
  liquidationRecord?: PublicKey;
};

const CLOSE_LIQ_RECORD_DISCRIMINATOR = createHash("sha256")
  .update("global:marginfi_account_close_liq_record")
  .digest()
  .subarray(0, 8);

export const closeLiquidationRecordIx = (
  program: Program<Marginfi>,
  args: CloseLiquidationRecordArgs,
) => {
  const liquidationRecord =
    args.liquidationRecord ??
    deriveLiquidationRecord(program.programId, args.marginfiAccount)[0];
  const accounts = {
    marginfiAccount: args.marginfiAccount,
    liquidationRecord,
    recordPayer: args.recordPayer,
  };
  const methodsAny = program.methods as any;

  if (typeof methodsAny.marginfiAccountCloseLiqRecord === "function") {
    return methodsAny
      .marginfiAccountCloseLiqRecord()
      .accounts(accounts)
      .instruction();
  }
  if (typeof methodsAny.marginfiAccountCloseLiquidationRecord === "function") {
    return methodsAny
      .marginfiAccountCloseLiquidationRecord()
      .accounts(accounts)
      .instruction();
  }
  if (typeof methodsAny.closeLiquidationRecord === "function") {
    return methodsAny.closeLiquidationRecord().accounts(accounts).instruction();
  }

  return Promise.resolve(
    new TransactionInstruction({
      programId: program.programId,
      keys: [
        {
          pubkey: args.marginfiAccount,
          isSigner: false,
          isWritable: true,
        },
        {
          pubkey: liquidationRecord,
          isSigner: false,
          isWritable: true,
        },
        {
          pubkey: args.recordPayer,
          isSigner: false,
          isWritable: true,
        },
      ],
      data: CLOSE_LIQ_RECORD_DISCRIMINATOR,
    }),
  );
};

/**
 * Converts an array that can be either PublicKey[] or AccountMeta[] into AccountMeta[].
 * If the input is already AccountMeta[], it preserves the existing isWritable flags.
 * If the input is PublicKey[], it converts using the provided default isWritable flag.
 */
const toAccountMetas = (
  remaining: Array<PublicKey | AccountMeta>,
  defaultWritable: boolean = false,
): AccountMeta[] => {
  if (remaining.length === 0) {
    return [];
  }
  const first = remaining[0] as AccountMeta;
  if (first.pubkey !== undefined) {
    return remaining as AccountMeta[];
  }
  // Convert PublicKey[] to AccountMeta[]
  return (remaining as PublicKey[]).map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: defaultWritable,
  }));
};

export type StartLiquidationArgs = {
  marginfiAccount: PublicKey;
  liquidationReceiver: PublicKey;
  remaining: PublicKey[] | AccountMeta[];
};

export const startLiquidationIx = (
  program: Program<Marginfi>,
  args: StartLiquidationArgs,
) => {
  const oracleMeta: AccountMeta[] = toAccountMetas(args.remaining, false);
  const [liquidationRecord] = deriveLiquidationRecord(
    program.programId,
    args.marginfiAccount,
  );
  return program.methods
    .startLiquidation()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      liquidationRecord,
      liquidationReceiver: args.liquidationReceiver,
      // instructionSysvar: // hard coded key
      // systemProgram: // hard coded key
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type EndLiquidationArgs = {
  marginfiAccount: PublicKey;
  remaining: PublicKey[] | AccountMeta[];
  /** Optional separate payer (must sign) for the flat fee; omitted => the receiver pays. */
  feePayer?: PublicKey;
};

export const endLiquidationIx = (
  program: Program<Marginfi>,
  args: EndLiquidationArgs,
) => {
  const oracleMeta: AccountMeta[] = toAccountMetas(args.remaining, false);
  const [liquidationRecord] = deriveLiquidationRecord(
    program.programId,
    args.marginfiAccount,
  );
  const liquidationReceiver = program.provider.publicKey;
  return program.methods
    .endLiquidation()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      liquidationRecord,
      liquidationReceiver,
      // feeState: // static pda
      // globalFeeWallet: // implied from feeState
      // systemProgram: // hard coded key
      feePayer: args.feePayer ?? null, // null => optional account omitted (receiver pays)
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type TagLiquidationRecordArgs = {
  marginfiAccount: PublicKey;
  remaining: PublicKey[] | AccountMeta[];
};

export const tagLiquidationRecordIx = (
  program: Program<Marginfi>,
  args: TagLiquidationRecordArgs
) => {
  const oracleMeta: AccountMeta[] = toAccountMetas(args.remaining, false);
  return program.methods
    .marginfiAccountTagLiqRecord()
    .accounts({
      marginfiAccount: args.marginfiAccount,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type StartDeleverageArgs = {
  marginfiAccount: PublicKey;
  riskAdmin: PublicKey;
  remaining: PublicKey[] | AccountMeta[];
};

export const startDeleverageIx = (
  program: Program<Marginfi>,
  args: StartDeleverageArgs,
) => {
  const oracleMeta: AccountMeta[] = toAccountMetas(args.remaining, false);
  const [liquidationRecord] = deriveLiquidationRecord(
    program.programId,
    args.marginfiAccount,
  );
  return program.methods
    .startDeleverage()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      liquidationRecord,
      riskAdmin: args.riskAdmin,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type EndDeleverageArgs = {
  marginfiAccount: PublicKey;
  remaining: PublicKey[] | AccountMeta[];
};

export const endDeleverageIx = (
  program: Program<Marginfi>,
  args: EndDeleverageArgs,
) => {
  const oracleMeta: AccountMeta[] = toAccountMetas(args.remaining, false);
  const [liquidationRecord] = deriveLiquidationRecord(
    program.programId,
    args.marginfiAccount,
  );
  const riskAdmin = program.provider.publicKey;
  return program.methods
    .endDeleverage()
    .accounts({
      marginfiAccount: args.marginfiAccount,
      liquidationRecord,
      riskAdmin,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type LiquidateIxArgs = {
  assetBankKey: PublicKey;
  liabilityBankKey: PublicKey;
  liquidatorMarginfiAccount: PublicKey;
  liquidateeMarginfiAccount: PublicKey;
  remaining: PublicKey[];
  amount: BN;
  liquidateeAccounts: number;
  liquidatorAccounts: number;
};

/**
 * Creates a Liquidate instruction.
 * * `remaining`:
 *     * liab_mint_ai (if token2022 mint),
 *     * asset_oracle_ai,
 *     * liab_oracle_ai,
 *     * liquidator_observation_ais...,
 *     * liquidatee_observation_ais...,
 *
 * @param program - The marginfi program instance.
 * @param args - The arguments required to create the instruction.
 * @returns The TransactionInstruction object.
 */
export const liquidateIx = (
  program: Program<Marginfi>,
  args: LiquidateIxArgs,
) => {
  const oracleMeta: AccountMeta[] = args.remaining.map((pubkey) => {
    return { pubkey, isSigner: false, isWritable: false };
  });

  return program.methods
    .lendingAccountLiquidate(
      args.amount,
      args.liquidateeAccounts,
      args.liquidatorAccounts,
    )
    .accounts({
      assetBank: args.assetBankKey,
      liabBank: args.liabilityBankKey,
      liquidatorMarginfiAccount: args.liquidatorMarginfiAccount,
      liquidateeMarginfiAccount: args.liquidateeMarginfiAccount,
      tokenProgram: TOKEN_PROGRAM_ID,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type HealthPulseArgs = {
  marginfiAccount: PublicKey;
  remaining: PublicKey[];
  /**
   * Optional. `group` has a has_one relation on `marginfi_account`, so Anchor's resolver
   * fills it automatically. Pass it explicitly to avoid the extra account fetch or when the
   * resolver cannot see the parent account.
   */
  group?: PublicKey;
};

export type PulseBankPriceArgs = {
  bank: PublicKey;
  remaining: PublicKey[];
};

/**
 * Creates a Health pulse instruction. This tx sets the user's risk engine health cache, a read-only
 * way to access the on-chain risk engine's current state, typically for debugging purposes.
 * * `remaining` - pass bank/oracles for each bank the user is involved with, in the SAME ORDER they
 *   appear in userAcc.balances (e.g. `[bank0, oracle0, bank1, oracle1]`). For staked collateral
 *   positions, pass the stake account and lst mint for the single pool as well: [bank0, oracle0,
 *   stakeAcc0, lstmint0]
 * @param program
 * @param args
 * @returns
 */
export const healthPulse = (
  program: Program<Marginfi>,
  args: HealthPulseArgs,
) => {
  const oracleMeta: AccountMeta[] = args.remaining.map((pubkey) => {
    return { pubkey, isSigner: false, isWritable: false };
  });

  const accounts: { marginfiAccount: PublicKey; group?: PublicKey } = {
    marginfiAccount: args.marginfiAccount,
  };
  if (args.group) {
    accounts.group = args.group;
  }

  return program.methods
    .lendingAccountPulseHealth()
    .accounts(accounts)
    .remainingAccounts(oracleMeta)
    .instruction();
};

/**
 * Creates a bank price pulse instruction. This ix refreshes the cached oracle price
 * for a given bank without modifying user positions.
 * * `remaining` - pass the oracle accounts required for this bank
 *   in the same order as used for other oracle reads for that bank.
 */
export const pulseBankPrice = (
  program: Program<Marginfi>,
  args: PulseBankPriceArgs,
) => {
  const oracleMeta: AccountMeta[] = args.remaining.map((pubkey) => {
    return { pubkey, isSigner: false, isWritable: false };
  });

  return program.methods
    .lendingPoolPulseBankPriceCache()
    .accounts({
      bank: args.bank,
    })
    .remainingAccounts(oracleMeta)
    .instruction();
};

export type BankAndOracles = PublicKey[]; // [bank, oracle, oracle_2...]

/**
 * Prepares transaction remaining accounts by processing bank-oracle groups:
 * 1. Sorts groups in descending order by bank public key (pushes inactive accounts to end)
 * 2. Flattens the structure into a single public key array
 *
 * Stable on most JS implementations (this shouldn't matter since we do not generally have duplicate
 * banks), in place, and uses the raw 32-byte value to sort in byte-wise lexicographical order (like
 * Rust's b.key.cmp(&a.key))
 *
 * @param banksAndOracles - Array where each element is a bank-oracle group: [bankPubkey,
 *                          oracle1Pubkey, oracle2Pubkey?, ...] Note: SystemProgram keys (111..111)
 *                          represent inactive accounts
 * @returns Flattened array of public keys with inactive accounts at the end, ready for transaction
 *          composition
 */
export const composeRemainingAccounts = (
  banksAndOracles: PublicKey[][],
): PublicKey[] => {
  banksAndOracles.sort((a, b) => {
    const A = a[0].toBytes();
    const B = b[0].toBytes();
    // find the first differing byte
    for (let i = 0; i < 32; i++) {
      if (A[i] !== B[i]) {
        // descending: bigger byte should come first
        return B[i] - A[i];
      }
    }
    return 0; // identical keys
  });

  // flatten out [bank, oracle…, oracle…] → [bank, oracle…, bank, oracle…, …]
  return banksAndOracles.flat();
};

/**
 * Use in place of `composeRemainingAccounts` when building Meta for Start Liquidate (marks banks as
 * mutable, which is required)
 * @param banksAndOracles
 * @returns
 */
export const composeRemainingAccountsWriteableMeta = (
  banksAndOracles: PublicKey[][],
): AccountMeta[] => {
  banksAndOracles.sort((a, b) => {
    const A = a[0].toBytes();
    const B = b[0].toBytes();
    for (let i = 0; i < 32; i++) {
      if (A[i] !== B[i]) {
        return B[i] - A[i];
      }
    }
    return 0;
  });

  return banksAndOracles.flatMap((accs) =>
    accs.map((pubkey, idx) => ({
      pubkey,
      isSigner: false,
      isWritable: idx === 0,
    })),
  );
};

/**
 * Use in place of `composeRemainingAccounts` when building Meta for End Liquidate (marks banks as
 * mutable and ignores/excludes all other accounts)
 * @param banksAndOracles
 * @returns
 */
export const composeRemainingAccountsMetaBanksOnly = (
  banksAndOracles: PublicKey[][],
): AccountMeta[] => {
  banksAndOracles.sort((a, b) => {
    const A = a[0].toBytes();
    const B = b[0].toBytes();
    for (let i = 0; i < 32; i++) {
      if (A[i] !== B[i]) {
        return B[i] - A[i];
      }
    }
    return 0;
  });

  return banksAndOracles.map((accs) => ({
    pubkey: accs[0],
    isSigner: false,
    isWritable: true,
  }));
};

export type AccountInitPdaArgs = {
  marginfiGroup: PublicKey;
  marginfiAccount: PublicKey;
  authority: PublicKey;
  feePayer: PublicKey;
  accountIndex: number;
  thirdPartyId?: number;
};

/**
 * Init a user account using PDA for some group.
 * * fee payer and authority must both sign.
 * * account address is derived as PDA, no keypair needed
 * @param program
 * @param args
 * @returns
 */
export const accountInitPda = (
  program: Program<Marginfi>,
  args: AccountInitPdaArgs,
) => {
  const accounts: any = {
    marginfiGroup: args.marginfiGroup,
    marginfiAccount: args.marginfiAccount,
    authority: args.authority,
    feePayer: args.feePayer,
    instructionsSysvar: SYSVAR_INSTRUCTIONS_PUBKEY,
  };

  const ix = program.methods
    .marginfiAccountInitializePda(args.accountIndex, args.thirdPartyId || null)
    .accounts(accounts)
    .instruction();

  return ix;
};

export type TransferAccountAuthorityPdaArgs = {
  oldAccount: PublicKey;
  newAccount: PublicKey;
  newAuthority: PublicKey;
  globalFeeWallet: PublicKey;
  accountIndex: number;
  thirdPartyId?: number;
};

export const transferAccountAuthorityPdaIx = (
  program: Program<Marginfi>,
  args: TransferAccountAuthorityPdaArgs,
) => {
  const accounts: any = {
    oldMarginfiAccount: args.oldAccount,
    newMarginfiAccount: args.newAccount,
    // group: args.marginfiGroup,  // implied from oldMarginfiAccount
    // authority: args.feePayer, // implied from oldMarginfiAccount
    newAuthority: args.newAuthority,
    globalFeeWallet: args.globalFeeWallet,
    instructionsSysvar: SYSVAR_INSTRUCTIONS_PUBKEY,
  };

  const ix = program.methods
    .transferToNewAccountPda(args.accountIndex, args.thirdPartyId || null)
    .accounts(accounts)
    .instruction();

  return ix;
};

export type PurgeDevelerageArgs = {
  account: PublicKey;
  bank: PublicKey;
};

export const purgeDeveleragedBalance = (
  program: Program<Marginfi>,
  args: PurgeDevelerageArgs,
) => {
  const ix = program.methods
    .purgeDeleverageBalance()
    .accounts({
      marginfiAccount: args.account,
      bank: args.bank,
    })
    .instruction();

  return ix;
};

// ---------------------------------------------------------------------------
// Orders
// ---------------------------------------------------------------------------

export type OrderTriggerArgs =
  | { stopLoss: { threshold: WrappedI80F48; maxSlippage: number } }
  | { takeProfit: { threshold: WrappedI80F48; maxSlippage: number } }
  | {
      both: {
        stopLoss: WrappedI80F48;
        takeProfit: WrappedI80F48;
        maxSlippage: number;
      };
    };

export type InterestTriggerArgs = {
  windowSeconds: number | null;
  exitBudgetSeconds: number | null;
  minNegativeApr: number | null;
};

export type PlaceOrderArgs = {
  marginfiAccount: PublicKey;
  authority: PublicKey;
  feePayer: PublicKey;
  bankKeys: PublicKey[];
  trigger: OrderTriggerArgs;
  feeState?: PublicKey;
  globalFeeWallet?: PublicKey;
};

export type PlaceInterestOrderArgs = PlaceOrderArgs & {
  interest: InterestTriggerArgs;
};

export const placeOrderIx = async (
  program: Program<Marginfi>,
  args: PlaceOrderArgs,
) => {
  const [orderPda] = deriveOrderPda(
    program.programId,
    args.marginfiAccount,
    args.bankKeys,
  );

  const feeState = args.feeState ?? deriveGlobalFeeState(program.programId)[0];
  const globalFeeWallet =
    args.globalFeeWallet ??
    (await program.account.feeState.fetch(feeState)).globalFeeWallet;

  const accounts = {
    authority: args.authority,
    marginfiAccount: args.marginfiAccount,
    feePayer: args.feePayer,
    order: orderPda,
    feeState,
    globalFeeWallet,
  };

  return program.methods
    .marginfiAccountPlaceOrder(args.bankKeys, args.trigger)
    .accounts(accounts)
    .instruction();
};

/** Places an order that also exits on negative carry. Same accounts as `placeOrderIx`. */
export const placeInterestOrderIx = async (
  program: Program<Marginfi>,
  args: PlaceInterestOrderArgs,
) => {
  const [orderPda] = deriveOrderPda(
    program.programId,
    args.marginfiAccount,
    args.bankKeys,
  );

  const feeState = args.feeState ?? deriveGlobalFeeState(program.programId)[0];
  const globalFeeWallet =
    args.globalFeeWallet ??
    (await program.account.feeState.fetch(feeState)).globalFeeWallet;

  return program.methods
    .marginfiAccountPlaceInterestOrder(
      args.bankKeys,
      args.trigger,
      args.interest,
    )
    .accounts({
      authority: args.authority,
      marginfiAccount: args.marginfiAccount,
      feePayer: args.feePayer,
      order: orderPda,
      feeState,
      globalFeeWallet,
    })
    .instruction();
};

export type BorrowOrderPlacementArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  authority: PublicKey;
  feePayer: PublicKey;
  bank: PublicKey;
  /** With no open trigger, the most of the account's existing borrow the order takes over. */
  amount: BN;
  /** Omit for an order that never borrows and only closes the borrow it takes over. */
  openBelowApr?: number | null;
  /** Repay once the realized rate rises over this. Omit to leave the borrow open. */
  closeAboveApr?: number | null;
  cooldownSeconds?: number | null;
  windowSeconds?: number | null;
  /** Lamports paid to the keeper from the account's fee pool per open and per close. */
  keeperTip?: BN | null;
  /**
   * Ignore `amount` and borrow all the account's health admits, less the health buffer, as far
   * as the triggers allow.
   */
  fillToHealth?: boolean | null;
  feeState?: PublicKey;
  globalFeeWallet?: PublicKey;
};

const placeBorrowOrderAccounts = async (
  program: Program<Marginfi>,
  args: BorrowOrderPlacementArgs,
) => {
  const [order] = deriveBorrowOrderPda(
    program.programId,
    args.marginfiAccount,
    args.bank,
  );
  const feeState = args.feeState ?? deriveGlobalFeeState(program.programId)[0];
  const globalFeeWallet =
    args.globalFeeWallet ??
    (await program.account.feeState.fetch(feeState)).globalFeeWallet;
  return {
    group: args.group,
    marginfiAccount: args.marginfiAccount,
    authority: args.authority,
    bank: args.bank,
    borrowOrder: order,
    feeState,
    globalFeeWallet,
    feePayer: args.feePayer,
  };
};

const bankMetas = (banks: PublicKey[]) =>
  banks.map(
    (pubkey): AccountMeta => ({ pubkey, isSigner: false, isWritable: false }),
  );

export type PlaceWalletBorrowOrderArgs = BorrowOrderPlacementArgs & {
  /** The bank whose deposit a close sells to repay. Required with `closeAboveApr`. */
  collateralBank?: PublicKey | null;
  /** The most a close may sell over the worth of what it repays (`centi_to_u32` encoding). */
  maxSlippage?: number | null;
};

/** The order pays what it borrows to the authority's wallet. */
export const placeWalletBorrowOrderIx = async (
  program: Program<Marginfi>,
  args: PlaceWalletBorrowOrderArgs,
) => {
  return program.methods
    .marginfiAccountPlaceWalletBorrowOrder(
      args.amount,
      args.openBelowApr ?? null,
      args.closeAboveApr ?? null,
      args.cooldownSeconds ?? null,
      args.windowSeconds ?? null,
      args.keeperTip ?? null,
      args.maxSlippage ?? null,
      args.fillToHealth ?? null,
    )
    .accounts(await placeBorrowOrderAccounts(program, args))
    .remainingAccounts(
      bankMetas(args.collateralBank ? [args.collateralBank] : []),
    )
    .instruction();
};

/** What an order that deposits adds to a wallet order: the spreads. */
type DepositingOrderArgs = {
  /** Also open while the bank deposited into pays this much over the borrow's cost. */
  openAboveSpread?: number | null;
  /** Also repay once the bank deposited into pays less than this over the borrow's cost. */
  closeBelowSpread?: number | null;
};

export type PlaceBorrowOrderArgs = BorrowOrderPlacementArgs &
  DepositingOrderArgs & {
    /** The same-mint bank the borrowed funds are deposited into. */
    destinationBank: PublicKey;
  };

/** The order deposits what it borrows into `destinationBank` and leaves it there. */
export const placeBorrowOrderIx = async (
  program: Program<Marginfi>,
  args: PlaceBorrowOrderArgs,
) => {
  return program.methods
    .marginfiAccountPlaceBorrowOrder(
      args.amount,
      args.openBelowApr ?? null,
      args.closeAboveApr ?? null,
      args.cooldownSeconds ?? null,
      args.windowSeconds ?? null,
      args.keeperTip ?? null,
      args.openAboveSpread ?? null,
      args.closeBelowSpread ?? null,
      args.fillToHealth ?? null,
    )
    .accounts(await placeBorrowOrderAccounts(program, args))
    .remainingAccounts(bankMetas([args.destinationBank]))
    .instruction();
};

export type PlaceReverseBorrowOrderArgs = BorrowOrderPlacementArgs &
  DepositingOrderArgs & {
    /** The mint of `bank`, which seeds the rebalance order the order is placed with. */
    mint: PublicKey;
    /** The two to eight same-mint banks the borrowed funds may be deposited into. */
    destinationBanks: PublicKey[];
    /** The rebalance order's margin and cooldown. Omitted, 5% and 24 hours. */
    minImprovement?: WrappedI80F48 | null;
    rebalanceCooldownSeconds?: BN | null;
  };

/**
 * A reverse order deposits what it borrows into the first of `destinationBanks`, and is placed
 * with the rebalance order that moves the deposit between them.
 */
export const placeReverseBorrowOrderIx = async (
  program: Program<Marginfi>,
  args: PlaceReverseBorrowOrderArgs,
) => {
  const [rebalanceOrder] = deriveRebalanceOrder(
    program.programId,
    args.marginfiAccount,
    args.mint,
  );
  return program.methods
    .marginfiAccountPlaceReverseBorrowOrder(
      args.amount,
      args.openBelowApr ?? null,
      args.closeAboveApr ?? null,
      args.cooldownSeconds ?? null,
      args.windowSeconds ?? null,
      args.keeperTip ?? null,
      args.openAboveSpread ?? null,
      args.closeBelowSpread ?? null,
      args.fillToHealth ?? null,
      args.minImprovement ?? null,
      args.rebalanceCooldownSeconds ?? null,
    )
    .accounts({
      ...(await placeBorrowOrderAccounts(program, args)),
      mint: args.mint,
      rebalanceOrder,
    })
    .remainingAccounts(bankMetas(args.destinationBanks))
    .instruction();
};

export type UpdateBorrowOrderArgs = {
  marginfiAccount: PublicKey;
  authority: PublicKey;
  order: PublicKey;
  /** The bank the order borrows from. */
  bank: PublicKey;
  /** A reverse order's rebalance order, which takes the order's tip and banks. */
  rebalanceOrder?: PublicKey | null;
  /**
   * Banks that replace the ones the order names: a borrow order's one bank, a reverse order's
   * whole list, or a wallet order's collateral bank.
   */
  banks?: PublicKey[];
  amount?: BN | null;
  /** Zero removes a level or a spread. */
  openBelowApr?: number | null;
  closeAboveApr?: number | null;
  cooldownSeconds?: number | null;
  windowSeconds?: number | null;
  keeperTip?: BN | null;
  openAboveSpread?: number | null;
  closeBelowSpread?: number | null;
  maxSlippage?: number | null;
  /** Turns filling to the account's health on or off. While on, `amount` is ignored. */
  fillToHealth?: boolean | null;
};

export const updateBorrowOrderIx = (
  program: Program<Marginfi>,
  args: UpdateBorrowOrderArgs,
) => {
  return program.methods
    .marginfiAccountUpdateBorrowOrder(
      args.amount ?? null,
      args.openBelowApr ?? null,
      args.closeAboveApr ?? null,
      args.cooldownSeconds ?? null,
      args.windowSeconds ?? null,
      args.keeperTip ?? null,
      args.openAboveSpread ?? null,
      args.closeBelowSpread ?? null,
      args.maxSlippage ?? null,
      args.fillToHealth ?? null,
    )
    .accounts({
      marginfiAccount: args.marginfiAccount,
      authority: args.authority,
      borrowOrder: args.order,
      bank: args.bank,
      rebalanceOrder: args.rebalanceOrder ?? null,
    })
    .remainingAccounts(bankMetas(args.banks ?? []))
    .instruction();
};

export type CloseBorrowOrderArgs = {
  marginfiAccount: PublicKey;
  authority: PublicKey;
  order: PublicKey;
  /** A reverse order's rebalance order, which closes with it. */
  rebalanceOrder?: PublicKey | null;
  feeRecipient: PublicKey;
};

const closeBorrowOrderAccounts = (args: CloseBorrowOrderArgs) => ({
  marginfiAccount: args.marginfiAccount,
  authority: args.authority,
  borrowOrder: args.order,
  rebalanceOrder: args.rebalanceOrder ?? null,
  feeRecipient: args.feeRecipient,
});

/** Removes an order that holds no borrow. */
export const cancelBorrowOrderIx = (
  program: Program<Marginfi>,
  args: CloseBorrowOrderArgs,
) => {
  return program.methods
    .marginfiAccountCancelBorrowOrder()
    .accounts(closeBorrowOrderAccounts(args))
    .instruction();
};

/** Removes an order whatever it holds, leaving its borrow and deposit on the account. */
export const closeBorrowOrderIx = (
  program: Program<Marginfi>,
  args: CloseBorrowOrderArgs,
) => {
  return program.methods
    .marginfiAccountCloseBorrowOrder()
    .accounts(closeBorrowOrderAccounts(args))
    .instruction();
};

/**
 * A bank an order's instruction prices, as it leads the remaining accounts: the bank (writable),
 * then its venue and oracle accounts in the order the program reads them.
 */
export type PricedBank = { bank: PublicKey; accounts: PublicKey[] };

export const pricedBankMetas = (priced: PricedBank[] = []): AccountMeta[] =>
  priced.flatMap(({ bank, accounts }) => [
    { pubkey: bank, isSigner: false, isWritable: true },
    ...accounts.map(
      (pubkey): AccountMeta => ({ pubkey, isSigner: false, isWritable: false }),
    ),
  ]);

export type StartBorrowOrderFillArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  order: PublicKey;
  bank: PublicKey;
  /**
   * The bank whose deposit the fill changes: the destination an open deposits into or a close
   * withdraws from, or the collateral a close sells. Null for a wallet order's open.
   */
  assetBank?: PublicKey | null;
  executor: PublicKey;
  feePayer: PublicKey;
  /** For a close on the spread: the destination bank. */
  pricedBanks?: PricedBank[];
  /** For a close that sells collateral: the account's health observation set. */
  remaining?: PublicKey[];
};

const startBorrowOrderFillAccounts = (
  program: Program<Marginfi>,
  args: StartBorrowOrderFillArgs,
) => {
  const [record] = deriveBorrowOrderRecordPda(program.programId, args.order);
  return {
    group: args.group,
    marginfiAccount: args.marginfiAccount,
    borrowOrder: args.order,
    bank: args.bank,
    assetBank: args.assetBank ?? null,
    executor: args.executor,
    borrowOrderRecord: record,
    feePayer: args.feePayer,
    instructionSysvar: SYSVAR_INSTRUCTIONS_PUBKEY,
  };
};

/** The legs carry the amounts: an open borrows what fits under the order's triggers, a close
 * repays all the destination can cover, up to the order's debt. */
export const startBorrowOrderOpenIx = (
  program: Program<Marginfi>,
  args: StartBorrowOrderFillArgs,
) => {
  return program.methods
    .marginfiAccountStartBorrowOrderOpen()
    .accounts(startBorrowOrderFillAccounts(program, args))
    .instruction();
};

export const startBorrowOrderCloseIx = (
  program: Program<Marginfi>,
  args: StartBorrowOrderFillArgs,
) => {
  return program.methods
    .marginfiAccountStartBorrowOrderClose()
    .accounts(startBorrowOrderFillAccounts(program, args))
    .remainingAccounts([
      ...pricedBankMetas(args.pricedBanks),
      ...bankMetas(args.remaining ?? []),
    ])
    .instruction();
};

export type EndBorrowOrderFillArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  order: PublicKey;
  bank: PublicKey;
  /** The bank `start` bound the fill to; null for a wallet order's open. */
  assetBank?: PublicKey | null;
  executor: PublicKey;
  /**
   * The banks the fill prices: the destination alone, and none for a wallet order's open. A close
   * that sells collateral prices the collateral bank, then the borrow bank.
   */
  pricedBanks?: PricedBank[];
  /** The post-fill health observation set: [bank, oracle...] per balance the account will hold. */
  remaining: PublicKey[];
};

const endBorrowOrderFillAccounts = (
  program: Program<Marginfi>,
  args: EndBorrowOrderFillArgs,
) => {
  const [record] = deriveBorrowOrderRecordPda(program.programId, args.order);
  const [feePool] = deriveRebalanceFeePool(
    program.programId,
    args.marginfiAccount,
  );
  return {
    group: args.group,
    marginfiAccount: args.marginfiAccount,
    borrowOrder: args.order,
    bank: args.bank,
    assetBank: args.assetBank ?? null,
    executor: args.executor,
    borrowOrderRecord: record,
    feePool,
  };
};

const endBorrowOrderFillRemaining = (args: EndBorrowOrderFillArgs) => [
  ...pricedBankMetas(args.pricedBanks),
  ...bankMetas(args.remaining),
];

export const endBorrowOrderOpenIx = (
  program: Program<Marginfi>,
  args: EndBorrowOrderFillArgs,
) => {
  return program.methods
    .marginfiAccountEndBorrowOrderOpen()
    .accounts(endBorrowOrderFillAccounts(program, args))
    .remainingAccounts(endBorrowOrderFillRemaining(args))
    .instruction();
};

export const endBorrowOrderCloseIx = (
  program: Program<Marginfi>,
  args: EndBorrowOrderFillArgs & { assetBank: PublicKey },
) => {
  return program.methods
    .marginfiAccountEndBorrowOrderClose()
    .accounts(endBorrowOrderFillAccounts(program, args))
    .remainingAccounts(endBorrowOrderFillRemaining(args))
    .instruction();
};

export type CloseOrderArgs = {
  marginfiAccount: PublicKey;
  authority: PublicKey;
  order: PublicKey;
  feeRecipient: PublicKey;
};

export const closeOrderIx = (
  program: Program<Marginfi>,
  args: CloseOrderArgs,
) => {
  const accounts = {
    marginfiAccount: args.marginfiAccount,
    authority: args.authority,
    order: args.order,
    feeRecipient: args.feeRecipient,
  };

  return program.methods
    .marginfiAccountCloseOrder()
    .accounts(accounts)
    .instruction();
};

export type KeeperCloseOrderArgs = {
  marginfiAccount: PublicKey;
  order: PublicKey;
  feeRecipient: PublicKey;
};

export const keeperCloseOrderIx = (
  program: Program<Marginfi>,
  args: KeeperCloseOrderArgs,
) => {
  const accounts = {
    marginfiAccount: args.marginfiAccount,
    order: args.order,
    feeRecipient: args.feeRecipient,
  };

  return program.methods
    .marginfiAccountKeeperCloseOrder()
    .accounts(accounts)
    .instruction();
};

export type SetKeeperCloseFlagsArgs = {
  marginfiAccount: PublicKey;
  authority: PublicKey;
  bankKeysOpt?: PublicKey[] | null;
};

export const setKeeperCloseFlagsIx = (
  program: Program<Marginfi>,
  args: SetKeeperCloseFlagsArgs,
) => {
  const accounts: any = {
    marginfiAccount: args.marginfiAccount,
    authority: args.authority,
  };

  return program.methods
    .marginfiAccountSetKeeperCloseFlags(args.bankKeysOpt ?? null)
    .accounts(accounts)
    .instruction();
};

export type StartExecuteOrderArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  feePayer: PublicKey;
  executor: PublicKey;
  order: PublicKey;
  remaining: PublicKey[];
  /**
   * The order's two banks, if it carries an interest trigger, which accrues them before reading
   * their share indices. Only those banks need the write lock, and only on `start`.
   */
  bankWritable?: PublicKey[];
};

export const startExecuteOrderIx = (
  program: Program<Marginfi>,
  args: StartExecuteOrderArgs,
) => {
  const [executeRecord] = deriveExecuteOrderPda(program.programId, args.order);

  const writable = args.bankWritable ?? [];
  const rem: AccountMeta[] = args.remaining.map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: writable.some((bank) => bank.equals(pubkey)),
  }));

  const accounts: any = {
    group: args.group,
    marginfiAccount: args.marginfiAccount,
    feePayer: args.feePayer,
    executor: args.executor,
    order: args.order,
    executeRecord,
    instructionSysvar: SYSVAR_INSTRUCTIONS_PUBKEY,
  };

  return program.methods
    .marginfiAccountStartExecuteOrder()
    .accounts(accounts)
    .remainingAccounts(rem)
    .instruction();
};

export type EndExecuteOrderArgs = {
  group: PublicKey;
  marginfiAccount: PublicKey;
  executor: PublicKey;
  order: PublicKey;
  executeRecord: PublicKey;
  feeRecipient: PublicKey;
  remaining: PublicKey[];
  feeState?: PublicKey;
};

export const endExecuteOrderIx = (
  program: Program<Marginfi>,
  args: EndExecuteOrderArgs,
) => {
  const feeState = args.feeState ?? deriveGlobalFeeState(program.programId)[0];
  const rem: AccountMeta[] = args.remaining.map((pubkey) => ({
    pubkey,
    isSigner: false,
    isWritable: false,
  }));

  const accounts: any = {
    group: args.group,
    marginfiAccount: args.marginfiAccount,
    executor: args.executor,
    feeRecipient: args.feeRecipient,
    order: args.order,
    executeRecord: args.executeRecord,
    feeState,
  };

  return program.methods
    .marginfiAccountEndExecuteOrder()
    .accountsStrict(accounts)
    .remainingAccounts(rem)
    .instruction();
};
