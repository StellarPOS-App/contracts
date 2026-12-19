//! Escrow service.
//!
//! ## Token compatibility
//! Uses `soroban_sdk::token::Client` and requires `transfer` and `balance`.
//! Compatible with Stellar Asset Contracts (SAC). Assumes 7-decimal-style
//! i128 amounts and that `balance` reflects post-`transfer` credits.
//!
//! Holds a buyer's payment for orders that are not fulfilled at the counter
//! (deliveries, pre-orders, custom work) until the buyer confirms receipt.
//!
//! ```text
//!            create (buyer funds)
//!                    |
//!                 Funded --release / claim after release_at--> Released
//!                 |    \--refund by seller--------------------> Refunded
//!        raise_dispute (before release_at)
//!                    |
//!                Disputed --arbiter resolves before deadline--> Resolved
//!                         \--deadline passes, default rule----> Resolved
//! ```
//!
//! * The buyer can release funds early, in full or in parts.
//! * After `release_at`, the seller can claim whatever is left, unless a
//!   dispute was raised first. This is the auto-release that protects
//!   sellers from buyers who never confirm.
//! * Disputes freeze the escrow. The arbiter splits the remaining funds by
//!   basis points. If the arbiter misses `arbitration_window`, anyone can
//!   apply the default ruling for the dispute reason (see [`dispute`]).
//!
//! ## Escrow insurance
//!
//! The seller opts into insurance by authorizing [`EscrowService::create_insured`].
//! The buyer pays a premium of 1% of the escrow amount, rounded down to the
//! token's smallest unit, in addition to the escrow payment. This premium is
//! transferred to the contract and added to the shared insurance reserve for
//! that asset; it is not returned when the escrow settles.
//!
//! If a dispute resolution refunds any remaining escrow funds to the buyer,
//! the seller may receive reimbursement from that asset's reserve. Reimbursement
//! is limited to the smallest of the buyer's refund, 10% of the original escrow
//! amount, and the reserve's available balance. Reserves are tracked separately
//! for each asset, so premiums and claims in one asset do not affect another.
//! `insurance_balance` reports the accounted reserve for an asset. If the
//! reserve is depleted, or is smaller than the applicable reimbursement, the
//! seller receives only the available balance; any uncovered amount is not
//! guaranteed or paid later.
//!
//! Insurance is therefore limited protection, not a guarantee of recovering
//! the seller's loss. Coverage depends on the dispute outcome and shared pool
//! balance, which can be reduced by claims from other insured escrows. Sellers
//! should consider this risk before authorizing an insured escrow.

// StorageSchema
// Key                              | Type            | TTL class  | Notes
// ---------------------------------|-----------------|------------|------
// Admin                            | Address         | instance   |
// Paused                           | bool            | instance   |
// Count                            | u64             | instance   | last escrow id
// Registry                         | Address         | instance   | merchant registry
// DefaultArbitrationWindow         | u64             | instance   | seconds
// SchemaVersion                    | u32             | instance   | CURRENT_SCHEMA_VERSION
// MinLockPeriod                    | u64             | instance   | seconds
// Escrow(u64)                      | Escrow          | persistent |
// Dispute(u64)                     | Dispute         | persistent |
// Evidence(u64)                    | Vec<Evidence>   | persistent | legacy evidence list
// DisputeEvidence(u64)             | DisputeEvidence | persistent | per-dispute evidence
// Insured(u64)                     | bool            | persistent |
// InsurancePool(Address)           | i128            | persistent | per-asset reserve
// MerchantEscrows(Address)         | Vec<u64>        | persistent |
// MerchantArbitrationWindow(Address) | u64          | persistent | seconds
// DisputeDeadlineLedger(u64)       | u32             | persistent | legacy absolute ledger
// DisputeOpenedAtLedger(u64)       | u32             | persistent | ledger when dispute opened
// LockUntil(u64)                   | u64             | persistent | timestamp
//
// TTL: instance ~30d, persistent ~90d (shared::extend_*).
// Migration: bump CURRENT_SCHEMA_VERSION and run migrate; never reuse a DataKey variant.

#![no_std]

pub mod dispute;

use dispute::DisputeReason;
use shared::{bps_of, extend_instance, extend_persistent};
use soroban_sdk::{
    contract, contractclient, contracterror, contractevent, contractimpl, contracttype, token,
    Address, BytesN, Env, Vec,
};

