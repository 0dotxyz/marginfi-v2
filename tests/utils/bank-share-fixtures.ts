import { bigNumberToWrappedI80F48 } from "@mrgnlabs/mrgn-common";
import { PublicKey } from "@solana/web3.js";
import { ProgramTestContext } from "./litesvm";

// Bank offsets include the discriminator; the Rust layout test fixes the latter at Bank::V1_LEN.
const TOTAL_ASSET_SHARES_OFFSET = 272;
const DESTROYED_ASSET_SHARES_OFFSET = 8 + 1856;

/** Simulate a bank after bankrupt balances have been purged, without changing its vaults. */
export async function setBankAssetShares(
  context: ProgramTestContext,
  bank: PublicKey,
  total: number,
  destroyed: number,
): Promise<void> {
  const info = await context.banksClient.getAccount(bank);
  if (!info) throw new Error("Bank account not found");
  const data = Buffer.from(info.data);
  data.set(bigNumberToWrappedI80F48(total).value, TOTAL_ASSET_SHARES_OFFSET);
  data.set(bigNumberToWrappedI80F48(destroyed).value, DESTROYED_ASSET_SHARES_OFFSET);
  context.setAccount(bank, { ...info, data });
}
