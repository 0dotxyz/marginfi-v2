#!/usr/bin/env python3
"""
Generate the SDK instruction builders in `type-crate/src/ix_builders`.

The builders come from `target/idl/marginfi.json`, which `anchor build -p marginfi` refreshes.
"""

from __future__ import annotations

import json
import re
import subprocess
import textwrap
from pathlib import Path
from typing import Any


IDL_PATH = Path("target/idl/marginfi.json")
BUILDERS_DIR = Path("type-crate/src/ix_builders")
CONSTANTS_PATH = Path("type-crate/src/constants.rs")
PROGRAM_LIB_PATH = Path("programs/marginfi/src/lib.rs")
INSTRUCTIONS_DIR = Path("programs/marginfi/src/instructions")

VENUES = ("drift", "juplend", "kamino", "solend")
DISCRIMINATOR_SUBMODULES = ("native", "integration")
MAX_LINE_WIDTH = 100

# The IDL has no remaining-account layouts; these notes hold them per instruction.
HEALTH_NOTE = (
    "Remaining accounts: each active bank followed by its oracle and integration accounts, "
    "for the health check."
)
T22_TRANSFER_NOTE = (
    "Remaining accounts for Token-2022: the bank mint, then the transfer-hook accounts if the "
    "mint has a hook."
)
NEW_SETUP_NOTE = (
    "Remaining accounts: the oracle and integration accounts of the new setup, in the order a "
    "health check takes them."
)
REBALANCE_BLOCKS = (
    "the participating bank blocks recorded by `marginfi_account_start_rebalance`, in the same "
    "order (excluding banks whose venues were in emergency at start)"
)
REMAINING_NOTES = {
    "marginfi_account_backfill_position_costs": (
        "Remaining accounts: one bank per active balance, in balance order."
    ),
    "admin_close_bankrupt_account": (
        "Remaining accounts: one writable bank per active balance, in balance order; then for "
        "each isolated deposit to seize, in balance order, the writable liquidity vault, vault "
        "authority, writable global fee wallet ATA, token program, and mint for Token-2022."
    ),
    "lending_account_borrow": (
        "Remaining accounts: the bank mint for Token-2022, then each active bank and its oracle "
        "accounts. Group rate limits can require the borrowed bank oracle group."
    ),
    "lending_account_withdraw": (
        "Remaining accounts: the bank mint for Token-2022, then each active bank and its oracle "
        "accounts. Group rate limits can require the withdrawn bank oracle group."
    ),
    "lending_account_pulse_health": (
        "Remaining accounts: each active bank followed by its oracle and integration accounts, "
        "for the health checks."
    ),
    "lending_account_liquidate": (
        "Remaining accounts: the liability mint for Token-2022, the asset bank's oracle and "
        "integration accounts, the liability bank's, any transfer-hook accounts, the "
        "liquidator's health accounts, then the liquidatee's."
    ),
    "monitor_archive_upsert_batch": (
        "Remaining accounts: one mint account per update, in the order of the updates."
    ),
    **dict.fromkeys(
        [
            "lending_account_end_flashloan",
            "start_liquidation",
            "end_liquidation",
            "start_deleverage",
            "end_deleverage",
            "marginfi_account_start_execute_order",
            "marginfi_account_end_execute_order",
            "kamino_withdraw",
            "drift_withdraw",
            "solend_withdraw",
            "juplend_withdraw",
            "marginfi_account_tag_liq_record",
        ],
        HEALTH_NOTE,
    ),
    **dict.fromkeys(
        [
            "lending_account_deposit",
            "lending_account_repay",
            "lending_pool_collect_bank_fees",
            "lending_pool_withdraw_fees",
            "lending_pool_withdraw_fees_permissionless",
            "lending_pool_withdraw_insurance",
            "super_admin_deposit",
            "super_admin_withdraw",
            "lending_pool_collect_bank_premium_fees",
        ],
        T22_TRANSFER_NOTE,
    ),
    **dict.fromkeys(
        ["lending_pool_configure_bank_oracle", "lending_pool_set_oracle_price"],
        NEW_SETUP_NOTE,
    ),
    "lending_pool_handle_bankruptcy": (
        "Remaining accounts: the bank mint for Token-2022, then each active bank of the bankrupt "
        "account followed by its oracle and integration accounts."
    ),
    "lending_pool_add_bank_drift": "Remaining accounts: the oracle, then the spot market.",
    "lending_pool_add_bank_solend": "Remaining accounts: the oracle, then the reserve.",
    "lending_pool_pulse_bank_price_cache": (
        "Remaining accounts: the bank's oracle and integration accounts from "
        "`pdas::bank_observation_keys`, without the bank itself."
    ),
    "propagate_staked_settings": (
        "When the settings change the oracle, the new oracle is the only remaining account."
    ),
    "lending_pool_add_bank_permissionless": (
        "Remaining accounts: the oracle, the LST mint, the SOL pool, then the on-ramp."
    ),
    "marginfi_account_start_rebalance": (
        "Remaining accounts: one block per bank in the order's allowlist. `moves` index the "
        "ordered blocks after excluding banks whose venues are in emergency. Each block is "
        "the bank, then JupLend's `TokenReserve` for JupLend "
        "banks, then the venue's reward accounts, then the bank's oracle and integration accounts."
    ),
    "marginfi_account_end_rebalance": (
        f"Remaining accounts: {REBALANCE_BLOCKS}, then each active bank followed by its oracle "
        "and integration accounts, for the health check."
    ),
    "marginfi_account_settle_rebalance_tip": (
        f"Remaining accounts: {REBALANCE_BLOCKS}, without the reward accounts."
    ),
    "drift_harvest_reward": (
        "Remaining accounts are forwarded to Drift's withdraw: oracle accounts, then the spot "
        "markets (writable), then the reward mint for Token-2022."
    ),
}

