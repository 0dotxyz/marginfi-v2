use {
    anchor_lang_idl_spec::{
        Idl, IdlArrayLen, IdlDefinedFields, IdlField, IdlInstruction, IdlInstructionAccountItem,
        IdlType, IdlTypeDef, IdlTypeDefTy,
    },
    anyhow::{anyhow, bail, Result},
    fixed::types::I80F48,
    marginfi::constants::{DFLOW_KEY, JUP_KEY, TITAN_KEY},
    solana_compute_budget_interface::ComputeBudgetInstruction,
    solana_sdk::{instruction::Instruction, pubkey::Pubkey},
    solana_system_interface::instruction::SystemInstruction,
    spl_associated_token_account::instruction::AssociatedTokenAccountInstruction,
    std::{collections::HashMap, str::FromStr},
};

/// marginfi's IDL, copied from `target/idl/marginfi.json` before each program pre-release.
const MARGINFI_IDL: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/assets/marginfi_idl.json"
));

/// Venue IDLs, matched to instructions by each IDL's `address` (the venue's mainnet program).
const VENUE_IDLS: [(&str, &str); 4] = [
    (
        "Kamino",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../idls-complete/kamino_lending.json"
        )),
    ),
    (
        "Kamino Farms",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../idls-complete/kamino_farms.json"
        )),
    ),
    (
        "Drift",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../idls-complete/drift.json"
        )),
    ),
    (
        "JupLend",
        include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../idls-complete/juplend_earn.json"
        )),
    ),
];

/// Programs the review names but cannot decode.
const NAMED_PROGRAMS: [(Pubkey, &str); 3] = [
    (JUP_KEY, "Jupiter"),
    (TITAN_KEY, "Titan"),
    (DFLOW_KEY, "DFlow"),
];

/// One instruction, decoded for the signing review.
pub struct DecodedInstruction {
    /// Program name, or its id when the program is unknown.
    pub program: String,
    /// Instruction name and arguments, or why they could not be decoded.
    pub call: Result<String>,
    /// Names of the instruction's accounts, in order. Accounts past the end have no name.
    pub account_names: Vec<String>,
}

struct IdlProgram {
    name: &'static str,
    instructions: Vec<IdlInstruction>,
    types: HashMap<String, IdlTypeDef>,
}

impl IdlProgram {
    fn new(name: &'static str, idl: Idl) -> Self {
        Self {
            name,
            instructions: idl.instructions,
            types: idl.types.into_iter().map(|t| (t.name.clone(), t)).collect(),
        }
    }

    fn decode(&self, ix: &Instruction) -> DecodedInstruction {
        let Some(idl_ix) = self
            .instructions
            .iter()
            .find(|idl_ix| ix.data.starts_with(&idl_ix.discriminator))
        else {
            return DecodedInstruction {
                program: self.name.to_string(),
                call: Err(anyhow!("unknown instruction")),
                account_names: vec![],
            };
        };

        let mut data = &ix.data[idl_ix.discriminator.len()..];
        let call = render_named_fields(&idl_ix.args, &mut data, &self.types).and_then(|args| {
            if !data.is_empty() {
                bail!("{} bytes left after the arguments", data.len());
            }
            Ok(format!("{}{args}", idl_ix.name))
        });
        let mut account_names = vec![];
        push_account_names(&idl_ix.accounts, "", &mut account_names);

        DecodedInstruction {
            program: self.name.to_string(),
            call,
            account_names,
        }
    }
}

/// Decodes instructions of marginfi, the venues and the built-in programs.
pub struct InstructionDecoder {
    idl_programs: HashMap<Pubkey, IdlProgram>,
}

impl InstructionDecoder {
    pub fn new(marginfi_program_id: Pubkey) -> Result<Self> {
        let mut idl_programs = HashMap::new();
        idl_programs.insert(
            marginfi_program_id,
            IdlProgram::new("marginfi", serde_json::from_str(MARGINFI_IDL)?),
        );
        for (name, json) in VENUE_IDLS {
            let idl: Idl = serde_json::from_str(json)?;
            idl_programs.insert(Pubkey::from_str(&idl.address)?, IdlProgram::new(name, idl));
        }
        Ok(Self { idl_programs })
    }

