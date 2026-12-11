import { Program } from "@coral-xyz/anchor";
import {
  Keypair,
  PublicKey,
  SystemProgram,
  Transaction,
} from "@solana/web3.js";
import { TOKEN_PROGRAM_ID } from "@solana/spl-token";
import { assert } from "chai";

import { Marginfi } from "../../../target/types/marginfi";
import {
  bankrunContext,
  bankrunProgram,
  banksClient,
  users,
} from "../../rootHooks";
import {
  assertBankrunTxFailed,
  assertKeyDefault,
  assertKeysEqual,
} from "../../utils/genericTests";
import { groupInitialize } from "../../utils/group-instructions";
import {
  deriveGlobalFeeState,
  deriveLiquidationRecord,
  deriveMarginfiAccountPda,
} from "../../utils/pdas";
import { processBankrunTransaction } from "../../utils/tools";
import {
  accountInitPda,
  closeLiquidationRecordIx,
  closeOrphanLiquidationRecordIx,
  initLiquidationRecordIx,
} from "../../utils/user-instructions";
import { MockUser } from "../../utils/mocks";

const ILLEGAL_ACTION = 6043;
const INVALID_FEE_WALLET = 6099;
const INVALID_LIQUIDATION_RECORD = 6095;
const ANCHOR_ACCOUNT_OWNED_BY_WRONG_PROGRAM = 3007;
const SYSTEM_ACCOUNT_ALREADY_IN_USE = 0;

let program: Program<Marginfi>;

const initGroup = async (user: MockUser): Promise<PublicKey> => {
  const group = Keypair.generate();
  await processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      await groupInitialize(user.mrgnBankrunProgram, {
        marginfiGroup: group.publicKey,
        admin: user.wallet.publicKey,
      })
    ),
    [user.wallet, group]
  );
  return group.publicKey;
};

const initPdaAccount = async (
  user: MockUser,
  group: PublicKey,
  accountIndex: number
): Promise<PublicKey> => {
  const [accountPk] = deriveMarginfiAccountPda(
    program.programId,
    group,
    user.wallet.publicKey,
    accountIndex
  );
  await processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      await accountInitPda(user.mrgnBankrunProgram, {
        marginfiGroup: group,
        marginfiAccount: accountPk,
        authority: user.wallet.publicKey,
        feePayer: user.wallet.publicKey,
        accountIndex,
      })
    ),
    [user.wallet]
  );
  return accountPk;
};

const initRecordTx = async (
  user: MockUser,
  marginfiAccount: PublicKey,
  trySend = false
) =>
  processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      await initLiquidationRecordIx(user.mrgnBankrunProgram, {
        marginfiAccount,
        feePayer: user.wallet.publicKey,
      })
    ),
    [user.wallet],
    trySend
  );

const closeOrphanTx = async (
  signer: MockUser,
  marginfiAccount: PublicKey,
  globalFeeWallet: PublicKey,
  liquidationRecord: PublicKey,
  trySend = false
) =>
  processBankrunTransaction(
    bankrunContext,
    new Transaction().add(
      await closeOrphanLiquidationRecordIx(signer.mrgnBankrunProgram, {
        marginfiAccount,
        globalFeeWallet,
        liquidationRecord,
      })
    ),
    [signer.wallet],
    trySend
  );

/** What `marginfi_account_close` did before it required the record to be closed first. */
const simulateLegacyAccountClose = (marginfiAccount: PublicKey) => {
  bankrunContext.setAccount(marginfiAccount, {
    lamports: 0,
    data: Buffer.alloc(0),
    owner: SystemProgram.programId,
    executable: false,
    rentEpoch: 0,
  });
};

const fetchGlobalFeeWallet = async (): Promise<PublicKey> => {
  const [feeState] = deriveGlobalFeeState(program.programId);
  return (await program.account.feeState.fetch(feeState)).globalFeeWallet;
};

