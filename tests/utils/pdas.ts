import { BN } from "@coral-xyz/anchor";
import { PublicKey } from "@solana/web3.js";
import { createHash } from "crypto";
import { KLEND_PROGRAM_ID, SINGLE_POOL_PROGRAM_ID } from "./types";

export const deriveLiquidityVaultAuthority = (
  programId: PublicKey,
  bank: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("liquidity_vault_auth", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveLiquidityVault = (programId: PublicKey, bank: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("liquidity_vault", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveJuplendFTokenVault = (
  programId: PublicKey,
  bank: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("f_token_vault", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveInsuranceVaultAuthority = (
  programId: PublicKey,
  bank: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("insurance_vault_auth", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveInsuranceVault = (programId: PublicKey, bank: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("insurance_vault", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveFeeVaultAuthority = (
  programId: PublicKey,
  bank: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("fee_vault_auth", "utf-8"), bank.toBuffer()],
    programId,
  );
};

export const deriveFeeVault = (programId: PublicKey, bank: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("fee_vault", "utf-8"), bank.toBuffer()],
    programId,
  );
};

/**
 * PDA for an order account.
 * Seeds: ["order", marginfi_account, sha256(concat(bank_pubkeys))]
 */
export const deriveOrderPda = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
  bankKeys: PublicKey[],
): [PublicKey, number] => {
  const sorted = [...bankKeys].sort((a, b) => {
    const A = a.toBuffer();
    const B = b.toBuffer();
    for (let i = 0; i < 32; i++) {
      if (A[i] !== B[i]) return A[i] - B[i];
    }
    return 0;
  });

  const hasher = createHash("sha256");
  sorted.forEach((k) => hasher.update(k.toBuffer()));
  const hash = hasher.digest(); // 32 bytes

  return PublicKey.findProgramAddressSync(
    [Buffer.from("order", "utf-8"), marginfiAccount.toBuffer(), hash],
    programId,
  );
};

/**
 * PDA for an execute-order record account.
 * Seeds: ["execute_order", order_pubkey]
 */
export const deriveExecuteOrderPda = (
  programId: PublicKey,
  order: PublicKey,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("execute_order", "utf-8"), order.toBuffer()],
    programId,
  );
};

export const deriveBankWithSeed = (
  programId: PublicKey,
  group: PublicKey,
  bankMint: PublicKey,
  seed: BN,
) => {
  return PublicKey.findProgramAddressSync(
    [group.toBuffer(), bankMint.toBuffer(), seed.toArrayLike(Buffer, "le", 8)],
    programId,
  );
};

/**
 * Derive the canonical bank PDA and its metadata PDA from the seeded bank inputs.
 */
export const deriveBankAndMetadataWithSeed = (
  programId: PublicKey,
  group: PublicKey,
  bankMint: PublicKey,
  seed: BN,
) => {
  const [bank, bankBump] = deriveBankWithSeed(programId, group, bankMint, seed);
  const [metadata, metadataBump] = deriveBankMetadata(programId, bank);

  return { bank, bankBump, metadata, metadataBump };
};

// ************* Below this line, not yet included in package ****************

export const deriveGlobalFeeState = (programId: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("feestate", "utf-8")],
    programId,
  );
};

export const deriveStakedSettings = (
  programId: PublicKey,
  group: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("staked_settings", "utf-8"), group.toBuffer()],
    programId,
  );
};

export const deriveSameAssetEmodeRegistry = (
  programId: PublicKey,
  group: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("same_asset_emode_registry", "utf-8"), group.toBuffer()],
    programId,
  );
};

export const deriveLiquidationRecord = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("liq_record", "utf-8"), marginfiAccount.toBuffer()],
    programId,
  );
};

export const deriveMarginfiAccountPda = (
  programId: PublicKey,
  group: PublicKey,
  authority: PublicKey,
  accountIndex: number,
  thirdPartyId?: number,
) => {
  const accountIndexBuffer = Buffer.allocUnsafe(2);
  accountIndexBuffer.writeUInt16LE(accountIndex, 0);

  const thirdPartyIdBuffer = Buffer.allocUnsafe(2);
  thirdPartyIdBuffer.writeUInt16LE(thirdPartyId || 0, 0);

  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("marginfi_account", "utf-8"),
      group.toBuffer(),
      authority.toBuffer(),
      accountIndexBuffer,
      thirdPartyIdBuffer,
    ],
    programId,
  );
};

