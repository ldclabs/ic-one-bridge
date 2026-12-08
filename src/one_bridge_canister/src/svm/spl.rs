use solana_instruction::{AccountMeta, Instruction};

use super::types::Pubkey;

const ASSOCIATED_TOKEN_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");
const SYSTEM_PROGRAM_ID: Pubkey = Pubkey::from_str_const("11111111111111111111111111111111");
const COMPUTE_BUDGET_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("ComputeBudget111111111111111111111111111111");
pub const MEMO_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr");

/// `ComputeBudgetInstruction::SetComputeUnitLimit` (discriminant 2, u32 LE).
pub fn set_compute_unit_limit_instruction(units: u32) -> Instruction {
    let mut data = Vec::with_capacity(5);
    data.push(2);
    data.extend_from_slice(&units.to_le_bytes());
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM_ID,
        accounts: vec![],
        data,
    }
}

/// `ComputeBudgetInstruction::SetComputeUnitPrice` (discriminant 3, u64 LE micro-lamports/CU).
pub fn set_compute_unit_price_instruction(micro_lamports: u64) -> Instruction {
    let mut data = Vec::with_capacity(9);
    data.push(3);
    data.extend_from_slice(&micro_lamports.to_le_bytes());
    Instruction {
        program_id: COMPUTE_BUDGET_PROGRAM_ID,
        accounts: vec![],
        data,
    }
}

/// Priority fee paid in lamports: `ceil(units * micro_lamports / 1_000_000)`.
pub fn priority_fee_lamports(compute_unit_limit: u32, micro_lamports_per_cu: u64) -> u64 {
    if compute_unit_limit == 0 || micro_lamports_per_cu == 0 {
        return 0;
    }
    let total = u128::from(compute_unit_limit).saturating_mul(u128::from(micro_lamports_per_cu));
    u64::try_from(total.div_ceil(1_000_000)).unwrap_or(u64::MAX)
}

pub fn get_associated_token_address(
    wallet_address: &Pubkey,
    token_mint_address: &Pubkey,
    token_program_id: &Pubkey,
) -> Pubkey {
    Pubkey::find_program_address(
        &[
            wallet_address.as_ref(),
            token_program_id.as_ref(),
            token_mint_address.as_ref(),
        ],
        &ASSOCIATED_TOKEN_PROGRAM_ID,
    )
    .0
}

/// Opens `associated_account`, the wallet's token account from
/// [`get_associated_token_address`], unless it exists already. The caller
/// passes the address it derived: finding it is a program-address search.
pub fn create_associated_token_account_idempotent(
    funding_address: &Pubkey,
    wallet_address: &Pubkey,
    associated_account: &Pubkey,
    token_mint_address: &Pubkey,
    token_program_id: &Pubkey,
) -> Instruction {
    Instruction {
        program_id: ASSOCIATED_TOKEN_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(*funding_address, true),
            AccountMeta::new(*associated_account, false),
            AccountMeta::new_readonly(*wallet_address, false),
            AccountMeta::new_readonly(*token_mint_address, false),
            AccountMeta::new_readonly(SYSTEM_PROGRAM_ID, false),
            AccountMeta::new_readonly(*token_program_id, false),
        ],
        // Associated Token Account instruction 1 is CreateIdempotent.
        data: vec![1],
    }
}