pub const MAX_EVIDENCE: u32 = 10;
/// Maximum active/history escrow IDs retained for one merchant.
pub const MAX_ESCROWS_PER_MERCHANT: u32 = 1_000;
pub const MIN_ESCROW_LOCK_PERIOD: u64 = 60 * 60;
/// Protected period after nominal release during which buyer disputes remain open (#123).
pub const SETTLEMENT_GRACE_PERIOD: u64 = 5 * 60;
/// Approximate Stellar close time used to convert dispute windows to ledger sequence (#128).
pub const LEDGER_CLOSE_SECONDS: u64 = 5;
pub const CURRENT_SCHEMA_VERSION: u32 = 1;
pub const MIN_ARBITRATION_WINDOW: u64 = 60 * 60;
pub const MAX_ARBITRATION_WINDOW: u64 = 30 * 24 * 60 * 60;
pub const DEFAULT_ARBITRATION_WINDOW: u64 = 7 * 24 * 60 * 60;
/// Premium charged for an insured escrow (1% of the payment amount).
pub const INSURANCE_PREMIUM_BPS: u32 = 100;
/// Maximum seller reimbursement for a buyer refund (10% of the escrow amount).
pub const INSURANCE_COVERAGE_BPS: u32 = 1_000;
pub const MIN_ESCROW_DURATION: u64 = 60;
/// Minimum lock period in seconds, derived from ledger close cadence.
pub const MIN_ESCROW_LOCK_PERIOD_SECONDS: u64 = MIN_ESCROW_DURATION * LEDGER_CLOSE_SECONDS;

