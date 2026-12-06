import { PublicKey, Transaction } from "@solana/web3.js";
import { bankrunProgram, groupAdmin, marginfiGroup } from "../rootHooks";
import {
  groupConfigure,
  lendingPoolSetEmissionsTargetFunder,
} from "./group-instructions";

/**
 * Name `funder` the emissions target funder of `bank`. The group admin takes the group's
 * emissions admin role for the transaction and hands it back, so the group is left as it was.
 */
export const nameEmissionsTargetFunder = async (
  bank: PublicKey,
  funder: PublicKey
) => {
  const group = await bankrunProgram.account.marginfiGroup.fetch(
    marginfiGroup.publicKey
  );
  const setEmissionsAdmin = (newEmissionsAdmin: PublicKey) =>
    groupConfigure(groupAdmin.mrgnProgram, {
      newEmissionsAdmin,
      marginfiGroup: marginfiGroup.publicKey,
    });

  await groupAdmin.mrgnProgram.provider.sendAndConfirm(
    new Transaction().add(
      await setEmissionsAdmin(groupAdmin.wallet.publicKey),
      await lendingPoolSetEmissionsTargetFunder(groupAdmin.mrgnProgram, {
        bank,
        funder,
      }),
      await setEmissionsAdmin(group.delegateEmissionsAdmin)
    )
  );
};
