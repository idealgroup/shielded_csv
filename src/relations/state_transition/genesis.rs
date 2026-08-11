use crate::{account::AccountState, ledger::StateRoot, state::account::{GenesisAccount, StateTransitionProof}};

pub fn genesis(
    genesis_account: GenesisAccount,
    commitment_blind: u128,
    // Root of MMR over all historical sigils
    ledger_state: StateRoot
) -> (
    AccountState,
    StateTransitionProof
) {
    // Assert account is constructed correctly
    let account = genesis_account.initialise_account(ledger_state);

    let account_commitment = account.commit(commitment_blind);

    (account, StateTransitionProof::Genesis(account_commitment))
}