    pub fn decode(&self, ix: &Instruction) -> DecodedInstruction {
        if let Some(program) = self.idl_programs.get(&ix.program_id) {
            return program.decode(ix);
        }
        let (program, call) = match ix.program_id {
            solana_system_interface::program::ID => (
                "System",
                debug_text(bincode::deserialize::<SystemInstruction>(&ix.data)),
            ),
            solana_compute_budget_interface::ID => (
                "Compute Budget",
                debug_text(decode_compute_budget(&ix.data)),
            ),
            spl_token::ID => (
                "SPL Token",
                debug_text(spl_token::instruction::TokenInstruction::unpack(&ix.data)),
            ),
            anchor_spl::token_2022::ID => (
                "Token-2022",
                debug_text(
                    anchor_spl::token_2022::spl_token_2022::instruction::TokenInstruction::unpack(
                        &ix.data,
                    ),
                ),
            ),
            spl_associated_token_account::ID => (
                "Associated Token",
                debug_text(decode_associated_token(&ix.data)),
            ),
            _ => {
                let program = NAMED_PROGRAMS
                    .iter()
                    .find(|(id, _)| *id == ix.program_id)
                    .map(|(_, name)| name.to_string())
                    .unwrap_or_else(|| ix.program_id.to_string());
                return DecodedInstruction {
                    program,
                    call: Err(anyhow!("no decoder for this program")),
                    account_names: vec![],
                };
            }
        };
        DecodedInstruction {
            program: program.to_string(),
            call,
            account_names: vec![],
        }
    }
}

fn debug_text<T: std::fmt::Debug, E: Into<anyhow::Error>>(
    decoded: std::result::Result<T, E>,
) -> Result<String> {
    decoded.map(|ix| format!("{ix:?}")).map_err(Into::into)
}

fn decode_compute_budget(data: &[u8]) -> Result<ComputeBudgetInstruction> {
    let mut rest = data;
    let tag = take(&mut rest, 1)?[0];
    let ix = match tag {
        1 => ComputeBudgetInstruction::RequestHeapFrame(u32::from_le_bytes(take_array(&mut rest)?)),
        2 => ComputeBudgetInstruction::SetComputeUnitLimit(u32::from_le_bytes(take_array(
            &mut rest,
        )?)),
        3 => ComputeBudgetInstruction::SetComputeUnitPrice(u64::from_le_bytes(take_array(
            &mut rest,
        )?)),
        4 => ComputeBudgetInstruction::SetLoadedAccountsDataSizeLimit(u32::from_le_bytes(
            take_array(&mut rest)?,
        )),
        _ => bail!("unknown compute budget instruction {tag}"),
    };
    Ok(ix)
}

fn decode_associated_token(data: &[u8]) -> Result<AssociatedTokenAccountInstruction> {
    match data.first() {
        None | Some(0) => Ok(AssociatedTokenAccountInstruction::Create),
        Some(1) => Ok(AssociatedTokenAccountInstruction::CreateIdempotent),
        Some(2) => Ok(AssociatedTokenAccountInstruction::RecoverNested),
        Some(tag) => bail!("unknown associated token instruction {tag}"),
    }
}

fn push_account_names(items: &[IdlInstructionAccountItem], prefix: &str, out: &mut Vec<String>) {
    for item in items {
        match item {
            IdlInstructionAccountItem::Single(account) => {
                out.push(format!("{prefix}{}", account.name))
            }
            IdlInstructionAccountItem::Composite(group) => {
                push_account_names(&group.accounts, &format!("{prefix}{}.", group.name), out)
            }
        }
    }
}

fn take<'a>(data: &mut &'a [u8], len: usize) -> Result<&'a [u8]> {
    if data.len() < len {
        bail!("instruction data ends early");
    }
    let (head, tail) = data.split_at(len);
    *data = tail;
    Ok(head)
}