pub fn system_transfer_instruction(
    from_address: &Pubkey,
    to_address: &Pubkey,
    lamports: u64,
) -> Instruction {
    let mut data = Vec::with_capacity(12);
    // bincode encoding of SystemInstruction::Transfer, the third enum variant.
    data.extend_from_slice(&2_u32.to_le_bytes());
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: SYSTEM_PROGRAM_ID,
        accounts: vec![
            AccountMeta::new(*from_address, true),
            AccountMeta::new(*to_address, false),
        ],
        data,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn transfer_checked_instruction(
    token_program_id: &Pubkey,
    source_pubkey: &Pubkey,
    mint_pubkey: &Pubkey,
    destination_pubkey: &Pubkey,
    authority_pubkey: &Pubkey, // The source account's owner/delegate.
    signer_pubkeys: &[&Pubkey],
    amount: u64,
    decimals: u8,
) -> Instruction {
    let mut data = Vec::with_capacity(10);
    // SPL token program "TransferChecked" instruction
    data.push(12);
    data.extend_from_slice(&amount.to_le_bytes());
    data.push(decimals);
    let mut accounts = Vec::with_capacity(4 + signer_pubkeys.len());
    accounts.push(AccountMeta::new(*source_pubkey, false));
    accounts.push(AccountMeta::new_readonly(*mint_pubkey, false));
    accounts.push(AccountMeta::new(*destination_pubkey, false));
    accounts.push(AccountMeta::new_readonly(
        *authority_pubkey,
        signer_pubkeys.is_empty(),
    ));
    for signer_pubkey in signer_pubkeys.iter() {
        accounts.push(AccountMeta::new_readonly(**signer_pubkey, true));
    }
    Instruction {
        program_id: *token_program_id,
        accounts,
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_transfer_uses_the_solana_wire_layout() {
        let from = Pubkey::new_from_array([1; 32]);
        let to = Pubkey::new_from_array([2; 32]);
        let instruction = system_transfer_instruction(&from, &to, 42);

        assert_eq!(instruction.program_id, SYSTEM_PROGRAM_ID);
        assert_eq!(instruction.accounts.len(), 2);
        assert!(instruction.accounts[0].is_signer);
        let mut expected = 2_u32.to_le_bytes().to_vec();
        expected.extend_from_slice(&42_u64.to_le_bytes());
        assert_eq!(instruction.data, expected);
    }

    #[test]
    fn associated_account_creation_is_idempotent() {
        let payer = Pubkey::new_from_array([1; 32]);
        let wallet = Pubkey::new_from_array([2; 32]);
        let mint = Pubkey::new_from_array([3; 32]);
        let token_program = Pubkey::new_from_array([4; 32]);
        let account = get_associated_token_address(&wallet, &mint, &token_program);
        let instruction = create_associated_token_account_idempotent(
            &payer,
            &wallet,
            &account,
            &mint,
            &token_program,
        );

        assert_eq!(instruction.program_id, ASSOCIATED_TOKEN_PROGRAM_ID);
        assert_eq!(instruction.accounts.len(), 6);
        assert_eq!(instruction.data, [1]);
        assert_eq!(instruction.accounts[1].pubkey, account);
    }

    #[test]
    fn associated_token_address_matches_known_mainnet_vector() {
        // Known-answer vector produced by the official
        // `spl-associated-token-account-interface` crate this module replaced:
        // any seed reordering in `get_associated_token_address` derives a
        // different address, which the self-referential test above cannot
        // catch, and would send every SVM payout to an account no wallet
        // computes.
        let wallet = Pubkey::from_str_const("So11111111111111111111111111111111111111112");
        let usdc_mint = Pubkey::from_str_const("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
        let token_program = Pubkey::from_str_const("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");

        assert_eq!(
            get_associated_token_address(&wallet, &usdc_mint, &token_program),
            Pubkey::from_str_const("DHe62eeQVEnNK7vg5xUpDkJm7tuqHadjhvmPRFBG9UPo")
        );
    }

    #[test]
    fn compute_budget_instructions_and_priority_fee_math() {
        let limit = set_compute_unit_limit_instruction(200_000);
        assert_eq!(limit.program_id, COMPUTE_BUDGET_PROGRAM_ID);
        assert_eq!(limit.data[0], 2);
        assert_eq!(
            u32::from_le_bytes(limit.data[1..5].try_into().unwrap()),
            200_000
        );

        let price = set_compute_unit_price_instruction(50_000);
        assert_eq!(price.program_id, COMPUTE_BUDGET_PROGRAM_ID);
        assert_eq!(price.data[0], 3);
        assert_eq!(
            u64::from_le_bytes(price.data[1..9].try_into().unwrap()),
            50_000
        );

        assert_eq!(priority_fee_lamports(200_000, 0), 0);
        assert_eq!(priority_fee_lamports(200_000, 50_000), 10_000);
        assert_eq!(priority_fee_lamports(1, 1), 1); // ceiling division
    }
}
