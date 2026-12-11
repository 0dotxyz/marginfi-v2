/**
 * Close every orphaned LiquidationRecord: a record whose marginfi account was closed (before
 * `marginfi_account_close` required the record to be closed first) or re-created without linking
 * it. Rent goes to the FeeState global fee wallet. Needs a program version with
 * `marginfi_account_close_orphan_liq_record`.
 *
 * The orphan rule mirrors the program: a record is orphaned unless its account address holds a
 * MarginfiAccount whose `liquidation_record` is this record. Without `--send` each transaction is
 * only simulated. Re-running is safe: closed records no longer show up.
 *
 * Usage:
 *   node_modules/.bin/ts-node --transpile-only scripts/close-orphan-liq-records/close.ts [flags]
 *
 * Flags:
 *   --rpc <url>        RPC endpoint (default: $RPC_URL)
 *   --payer <path>     keypair paying tx fees (default: ~/.config/solana/id.json)
 *   --program <key>    marginfi program id (default: mainnet)
 *   --idl <path>       IDL used to decode accounts (default: target/idl/marginfi.json)
 *   --out <path>       write the orphan list as JSON
 *   --send             sign and send instead of simulating
 */
import fs from "fs";
import os from "os";
import path from "path";
import { createHash } from "crypto";
import { BorshAccountsCoder, Idl } from "@coral-xyz/anchor";
import {
  AccountInfo,
  ComputeBudgetProgram,
  Connection,
  Keypair,
  PublicKey,
  SystemProgram,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";

const MAINNET_PROGRAM = "MFv2hWf31Z9kbCa1snEPYctwafyhdvnV7FZnsebVacA";
const MAX_TX_BYTES = 1232;
const COMPUTE_UNITS = 600_000;
const ACCOUNTS_PER_FETCH = 100;

type Args = {
  rpc: string;
  payer: string;
  program: PublicKey;
  idl: string;
  out: string | undefined;
  send: boolean;
};

type Orphan = {
  record: PublicKey;
  marginfiAccount: PublicKey;
  recordPayer: string;
  lamports: number;
  reason: string;
};

const parseArgs = (argv: string[]): Args => {
  const flag = (name: string) => {
    const i = argv.indexOf(name);
    return i === -1 ? undefined : argv[i + 1];
  };
  const rpc = flag("--rpc") ?? process.env.RPC_URL;
  if (!rpc) throw new Error("No RPC: pass --rpc <url> or set RPC_URL");
  return {
    rpc,
    payer: flag("--payer") ?? path.join(os.homedir(), ".config/solana/id.json"),
    program: new PublicKey(flag("--program") ?? MAINNET_PROGRAM),
    idl:
      flag("--idl") ?? path.join(__dirname, "../../target/idl/marginfi.json"),
    out: flag("--out"),
    send: argv.includes("--send"),
  };
};

const ixDiscriminator = (name: string) =>
  createHash("sha256").update(`global:${name}`).digest().subarray(0, 8);

const loadKeypair = (file: string) =>
  Keypair.fromSecretKey(
    Uint8Array.from(JSON.parse(fs.readFileSync(file, "utf8")))
  );

/** Why the record is orphaned, or null if its account still links it (same rule as the program). */
const orphanReason = (
  coder: BorshAccountsCoder,
  program: PublicKey,
  record: PublicKey,
  info: AccountInfo<Buffer> | null
): string | null => {
  if (!info) return "account closed";
  if (!info.owner.equals(program)) {
    const isClosed =
      info.owner.equals(SystemProgram.programId) && info.data.length === 0;
    return isClosed
      ? "account closed"
      : `address holds an account owned by ${info.owner.toBase58()}`;
  }
  const accountDisc = coder.accountDiscriminator("MarginfiAccount");
  if (!info.data.subarray(0, 8).equals(accountDisc)) {
    return "address holds another marginfi account type";
  }
  const link: PublicKey = coder.decode(
    "MarginfiAccount",
    info.data
  ).liquidation_record;
  if (link.equals(record)) return null;
  return link.equals(PublicKey.default)
    ? "account re-created, link empty"
    : `account links ${link.toBase58()}`;
};

const findOrphans = async (
  connection: Connection,
  coder: BorshAccountsCoder,
  program: PublicKey
): Promise<{ total: number; orphans: Orphan[] }> => {
  const recordDisc = coder.accountDiscriminator("LiquidationRecord");
  const records = await connection.getProgramAccounts(program, {
    filters: [
      {
        memcmp: {
          offset: 0,
          bytes: recordDisc.toString("base64"),
          encoding: "base64",
        },
      },
    ],
  });
  const decoded = records.map(({ pubkey, account }) => {
    const rec = coder.decode("LiquidationRecord", account.data);
    return {
      record: pubkey,
      marginfiAccount: rec.marginfi_account as PublicKey,
      recordPayer: (rec.record_payer as PublicKey).toBase58(),
      receiver: rec.liquidation_receiver as PublicKey,
      lamports: account.lamports,
    };
  });

  const orphans: Orphan[] = [];
  for (let i = 0; i < decoded.length; i += ACCOUNTS_PER_FETCH) {
    const chunk = decoded.slice(i, i + ACCOUNTS_PER_FETCH);
    const infos = await connection.getMultipleAccountsInfo(
      chunk.map((r) => r.marginfiAccount)
    );
    chunk.forEach((r, j) => {
      const reason = orphanReason(coder, program, r.record, infos[j]);
      if (reason === null) return;
      if (!r.receiver.equals(PublicKey.default)) {
        throw new Error(
          `Orphaned record ${r.record.toBase58()} has an active liquidation receiver; investigate`
        );
      }
      const { receiver: _receiver, ...orphan } = r;
      orphans.push({ ...orphan, reason });
    });
  }
  return { total: decoded.length, orphans };
};

const readGlobalFeeWallet = async (
  connection: Connection,
  coder: BorshAccountsCoder,
  program: PublicKey
) => {
  const [feeState] = PublicKey.findProgramAddressSync(
    [Buffer.from("feestate")],
    program
  );
  const info = await connection.getAccountInfo(feeState);
  if (!info)
    throw new Error(
      `FeeState ${feeState.toBase58()} not found for program ${program}`
    );
  const wallet: PublicKey = coder.decode(
    "FeeState",
    info.data
  ).global_fee_wallet;
  return { feeState, wallet };
};

const closeOrphanIx = (
  program: PublicKey,
  orphan: Orphan,
  feeState: PublicKey,
  feeWallet: PublicKey
) =>
  new TransactionInstruction({
    programId: program,
    keys: [
      { pubkey: orphan.marginfiAccount, isSigner: false, isWritable: false },
      { pubkey: orphan.record, isSigner: false, isWritable: true },
      { pubkey: feeState, isSigner: false, isWritable: false },
      { pubkey: feeWallet, isSigner: false, isWritable: true },
    ],
    data: ixDiscriminator("marginfi_account_close_orphan_liq_record"),
  });

const buildTx = (
  payer: Keypair,
  blockhash: string,
  ixs: TransactionInstruction[]
) => {
  const message = new TransactionMessage({
    payerKey: payer.publicKey,
    recentBlockhash: blockhash,
    instructions: [
      ComputeBudgetProgram.setComputeUnitLimit({ units: COMPUTE_UNITS }),
      ...ixs,
    ],
  }).compileToV0Message();
  return new VersionedTransaction(message);
};

/** web3.js throws when serializing past the packet limit instead of returning the size. */
const fitsInPacket = (tx: VersionedTransaction) => {
  try {
    return tx.serialize().length <= MAX_TX_BYTES;
  } catch {
    return false;
  }
};

/** Greedily packs instructions into transactions that fit the packet size limit. */
const packBatches = (payer: Keypair, ixs: TransactionInstruction[]) => {
  const batches: TransactionInstruction[][] = [];
  let current: TransactionInstruction[] = [];
  for (const ix of ixs) {
    const candidate = [...current, ix];
    const draft = buildTx(payer, PublicKey.default.toBase58(), candidate);
    if (current.length > 0 && !fitsInPacket(draft)) {
      batches.push(current);
      current = [ix];
    } else {
      current = candidate;
    }
  }
  if (current.length > 0) batches.push(current);
  return batches;
};

const runBatch = async (
  connection: Connection,
  payer: Keypair,
  batch: TransactionInstruction[],
  send: boolean
) => {
  const { blockhash, lastValidBlockHeight } =
    await connection.getLatestBlockhash("confirmed");
  const tx = buildTx(payer, blockhash, batch);
  tx.sign([payer]);
  const sim = await connection.simulateTransaction(tx, { sigVerify: false });
  if (sim.value.err) {
    const logs = (sim.value.logs ?? []).slice(-8).join("\n    ");
    throw new Error(
      `Simulation failed: ${JSON.stringify(sim.value.err)}\n    ${logs}`
    );
  }
  if (!send) return `simulated ok, ${sim.value.unitsConsumed} CU`;
  const signature = await connection.sendTransaction(tx);
  const confirmation = await connection.confirmTransaction(
    { signature, blockhash, lastValidBlockHeight },
    "confirmed"
  );
  if (confirmation.value.err) {
    throw new Error(
      `Transaction ${signature} failed: ${JSON.stringify(
        confirmation.value.err
      )}`
    );
  }
  return `sent ${signature}`;
};

const main = async () => {
  const args = parseArgs(process.argv.slice(2));
  const connection = new Connection(args.rpc, "confirmed");
  const coder = new BorshAccountsCoder(
    JSON.parse(fs.readFileSync(args.idl, "utf8")) as Idl
  );
  const payer = loadKeypair(args.payer);

  const { feeState, wallet } = await readGlobalFeeWallet(
    connection,
    coder,
    args.program
  );
  const { total, orphans } = await findOrphans(connection, coder, args.program);
  const lamports = orphans.reduce((sum, o) => sum + o.lamports, 0);
  console.log(`program:            ${args.program.toBase58()}`);
  console.log(`global fee wallet:  ${wallet.toBase58()}`);
  console.log(`records:            ${total}`);
  console.log(`orphaned:           ${orphans.length} (${lamports / 1e9} SOL)`);
  const reasons = new Map<string, number>();
  for (const o of orphans)
    reasons.set(o.reason, (reasons.get(o.reason) ?? 0) + 1);
  for (const [reason, count] of reasons) console.log(`  ${reason}: ${count}`);
  if (args.out) {
    fs.writeFileSync(args.out, JSON.stringify(orphans, null, 1));
    console.log(`orphan list written to ${args.out}`);
  }
  if (orphans.length === 0) return;

  const ixs = orphans.map((o) =>
    closeOrphanIx(args.program, o, feeState, wallet)
  );
  const batches = packBatches(payer, ixs);
  console.log(
    `${args.send ? "sending" : "simulating"} ${batches.length} transactions`
  );
  for (const [i, batch] of batches.entries()) {
    const result = await runBatch(connection, payer, batch, args.send);
    console.log(
      `  tx ${i + 1}/${batches.length} (${batch.length} records): ${result}`
    );
  }

  if (args.send) {
    const after = await findOrphans(connection, coder, args.program);
    console.log(`orphaned after: ${after.orphans.length}`);
  }
};

main().catch((err) => {
  console.error(err instanceof Error ? err.message : err);
  process.exit(1);
});
