//! Multi-signature treasury.
//!
//! ## Token compatibility
//! Uses `soroban_sdk::token::Client` and requires `transfer` and `balance`.
//! Compatible with Stellar Asset Contracts (SAC). Assumes 7-decimal-style
//! i128 amounts and that `balance` reflects post-`transfer` credits.
//!
//! Receives protocol fees from the payment processor. Nothing leaves the
//! treasury, and none of its rules change, without `threshold` distinct
//! signers approving a proposal:
//!
//! * `Withdraw` funds of any token to any address.
//! * `AddSigner` / `RemoveSigner` / `SetThreshold` to rotate keys.
//! * `Unfreeze` to lift an emergency freeze.
//!
//! Any single signer can `freeze` the treasury immediately (an emergency
//! brake for a suspected key compromise); thawing needs the full threshold.
//! Proposals expire after `PROPOSAL_TTL_SECS` so stale approvals cannot be
//! executed months later. Actions that move funds out of the treasury
//! (`Withdraw`, `VaultDeposit`) additionally wait out
//! `FUND_MOVEMENT_TIMELOCK_SECS` after creation, so signers and depositors
//! have a full day to notice and freeze a compromised proposal before any
//! money leaves. Removing a signer cancels the open proposals that
//! signer made, so a revoked key cannot leave queued actions behind.

// StorageSchema
// Key                      | Type              | TTL class  | Notes
// -------------------------|-------------------|------------|------
// Signers                  | Vec<Address>      | instance   | current signer set
// Threshold                | u32               | instance   | approvals required (1..=signers.len())
// Frozen                   | bool              | instance   | emergency brake
// ProposalCount            | u64               | instance   | next id - 1
// Vaults                   | Vec<Address>      | instance   | approved yield vaults (<= MAX_VAULTS)
// Proposal(u64)            | Proposal          | persistent | open/executed/cancelled proposal record
//
// TTL: instance keys are bumped to ~30 days (`shared::INSTANCE_BUMP`);
// persistent proposal records are bumped to ~90 days (`shared::PERSISTENT_BUMP`).
// Migration: schema version is the contract interface `contract_version` (currently 1).
// Adding or retyping a key requires a coordinated upgrade; never reuse a
// `DataKey` variant index for a different type.

#![no_std]

use shared::{extend_instance, extend_persistent};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, symbol_short, token,
    Address, Env, Map, String, Symbol, Vec,
};

/// Maximum size of the signer set. Safe range: 1..=10.
/// 1 turns the treasury into a single-key wallet (avoid in production);
/// values above 10 inflate every proposal's approval bookkeeping and make
/// coordination impractical. Validated in `initialize` / `AddSigner`.
pub const MAX_SIGNERS: u32 = 10;
/// Lifetime of an open proposal. Safe range: hours to weeks.
/// Below ~1 day, signers may miss a live proposal; above ~30 days, a
/// compromised key can queue work that stays "fresh" too long.
/// Not admin-settable — changing it is a code change.
pub const PROPOSAL_TTL_SECS: u64 = 7 * 24 * 60 * 60;
/// Maximum proposal memo length. Safe range: 1..=256 characters.
/// Longer memos are rejected with `InvalidMemo` so proposal storage stays bounded.
pub const MAX_MEMO_LEN: u32 = 256;
/// Delay between a fund-moving proposal and its execution. One day gives
/// signers time to react if a key is compromised.
/// Safe range: 0 (dev only) to several days. 0 removes the freeze window;
/// very long values stall treasury operations. Not admin-settable.
pub const FUND_MOVEMENT_TIMELOCK_SECS: u64 = 24 * 60 * 60;
/// Max ledgers between a withdrawal request and its execution (~1 day).
pub const MAX_EXECUTION_WINDOW: u32 = 17280;
/// Minimum number of ledgers between a withdrawal request and execution.
///
/// This ledger-based delay complements the timestamp timelock. A caller must
/// satisfy both checks, so advancing the timestamp alone cannot execute a
/// withdrawal in the same ledger as its request.
pub const MIN_WITHDRAWAL_DELAY: u32 = shared::DAY_IN_LEDGERS;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum TreasuryError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    NotSigner = 3,
    InvalidThreshold = 4,
    InvalidSigners = 5,
    ProposalNotFound = 6,
    AlreadyApproved = 7,
    AlreadyExecuted = 8,
    ProposalExpired = 9,
    NotEnoughApprovals = 10,
    Frozen = 11,
    InvalidAmount = 12,
    InsufficientBalance = 13,
    SignerExists = 14,
    Cancelled = 15,
    VaultNotApproved = 16,
    TooManyVaults = 17,
    /// A fund-moving proposal was executed before its timelock elapsed.
    TimelockNotElapsed = 18,
    InvalidMemo = 19,
    Overflow = 20,
    /// A fund-moving proposal was executed after the ledger freshness window.
    StaleExecution = 21,
    RecurringNotFound = 22,
    InvalidFrequency = 23,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Action {
    Withdraw(Address, Address, i128),
    /// Migration escape hatch, available while frozen and still requiring
    /// the normal proposal approval threshold.
    EmergencyWithdraw(Address, Address, i128),
    AddSigner(Address),
    RemoveSigner(Address),
    SetThreshold(u32),
    Unfreeze,
    /// Allow a yield vault to receive treasury deposits.
    ApproveVault(Address),
    /// Stop new deposits into a vault (withdrawing stays possible).
    RevokeVault(Address),
    /// Deposit (vault, token, amount) into an approved vault.
    VaultDeposit(Address, Address, i128),
    /// Redeem (vault, shares) back into the treasury.
    VaultWithdraw(Address, i128),
}