/// The subset of the merchant registry used to validate escrow sellers.
#[allow(dead_code)]
#[contractclient(name = "MerchantRegistryClient")]
pub trait MerchantRegistryInterface {
    fn is_active_merchant(env: Env, owner: Address) -> bool;
}

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum EscrowError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Paused = 3,
    InvalidAmount = 4,
    InvalidParties = 5,
    InvalidSchedule = 6,
    EscrowNotFound = 7,
    InvalidStatus = 8,
    NotParty = 9,
    NotArbiter = 10,
    ReleaseNotDue = 11,
    DisputeWindowClosed = 12,
    ReasonNotAllowed = 13,
    TooMuchEvidence = 14,
    DeadlineNotPassed = 15,
    DeadlinePassed = 16,
    InvalidSplit = 17,
    Overflow = 18,
    EscrowExpired = 19,
    UnsupportedSchemaVersion = 20,
    MerchantEscrowLimit = 21,
    /// Token allowance has expired and cannot complete the transfer.
    AllowanceExpired = 22,
    /// The seller is not an active merchant in the configured registry.
    InactiveMerchant = 23,
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum EscrowStatus {
    Funded,
    PartiallyReleased,
    Disputed,
    Released,
    Refunded,
    Resolved,
    ExpiredRefunded,
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PartyRole {
    Buyer,
    Seller,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Dispute {
    pub raised_by: Address,
    pub reason: DisputeReason,
    pub raised_at: u64,
    /// Arbiter must rule by this time; afterwards the default applies.
    pub deadline: u64,
    /// Buyer share chosen by the arbiter or the default rule, once resolved.
    /// `UNRESOLVED` while the dispute is still open.
    pub buyer_bps: u32,
    pub by_default: bool,
}

/// Sentinel for "arbiter has not ruled yet".
const UNRESOLVED: u32 = u32::MAX;

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Escrow {
    pub id: u64,
    pub buyer: Address,
    pub seller: Address,
    pub arbiter: Address,
    pub asset: Address,
    pub amount: i128,
    /// Paid out to the seller so far.
    pub released: i128,
    /// Returned to the buyer so far.
    pub refunded: i128,
    pub release_at: u64,
    pub arbitration_window: u64,
    pub status: EscrowStatus,
    pub created_at: u64,
    /// Maximum time by which the escrow must be claimed, after this it expires.
    pub expires_at: u64,
    /// Reference to any active or resolved dispute, keeping evidence separate.
    pub dispute_id: Option<u64>,
}

impl Escrow {
    pub fn remaining(&self) -> i128 {
        self.amount - self.released - self.refunded
    }

    fn role_of(&self, who: &Address) -> Option<PartyRole> {
        if *who == self.buyer {
            Some(PartyRole::Buyer)
        } else if *who == self.seller {
            Some(PartyRole::Seller)
        } else {
            None
        }
    }
}

/// A hash of an off-chain evidence file (photo, tracking page, chat log).
/// Only the hash is stored; files stay off-chain.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Evidence {
    pub party: Address,
    pub hash: BytesN<32>,
    pub submitted_at: u64,
}

#[contracttype]
#[derive(Clone)]
pub(crate) enum DataKey {
    Admin,
    Paused,
    Count,
    Escrow(u64),
    Dispute(u64),
    Evidence(u64),
    Insured(u64),
    InsurancePool(Address),
    Registry,
    MerchantEscrows(Address),
    DefaultArbitrationWindow,
    MerchantArbitrationWindow(Address),
    SchemaVersion,
    DisputeDeadlineLedger(u64),
    DisputeOpenedAtLedger(u64),
    LockUntil(u64),
    MinLockPeriod,
    DisputeEvidence(u64),
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowCreated {
    #[topic]
    pub id: u64,
    pub buyer: Address,
    pub seller: Address,
    pub amount: i128,
    pub release_at: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FundsReleased {
    #[topic]
    pub id: u64,
    pub to_seller: i128,
    pub to_buyer: i128,
    pub status: EscrowStatus,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeRaised {
    #[topic]
    pub id: u64,
    pub raised_by: Address,
    pub reason: DisputeReason,
    pub deadline: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EvidenceSubmitted {
    #[topic]
    pub id: u64,
    pub party: Address,
    pub hash: BytesN<32>,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DisputeResolved {
    #[topic]
    pub id: u64,
    pub buyer_bps: u32,
    pub by_default: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EscrowLockPeriodChanged {
    pub seconds: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StorageMigrated {
    pub from_version: u32,
    pub to_version: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ContractUpgraded {
    pub schema_version: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirectPayment {
    #[topic]
    pub buyer: Address,
    #[topic]
    pub seller: Address,
    pub asset: Address,
    pub amount: i128,
}

// Build metadata embedded in the wasm (SEP-0055), so anyone can trace a
// deployed contract back to its source; see scripts/verify.sh.
soroban_sdk::contractmeta!(key = "source_repo", val = "github:StellarPOS-App/contracts");
soroban_sdk::contractmeta!(key = "home_domain", val = "github.com/StellarPOS-App");
soroban_sdk::contractmeta!(key = "desc", val = "StellarPOS escrow service");

#[contract]
pub struct EscrowService;

#[contractimpl]
impl EscrowService {
    pub fn initialize(env: Env, admin: Address) -> Result<(), EscrowError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(EscrowError::AlreadyInitialized);
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage().instance().set(&DataKey::Count, &0u64);
        env.storage().instance().set(
            &DataKey::DefaultArbitrationWindow,
            &DEFAULT_ARBITRATION_WINDOW,
        );
        extend_instance(&env);
        Ok(())
    }

    /// Fast path for immediate direct payments when both buyer and seller
    /// agree to bypass escrow creation, storage writes, and separate release.
    pub fn pay_direct(
        env: Env,
        buyer: Address,
        seller: Address,
        asset: Address,
        amount: i128,
    ) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        if amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if buyer == seller {
            return Err(EscrowError::InvalidParties);
        }
        buyer.require_auth();
        seller.require_auth();

        token::Client::new(&env, &asset).transfer(&buyer, &seller, &amount);

        DirectPayment {
            buyer,
            seller,
            asset,
            amount,
        }
        .publish(&env);
        Ok(())
    }

    /// Opens an escrow and pulls `amount` from the buyer into the contract.
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        env: Env,
        buyer: Address,
        seller: Address,
        arbiter: Address,
        asset: Address,
        amount: i128,
        release_at: u64,
        arbitration_window: u64,
        expires_at: u64,
    ) -> Result<u64, EscrowError> {
        Self::require_not_paused(&env)?;
        buyer.require_auth();

        if amount <= 0 {
            return Err(EscrowError::InvalidAmount);
        }
        if buyer == seller
            || arbiter == buyer
            || arbiter == seller
            || arbiter == env.current_contract_address()
        {
            return Err(EscrowError::InvalidParties);
        }
        if let Some(registry) = env.storage().instance().get(&DataKey::Registry) {
            if !MerchantRegistryClient::new(&env, &registry)
                .is_active_merchant(&seller)
            {
                return Err(EscrowError::InactiveMerchant);
            }
        }
        let now = env.ledger().timestamp();
        let arbitration_window = if arbitration_window == 0 {
            Self::resolve_arbitration_window(&env, &seller)
        } else {
            arbitration_window
        };
        if release_at <= now
            || release_at
                < now
                    .checked_add(MIN_ESCROW_LOCK_PERIOD_SECONDS)
                    .ok_or(EscrowError::Overflow)?
            || expires_at <= release_at
            || !Self::valid_arbitration_window(arbitration_window)
        {
            return Err(EscrowError::InvalidSchedule);
        }

        token::Client::new(&env, &asset).transfer(&buyer, env.current_contract_address(), &amount);

        let id: u64 = env.storage().instance().get(&DataKey::Count).unwrap_or(0) + 1;
        let escrow = Escrow {
            id,
            buyer: buyer.clone(),
            seller: seller.clone(),
            arbiter,
            asset,
            amount,
            released: 0,
            refunded: 0,
            release_at,
            arbitration_window,
            status: EscrowStatus::Funded,
            created_at: now,
            expires_at,
            dispute_id: None,
        };
        Self::save(&env, &escrow);
        Self::track_merchant_escrow(&env, &seller, id)?;
        env.storage().instance().set(&DataKey::Count, &id);
        extend_instance(&env);

        EscrowCreated {
            id,
            buyer,
            seller,
            amount,
            release_at,
        }
        .publish(&env);
        Ok(id)
    }

    /// Opens an insured escrow. The seller opts in by authorizing this call;
    /// the buyer pays a 1% premium into the pool for this asset.
    #[allow(clippy::too_many_arguments)]
    pub fn create_insured(
        env: Env,
        buyer: Address,
        seller: Address,
        arbiter: Address,
        asset: Address,
        amount: i128,
        release_at: u64,
        arbitration_window: u64,
        expires_at: u64,
    ) -> Result<u64, EscrowError> {
        seller.require_auth();
        let premium = amount
            .checked_mul(INSURANCE_PREMIUM_BPS as i128)
            .ok_or(EscrowError::Overflow)?
            / 10_000;
        if premium <= 0 {
            return Err(EscrowError::InvalidAmount);
        }

        let id = Self::create(
            env.clone(),
            buyer.clone(),
            seller,
            arbiter,
            asset.clone(),
            amount,
            release_at,
            arbitration_window,
            expires_at,
        )?;
        token::Client::new(&env, &asset).transfer(&buyer, env.current_contract_address(), &premium);
        env.storage().persistent().set(&DataKey::Insured(id), &true);
        let pool_key = DataKey::InsurancePool(asset);
        let pool: i128 = env.storage().persistent().get(&pool_key).unwrap_or(0);
        let pool = pool.checked_add(premium).ok_or(EscrowError::Overflow)?;
        env.storage().persistent().set(&pool_key, &pool);
        extend_persistent(&env, &pool_key);
        extend_persistent(&env, &DataKey::Insured(id));
        Ok(id)
    }

    /// Returns the accounted insurance reserve for an asset.
    pub fn insurance_balance(env: Env, asset: Address) -> i128 {
        env.storage()
            .persistent()
            .get(&DataKey::InsurancePool(asset))
            .unwrap_or(0)
    }

    /// Buyer confirms delivery and releases everything left to the seller.
    pub fn release(env: Env, id: u64) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let mut escrow = Self::funded(&env, id)?;
        escrow.buyer.require_auth();
        Self::require_release_unlocked(&env, &escrow)?;
        let amount = escrow.remaining();
        Self::payout(&env, &mut escrow, amount, 0, EscrowStatus::Released);
        Ok(())
    }

    /// Buyer releases part of the escrow, e.g. per delivered milestone.
    pub fn release_partial(env: Env, id: u64, amount: i128) -> Result<i128, EscrowError> {
        Self::require_not_paused(&env)?;
        let mut escrow = Self::funded(&env, id)?;
        escrow.buyer.require_auth();
        Self::require_release_unlocked(&env, &escrow)?;
        if amount <= 0 || amount > escrow.remaining() {
            return Err(EscrowError::InvalidAmount);
        }
        let status = if amount == escrow.remaining() {
            EscrowStatus::Released
        } else {
            EscrowStatus::PartiallyReleased
        };
        Self::payout(&env, &mut escrow, amount, 0, status);
        Ok(escrow.remaining())
    }

    /// Alias for releasing a partial escrow amount to the seller while keeping
    /// the remaining balance locked under `EscrowStatus::PartiallyReleased`.
    pub fn partial_release(env: Env, escrow_id: u64, amount: i128) -> Result<i128, EscrowError> {
        Self::release_partial(env, escrow_id, amount)
    }

    /// Seller refunds part of an open escrow to the buyer (e.g., partial item return).
    pub fn partial_refund(env: Env, escrow_id: u64, amount: i128) -> Result<i128, EscrowError> {
        let mut escrow = Self::funded(&env, escrow_id)?;
        escrow.seller.require_auth();
        if amount <= 0 || amount > escrow.remaining() {
            return Err(EscrowError::InvalidAmount);
        }
        let status = if amount == escrow.remaining() {
            EscrowStatus::Refunded
        } else {
            EscrowStatus::PartiallyReleased
        };
        Self::payout(&env, &mut escrow, 0, amount, status);
        Ok(escrow.remaining())
    }

    /// Seller claims the remainder once `release_at` has passed without a
    /// dispute.
    pub fn claim(env: Env, id: u64) -> Result<(), EscrowError> {
        Self::require_not_paused(&env)?;
        let mut escrow = Self::funded(&env, id)?;
        escrow.seller.require_auth();
        let now = env.ledger().timestamp();
        if now < escrow.release_at {
            return Err(EscrowError::ReleaseNotDue);
        }
        // The escrow remains live through the exact release ledger close.
        // A claim is due only strictly after `release_at`, so a transaction at
        // the boundary is not incorrectly treated as expired (#119).
        let claim_after = escrow
            .release_at
            .checked_add(SETTLEMENT_GRACE_PERIOD)
            .ok_or(EscrowError::Overflow)?;
        if now > claim_after {
            return Err(EscrowError::ReleaseNotDue);
        }
        if now > escrow.expires_at {
            return Err(EscrowError::EscrowExpired);
        }
        let amount = escrow.remaining();
        Self::payout(&env, &mut escrow, amount, 0, EscrowStatus::Released);
        Ok(())
    }

    /// Seller cancels the order and returns the remainder to the buyer.
    /// Allowed even while paused: returning funds is always safe.
    pub fn refund(env: Env, id: u64) -> Result<(), EscrowError> {
        let mut escrow = Self::funded(&env, id)?;
        escrow.seller.require_auth();
        let amount = escrow.remaining();
        Self::payout(&env, &mut escrow, 0, amount, EscrowStatus::Refunded);
        Ok(())
    }

    /// Anyone can refund the remaining funds to the buyer once the escrow
    /// deadline has passed.
    pub fn claim_expired(env: Env, id: u64) -> Result<(), EscrowError> {
        let mut escrow = Self::funded(&env, id)?;
        if env.ledger().timestamp() <= escrow.expires_at {
            return Err(EscrowError::DeadlineNotPassed);
        }
        let amount = escrow.remaining();
        Self::payout(&env, &mut escrow, 0, amount, EscrowStatus::ExpiredRefunded);
        Ok(())
    }

    /// Configures the registry that is allowed to cancel a merchant's active
    /// escrows during deregistration.
    pub fn set_registry(env: Env, registry: Address) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Registry, &registry);
        extend_instance(&env);
        Ok(())
    }

    /// Sets the default dispute window. Passing zero to `create` uses this
    /// value, while an explicit non-zero value remains a per-escrow override.
    pub fn set_default_arbitration_window(env: Env, window: u64) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        if !Self::valid_arbitration_window(window) {
            return Err(EscrowError::InvalidSchedule);
        }
        env.storage()
            .instance()
            .set(&DataKey::DefaultArbitrationWindow, &window);
        extend_instance(&env);
        Ok(())
    }

    /// Sets a merchant-specific default dispute window.
    pub fn set_merchant_arbitration_window(
        env: Env,
        merchant: Address,
        window: u64,
    ) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        if !Self::valid_arbitration_window(window) {
            return Err(EscrowError::InvalidSchedule);
        }
        let key = DataKey::MerchantArbitrationWindow(merchant);
        env.storage().persistent().set(&key, &window);
        extend_persistent(&env, &key);
        Ok(())
    }

    pub fn arbitration_window(env: Env, merchant: Address) -> u64 {
        Self::resolve_arbitration_window(&env, &merchant)
    }

    /// Refunds all funded or disputed escrows belonging to a deregistered
    /// merchant. Contract authorization is checked against the configured
    /// registry, so callers cannot impersonate the registry account.
    pub fn cancel_for_merchant(env: Env, merchant: Address) -> u32 {
        let registry: Address = env
            .storage()
            .instance()
            .get(&DataKey::Registry)
            .expect("escrow registry is not configured");
        registry.require_auth();
        let key = DataKey::MerchantEscrows(merchant);
        let ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(&env));
        let mut cancelled = 0;
        for id in ids.iter() {
            if let Ok(mut escrow) = Self::load(&env, id) {
                if matches!(
                    escrow.status,
                    EscrowStatus::Funded | EscrowStatus::PartiallyReleased | EscrowStatus::Disputed
                ) {
                    let amount = escrow.remaining();
                    Self::payout(&env, &mut escrow, 0, amount, EscrowStatus::Refunded);
                    cancelled += 1;
                }
            }
        }
        cancelled
    }

    // ---------------------------------------------------------------------
    // Disputes
    // ---------------------------------------------------------------------

    pub fn raise_dispute(
        env: Env,
        party: Address,
        id: u64,
        reason: DisputeReason,
        evidence: Option<BytesN<32>>,
    ) -> Result<u64, EscrowError> {
        Self::require_not_paused(&env)?;
        party.require_auth();
        let mut escrow = Self::funded(&env, id)?;
        let role = escrow.role_of(&party).ok_or(EscrowError::NotParty)?;
        if !reason.can_be_raised_by(role) {
            return Err(EscrowError::ReasonNotAllowed);
        }
        let now = env.ledger().timestamp();
        // Buyers must dispute before auto-release kicks in. Sellers may
        // dispute any time while funded, to get a ruling sooner than
        // release_at (e.g. a buyer blocking a partial release).
        let window_open = match role {
            PartyRole::Buyer => {
                now <= escrow
                    .release_at
                    .checked_add(SETTLEMENT_GRACE_PERIOD)
                    .ok_or(EscrowError::Overflow)?
            }
            PartyRole::Seller => true,
        };
        if !window_open {
            return Err(EscrowError::DisputeWindowClosed);
        }

        let deadline = now
            .checked_add(escrow.arbitration_window)
            .ok_or(EscrowError::Overflow)?
            .max(Self::lock_until(&env, &escrow));
        
        // Store the ledger sequence when the dispute was opened
        let opened_at_ledger = env.ledger().sequence();
        let opened_key = DataKey::DisputeOpenedAtLedger(id);
        env.storage()
            .persistent()
            .set(&opened_key, &opened_at_ledger);
        extend_persistent(&env, &opened_key);
        
        escrow.status = EscrowStatus::Disputed;
        escrow.dispute_id = Some(id);
        Self::save(&env, &escrow);
        Self::save_dispute(
            &env,
            id,
            &Dispute {
                raised_by: party.clone(),
                reason,
                raised_at: now,
                deadline,
                buyer_bps: UNRESOLVED,
                by_default: false,
            },
        );
        if let Some(hash) = evidence {
            Self::push_evidence(&env, id, &party, hash)?;
        }

        DisputeRaised {
            id,
            raised_by: party,
            reason,
            deadline,
        }
        .publish(&env);
        Ok(deadline)
    }

    pub fn submit_evidence(
        env: Env,
        party: Address,
        id: u64,
        hash: BytesN<32>,
    ) -> Result<u32, EscrowError> {
        party.require_auth();
        let escrow = Self::load(&env, id)?;
        if escrow.status != EscrowStatus::Disputed {
            return Err(EscrowError::InvalidStatus);
        }
        escrow.role_of(&party).ok_or(EscrowError::NotParty)?;
        Self::push_evidence(&env, id, &party, hash)
    }

    /// Arbiter splits the remaining funds: `buyer_bps` of it back to the
    /// buyer, the rest to the seller.
    pub fn resolve(env: Env, id: u64, buyer_bps: u32) -> Result<(), EscrowError> {
        let escrow = Self::disputed(&env, id)?;
        escrow.arbiter.require_auth();
        let dispute = Self::load_dispute(&env, id)?;
        if Self::dispute_deadline_passed(&env, id, &dispute)? {
            return Err(EscrowError::DeadlinePassed);
        }
        Self::settle_dispute(&env, escrow, dispute, buyer_bps, false)
    }

    /// Applies the default ruling once the arbiter has missed the deadline.
    /// Callable by anyone, so funds can never be stranded.
    pub fn resolve_by_default(env: Env, id: u64) -> Result<u32, EscrowError> {
        let escrow = Self::disputed(&env, id)?;
        let dispute = Self::load_dispute(&env, id)?;
        if !Self::dispute_deadline_passed(&env, id, &dispute)? {
            return Err(EscrowError::DeadlineNotPassed);
        }
        let bps = dispute.reason.default_buyer_bps();
        Self::settle_dispute(&env, escrow, dispute, bps, true)?;
        Ok(bps)
    }

    // ---------------------------------------------------------------------
    // Admin and views
    // ---------------------------------------------------------------------

    pub fn migrate(env: Env) -> Result<u32, EscrowError> {
        Self::admin(&env)?.require_auth();
        Self::migrate_storage(&env)
    }

    pub fn upgrade(env: Env, wasm_hash: BytesN<32>) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        let version = Self::migrate_storage(&env)?;
        env.deployer().update_current_contract_wasm(wasm_hash);
        ContractUpgraded {
            schema_version: version,
        }
        .publish(&env);
        Ok(())
    }

    pub fn schema_version(env: Env) -> u32 {
        env.storage()
            .instance()
            .get(&DataKey::SchemaVersion)
            .unwrap_or(0)
    }

    pub fn pause(env: Env) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Paused, &true);
        Ok(())
    }

    pub fn unpause(env: Env) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Paused, &false);
        Ok(())
    }

    pub fn set_min_lock_period(env: Env, seconds: u64) -> Result<(), EscrowError> {
        Self::admin(&env)?.require_auth();
        if seconds < MIN_ESCROW_LOCK_PERIOD {
            return Err(EscrowError::InvalidSchedule);
        }
        env.storage()
            .instance()
            .set(&DataKey::MinLockPeriod, &seconds);
        extend_instance(&env);
        EscrowLockPeriodChanged { seconds }.publish(&env);
        Ok(())
    }

    pub fn min_lock_period(env: Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::MinLockPeriod)
            .unwrap_or(MIN_ESCROW_LOCK_PERIOD)
    }

    pub fn get_escrow(env: Env, id: u64) -> Result<Escrow, EscrowError> {
        Self::load(&env, id)
    }

    pub fn get_dispute(env: Env, id: u64) -> Result<Dispute, EscrowError> {
        Self::load_dispute(&env, id)
    }

    pub fn get_evidence(env: Env, id: u64) -> Vec<Evidence> {
        let dispute_id = Self::load(&env, id)
            .ok()
            .and_then(|escrow| escrow.dispute_id)
            .unwrap_or(id);
        dispute::load_evidence(&env, dispute_id).items
    }

    /// Explicitly loads [`dispute::DisputeEvidence`] stored under `dispute_id`.
    pub fn get_dispute_evidence(env: Env, dispute_id: u64) -> dispute::DisputeEvidence {
        dispute::load_evidence(&env, dispute_id)
    }

    pub fn escrow_count(env: Env) -> u64 {
        env.storage().instance().get(&DataKey::Count).unwrap_or(0)
    }

    // ---------------------------------------------------------------------
    // Internals
    // ---------------------------------------------------------------------

    fn migrate_storage(env: &Env) -> Result<u32, EscrowError> {
        let from: u32 = env
            .storage()
            .instance()
            .get(&DataKey::SchemaVersion)
            .unwrap_or(0);
        if from > CURRENT_SCHEMA_VERSION {
            return Err(EscrowError::UnsupportedSchemaVersion);
        }
        if from < CURRENT_SCHEMA_VERSION {
            env.storage()
                .instance()
                .set(&DataKey::SchemaVersion, &CURRENT_SCHEMA_VERSION);
            extend_instance(env);
            StorageMigrated {
                from_version: from,
                to_version: CURRENT_SCHEMA_VERSION,
            }
            .publish(env);
        }
        Ok(CURRENT_SCHEMA_VERSION)
    }

    fn seconds_to_ledgers(seconds: u64) -> Result<u32, EscrowError> {
        let ledgers = seconds
            .checked_add(LEDGER_CLOSE_SECONDS - 1)
            .ok_or(EscrowError::Overflow)?
            / LEDGER_CLOSE_SECONDS;
        u32::try_from(ledgers).map_err(|_| EscrowError::Overflow)
    }

    fn dispute_deadline_passed(env: &Env, id: u64, dispute: &Dispute) -> Result<bool, EscrowError> {
        let opened_key = DataKey::DisputeOpenedAtLedger(id);
        if let Some(opened_at_ledger) = env.storage().persistent().get::<_, u32>(&opened_key) {
            extend_persistent(env, &opened_key);
            // Calculate deadline as opened_at_ledger + duration in ledgers
            // Get the escrow to access arbitration_window
            let escrow = Self::load(env, id)?;
            let duration_ledgers = Self::seconds_to_ledgers(escrow.arbitration_window)?;
            let deadline_ledger = opened_at_ledger
                .checked_add(duration_ledgers)
                .ok_or(EscrowError::Overflow)?;
            return Ok(env.ledger().sequence() > deadline_ledger);
        }
        // Legacy fallback: check deadline_ledger if it exists
        let legacy_key = DataKey::DisputeDeadlineLedger(id);
        if let Some(deadline_ledger) = env.storage().persistent().get::<_, u32>(&legacy_key) {
            extend_persistent(env, &legacy_key);
            return Ok(env.ledger().sequence() > deadline_ledger);
        }
        // Final fallback: use timestamp-based deadline
        Ok(env.ledger().timestamp() > dispute.deadline)
    }

    fn admin(env: &Env) -> Result<Address, EscrowError> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(EscrowError::NotInitialized)
    }

    fn valid_arbitration_window(window: u64) -> bool {
        (MIN_ARBITRATION_WINDOW..=MAX_ARBITRATION_WINDOW).contains(&window)
    }

    fn resolve_arbitration_window(env: &Env, merchant: &Address) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::MerchantArbitrationWindow(merchant.clone()))
            .or_else(|| {
                env.storage()
                    .instance()
                    .get(&DataKey::DefaultArbitrationWindow)
            })
            .unwrap_or(DEFAULT_ARBITRATION_WINDOW)
    }

    fn track_merchant_escrow(env: &Env, merchant: &Address, id: u64) -> Result<(), EscrowError> {
        let key = DataKey::MerchantEscrows(merchant.clone());
        let mut ids: Vec<u64> = env
            .storage()
            .persistent()
            .get(&key)
            .unwrap_or_else(|| Vec::new(env));
        if ids.len() >= MAX_ESCROWS_PER_MERCHANT {
            return Err(EscrowError::MerchantEscrowLimit);
        }
        ids.push_back(id);
        env.storage().persistent().set(&key, &ids);
        extend_persistent(env, &key);
        Ok(())
    }

    fn require_not_paused(env: &Env) -> Result<(), EscrowError> {
        if env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false)
        {
            return Err(EscrowError::Paused);
        }
        Ok(())
    }

    fn lock_until(env: &Env, escrow: &Escrow) -> u64 {
        env.storage()
            .persistent()
            .get(&DataKey::LockUntil(escrow.id))
            .unwrap_or_else(|| escrow.created_at.saturating_add(MIN_ESCROW_LOCK_PERIOD))
    }

    fn require_release_unlocked(env: &Env, escrow: &Escrow) -> Result<(), EscrowError> {
        if env.ledger().timestamp() < Self::lock_until(env, escrow) {
            return Err(EscrowError::ReleaseNotDue);
        }
        Ok(())
    }

    fn settle_dispute(
        env: &Env,
        mut escrow: Escrow,
        mut dispute: Dispute,
        buyer_bps: u32,
        by_default: bool,
    ) -> Result<(), EscrowError> {
        let remaining = escrow.remaining();
        let to_buyer = bps_of(remaining, buyer_bps).ok_or(EscrowError::InvalidSplit)?;
        let to_seller = remaining - to_buyer;
        if to_seller > 0 || to_buyer > 0 {
            Self::require_release_unlocked(env, &escrow)?;
        }
        if to_buyer > 0
            && env
                .storage()
                .persistent()
                .get::<_, bool>(&DataKey::Insured(escrow.id))
                .unwrap_or(false)
        {
            let cap = bps_of(escrow.amount, INSURANCE_COVERAGE_BPS).ok_or(EscrowError::Overflow)?;
            let pool_key = DataKey::InsurancePool(escrow.asset.clone());
            let pool: i128 = env.storage().persistent().get(&pool_key).unwrap_or(0);
            let cover = to_buyer.min(cap).min(pool);
            if cover > 0 {
                token::Client::new(env, &escrow.asset).transfer(
                    &env.current_contract_address(),
                    &escrow.seller,
                    &cover,
                );
                let new_pool = pool.checked_sub(cover).ok_or(EscrowError::Overflow)?;
                env.storage().persistent().set(&pool_key, &new_pool);
                extend_persistent(env, &pool_key);
            }
        }
        dispute.buyer_bps = buyer_bps;
        dispute.by_default = by_default;
        Self::save_dispute(env, escrow.id, &dispute);
        Self::payout(
            env,
            &mut escrow,
            to_seller,
            to_buyer,
            EscrowStatus::Resolved,
        );
        DisputeResolved {
            id: escrow.id,
            buyer_bps,
            by_default,
        }
        .publish(env);
        Ok(())
    }

    /// Moves funds out of the contract and records the new state.
    fn payout(
        env: &Env,
        escrow: &mut Escrow,
        to_seller: i128,
        to_buyer: i128,
        status: EscrowStatus,
    ) {
        let token = token::Client::new(env, &escrow.asset);
        let this = env.current_contract_address();
        
        // Verify contract has sufficient balance before attempting transfers
        let required = to_seller.saturating_add(to_buyer);
        let balance = token.balance(&this);
        if balance < required {
            panic!("Insufficient token balance for payout");
        }
        
        if to_seller > 0 {
            token.transfer(&this, &escrow.seller, &to_seller);
        }
        if to_buyer > 0 {
            token.transfer(&this, &escrow.buyer, &to_buyer);
        }
        escrow.released += to_seller;
        escrow.refunded += to_buyer;
        escrow.status = status;
        Self::save(env, escrow);
        if status != EscrowStatus::Funded {
            env.storage()
                .persistent()
                .remove(&DataKey::LockUntil(escrow.id));
        }
        FundsReleased {
            id: escrow.id,
            to_seller,
            to_buyer,
            status,
        }
        .publish(env);
    }

    fn push_evidence(
        env: &Env,
        id: u64,
        party: &Address,
        hash: BytesN<32>,
    ) -> Result<u32, EscrowError> {
        dispute::append_evidence(env, id, party, hash)
    }

    fn funded(env: &Env, id: u64) -> Result<Escrow, EscrowError> {
        let escrow = Self::load(env, id)?;
        if !matches!(
            escrow.status,
            EscrowStatus::Funded | EscrowStatus::PartiallyReleased
        ) {
            return Err(EscrowError::InvalidStatus);
        }
        Ok(escrow)
    }

    fn disputed(env: &Env, id: u64) -> Result<Escrow, EscrowError> {
        let escrow = Self::load(env, id)?;
        if escrow.status != EscrowStatus::Disputed {
            return Err(EscrowError::InvalidStatus);
        }
        Ok(escrow)
    }

    fn load_dispute(env: &Env, id: u64) -> Result<Dispute, EscrowError> {
        env.storage()
            .persistent()
            .get(&DataKey::Dispute(id))
            .ok_or(EscrowError::InvalidStatus)
    }

    fn save_dispute(env: &Env, id: u64, dispute: &Dispute) {
        let key = DataKey::Dispute(id);
        env.storage().persistent().set(&key, dispute);
        extend_persistent(env, &key);
    }

    fn load(env: &Env, id: u64) -> Result<Escrow, EscrowError> {
        let key = DataKey::Escrow(id);
        let escrow = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(EscrowError::EscrowNotFound)?;
        extend_persistent(env, &key);
        let lock_key = DataKey::LockUntil(id);
        if env.storage().persistent().has(&lock_key) {
            extend_persistent(env, &lock_key);
        }
        Ok(escrow)
    }

    fn save(env: &Env, escrow: &Escrow) {
        let key = DataKey::Escrow(escrow.id);
        env.storage().persistent().set(&key, escrow);
        extend_persistent(env, &key);
    }
}

#[cfg(test)]
mod test;