describe("Close orphaned liquidation record", () => {
  before(() => {
    program = bankrunProgram;
  });

  it("(user 0) closes the record of a closed account, rent goes to the global fee wallet", async () => {
    const payer = users[0];
    const cranker = users[1];
    const feeWallet = await fetchGlobalFeeWallet();
    const group = await initGroup(payer);
    const accountPk = await initPdaAccount(payer, group, 0);
    const [recordPk] = deriveLiquidationRecord(program.programId, accountPk);
    await initRecordTx(payer, accountPk);

    const linkedResult = await closeOrphanTx(
      cranker,
      accountPk,
      feeWallet,
      recordPk,
      true
    );
    assertBankrunTxFailed(linkedResult, ILLEGAL_ACTION);

    simulateLegacyAccountClose(accountPk);

    const regularCloseResult = await processBankrunTransaction(
      bankrunContext,
      new Transaction().add(
        await closeLiquidationRecordIx(cranker.mrgnBankrunProgram, {
          marginfiAccount: accountPk,
          recordPayer: payer.wallet.publicKey,
          liquidationRecord: recordPk,
        })
      ),
      [cranker.wallet],
      true
    );
    assertBankrunTxFailed(
      regularCloseResult,
      ANCHOR_ACCOUNT_OWNED_BY_WRONG_PROGRAM
    );

    const wrongWalletResult = await closeOrphanTx(
      cranker,
      accountPk,
      payer.wallet.publicKey,
      recordPk,
      true
    );
    assertBankrunTxFailed(wrongWalletResult, INVALID_FEE_WALLET);

    const recordLamports = (await banksClient.getAccount(recordPk)).lamports;
    const feeWalletBefore = await banksClient.getBalance(feeWallet);
    const payerBefore = await banksClient.getBalance(payer.wallet.publicKey);

    await closeOrphanTx(cranker, accountPk, feeWallet, recordPk);

    assert.isNull(await banksClient.getAccount(recordPk));
    const feeWalletAfter = await banksClient.getBalance(feeWallet);
    const payerAfter = await banksClient.getBalance(payer.wallet.publicKey);
    assert.equal(
      (feeWalletAfter - feeWalletBefore).toString(),
      recordLamports.toString()
    );
    assert.equal(payerAfter.toString(), payerBefore.toString());
  });

  it("(user 1) re-created account can open a record once the orphan is closed", async () => {
    const user = users[1];
    const feeWallet = await fetchGlobalFeeWallet();
    const group = await initGroup(user);
    const accountPk = await initPdaAccount(user, group, 0);
    const otherAccountPk = await initPdaAccount(user, group, 1);
    const [recordPk] = deriveLiquidationRecord(program.programId, accountPk);
    await initRecordTx(user, accountPk);

    simulateLegacyAccountClose(accountPk);
    await initPdaAccount(user, group, 0);

    const recreated = await program.account.marginfiAccount.fetch(accountPk);
    assertKeyDefault(recreated.liquidationRecord);

    const blockedInit = await initRecordTx(user, accountPk, true);
    assertBankrunTxFailed(blockedInit, SYSTEM_ACCOUNT_ALREADY_IN_USE);

    const wrongAccountResult = await closeOrphanTx(
      user,
      otherAccountPk,
      feeWallet,
      recordPk,
      true
    );
    assertBankrunTxFailed(wrongAccountResult, INVALID_LIQUIDATION_RECORD);

    await closeOrphanTx(user, accountPk, feeWallet, recordPk);
    assert.isNull(await banksClient.getAccount(recordPk));

    await initRecordTx(user, accountPk);
    const linked = await program.account.marginfiAccount.fetch(accountPk);
    assertKeysEqual(linked.liquidationRecord, recordPk);
    const record = await program.account.liquidationRecord.fetch(recordPk);
    assertKeysEqual(record.marginfiAccount, accountPk);
    assertKeysEqual(record.recordPayer, user.wallet.publicKey);
  });

  it("(user 0) closes the record when the account address now holds another program's account", async () => {
    const user = users[0];
    const feeWallet = await fetchGlobalFeeWallet();
    const group = await initGroup(user);
    const accountPk = await initPdaAccount(user, group, 0);
    const [recordPk] = deriveLiquidationRecord(program.programId, accountPk);
    await initRecordTx(user, accountPk);

    bankrunContext.setAccount(accountPk, {
      lamports: 2_039_280,
      data: Buffer.alloc(165, 1),
      owner: TOKEN_PROGRAM_ID,
      executable: false,
      rentEpoch: 0,
    });

    await closeOrphanTx(user, accountPk, feeWallet, recordPk);
    assert.isNull(await banksClient.getAccount(recordPk));
  });
});