export const deriveBankMetadata = (programId: PublicKey, bank: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("metadata", "utf-8"), bank.toBuffer()],
    programId,
  );
};

// ************* Kamino Related ****************

export const SEED_LENDING_MARKET_AUTH = "lma";
export const SEED_RESERVE_LIQ_SUPPLY = "reserve_liq_supply";
export const SEED_FEE_RECEIVER = "fee_receiver";
export const SEED_RESERVE_COLL_MINT = "reserve_coll_mint";
export const SEED_RESERVE_COLL_SUPPLY = "reserve_coll_supply";
export const SEED_BASE_REFERRER_TOKEN_STATE = "referrer_acc";
export const SEED_BASE_USER_METADATA = "user_meta";
export const SEED_BASE_REFERRER_STATE = "ref_state";
export const SEED_BASE_SHORT_URL = "short_url";
export const SEED_USER_STATE = "user";
export const SEED_AUTHORITY = "authority";
export const SEED_GLOBAL_CONFIG_STATE = "global_config";

export function deriveLendingMarketAuthority(
  programId: PublicKey,
  lendingMarket: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_LENDING_MARKET_AUTH), lendingMarket.toBuffer()],
    programId,
  );
}

export function deriveFeeReceiver(
  programId: PublicKey,
  reserve: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_FEE_RECEIVER), reserve.toBuffer()],
    programId,
  );
}

export function deriveReserveLiquiditySupply(
  programId: PublicKey,
  reserve: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_RESERVE_LIQ_SUPPLY), reserve.toBuffer()],
    programId,
  );
}

export function deriveReserveCollateralMint(
  programId: PublicKey,
  reserve: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_RESERVE_COLL_MINT), reserve.toBuffer()],
    programId,
  );
}

export function deriveReserveCollateralSupply(
  programId: PublicKey,
  reserve: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_RESERVE_COLL_SUPPLY), reserve.toBuffer()],
    programId,
  );
}

export function deriveReferrerTokenState(
  programId: PublicKey,
  referrer: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_BASE_REFERRER_TOKEN_STATE), referrer.toBuffer()],
    programId,
  );
}

export function deriveUserMetadata(
  programId: PublicKey,
  user: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_BASE_USER_METADATA), user.toBuffer()],
    programId,
  );
}

export function deriveReferrerState(
  programId: PublicKey,
  user: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_BASE_REFERRER_STATE), user.toBuffer()],
    programId,
  );
}

export function deriveShortUrl(
  programId: PublicKey,
  identifier: Buffer,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_BASE_SHORT_URL), identifier],
    programId,
  );
}

export function deriveGlobalConfig(programId: PublicKey): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_GLOBAL_CONFIG_STATE)],
    programId,
  );
}

/**
 * Typically the obligation for each bank will have tag and id = 0
 * @param ownerPublicKey
 * @param marketPublicKey
 * @param programId - Default KLEND_PROGRAM_ID
 * @param seed1AccountKey - Default PublicKey.default
 * @param seed2AccountKey - Default PublicKey.default
 * @param tag - Default 0
 * @param id - Default 0
 * @returns
 */
export const deriveBaseObligation = (
  ownerPublicKey: PublicKey,
  marketPublicKey: PublicKey,
  programId: PublicKey = KLEND_PROGRAM_ID,
  seed1AccountKey: PublicKey = PublicKey.default,
  seed2AccountKey: PublicKey = PublicKey.default,
  tag: number = 0,
  id: number = 0,
) => {
  return deriveObligation(
    programId,
    tag,
    id,
    ownerPublicKey,
    marketPublicKey,
    seed1AccountKey,
    seed2AccountKey,
  );
};

export const deriveObligation = (
  programId: PublicKey,
  tag: number,
  id: number,
  ownerPublicKey: PublicKey,
  marketPublicKey: PublicKey,
  seed1AccountKey: PublicKey,
  seed2AccountKey: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from([tag]),
      Buffer.from([id]),
      ownerPublicKey.toBuffer(),
      marketPublicKey.toBuffer(),
      seed1AccountKey.toBuffer(),
      seed2AccountKey.toBuffer(),
    ],
    programId,
  );
};

/**
 * Somewhat contrary to the name, this is the rewards state of the farms program for an obligation
 * (like one owned by a bank), and has nothing to do with "users" in a margin context.
 * @param programId
 * @param farmState
 * @param obligation
 * @returns
 */
export function deriveUserState(
  programId: PublicKey,
  farmState: PublicKey,
  obligation: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_USER_STATE), farmState.toBuffer(), obligation.toBuffer()],
    programId,
  );
}

