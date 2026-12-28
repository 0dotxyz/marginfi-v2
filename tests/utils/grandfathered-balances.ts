import { PublicKey } from "@solana/web3.js";
import { ProgramTestContext } from "./litesvm";

// These stress suites deliberately measure account shapes that can no longer be opened.
// Park real deposited balances between deposits, then restore them with legacy cost flags.
// MarginfiAccount: discriminator + group + authority, followed by 16 104-byte balances.
const BALANCES_OFFSET = 8 + 32 + 32;
const BALANCE_SIZE = 104;
const BALANCE_COUNT = 16;
const COST_FLAGS = 0x1e;
const FLAGS_OFFSET = 96;

export class GrandfatheredBalances {
  private balances: Buffer[] = [];

  constructor(private context: ProgramTestContext, private account: PublicKey) {}

  async park(bank: PublicKey): Promise<void> {
    const account = await this.context.banksClient.getAccount(this.account);
    if (!account) throw new Error("marginfi account missing");
    const data = Buffer.from(account.data);
    for (let i = 0; i < BALANCE_COUNT; i++) {
      const start = BALANCES_OFFSET + i * BALANCE_SIZE;
      const row = data.subarray(start, start + BALANCE_SIZE);
      if (row[0] && row.subarray(1, 33).equals(bank.toBuffer())) {
        const balance = Buffer.from(row);
        balance[FLAGS_OFFSET] &= ~COST_FLAGS;
        this.balances.push(balance);
        row.fill(0);
        this.context.setAccount(this.account, { ...account, data });
        return;
      }
    }
    throw new Error(`active balance missing for ${bank.toBase58()}`);
  }

  async restore(): Promise<void> {
    const account = await this.context.banksClient.getAccount(this.account);
    if (!account) throw new Error("marginfi account missing");
    const data = Buffer.from(account.data);
    const balances = [...this.balances];
    for (let i = 0; i < BALANCE_COUNT; i++) {
      const start = BALANCES_OFFSET + i * BALANCE_SIZE;
      const row = data.subarray(start, start + BALANCE_SIZE);
      if (row[0]) balances.push(Buffer.from(row));
      row.fill(0);
    }
    if (balances.length > BALANCE_COUNT) throw new Error("too many balances");
    balances.sort((a, b) => Buffer.compare(b.subarray(1, 33), a.subarray(1, 33)));
    balances.forEach((balance, i) => balance.copy(data, BALANCES_OFFSET + i * BALANCE_SIZE));
    this.context.setAccount(this.account, { ...account, data });
    this.balances = [];
  }
}