fn take_array<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    Ok(take(data, N)?.try_into()?)
}

/// Reads a Borsh length prefix, and rejects a length longer than the bytes left before any
/// element is read.
fn take_len(data: &mut &[u8]) -> Result<usize> {
    let len = u32::from_le_bytes(take_array(data)?) as usize;
    if len > data.len() {
        bail!("length {len} is longer than the data left");
    }
    Ok(len)
}

/// Renders `{ name: value, .. }`, or nothing when there are no fields.
fn render_named_fields(
    fields: &[IdlField],
    data: &mut &[u8],
    types: &HashMap<String, IdlTypeDef>,
) -> Result<String> {
    if fields.is_empty() {
        return Ok(String::new());
    }
    let values = fields
        .iter()
        .map(|field| {
            Ok(format!(
                "{}: {}",
                field.name,
                render(&field.ty, data, types)?
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(" {{ {} }}", values.join(", ")))
}

fn render_defined_fields(
    fields: Option<&IdlDefinedFields>,
    data: &mut &[u8],
    types: &HashMap<String, IdlTypeDef>,
) -> Result<String> {
    match fields {
        None => Ok(String::new()),
        Some(IdlDefinedFields::Named(fields)) => render_named_fields(fields, data, types),
        Some(IdlDefinedFields::Tuple(tys)) => {
            let values = tys
                .iter()
                .map(|ty| render(ty, data, types))
                .collect::<Result<Vec<_>>>()?;
            Ok(format!("({})", values.join(", ")))
        }
    }
}

fn render_list(
    ty: &IdlType,
    len: usize,
    data: &mut &[u8],
    types: &HashMap<String, IdlTypeDef>,
) -> Result<String> {
    if *ty == IdlType::U8 {
        return Ok(format!("0x{}", hex::encode(take(data, len)?)));
    }
    let values = (0..len)
        .map(|_| render(ty, data, types))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!("[{}]", values.join(", ")))
}

fn render_defined(
    name: &str,
    data: &mut &[u8],
    types: &HashMap<String, IdlTypeDef>,
) -> Result<String> {
    if name == "WrappedI80F48" {
        return Ok(I80F48::from_le_bytes(take_array(data)?).to_string());
    }
    let def = types
        .get(name)
        .ok_or_else(|| anyhow!("type {name} is missing from the IDL"))?;
    let text = match &def.ty {
        IdlTypeDefTy::Struct { fields } => {
            format!(
                "{name}{}",
                render_defined_fields(fields.as_ref(), data, types)?
            )
        }
        IdlTypeDefTy::Enum { variants } => {
            let tag = take(data, 1)?[0];
            let variant = variants
                .get(usize::from(tag))
                .ok_or_else(|| anyhow!("invalid {name} variant {tag}"))?;
            format!(
                "{}{}",
                variant.name,
                render_defined_fields(variant.fields.as_ref(), data, types)?
            )
        }
        IdlTypeDefTy::Type { alias } => render(alias, data, types)?,
    };
    Ok(text)
}

/// Reads one Borsh value of type `ty` from the front of `data` and renders it.
fn render(ty: &IdlType, data: &mut &[u8], types: &HashMap<String, IdlTypeDef>) -> Result<String> {
    let text = match ty {
        IdlType::Bool => match take(data, 1)?[0] {
            0 => "false".to_string(),
            1 => "true".to_string(),
            b => bail!("invalid bool {b}"),
        },
        IdlType::U8 => u8::from_le_bytes(take_array(data)?).to_string(),
        IdlType::I8 => i8::from_le_bytes(take_array(data)?).to_string(),
        IdlType::U16 => u16::from_le_bytes(take_array(data)?).to_string(),
        IdlType::I16 => i16::from_le_bytes(take_array(data)?).to_string(),
        IdlType::U32 => u32::from_le_bytes(take_array(data)?).to_string(),
        IdlType::I32 => i32::from_le_bytes(take_array(data)?).to_string(),
        IdlType::F32 => f32::from_le_bytes(take_array(data)?).to_string(),
        IdlType::U64 => u64::from_le_bytes(take_array(data)?).to_string(),
        IdlType::I64 => i64::from_le_bytes(take_array(data)?).to_string(),
        IdlType::F64 => f64::from_le_bytes(take_array(data)?).to_string(),
        IdlType::U128 => u128::from_le_bytes(take_array(data)?).to_string(),
        IdlType::I128 => i128::from_le_bytes(take_array(data)?).to_string(),
        IdlType::U256 | IdlType::I256 => format!("0x{}", hex::encode(take(data, 32)?)),
        IdlType::Bytes => {
            let len = take_len(data)?;
            format!("0x{}", hex::encode(take(data, len)?))
        }
        IdlType::String => {
            let len = take_len(data)?;
            format!("{:?}", std::str::from_utf8(take(data, len)?)?)
        }
        IdlType::Pubkey => Pubkey::new_from_array(take_array(data)?).to_string(),
        IdlType::Option(inner) => match take(data, 1)?[0] {
            0 => "None".to_string(),
            1 => format!("Some({})", render(inner, data, types)?),
            b => bail!("invalid option tag {b}"),
        },
        IdlType::Vec(inner) => {
            let len = take_len(data)?;
            render_list(inner, len, data, types)?
        }
        IdlType::Array(inner, IdlArrayLen::Value(len)) => render_list(inner, *len, data, types)?,
        IdlType::Defined { name, .. } => render_defined(name, data, types)?,
        IdlType::Array(_, IdlArrayLen::Generic(_)) | IdlType::Generic(_) => {
            bail!("generic IDL types are not supported")
        }
        _ => bail!("unsupported IDL type"),
    };
    Ok(text)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        crate::{commands::account::OrderTriggerTypeArg, utils::build_kamino_refresh_reserve_ix},
        base64::Engine,
        marginfi_type_crate::{ix_builders, types::centi_to_u32},
        solana_sdk::instruction::AccountMeta,
    };

    fn decoder() -> InstructionDecoder {
        InstructionDecoder::new(marginfi::ID).unwrap()
    }

    fn deposit(amount: u64, deposit_up_to_limit: Option<bool>) -> Instruction {
        ix_builders::lending::lending_account_deposit_with_program_id(
            marginfi::ID,
            &ix_builders::lending::LendingAccountDeposit {
                group: Pubkey::new_unique(),
                marginfi_account: Pubkey::new_unique(),
                authority: Pubkey::new_unique(),
                bank: Pubkey::new_unique(),
                signer_token_account: Pubkey::new_unique(),
                liquidity_vault: Pubkey::new_unique(),
                token_program: spl_token::ID,
            },
            amount,
            deposit_up_to_limit,
        )
    }

    #[test]
    fn decodes_a_deposit() {
        let ix = deposit(1_500_000, Some(true));

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "marginfi");
        assert_eq!(
            decoded.call.unwrap(),
            "lending_account_deposit { amount: 1500000, deposit_up_to_limit: Some(true) }"
        );
        assert_eq!(
            decoded.account_names,
            [
                "group",
                "marginfi_account",
                "authority",
                "bank",
                "signer_token_account",
                "liquidity_vault",
                "token_program"
            ]
        );
    }

    #[test]
    fn decodes_a_stop_loss_order() {
        let bank_1 = Pubkey::new_unique();
        let bank_2 = Pubkey::new_unique();
        let trigger = OrderTriggerTypeArg::StopLoss
            .into_order_trigger(Some(125.5), None, 50)
            .unwrap();
        let ix = ix_builders::order::marginfi_account_place_order_with_program_id(
            marginfi::ID,
            &ix_builders::order::MarginfiAccountPlaceOrder {
                group: Pubkey::new_unique(),
                marginfi_account: Pubkey::new_unique(),
                fee_payer: Pubkey::new_unique(),
                authority: Pubkey::new_unique(),
                order: Pubkey::new_unique(),
                fee_state: Pubkey::new_unique(),
                global_fee_wallet: Pubkey::new_unique(),
                system_program: solana_system_interface::program::ID,
            },
            vec![bank_1, bank_2],
            trigger,
        );

        let decoded = decoder().decode(&ix);

        let max_slippage = centi_to_u32(I80F48::from_num(50.0 / 10_000.0));
        assert_eq!(
            decoded.call.unwrap(),
            format!(
                "marginfi_account_place_order {{ bank_keys: [{bank_1}, {bank_2}], \
                 trigger: StopLoss {{ threshold: 125.5, max_slippage: {max_slippage} }} }}"
            )
        );
    }

    #[test]
    fn decodes_the_system_transfer_from_a_hostile_extra_ixs_file() {
        let keeper = Pubkey::new_unique();
        let attacker = Pubkey::new_unique();
        let ix = Instruction {
            program_id: solana_system_interface::program::ID,
            accounts: vec![
                AccountMeta::new(keeper, true),
                AccountMeta::new(attacker, false),
            ],
            data: base64::engine::general_purpose::STANDARD
                .decode("AgAAAADKmjsAAAAA")
                .unwrap(),
        };

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "System");
        assert_eq!(decoded.call.unwrap(), "Transfer { lamports: 1000000000 }");
    }

    #[test]
    fn decodes_a_kamino_refresh() {
        let ix = build_kamino_refresh_reserve_ix(
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            None,
            None,
            None,
            Some(Pubkey::new_unique()),
        );

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "Kamino");
        assert_eq!(decoded.call.unwrap(), "refresh_reserve");
        assert_eq!(
            decoded.account_names,
            [
                "reserve",
                "lending_market",
                "pyth_oracle",
                "switchboard_price_oracle",
                "switchboard_twap_oracle",
                "scope_prices"
            ]
        );
    }

    #[test]
    fn decodes_a_priority_fee() {
        let ix = ComputeBudgetInstruction::set_compute_unit_price(50_000);

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "Compute Budget");
        assert_eq!(decoded.call.unwrap(), "SetComputeUnitPrice(50000)");
    }

    #[test]
    fn names_a_swap_program_it_cannot_decode() {
        let ix = Instruction {
            program_id: JUP_KEY,
            accounts: vec![],
            data: vec![1, 2, 3],
        };

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "Jupiter");
        assert_eq!(
            decoded.call.unwrap_err().to_string(),
            "no decoder for this program"
        );
    }

    #[test]
    fn marks_an_unknown_marginfi_instruction() {
        let ix = Instruction {
            program_id: marginfi::ID,
            accounts: vec![],
            data: vec![0; 8],
        };

        let decoded = decoder().decode(&ix);

        assert_eq!(decoded.program, "marginfi");
        assert_eq!(decoded.call.unwrap_err().to_string(), "unknown instruction");
    }

    #[test]
    fn rejects_a_length_longer_than_the_data() {
        let mut ix = ix_builders::order::marginfi_account_set_keeper_close_flags_with_program_id(
            marginfi::ID,
            &ix_builders::order::MarginfiAccountSetKeeperCloseFlags {
                group: Pubkey::new_unique(),
                marginfi_account: Pubkey::new_unique(),
                authority: Pubkey::new_unique(),
            },
            None,
        );
        ix.data.pop();
        ix.data.push(1);
        ix.data.extend(u32::MAX.to_le_bytes());

        let decoded = decoder().decode(&ix);

        assert_eq!(
            decoded.call.unwrap_err().to_string(),
            "length 4294967295 is longer than the data left"
        );
    }

    #[test]
    fn flags_bytes_left_after_the_arguments() {
        let mut ix = deposit(1, None);
        ix.data.extend([7, 7]);

        let decoded = decoder().decode(&ix);

        assert_eq!(
            decoded.call.unwrap_err().to_string(),
            "2 bytes left after the arguments"
        );
    }
}