export function deriveFarmsVaultAuthority(
  programId: PublicKey,
  farmState: PublicKey,
): [PublicKey, number] {
  return PublicKey.findProgramAddressSync(
    [Buffer.from(SEED_AUTHORITY), farmState.toBuffer()],
    programId,
  );
}

// ************* Drift Related ****************

export const deriveDriftStatePDA = (
  programId: PublicKey,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("drift_state")],
    programId,
  );
};

export const deriveDriftSignerPDA = (
  programId: PublicKey,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("drift_signer")],
    programId,
  );
};

export const deriveSpotMarketPDA = (
  programId: PublicKey,
  marketIndex: number,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("spot_market"),
      new BN(marketIndex).toArrayLike(Buffer, "le", 2),
    ],
    programId,
  );
};

export const deriveSpotMarketVaultPDA = (
  programId: PublicKey,
  marketIndex: number,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("spot_market_vault"),
      new BN(marketIndex).toArrayLike(Buffer, "le", 2),
    ],
    programId,
  );
};

export const deriveInsuranceFundVaultPDA = (
  programId: PublicKey,
  marketIndex: number,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("insurance_fund_vault"),
      new BN(marketIndex).toArrayLike(Buffer, "le", 2),
    ],
    programId,
  );
};

export const deriveUserPDA = (
  programId: PublicKey,
  authority: PublicKey,
  subAccountId: number,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("user"),
      authority.toBuffer(),
      new BN(subAccountId).toArrayLike(Buffer, "le", 2),
    ],
    programId,
  );
};

export const deriveUserStatsPDA = (
  programId: PublicKey,
  authority: PublicKey,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("user_stats"), authority.toBuffer()],
    programId,
  );
};

export const deriveSolendObligation = (
  programId: PublicKey,
  bank: PublicKey,
): [PublicKey, number] => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("solend_obligation"), bank.toBuffer()],
    programId,
  );
};

// *************** Below this line, spl-single-token **************

/**
 * SVSP stake pool that stores MEV rewards teporarily before they are merged into the main pool
 * @param stakePool
 * @returns
 */
export const deriveOnRampPool = (stakePool: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("onramp"), stakePool.toBuffer()],
    SINGLE_POOL_PROGRAM_ID,
  );
};

/**
 * Copy of SVSP `findPoolStakeAddress`
 * @param stakePool
 * @returns
 */
export const deriveStakePool = (stakePool: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("stake"), stakePool.toBuffer()],
    SINGLE_POOL_PROGRAM_ID,
  );
};

/**
 * Copy of SVSP `findPoolStakeAuthorityAddress`
 * @param stakePool
 * @returns
 */
export const deriveStakeAuthority = (stakePool: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("stake_authority"), stakePool.toBuffer()],
    SINGLE_POOL_PROGRAM_ID,
  );
};

/**
 * Copy of SVSP `findPoolAddress`
 * @param stakePool
 * @returns
 */
export const deriveSVSPpool = (voteAccount: PublicKey) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("pool"), voteAccount.toBuffer()],
    SINGLE_POOL_PROGRAM_ID,
  );
};

export const deriveBorrowOrderPda = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
  bank: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("borrow_order", "utf-8"),
      marginfiAccount.toBuffer(),
      bank.toBuffer(),
    ],
    programId,
  );
};

export const deriveBorrowOrderRecordPda = (
  programId: PublicKey,
  order: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("borrow_order_record", "utf-8"), order.toBuffer()],
    programId,
  );
};

export const deriveRebalanceOrder = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
  mint: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("rebalance_order", "utf-8"),
      marginfiAccount.toBuffer(),
      mint.toBuffer(),
    ],
    programId,
  );
};

/** The record of the account's rebalance execution number `seq`. */
export const deriveRebalanceRecord = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
  seq: bigint,
) => {
  const seqBytes = Buffer.alloc(8);
  seqBytes.writeBigUInt64LE(seq);
  return PublicKey.findProgramAddressSync(
    [
      Buffer.from("rebalance_record", "utf-8"),
      marginfiAccount.toBuffer(),
      seqBytes,
    ],
    programId,
  );
};

export const deriveRebalanceFeePool = (
  programId: PublicKey,
  marginfiAccount: PublicKey,
) => {
  return PublicKey.findProgramAddressSync(
    [Buffer.from("rebalance_fee_pool", "utf-8"), marginfiAccount.toBuffer()],
    programId,
  );
};