MODULE_HEADER = [
    "//! Anchor-independent marginfi instruction builders.",
    "//!",
    "//! Builders serialize fixed accounts and arguments for the current program interface.",
    "//! Remaining accounts depend on the instruction and its oracle or integration setup, and",
    "//! are not included.",
    "",
]


def existing_builder_modules() -> dict[str, str]:
    """Maps each builder already generated to its module, so a builder keeps its file."""
    modules = {}
    for path in BUILDERS_DIR.glob("*.rs"):
        if path.name == "mod.rs":
            continue
        for name in re.findall(r"^pub fn (\w+)\(", path.read_text(), re.M):
            if not name.endswith("_with_program_id"):
                modules[name] = path.stem
    return modules


def builder_module(name: str, existing_modules: dict[str, str]) -> str:
    if name in existing_modules:
        return existing_modules[name]
    if "rebalance" in name:
        return "rebalance"
    if name.startswith("monitor_archive"):
        return "archive"
    for venue in VENUES:
        is_venue_instruction = name.startswith((f"{venue}_", f"propagate_{venue}"))
        is_venue_bank_instruction = name in (
            f"lending_pool_add_bank_{venue}",
            f"close_bank_{venue}",
        )
        if is_venue_instruction or is_venue_bank_instruction:
            return venue
    if name.startswith("marginfi_account_"):
        return "account"
    if name.startswith(("marginfi_group_", "lending_pool_")) or name == "close_bank":
        return "pool"
    return "admin"


def discriminator_submodule(module: str) -> str:
    """Builders in a venue module read `ix_discriminators::integration`, the rest `::native`."""
    return "integration" if module in VENUES else "native"


def load_discriminator_constants() -> dict[tuple[int, ...], tuple[str, str]]:
    """Maps discriminator bytes to the `(submodule, constant name)` that holds them."""
    constants = CONSTANTS_PATH.read_text()
    discriminators_source = constants[constants.index("pub mod ix_discriminators {") :]
    by_bytes = {}
    for submodule in DISCRIMINATOR_SUBMODULES:
        body = discriminators_source[discriminators_source.index(f"pub mod {submodule} {{") :]
        body = body[: body.index("\n    }\n")]
        for name, values in re.findall(r"pub const (\w+): \[u8; 8\] =\s*\[([^\]]*)\]", body):
            by_bytes[tuple(map(int, values.split(",")))] = (submodule, name)
    return by_bytes


def check_discriminator_constants(
    instructions: list[dict[str, Any]],
    modules: dict[str, str],
    constants: dict[tuple[int, ...], tuple[str, str]],
) -> None:
    missing = [ix for ix in instructions if tuple(ix["discriminator"]) not in constants]
    if missing:
        lines = [
            f"    {discriminator_submodule(modules[ix['name']])}: "
            f"pub const {ix['name'].upper()}: [u8; 8] = {ix['discriminator']};"
            for ix in missing
        ]
        raise SystemExit(
            "ix_discriminators in type-crate/src/constants.rs has no constant for:\n"
            + "\n".join(lines)
        )

    misplaced = []
    for ix in instructions:
        submodule = constants[tuple(ix["discriminator"])][0]
        module = modules[ix["name"]]
        if submodule != discriminator_submodule(module):
            misplaced.append(f"{ix['name']} (in {submodule}, builder in {module})")
    if misplaced:
        raise SystemExit(
            "ix_discriminators has these in the wrong submodule: " + ", ".join(misplaced)
        )