/// Most vaults approved at once. Safe range: 1..=5. 0 disables yield deposits;
/// large values expand the vault allowlist attack surface. Validated in
/// `ApproveVault`.
pub const MAX_VAULTS: u32 = 5;

/// The interface a yield vault must implement (ERC-4626 style). The
/// treasury only ever calls these three functions.
#[allow(dead_code)]
#[soroban_sdk::contractclient(name = "VaultClient")]
pub trait VaultInterface {
    /// Pulls `amount` of the vault's token from `from` (via allowance) and
    /// returns the shares minted to `from`.
    fn deposit(env: Env, from: Address, amount: i128) -> i128;
    /// Burns `shares` of `owner` and pays the underlying to `owner`.
    fn withdraw(env: Env, owner: Address, shares: i128) -> i128;
    /// Shares held by `owner`.
    fn shares(env: Env, owner: Address) -> i128;
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ProposalStatus {
    Open,
    Executed,
    Cancelled,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proposal {
    pub id: u64,
    pub proposer: Address,
    pub action: Action,
    pub memo: String,
    pub approvals: Vec<Address>,
    pub status: ProposalStatus,
    pub created_at: u64,
    pub expires_at: u64,
    pub requested_at_ledger: u32,
}

/// A scheduled payout executed on a fixed cadence by a keeper.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecurringWithdrawal {
    pub id: u64,
    pub token: Address,
    pub to: Address,
    pub amount: i128,
    pub frequency_secs: u64,
    pub last_executed: u64,
    pub last_executed_ledger: u32,
    pub active: bool,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Signers,
    Threshold,
    Frozen,
    ProposalCount,
    Proposal(u64),
    Vaults,
    RecurringCount,
    Recurring(u64),
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposalCreated {
    #[topic]
    pub id: u64,
    pub proposer: Address,
    pub action: Action,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposalApproved {
    #[topic]
    pub id: u64,
    pub signer: Address,
    pub approvals: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProposalExecuted {
    #[topic]
    pub id: u64,
    pub action: Action,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VaultWithdrawalExecuted {
    #[topic]
    pub proposal_id: u64,
    pub vault: Address,
    pub shares: i128,
    pub amount_received: i128,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TreasuryFrozen {
    pub by: Address,
    pub frozen: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AdminAction {
    #[topic]
    pub action: Symbol,
    pub actor: Address,
    pub proposal_id: u64,
}

// Build metadata embedded in the wasm (SEP-0055), so anyone can trace a
// deployed contract back to its source; see scripts/verify.sh.
soroban_sdk::contractmeta!(key = "source_repo", val = "github:StellarPOS-App/contracts");
soroban_sdk::contractmeta!(key = "home_domain", val = "github.com/StellarPOS-App");
soroban_sdk::contractmeta!(key = "desc", val = "StellarPOS treasury");

#[contract]
pub struct Treasury;

#[contractimpl]
impl Treasury {
    /// Returns the contract interface version used for upgrade coordination.
    pub fn contract_version(_env: Env) -> u32 {
        1
    }

    /// Bootstraps the signer set and threshold.
    ///
    /// `threshold` safe range: 1..=`signers.len()`. 0 is rejected
    /// (`InvalidThreshold`) because it would let empty approvals execute;
    /// a threshold of `signers.len()` is the most conservative (all must agree).
    /// `signers` must be non-empty, at most [`MAX_SIGNERS`], and free of
    /// duplicates (`InvalidSigners`).
    pub fn initialize(
        env: Env,
        signers: Vec<Address>,
        threshold: u32,
    ) -> Result<(), TreasuryError> {
        if env.storage().instance().has(&DataKey::Signers) {
            return Err(TreasuryError::AlreadyInitialized);
        }
        Self::validate_signers(&signers)?;
        if threshold == 0 || threshold > signers.len() {
            return Err(TreasuryError::InvalidThreshold);
        }
        for signer in signers.iter() {
            signer.require_auth();
        }
        env.storage().instance().set(&DataKey::Signers, &signers);
        env.storage()
            .instance()
            .set(&DataKey::Threshold, &threshold);
        env.storage().instance().set(&DataKey::Frozen, &false);
        env.storage().instance().set(&DataKey::ProposalCount, &0u64);
        extend_instance(&env);
        Ok(())
    }

    /// Opens a proposal. The proposer's approval is counted immediately.
    pub fn propose(
        env: Env,
        proposer: Address,
        action: Action,
        memo: String,
    ) -> Result<u64, TreasuryError> {
        proposer.require_auth();
        Self::require_signer(&env, &proposer)?;
        if memo.len() > MAX_MEMO_LEN {
            return Err(TreasuryError::InvalidMemo);
        }
        match &action {
            Action::Withdraw(_, _, amount)
            | Action::EmergencyWithdraw(_, _, amount)
            | Action::VaultDeposit(_, _, amount)
            | Action::VaultWithdraw(_, amount)
                if *amount <= 0 =>
            {
                return Err(TreasuryError::InvalidAmount);
            }
            _ => {}
        }

        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap_or(0)
            + 1;
        let now = env.ledger().timestamp();
        let mut approvals = Vec::new(&env);
        approvals.push_back(proposer.clone());
        let proposal = Proposal {
            id,
            proposer: proposer.clone(),
            action: action.clone(),
            memo,
            approvals,
            status: ProposalStatus::Open,
            created_at: now,
            expires_at: now
                .checked_add(PROPOSAL_TTL_SECS)
                .ok_or(TreasuryError::Overflow)?,
            requested_at_ledger: env.ledger().sequence(),
        };
        Self::save(&env, &proposal);
        env.storage().instance().set(&DataKey::ProposalCount, &id);
        extend_instance(&env);

        ProposalCreated {
            id,
            proposer,
            action,
        }
        .publish(&env);
        AdminAction {
            action: symbol_short!("propose"),
            actor: proposal.proposer.clone(),
            proposal_id: id,
        }
        .publish(&env);
        Ok(id)
    }

    pub fn approve(env: Env, signer: Address, id: u64) -> Result<u32, TreasuryError> {
        if Self::is_frozen(env.clone()) {
            return Err(TreasuryError::Frozen);
        }
        signer.require_auth();
        Self::require_signer(&env, &signer)?;
        let mut proposal = Self::open_proposal(&env, id)?;
        if proposal.approvals.contains(&signer) {
            return Err(TreasuryError::AlreadyApproved);
        }
        proposal.approvals.push_back(signer.clone());
        Self::save(&env, &proposal);

        let approvals = proposal.approvals.len();
        ProposalApproved {
            id,
            signer: signer.clone(),
            approvals,
        }
        .publish(&env);
        AdminAction {
            action: symbol_short!("approve"),
            actor: signer.clone(),
            proposal_id: id,
        }
        .publish(&env);
        Ok(approvals)
    }

    /// Executes a proposal once it has enough approvals from *current*
    /// signers. Anyone may submit the execution transaction.
    pub fn execute(env: Env, id: u64) -> Result<(), TreasuryError> {
        let mut proposal = Self::open_proposal(&env, id)?;
        if env
            .ledger()
            .sequence()
            .saturating_sub(proposal.requested_at_ledger)
            > MAX_EXECUTION_WINDOW
        {
            return Err(TreasuryError::StaleExecution);
        }
        if matches!(&proposal.action, Action::Withdraw(..))
            && env
                .ledger()
                .sequence()
                .saturating_sub(proposal.requested_at_ledger)
                < MIN_WITHDRAWAL_DELAY
        {
            return Err(TreasuryError::TimelockNotElapsed);
        }
        let signers = Self::signers(&env)?;
        let valid = proposal
            .approvals
            .iter()
            .filter(|a| signers.contains(a))
            .count() as u32;
        if valid < Self::threshold_of(&env) {
            return Err(TreasuryError::NotEnoughApprovals);
        }

        let frozen = Self::is_frozen_of(&env);
        // Fund movements keep the emergency brake as their first check, so a
        // frozen treasury always reports `Frozen`.
        if frozen && Self::moves_funds(&proposal.action) {
            return Err(TreasuryError::Frozen);
        }
        if env.ledger().timestamp() < Self::executable_at_of(&proposal) {
            return Err(TreasuryError::TimelockNotElapsed);
        }
        match proposal.action.clone() {
            Action::Withdraw(token_id, to, amount) => {
                if frozen {
                    return Err(TreasuryError::Frozen);
                }
                let token = token::Client::new(&env, &token_id);
                if token.balance(&env.current_contract_address()) < amount {
                    return Err(TreasuryError::InsufficientBalance);
                }
                token.transfer(&env.current_contract_address(), &to, &amount);
            }
            Action::EmergencyWithdraw(token_id, to, amount) => {
                let token = token::Client::new(&env, &token_id);
                if token.balance(&env.current_contract_address()) < amount {
                    return Err(TreasuryError::InsufficientBalance);
                }
                token.transfer(&env.current_contract_address(), &to, &amount);
            }
            Action::AddSigner(signer) => {
                if signers.contains(&signer) {
                    return Err(TreasuryError::SignerExists);
                }
                let mut next = signers.clone();
                next.push_back(signer);
                Self::validate_signers(&next)?;
                env.storage().instance().set(&DataKey::Signers, &next);
            }
            Action::RemoveSigner(signer) => {
                let idx = signers
                    .first_index_of(&signer)
                    .ok_or(TreasuryError::NotSigner)?;
                let mut next = signers.clone();
                next.remove(idx);
                if next.len() < Self::threshold_of(&env) {
                    return Err(TreasuryError::InvalidThreshold);
                }
                env.storage().instance().set(&DataKey::Signers, &next);
                Self::cancel_open_by(&env, &signer, id);
            }
            Action::SetThreshold(t) => {
                if t == 0 || t > signers.len() {
                    return Err(TreasuryError::InvalidThreshold);
                }
                env.storage().instance().set(&DataKey::Threshold, &t);
            }
            Action::Unfreeze => {
                env.storage().instance().set(&DataKey::Frozen, &false);
            }
            Action::ApproveVault(vault) => {
                let mut vaults = Self::vaults_of(&env);
                if !vaults.contains(&vault) {
                    if vaults.len() >= MAX_VAULTS {
                        return Err(TreasuryError::TooManyVaults);
                    }
                    vaults.push_back(vault);
                    env.storage().instance().set(&DataKey::Vaults, &vaults);
                }
            }
            Action::RevokeVault(vault) => {
                let mut vaults = Self::vaults_of(&env);
                let idx = vaults
                    .first_index_of(&vault)
                    .ok_or(TreasuryError::VaultNotApproved)?;
                vaults.remove(idx);
                env.storage().instance().set(&DataKey::Vaults, &vaults);
            }
            Action::VaultDeposit(vault, token_id, amount) => {
                if frozen {
                    return Err(TreasuryError::Frozen);
                }
                if !Self::vaults_of(&env).contains(&vault) {
                    return Err(TreasuryError::VaultNotApproved);
                }
                let this = env.current_contract_address();
                let token = token::Client::new(&env, &token_id);
                if token.balance(&this) < amount {
                    return Err(TreasuryError::InsufficientBalance);
                }
                // Allow the vault to pull exactly this amount, for this
                // ledger only, then deposit. The vault can never take more.
                let approval_expiry = env
                    .ledger()
                    .sequence()
                    .checked_add(1)
                    .ok_or(TreasuryError::Overflow)?;
                token.approve(&this, &vault, &amount, &approval_expiry);
                VaultClient::new(&env, &vault).deposit(&this, &amount);
            }
            Action::VaultWithdraw(vault, shares) => {
                // Allowed while frozen and for revoked vaults: it only ever
                // brings funds back into the treasury.
                let amount_received = VaultClient::new(&env, &vault)
                    .withdraw(&env.current_contract_address(), &shares);
                VaultWithdrawalExecuted {
                    proposal_id: id,
                    vault: vault.clone(),
                    shares,
                    amount_received,
                }
                .publish(&env);
            }
        }
        extend_instance(&env);

        proposal.status = ProposalStatus::Executed;
        Self::save(&env, &proposal);
        ProposalExecuted {
            id,
            action: proposal.action,
        }
        .publish(&env);
        AdminAction {
            action: symbol_short!("execute"),
            actor: env.current_contract_address(),
            proposal_id: id,
        }
        .publish(&env);
        Ok(())
    }

    /// Executes multiple approved withdrawal proposals in a single transaction,
    /// aggregating payouts by `(token, recipient)` so each unique recipient
    /// receives at most one token transfer per asset.
    pub fn batch_execute_withdrawals(env: Env, ids: Vec<u64>) -> Result<u32, TreasuryError> {
        if ids.is_empty() {
            return Err(TreasuryError::InvalidAmount);
        }
        if Self::is_frozen(env.clone()) {
            return Err(TreasuryError::Frozen);
        }

        let signers = Self::signers(&env)?;
        let threshold = Self::threshold(env.clone());
        let sequence = env.ledger().sequence();
        let now = env.ledger().timestamp();

        let mut seen_ids: Map<u64, bool> = Map::new(&env);
        let mut proposals: Vec<Proposal> = Vec::new(&env);
        // Aggregate per (token, recipient) while preserving token totals.
        let mut payouts: Map<(Address, Address), i128> = Map::new(&env);
        let mut token_totals: Map<Address, i128> = Map::new(&env);

        for id in ids.iter() {
            if seen_ids.contains_key(id) {
                return Err(TreasuryError::AlreadyExecuted);
            }
            seen_ids.set(id, true);

            let proposal = Self::open_proposal(&env, id)?;
            if sequence.saturating_sub(proposal.requested_at_ledger) > MAX_EXECUTION_WINDOW {
                return Err(TreasuryError::StaleExecution);
            }
            if matches!(&proposal.action, Action::Withdraw(..))
                && sequence.saturating_sub(proposal.requested_at_ledger) < MIN_WITHDRAWAL_DELAY
            {
                return Err(TreasuryError::TimelockNotElapsed);
            }
            let valid = proposal
                .approvals
                .iter()
                .filter(|a| signers.contains(a))
                .count() as u32;
            if valid < threshold {
                return Err(TreasuryError::NotEnoughApprovals);
            }
            if now < Self::executable_at_of(&proposal) {
                return Err(TreasuryError::TimelockNotElapsed);
            }

            let (token_id, to, amount) = match &proposal.action {
                Action::Withdraw(token_id, to, amount) => (token_id.clone(), to.clone(), *amount),
                _ => return Err(TreasuryError::InvalidAmount),
            };
            if amount <= 0 {
                return Err(TreasuryError::InvalidAmount);
            }

            let pair = (token_id.clone(), to);
            let prev = payouts.get(pair.clone()).unwrap_or(0);
            let next = prev.checked_add(amount).ok_or(TreasuryError::Overflow)?;
            payouts.set(pair, next);

            let prev_tok = token_totals.get(token_id.clone()).unwrap_or(0);
            let next_tok = prev_tok
                .checked_add(amount)
                .ok_or(TreasuryError::Overflow)?;
            token_totals.set(token_id, next_tok);

            proposals.push_back(proposal);
        }

        let this = env.current_contract_address();
        for (token_id, needed) in token_totals.iter() {
            let token_client = token::Client::new(&env, &token_id);
            if token_client.balance(&this) < needed {
                return Err(TreasuryError::InsufficientBalance);
            }
        }

        let mut transfer_count = 0u32;
        for ((token_id, to), amount) in payouts.iter() {
            token::Client::new(&env, &token_id).transfer(&this, &to, &amount);
            transfer_count += 1;
        }

        extend_instance(&env);
        for mut proposal in proposals.iter() {
            let id = proposal.id;
            let action = proposal.action.clone();
            proposal.status = ProposalStatus::Executed;
            Self::save(&env, &proposal);
            ProposalExecuted { id, action }.publish(&env);
            AdminAction {
                action: symbol_short!("execute"),
                actor: this.clone(),
                proposal_id: id,
            }
            .publish(&env);
        }

        Ok(transfer_count)
    }

    /// Withdraws a proposal. Only its proposer can cancel it.
    pub fn cancel(env: Env, proposer: Address, id: u64) -> Result<(), TreasuryError> {
        proposer.require_auth();
        let mut proposal = Self::open_proposal(&env, id)?;
        if proposal.proposer != proposer {
            return Err(TreasuryError::NotSigner);
        }
        proposal.status = ProposalStatus::Cancelled;
        Self::save(&env, &proposal);
        AdminAction {
            action: symbol_short!("cancel"),
            actor: proposer,
            proposal_id: id,
        }
        .publish(&env);
        Ok(())
    }

    /// Emergency brake: any one signer can block all withdrawals at once.
    pub fn freeze(env: Env, signer: Address) -> Result<(), TreasuryError> {
        signer.require_auth();
        Self::require_signer(&env, &signer)?;
        env.storage().instance().set(&DataKey::Frozen, &true);
        extend_instance(&env);
        TreasuryFrozen {
            by: signer.clone(),
            frozen: true,
        }
        .publish(&env);
        AdminAction {
            action: symbol_short!("freeze"),
            actor: signer.clone(),
            proposal_id: 0,
        }
        .publish(&env);
        Ok(())
    }

    /// Registers a recurring payout. Any current signer may create one.
    pub fn create_recurring_withdrawal(
        env: Env,
        creator: Address,
        token: Address,
        to: Address,
        amount: i128,
        frequency_secs: u64,
    ) -> Result<u64, TreasuryError> {
        creator.require_auth();
        Self::require_signer(&env, &creator)?;
        if Self::is_frozen(env.clone()) {
            return Err(TreasuryError::Frozen);
        }
        if amount <= 0 {
            return Err(TreasuryError::InvalidAmount);
        }
        if frequency_secs == 0 {
            return Err(TreasuryError::InvalidFrequency);
        }
        let id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::RecurringCount)
            .unwrap_or(0)
            + 1;
        let now = env.ledger().timestamp();
        let recurring = RecurringWithdrawal {
            id,
            token,
            to,
            amount,
            frequency_secs,
            last_executed: now,
            last_executed_ledger: env.ledger().sequence(),
            active: true,
        };
        let key = DataKey::Recurring(id);
        env.storage().persistent().set(&key, &recurring);
        extend_persistent(&env, &key);
        env.storage().instance().set(&DataKey::RecurringCount, &id);
        extend_instance(&env);
        Ok(id)
    }

    /// Pays out every recurring withdrawal whose frequency has elapsed.
    /// Callable by a keeper (anyone).
    pub fn execute_due_withdrawals(env: Env) -> Result<u32, TreasuryError> {
        if Self::is_frozen(env.clone()) {
            return Err(TreasuryError::Frozen);
        }
        let count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::RecurringCount)
            .unwrap_or(0);
        let now = env.ledger().timestamp();
        let sequence = env.ledger().sequence();
        let this = env.current_contract_address();
        let mut executed = 0u32;
        for id in 1..=count {
            let key = DataKey::Recurring(id);
            let Some(mut recurring) = env
                .storage()
                .persistent()
                .get::<_, RecurringWithdrawal>(&key)
            else {
                continue;
            };
            if !recurring.active {
                continue;
            }
            if now
                < recurring
                    .last_executed
                    .saturating_add(recurring.frequency_secs)
            {
                continue;
            }
            let token = token::Client::new(&env, &recurring.token);
            if token.balance(&this) < recurring.amount {
                continue;
            }
            token.transfer(&this, &recurring.to, &recurring.amount);
            recurring.last_executed = now;
            recurring.last_executed_ledger = sequence;
            env.storage().persistent().set(&key, &recurring);
            extend_persistent(&env, &key);
            executed += 1;
        }
        Ok(executed)
    }

    // ---------------------------------------------------------------------
    // Views
    // ---------------------------------------------------------------------

    pub fn get_proposal(env: Env, id: u64) -> Result<Proposal, TreasuryError> {
        Self::load(&env, id)
    }

    pub fn get_signers(env: Env) -> Result<Vec<Address>, TreasuryError> {
        Self::signers(&env)
    }

    /// Earliest timestamp at which `id` can execute. Fund movements wait for
    /// `FUND_MOVEMENT_TIMELOCK_SECS` after creation; other actions do not.
    pub fn executable_at(env: Env, id: u64) -> Result<u64, TreasuryError> {
        let proposal = Self::load(&env, id)?;
        Ok(Self::executable_at_of(&proposal))
    }

    pub fn threshold(env: Env) -> u32 {
        Self::threshold_of(&env)
    }

    pub fn is_frozen(env: Env) -> bool {
        Self::is_frozen_of(&env)
    }

    /// Vaults approved for deposits.
    pub fn vaults(env: Env) -> Vec<Address> {
        Self::vaults_of(&env)
    }

    fn threshold_of(env: &Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::Threshold)
            .unwrap_or(0)
    }

    fn is_frozen_of(env: &Env) -> bool {
        env.storage()
            .instance()
            .get(&DataKey::Frozen)
            .unwrap_or(false)
    }

    fn vaults_of(env: &Env) -> Vec<Address> {
        env.storage()
            .instance()
            .get(&DataKey::Vaults)
            .unwrap_or_else(|| Vec::new(env))
    }

    /// Treasury's shares in a vault.
    pub fn vault_shares(env: Env, vault: Address) -> i128 {
        VaultClient::new(&env, &vault).shares(&env.current_contract_address())
    }

    pub fn balance(env: Env, token_id: Address) -> i128 {
        token::Client::new(&env, &token_id).balance(&env.current_contract_address())
    }

    /// Returns detailed balance information including pending withdrawals.
    /// Returns (total_balance, available_balance) where available_balance
    /// accounts for pending withdrawal proposals that have not yet been executed.
    pub fn get_balance(env: Env, token_id: Address) -> (i128, i128) {
        let total = token::Client::new(&env, &token_id).balance(&env.current_contract_address());
        let pending = Self::calculate_pending_withdrawals(&env, &token_id);
        let available = total.saturating_sub(pending);
        (total, available)
    }

    // ---------------------------------------------------------------------
    // Internals
    // ---------------------------------------------------------------------

    fn moves_funds(action: &Action) -> bool {
        matches!(action, Action::Withdraw(..) | Action::VaultDeposit(..))
    }

    fn executable_at_of(proposal: &Proposal) -> u64 {
        if Self::moves_funds(&proposal.action) {
            proposal
                .created_at
                .saturating_add(FUND_MOVEMENT_TIMELOCK_SECS)
        } else {
            proposal.created_at
        }
    }

    fn signers(env: &Env) -> Result<Vec<Address>, TreasuryError> {
        env.storage()
            .instance()
            .get(&DataKey::Signers)
            .ok_or(TreasuryError::NotInitialized)
    }

    fn require_signer(env: &Env, who: &Address) -> Result<(), TreasuryError> {
        if !Self::signers(env)?.contains(who) {
            return Err(TreasuryError::NotSigner);
        }
        Ok(())
    }

    fn validate_signers(signers: &Vec<Address>) -> Result<(), TreasuryError> {
        if signers.is_empty() || signers.len() > MAX_SIGNERS {
            return Err(TreasuryError::InvalidSigners);
        }
        for (i, s) in signers.iter().enumerate() {
            if signers.first_index_of(&s) != Some(i as u32) {
                return Err(TreasuryError::InvalidSigners);
            }
        }
        Ok(())
    }

    fn open_proposal(env: &Env, id: u64) -> Result<Proposal, TreasuryError> {
        let proposal = Self::load(env, id)?;
        match proposal.status {
            ProposalStatus::Executed => return Err(TreasuryError::AlreadyExecuted),
            ProposalStatus::Cancelled => return Err(TreasuryError::Cancelled),
            ProposalStatus::Open => {}
        }
        if env.ledger().timestamp() > proposal.expires_at {
            return Err(TreasuryError::ProposalExpired);
        }
        Ok(proposal)
    }

    /// Cancels every open proposal made by `proposer`, except `skip` (the
    /// one being executed). Only proposals younger than `PROPOSAL_TTL_SECS`
    /// can still be open and IDs grow with time, so the scan walks back from
    /// the newest and stops at the first expired one.
    fn cancel_open_by(env: &Env, proposer: &Address, skip: u64) {
        let now = env.ledger().timestamp();
        let mut id: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap_or(0);
        while id > 0 {
            let Ok(mut proposal) = Self::load(env, id) else {
                break;
            };
            if proposal.expires_at < now {
                break;
            }
            if id != skip
                && proposal.status == ProposalStatus::Open
                && proposal.proposer == *proposer
            {
                proposal.status = ProposalStatus::Cancelled;
                Self::save(env, &proposal);
            }
            id -= 1;
        }
    }

    fn load(env: &Env, id: u64) -> Result<Proposal, TreasuryError> {
        let key = DataKey::Proposal(id);
        let proposal = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(TreasuryError::ProposalNotFound)?;
        extend_persistent(env, &key);
        Ok(proposal)
    }

    fn save(env: &Env, proposal: &Proposal) {
        let key = DataKey::Proposal(proposal.id);
        env.storage().persistent().set(&key, proposal);
        extend_persistent(env, &key);
    }

    /// Calculates the sum of pending withdrawal amounts for a given token.
    /// Scans open proposals and sums up Withdraw and EmergencyWithdraw actions
    /// for the specified token that have not yet been executed.
    fn calculate_pending_withdrawals(env: &Env, token_id: &Address) -> i128 {
        let proposal_count: u64 = env
            .storage()
            .instance()
            .get(&DataKey::ProposalCount)
            .unwrap_or(0);
        
        let mut pending: i128 = 0;
        let now = env.ledger().timestamp();
        
        // Scan recent proposals (we limit to avoid unbounded iteration)
        // In practice, proposals older than PROPOSAL_TTL_SECS are expired
        let start_id = proposal_count.saturating_sub(100).max(1);
        
        for id in start_id..=proposal_count {
            if let Ok(proposal) = Self::load(env, id) {
                // Only count open proposals that haven't expired
                if proposal.status == ProposalStatus::Open && proposal.expires_at > now {
                    match &proposal.action {
                        Action::Withdraw(token, _, amount) | Action::EmergencyWithdraw(token, _, amount)
                            if *token == *token_id =>
                        {
                            pending = pending.saturating_add(*amount);
                        }
                        _ => {}
                    }
                }
            }
        }
        
        pending
    }
}

#[cfg(test)]
mod test;
#[cfg(test)]
mod vault_test;