def load_handler_sources() -> dict[str, str]:
    """Maps each `pub fn` under the program's instructions to its source, signature included."""
    handlers: dict[str, str] = {}
    for path in INSTRUCTIONS_DIR.rglob("*.rs"):
        source = path.read_text()
        for match in re.finditer(r"pub fn (\w+)\b[^{;]*\{", source):
            depth = 1
            end = match.end()
            while depth and end < len(source):
                depth += {"{": 1, "}": -1}.get(source[end], 0)
                end += 1
            name = match.group(1)
            handlers[name] = handlers.get(name, "") + source[match.start() : end]
    return handlers


def reads_remaining_accounts(name: str, program_lib: str, handlers: dict[str, str]) -> bool:
    """True if a handler the instruction's entrypoint calls with `ctx` reads remaining accounts."""
    entrypoint = program_lib[re.search(rf"pub fn {name}\b", program_lib).start() :]
    entrypoint = entrypoint[: entrypoint.find("pub fn ", 7)]
    called = re.findall(r"(\w+)\(\s*ctx\b", entrypoint)
    return any(
        re.search(r"\bremaining_accounts\b", handlers.get(handler, "")) for handler in called
    )


def check_remaining_notes(instructions: list[dict[str, Any]]) -> None:
    program_lib = PROGRAM_LIB_PATH.read_text()
    handlers = load_handler_sources()
    undocumented = [
        ix["name"]
        for ix in instructions
        if reads_remaining_accounts(ix["name"], program_lib, handlers)
        and ix["name"] not in REMAINING_NOTES
        and "remaining" not in " ".join(ix.get("docs", [])).lower()
    ]
    if undocumented:
        raise SystemExit(
            "REMAINING_NOTES has no entry for these instructions, whose handlers read remaining "
            "accounts: " + ", ".join(undocumented)
        )


def flatten_accounts(accounts: list[dict[str, Any]]) -> list[dict[str, Any]]:
    """Expands each nested accounts struct into its accounts, in program order."""
    flat = []
    for account in accounts:
        if "accounts" in account:
            flat += flatten_accounts(account["accounts"])
        else:
            flat.append(account)
    return flat


def pascal_case(name: str) -> str:
    return "".join(word.capitalize() for word in name.split("_"))


def rust_type(idl_type: Any) -> str:
    if isinstance(idl_type, str):
        return {"pubkey": "Pubkey", "bytes": "Vec<u8>"}.get(idl_type, idl_type)
    if "option" in idl_type:
        return f"Option<{rust_type(idl_type['option'])}>"
    if "vec" in idl_type:
        return f"Vec<{rust_type(idl_type['vec'])}>"
    if "array" in idl_type:
        element, length = idl_type["array"]
        return f"[{rust_type(element)}; {length}]"
    if "defined" in idl_type:
        return idl_type["defined"]["name"]
    raise ValueError(idl_type)


def defined_type_names(instructions: list[dict[str, Any]]) -> list[str]:
    """Names of the type-crate types the instructions' arguments use, nested ones included."""
    arg_types = str([arg["type"] for ix in instructions for arg in ix["args"]])
    return sorted(set(re.findall(r"'name': '([A-Za-z][A-Za-z0-9_]*)'", arg_types)))


def doc_lines(text: str) -> list[str]:
    return [f"/// {line}" for line in textwrap.wrap(text, MAX_LINE_WIDTH - len("/// "))]


def account_meta(account: dict[str, Any]) -> str:
    key = f"self.{account['name']}"
    constructor = "new" if account.get("writable", False) else "new_readonly"
    signer = str(account.get("signer", False)).lower()
    if account.get("optional", False):
        return (
            f"            match {key} {{ Some(key) => AccountMeta::{constructor}(key, {signer}), "
            "None => AccountMeta::new_readonly(program_id, false) },"
        )
    return f"            AccountMeta::{constructor}({key}, {signer}),"


def render_instruction(ix: dict[str, Any], constant: tuple[str, str]) -> list[str]:
    name = ix["name"]
    struct_name = pascal_case(name)
    accounts = flatten_accounts(ix["accounts"])
    args = ix["args"]
    has_optional_account = any(account.get("optional") for account in accounts)
    program_id_param = "program_id" if has_optional_account else "_program_id"
    arg_params = [f"    {arg['name']}: {rust_type(arg['type'])}," for arg in args]
    arg_names = "".join(f", {arg['name']}" for arg in args)

    lines = [
        f"/// Fixed accounts for [`{name}`].",
        "#[derive(Clone, Debug, PartialEq, Eq)]",
        f"pub struct {struct_name} {{",
    ]
    for account in accounts:
        lines += [f"    /// {line}" for line in account.get("docs", [])]
        field_type = "Option<Pubkey>" if account.get("optional") else "Pubkey"
        lines.append(f"    pub {account['name']}: {field_type},")
    lines += [
        "}",
        f"impl {struct_name} {{",
        "    pub const DISCRIMINATOR: [u8; 8] = ix_discriminators::{}::{};".format(*constant),
        "",
        "    /// Account metas for `program_id`. A missing optional account is passed as "
        "`program_id`.",
        f"    pub fn to_account_metas_with_program_id(&self, {program_id_param}: Pubkey) "
        "-> Vec<AccountMeta> {",
        "        vec![",
    ]
    lines += [account_meta(account) for account in accounts]
    lines += [
        "        ]",
        "    }",
        "}",
        f"impl ToAccountMetas for {struct_name} {{",
        "    fn to_account_metas(&self) -> Vec<AccountMeta> {",
        "        self.to_account_metas_with_program_id(crate::ID)",
        "    }",
        "}",
    ]
    lines += [f"/// {doc}" for doc in ix.get("docs", [])]
    if name in REMAINING_NOTES:
        lines += ["///", *doc_lines(REMAINING_NOTES[name])]
    lines += [
        "///",
        "/// The returned instruction does not include remaining accounts.",
        "#[allow(clippy::too_many_arguments)]",
        f"pub fn {name}(",
        f"    accounts: &{struct_name},",
        *arg_params,
        ") -> Instruction {",
        f"    {name}_with_program_id(crate::ID, accounts{arg_names})",
        "}",
        "",
        "/// Builds the instruction for a program ID chosen at runtime.",
        "#[allow(clippy::too_many_arguments)]",
        f"pub fn {name}_with_program_id(",
        "    program_id: Pubkey,",
        f"    accounts: &{struct_name},",
        *arg_params,
        ") -> Instruction {",
        f"    let {'mut ' if args else ''}data = {struct_name}::DISCRIMINATOR.to_vec();",
    ]
    lines += [
        f'    {arg["name"]}.serialize(&mut data).expect("serializing into Vec cannot fail");'
        for arg in args
    ]
    lines += [
        "    Instruction { program_id, accounts: "
        "accounts.to_account_metas_with_program_id(program_id), data }",
        "}",
        "",
    ]
    return lines


def render_module(
    instructions: list[dict[str, Any]],
    constants: dict[tuple[int, ...], tuple[str, str]],
) -> str:
    lines = [
        "//! Instruction builders generated from the marginfi IDL.",
        "#![allow(clippy::doc_lazy_continuation)]",
        "",
        "use super::ToAccountMetas;",
        "use crate::constants::ix_discriminators;",
    ]
    type_names = defined_type_names(instructions)
    if type_names:
        lines.append(f"use crate::types::{{{', '.join(type_names)}}};")
    if any(ix["args"] for ix in instructions):
        lines.append("use borsh::BorshSerialize;")
    lines += [
        "use solana_instruction::{AccountMeta, Instruction};",
        "use solana_pubkey::Pubkey;",
        "",
    ]
    for ix in instructions:
        lines += render_instruction(ix, constants[tuple(ix["discriminator"])])
    return "\n".join(lines)


def render_builders_root(module_names: list[str], instructions: list[dict[str, Any]]) -> str:
    lines = [
        *MODULE_HEADER,
        *[f"pub mod {module};" for module in module_names],
        "",
        "use solana_instruction::AccountMeta;",
        "",
        "/// Account metas in the order expected by the program.",
        "pub trait ToAccountMetas {",
        "    fn to_account_metas(&self) -> Vec<AccountMeta>;",
        "}",
        "",
        "/// Names of all generated instruction builders.",
        "pub const BUILDERS: &[&str] = &[",
        *[f'    "{ix["name"]}",' for ix in instructions],
        "];",
        "",
    ]
    return "\n".join(lines)


def main() -> None:
    instructions = json.loads(IDL_PATH.read_text())["instructions"]
    existing_modules = existing_builder_modules()
    modules = {ix["name"]: builder_module(ix["name"], existing_modules) for ix in instructions}
    constants = load_discriminator_constants()
    check_discriminator_constants(instructions, modules, constants)
    check_remaining_notes(instructions)

    by_module: dict[str, list[dict[str, Any]]] = {}
    for ix in instructions:
        by_module.setdefault(modules[ix["name"]], []).append(ix)
    for module, module_instructions in by_module.items():
        (BUILDERS_DIR / f"{module}.rs").write_text(render_module(module_instructions, constants))
    module_names = sorted(by_module)
    (BUILDERS_DIR / "mod.rs").write_text(render_builders_root(module_names, instructions))

    builder_files = sorted(str(path) for path in BUILDERS_DIR.glob("*.rs"))
    subprocess.run(["rustfmt", "--edition", "2021", *builder_files], check=True)
    print("Generated", len(instructions), "builders across", len(module_names), "modules")


if __name__ == "__main__":
    main()
