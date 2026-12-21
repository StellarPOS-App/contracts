//! Loyalty program.
//!
//! Each merchant runs its own points program. Points accrue on purchases,
//! either automatically when the payment processor settles a sale, or
//! manually by the merchant for off-chain sales (cash, card). Customers
//! redeem points with the merchant for discounts.
//!
//! Tiers are automatic: a customer's tier is derived from the *lifetime*
//! points they have earned with a merchant (redeeming never demotes them),
//! and higher tiers earn at a multiplier. Points and lifetime totals expire
//! after a configurable period of inactivity (one year by default), which
//! resets the balance and recalculates the tier from zero.
//!
//! | Tier     | Lifetime points | Earn multiplier |
//! |----------|-----------------|-----------------|
//! | Bronze   | 0               | 1.00x           |
//! | Silver   | 1,000           | 1.10x           |
//! | Gold     | 5,000           | 1.25x           |
//! | Platinum | 20,000          | 1.50x           |

// StorageSchema
// Key                         | Type                    | TTL class  | Notes
// ----------------------------|-------------------------|------------|------
// Admin                       | Address                 | instance   |
// Processor                   | Address                 | instance   | legacy single processor
// Processors                  | Vec<Address>            | instance   | allowlist
// Paused                      | bool                    | instance   |
// Program(Address)            | Program                 | persistent |
// ExpiryPeriod                | u64                     | instance   | seconds; 0 disables expiry
// Account(Address, Address)   | Account                 | persistent | merchant, customer
// FrozenAccount(Address, Address) | bool                | persistent | freeze flag
//
// TTL: instance ~30d, persistent ~90d (shared::extend_*).
// Migration: new keys are backward-compatible; retypes need a coordinated upgrade.

#![no_std]

use shared::{bps_of, extend_instance, extend_persistent, BPS_DENOMINATOR};
use soroban_sdk::{
    contract, contracterror, contractevent, contractimpl, contracttype, Address, Env, String, Vec,
};

/// Most payment processors allowed to accrue at once (e.g. old and new
/// during an upgrade).
pub const MAX_PROCESSORS: u32 = 5;

pub const SILVER_THRESHOLD: u64 = 1_000;
pub const GOLD_THRESHOLD: u64 = 5_000;
pub const PLATINUM_THRESHOLD: u64 = 20_000;
/// Default inactivity period before points and lifetime totals expire.
pub const DEFAULT_EXPIRY_PERIOD: u64 = 365 * 24 * 60 * 60;

#[contracterror]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
#[repr(u32)]
pub enum LoyaltyError {
    AlreadyInitialized = 1,
    NotInitialized = 2,
    Paused = 3,
    NotEnrolled = 4,
    AlreadyEnrolled = 5,
    InvalidRate = 6,
    InvalidAmount = 7,
    InsufficientPoints = 8,
    Unauthorized = 9,
    Overflow = 10,
    TooManyProcessors = 11,
    ProcessorNotFound = 12,
    AccountFrozen = 13,
    RewardNotFound = 14,
    RewardUnavailable = 15,
    AccountNotFound = 16,
}

#[contracttype]
#[derive(Copy, Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub enum Tier {
    Bronze,
    Silver,
    Gold,
    Platinum,
}

impl Tier {
    pub fn for_lifetime(lifetime: u64) -> Tier {
        if lifetime >= PLATINUM_THRESHOLD {
            Tier::Platinum
        } else if lifetime >= GOLD_THRESHOLD {
            Tier::Gold
        } else if lifetime >= SILVER_THRESHOLD {
            Tier::Silver
        } else {
            Tier::Bronze
        }
    }

    pub fn multiplier_bps(self) -> u32 {
        match self {
            Tier::Bronze => 10_000,
            Tier::Silver => 11_000,
            Tier::Gold => 12_500,
            Tier::Platinum => 15_000,
        }
    }
}

/// A merchant's program configuration.
#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Program {
    /// Points earned per whole unit of the sale asset at Bronze tier.
    pub points_per_unit: u32,
    /// Token decimals (7 for typical Stellar assets, 0 for whole-unit tokens).
    pub decimals: u32,
    pub active: bool,
}

#[contracttype]
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Account {
    pub points: u64,
    pub lifetime: u64,
    /// Timestamp of the last accrual, redemption or correction. `None` marks
    /// a legacy record created before expiry existed; its clock starts on the
    /// next activity.
    pub last_activity: Option<u64>,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountView {
    pub points: u64,
    pub lifetime: u64,
    pub tier: Tier,
    /// Lifetime points still needed for the next tier; 0 at Platinum.
    pub to_next_tier: u64,
}

#[contracttype]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reward {
    pub id: u64,
    pub name: String,
    pub points_cost: u64,
    pub available_quantity: u32,
}

#[contracttype]
#[derive(Clone)]
enum DataKey {
    Admin,
    /// Single processor written by versions before the allowlist; still
    /// honored so upgraded deployments keep working.
    Processor,
    Processors,
    Paused,
    ExpiryPeriod,
    Program(Address),
    Account(Address, Address),
    FrozenAccount(Address, Address),
    RewardCount(Address),
    Reward(Address, u64),
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PointsEarned {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub points: u64,
    pub tier: Tier,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PointsRedeemed {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub points: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PointsCorrected {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub delta: i64,
    pub balance: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ProcessorAccess {
    #[topic]
    pub processor: Address,
    pub allowed: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TierChanged {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub tier: Tier,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExpiryPeriodChanged {
    pub expiry_period: u64,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AccountFreezeChanged {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub frozen: bool,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RewardClaimed {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub customer: Address,
    pub reward_id: u64,
    pub points_cost: u64,
    pub remaining_quantity: u32,
}

#[contractevent]
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PointsTransferred {
    #[topic]
    pub merchant: Address,
    #[topic]
    pub from: Address,
    pub to: Address,
    pub points: u64,
}

/// Points earned for `amount` at `tier`: whole units times the program rate,
/// boosted by the tier multiplier. `None` on overflow.
fn points_for(program: &Program, tier: Tier, amount: i128) -> Option<u64> {
    let unit = 10i128.checked_pow(program.decimals)?;
    let base = amount.checked_mul(program.points_per_unit as i128)? / unit;
    let bonus_bps = tier.multiplier_bps().checked_sub(BPS_DENOMINATOR)?;
    let bonus = bps_of(base, bonus_bps)?;
    let boosted = base.checked_add(bonus)?;
    u64::try_from(boosted).ok()
}

// Build metadata embedded in the wasm (SEP-0055), so anyone can trace a
// deployed contract back to its source; see scripts/verify.sh.
soroban_sdk::contractmeta!(key = "source_repo", val = "github:StellarPOS-App/contracts");
soroban_sdk::contractmeta!(key = "home_domain", val = "github.com/StellarPOS-App");
soroban_sdk::contractmeta!(key = "desc", val = "StellarPOS loyalty program");

#[contract]
pub struct LoyaltyProgram;

#[contractimpl]
impl LoyaltyProgram {
    pub fn initialize(env: Env, admin: Address) -> Result<(), LoyaltyError> {
        if env.storage().instance().has(&DataKey::Admin) {
            return Err(LoyaltyError::AlreadyInitialized);
        }
        admin.require_auth();
        env.storage().instance().set(&DataKey::Admin, &admin);
        env.storage().instance().set(&DataKey::Paused, &false);
        env.storage()
            .instance()
            .set(&DataKey::ExpiryPeriod, &DEFAULT_EXPIRY_PERIOD);
        extend_instance(&env);
        Ok(())
    }

    /// Allows a payment processor contract to accrue points on settled
    /// sales. Several can be allowed at once, so a new processor can go live
    /// before the old one is retired. Adding one twice is a no-op.
    pub fn add_processor(env: Env, processor: Address) -> Result<(), LoyaltyError> {
        Self::admin(&env)?.require_auth();
        let mut list = Self::processors(env.clone());
        if list.contains(&processor) {
            return Ok(());
        }
        if list.len() >= MAX_PROCESSORS {
            return Err(LoyaltyError::TooManyProcessors);
        }
        list.push_back(processor.clone());
        Self::save_processors(&env, &list);
        ProcessorAccess {
            processor,
            allowed: true,
        }
        .publish(&env);
        Ok(())
    }

    /// Revokes a processor's access immediately, e.g. after retiring it or
    /// if it is compromised.
    pub fn remove_processor(env: Env, processor: Address) -> Result<(), LoyaltyError> {
        Self::admin(&env)?.require_auth();
        let mut list = Self::processors(env.clone());
        let index = list
            .first_index_of(&processor)
            .ok_or(LoyaltyError::ProcessorNotFound)?;
        list.remove(index);
        Self::save_processors(&env, &list);
        ProcessorAccess {
            processor,
            allowed: false,
        }
        .publish(&env);
        Ok(())
    }

    /// Backwards-compatible name for add_processor.
    pub fn set_processor(env: Env, processor: Address) -> Result<(), LoyaltyError> {
        Self::add_processor(env, processor)
    }

    /// Processors currently allowed to accrue points.
    pub fn processors(env: Env) -> Vec<Address> {
        let storage = env.storage().instance();
        let mut list: Vec<Address> = storage
            .get(&DataKey::Processors)
            .unwrap_or_else(|| Vec::new(&env));
        if let Some(legacy) = storage.get::<_, Address>(&DataKey::Processor) {
            if !list.contains(&legacy) {
                list.push_front(legacy);
            }
        }
        list
    }

    pub fn pause(env: Env) -> Result<(), LoyaltyError> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Paused, &true);
        Ok(())
    }

    pub fn unpause(env: Env) -> Result<(), LoyaltyError> {
        Self::admin(&env)?.require_auth();
        env.storage().instance().set(&DataKey::Paused, &false);
        Ok(())
    }

    /// Sets how long an account may be inactive before its points and tier
    /// expire. Zero disables expiry.
    pub fn set_expiry_period(env: Env, expiry_period: u64) -> Result<(), LoyaltyError> {
        Self::admin(&env)?.require_auth();
        env.storage()
            .instance()
            .set(&DataKey::ExpiryPeriod, &expiry_period);
        extend_instance(&env);
        ExpiryPeriodChanged { expiry_period }.publish(&env);
        Ok(())
    }

    /// Current inactivity period before points expire.
    pub fn expiry_period(env: Env) -> u64 {
        Self::expiry_period_secs(&env)
    }

    // ---------------------------------------------------------------------
    // Merchant program management
    // ---------------------------------------------------------------------

    pub fn enroll(
        env: Env,
        merchant: Address,
        points_per_unit: u32,
        decimals: u32,
    ) -> Result<(), LoyaltyError> {
        Self::require_not_paused(&env)?;
        merchant.require_auth();
        let key = DataKey::Program(merchant);
        if env.storage().persistent().has(&key) {
            return Err(LoyaltyError::AlreadyEnrolled);
        }
        Self::validate_rate(points_per_unit, decimals)?;
        let program = Program {
            points_per_unit,
            decimals,
            active: true,
        };
        env.storage().persistent().set(&key, &program);
        extend_persistent(&env, &key);
        Ok(())
    }

    pub fn configure(
        env: Env,
        merchant: Address,
        points_per_unit: u32,
        decimals: u32,
        active: bool,
    ) -> Result<(), LoyaltyError> {
        merchant.require_auth();
        Self::validate_rate(points_per_unit, decimals)?;
        let key = DataKey::Program(merchant.clone());
        Self::program(&env, &merchant)?;
        env.storage().persistent().set(
            &key,
            &Program {
                points_per_unit,
                decimals,
                active,
            },
        );
        extend_persistent(&env, &key);
        Ok(())
    }

    /// Prevents a customer from redeeming points with this merchant.
    pub fn freeze_account(
        env: Env,
        merchant: Address,
        customer: Address,
    ) -> Result<(), LoyaltyError> {
        merchant.require_auth();
        Self::program(&env, &merchant)?;
        let key = DataKey::FrozenAccount(merchant.clone(), customer.clone());
        env.storage().persistent().set(&key, &true);
        extend_persistent(&env, &key);
        AccountFreezeChanged {
            merchant,
            customer,
            frozen: true,
        }
        .publish(&env);
        Ok(())
    }

    /// Restores redemption access for a previously frozen customer.
    pub fn unfreeze_account(
        env: Env,
        merchant: Address,
        customer: Address,
    ) -> Result<(), LoyaltyError> {
        merchant.require_auth();
        Self::program(&env, &merchant)?;
        let key = DataKey::FrozenAccount(merchant.clone(), customer.clone());
        env.storage().persistent().remove(&key);
        AccountFreezeChanged {
            merchant,
            customer,
            frozen: false,
        }
        .publish(&env);
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Earning and redeeming
    // ---------------------------------------------------------------------

    /// Credits points for a purchase of `amount` (smallest units).
    ///
    /// `caller` must be either the registered payment processor contract or
    /// the merchant itself. Returns the points credited; returns 0 without
    /// failing when the merchant has no active program, so a processor can
    /// call this unconditionally on every sale.
    pub fn accrue(
        env: Env,
        caller: Address,
        merchant: Address,
        customer: Address,
        amount: i128,
    ) -> Result<u64, LoyaltyError> {
        Self::require_not_paused(&env)?;
        caller.require_auth();
        if caller != merchant && !Self::processors(env.clone()).contains(&caller) {
            return Err(LoyaltyError::Unauthorized);
        }
        if amount <= 0 {
            return Err(LoyaltyError::InvalidAmount);
        }

        let program = Self::program(&env, &merchant)?;
        if !program.active {
            return Ok(0);
        }

        let now = env.ledger().timestamp();
        let key = DataKey::Account(merchant.clone(), customer.clone());
        let mut account: Account = env.storage().persistent().get(&key).unwrap_or_default();
        let old_tier = Tier::for_lifetime(account.lifetime);
        let expired = Self::is_expired(&env, &account);
        if expired {
            // Expired points and tier history are cleared before the new
            // purchase is priced, so it earns at the Bronze rate.
            account.points = 0;
            account.lifetime = 0;
        }
        let tier_before = Tier::for_lifetime(account.lifetime);

        let points = points_for(&program, tier_before, amount).ok_or(LoyaltyError::Overflow)?;
        if points == 0 {
            if expired {
                account.last_activity = Some(now);
                env.storage().persistent().set(&key, &account);
                extend_persistent(&env, &key);
                if old_tier != tier_before {
                    TierChanged {
                        merchant,
                        customer,
                        tier: tier_before,
                    }
                    .publish(&env);
                }
            }
            return Ok(0);
        }

        account.points = account
            .points
            .checked_add(points)
            .ok_or(LoyaltyError::Overflow)?;
        account.lifetime = account
            .lifetime
            .checked_add(points)
            .ok_or(LoyaltyError::Overflow)?;
        account.last_activity = Some(now);
        env.storage().persistent().set(&key, &account);
        extend_persistent(&env, &key);

        let tier_after = Tier::for_lifetime(account.lifetime);
        PointsEarned {
            merchant: merchant.clone(),
            customer: customer.clone(),
            points,
            tier: tier_after,
        }
        .publish(&env);
        if tier_after != old_tier {
            TierChanged {
                merchant,
                customer,
                tier: tier_after,
            }
            .publish(&env);
        }
        Ok(points)
    }

    /// Spends `points` from the customer's balance with `merchant`. Both the
    /// customer and the merchant sign: the customer consents to spending, the
    /// merchant commits to honoring the discount.
    pub fn redeem(
        env: Env,
        merchant: Address,
        customer: Address,
        points: u64,
    ) -> Result<u64, LoyaltyError> {
        Self::require_not_paused(&env)?;
        customer.require_auth();
        merchant.require_auth();
        if points == 0 {
            return Err(LoyaltyError::InvalidAmount);
        }
        Self::program(&env, &merchant)?;

        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::FrozenAccount(merchant.clone(), customer.clone()))
            .unwrap_or(false)
        {
            return Err(LoyaltyError::AccountFrozen);
        }

        let key = DataKey::Account(merchant.clone(), customer.clone());
        let mut account: Account = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(LoyaltyError::InsufficientPoints)?;
        if Self::is_expired(&env, &account) || account.points < points {
            return Err(LoyaltyError::InsufficientPoints);
        }
        account.points -= points;
        account.last_activity = Some(env.ledger().timestamp());
        env.storage().persistent().set(&key, &account);
        extend_persistent(&env, &key);

        PointsRedeemed {
            merchant,
            customer,
            points,
        }
        .publish(&env);
        Ok(account.points)
    }

    /// Applies a merchant-authorized correction to a customer's spendable
    /// points balance. Corrections never change lifetime points or tier
    /// history, and a negative correction cannot exceed the current balance.
    pub fn correct_points(
        env: Env,
        merchant: Address,
        customer: Address,
        delta: i64,
    ) -> Result<u64, LoyaltyError> {
        Self::require_not_paused(&env)?;
        merchant.require_auth();
        if delta == 0 {
            return Err(LoyaltyError::InvalidAmount);
        }
        Self::program(&env, &merchant)?;

        let key = DataKey::Account(merchant.clone(), customer.clone());
        let mut account: Account = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(LoyaltyError::NotEnrolled)?;
        if Self::is_expired(&env, &account) {
            account.points = 0;
            account.lifetime = 0;
        }
        if delta < 0 {
            let deduction = delta.unsigned_abs();
            if deduction > account.points {
                return Err(LoyaltyError::InsufficientPoints);
            }
            account.points -= deduction;
        } else {
            account.points = account
                .points
                .checked_add(delta as u64)
                .ok_or(LoyaltyError::Overflow)?;
        }
        account.last_activity = Some(env.ledger().timestamp());
        env.storage().persistent().set(&key, &account);
        extend_persistent(&env, &key);
        PointsCorrected {
            merchant,
            customer,
            delta,
            balance: account.points,
        }
        .publish(&env);
        Ok(account.points)
    }

    /// Transfers spendable points from `from` to `to` within `merchant`'s
    /// program. Both the sender and merchant authorize the transfer; `to`'s
    /// lifetime tier points are untouched so tiers cannot be farmed or transferred.
    pub fn transfer_points(
        env: Env,
        merchant: Address,
        from: Address,
        to: Address,
        amount: u64,
    ) -> Result<u64, LoyaltyError> {
        Self::require_not_paused(&env)?;
        from.require_auth();
        merchant.require_auth();
        if amount == 0 || from == to {
            return Err(LoyaltyError::InvalidAmount);
        }
        Self::program(&env, &merchant)?;

        if Self::is_frozen(&env, &merchant, &from) || Self::is_frozen(&env, &merchant, &to) {
            return Err(LoyaltyError::AccountFrozen);
        }

        let now = env.ledger().timestamp();
        let from_key = DataKey::Account(merchant.clone(), from.clone());
        let mut from_account: Account = env
            .storage()
            .persistent()
            .get(&from_key)
            .ok_or(LoyaltyError::InsufficientPoints)?;
        if Self::is_expired(&env, &from_account) || from_account.points < amount {
            return Err(LoyaltyError::InsufficientPoints);
        }
        from_account.points -= amount;
        from_account.last_activity = Some(now);
        env.storage().persistent().set(&from_key, &from_account);
        extend_persistent(&env, &from_key);

        let to_key = DataKey::Account(merchant.clone(), to.clone());
        let mut to_account: Account = env.storage().persistent().get(&to_key).unwrap_or_default();
        if Self::is_expired(&env, &to_account) {
            to_account.points = 0;
            to_account.lifetime = 0;
        }
        to_account.points = to_account
            .points
            .checked_add(amount)
            .ok_or(LoyaltyError::Overflow)?;
        to_account.last_activity = Some(now);
        env.storage().persistent().set(&to_key, &to_account);
        extend_persistent(&env, &to_key);

        PointsTransferred {
            merchant,
            from,
            to,
            points: amount,
        }
        .publish(&env);
        Ok(from_account.points)
    }

    // ---------------------------------------------------------------------
    // Reward catalog
    // ---------------------------------------------------------------------

    pub fn add_reward(
        env: Env,
        merchant: Address,
        name: String,
        points_cost: u64,
        available_quantity: u32,
    ) -> Result<u64, LoyaltyError> {
        merchant.require_auth();
        Self::program(&env, &merchant)?;
        if points_cost == 0 || available_quantity == 0 {
            return Err(LoyaltyError::InvalidAmount);
        }
        let count_key = DataKey::RewardCount(merchant.clone());
        let id: u64 = env
            .storage()
            .persistent()
            .get::<_, u64>(&count_key)
            .unwrap_or(0)
            .checked_add(1)
            .ok_or(LoyaltyError::Overflow)?;
        let key = DataKey::Reward(merchant.clone(), id);
        env.storage().persistent().set(
            &key,
            &Reward {
                id,
                name,
                points_cost,
                available_quantity,
            },
        );
        extend_persistent(&env, &key);
        env.storage().persistent().set(&count_key, &id);
        extend_persistent(&env, &count_key);
        Ok(id)
    }

    pub fn remove_reward(env: Env, merchant: Address, reward_id: u64) -> Result<(), LoyaltyError> {
        merchant.require_auth();
        Self::program(&env, &merchant)?;
        let key = DataKey::Reward(merchant.clone(), reward_id);
        if !env.storage().persistent().has(&key) {
            return Err(LoyaltyError::RewardNotFound);
        }
        env.storage().persistent().remove(&key);
        Ok(())
    }

    pub fn list_rewards(env: Env, merchant: Address) -> Vec<Reward> {
        let count: u64 = env
            .storage()
            .persistent()
            .get(&DataKey::RewardCount(merchant.clone()))
            .unwrap_or(0);
        let mut rewards = Vec::new(&env);
        for id in 1..=count {
            let key = DataKey::Reward(merchant.clone(), id);
            if let Some(reward) = env.storage().persistent().get::<_, Reward>(&key) {
                extend_persistent(&env, &key);
                rewards.push_back(reward);
            }
        }
        rewards
    }

    pub fn redeem_reward(
        env: Env,
        merchant: Address,
        customer: Address,
        reward_id: u64,
    ) -> Result<(), LoyaltyError> {
        Self::require_not_paused(&env)?;
        customer.require_auth();
        merchant.require_auth();
        Self::program(&env, &merchant)?;

        if env
            .storage()
            .persistent()
            .get::<_, bool>(&DataKey::FrozenAccount(merchant.clone(), customer.clone()))
            .unwrap_or(false)
        {
            return Err(LoyaltyError::AccountFrozen);
        }

        let key = DataKey::Reward(merchant.clone(), reward_id);
        let mut reward: Reward = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(LoyaltyError::RewardNotFound)?;
        if reward.available_quantity == 0 {
            return Err(LoyaltyError::RewardUnavailable);
        }

        let account_key = DataKey::Account(merchant.clone(), customer.clone());
        let mut account: Account = env
            .storage()
            .persistent()
            .get(&account_key)
            .ok_or(LoyaltyError::InsufficientPoints)?;
        if Self::is_expired(&env, &account) || account.points < reward.points_cost {
            return Err(LoyaltyError::InsufficientPoints);
        }
        account.points -= reward.points_cost;
        account.last_activity = Some(env.ledger().timestamp());
        env.storage().persistent().set(&account_key, &account);
        extend_persistent(&env, &account_key);

        reward.available_quantity -= 1;
        let remaining_quantity = reward.available_quantity;
        env.storage().persistent().set(&key, &reward);
        extend_persistent(&env, &key);

        RewardClaimed {
            merchant,
            customer,
            reward_id,
            points_cost: reward.points_cost,
            remaining_quantity,
        }
        .publish(&env);
        Ok(())
    }

    // ---------------------------------------------------------------------
    // Views
    // ---------------------------------------------------------------------

    pub fn get_program(env: Env, merchant: Address) -> Result<Program, LoyaltyError> {
        Self::program(&env, &merchant)
    }

    pub fn get_account(
        env: Env,
        merchant: Address,
        customer: Address,
    ) -> Result<AccountView, LoyaltyError> {
        let key = DataKey::Account(merchant.clone(), customer.clone());
        let account: Account = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(LoyaltyError::AccountNotFound)?;
        extend_persistent(&env, &key);
        let mut account = account;
        if Self::is_expired(&env, &account) {
            account.points = 0;
            account.lifetime = 0;
        }
        let tier = Tier::for_lifetime(account.lifetime);
        let next = match tier {
            Tier::Bronze => SILVER_THRESHOLD,
            Tier::Silver => GOLD_THRESHOLD,
            Tier::Gold => PLATINUM_THRESHOLD,
            Tier::Platinum => account.lifetime,
        };
        Ok(AccountView {
            points: account.points,
            lifetime: account.lifetime,
            tier,
            // Saturate at zero: legacy records can legitimately contain more
            // lifetime points than the current tier threshold.
            to_next_tier: next.saturating_sub(account.lifetime),
        })
    }

    /// Returns the contract interface version used for upgrade coordination.
    pub fn contract_version(_env: Env) -> u32 {
        1
    }

    /// Previews how many points a purchase would earn without writing state.
    pub fn quote(env: Env, merchant: Address, customer: Address, amount: i128) -> u64 {
        let program = match Self::program(&env, &merchant) {
            Ok(p) if p.active && amount > 0 => p,
            _ => return 0,
        };
        let tier = match Self::get_account(env, merchant, customer) {
            Ok(view) => view.tier,
            Err(_) => Tier::Bronze, // Default to Bronze for non-existent accounts
        };
        points_for(&program, tier, amount).unwrap_or(0)
    }

    // ---------------------------------------------------------------------
    // Internals
    // ---------------------------------------------------------------------

    fn expiry_period_secs(env: &Env) -> u64 {
        env.storage()
            .instance()
            .get(&DataKey::ExpiryPeriod)
            .unwrap_or(DEFAULT_EXPIRY_PERIOD)
    }

    /// True when the account's inactivity has reached the configured expiry
    /// period. A legacy account with no recorded activity never expires until
    /// its next activity starts the clock.
    fn is_expired(env: &Env, account: &Account) -> bool {
        let period = Self::expiry_period_secs(env);
        if period == 0 {
            return false;
        }
        match account.last_activity {
            Some(last) => env.ledger().timestamp() >= last.saturating_add(period),
            None => false,
        }
    }

    fn is_frozen(env: &Env, merchant: &Address, customer: &Address) -> bool {
        env.storage()
            .persistent()
            .get::<_, bool>(&DataKey::FrozenAccount(merchant.clone(), customer.clone()))
            .unwrap_or(false)
    }

    fn admin(env: &Env) -> Result<Address, LoyaltyError> {
        env.storage()
            .instance()
            .get(&DataKey::Admin)
            .ok_or(LoyaltyError::NotInitialized)
    }

    /// Stores the allowlist and retires the legacy single-processor key.
    fn save_processors(env: &Env, list: &Vec<Address>) {
        let storage = env.storage().instance();
        storage.set(&DataKey::Processors, list);
        storage.remove(&DataKey::Processor);
        extend_instance(env);
    }

    fn require_not_paused(env: &Env) -> Result<(), LoyaltyError> {
        let paused: bool = env
            .storage()
            .instance()
            .get(&DataKey::Paused)
            .unwrap_or(false);
        if paused {
            return Err(LoyaltyError::Paused);
        }
        Ok(())
    }

    fn program(env: &Env, merchant: &Address) -> Result<Program, LoyaltyError> {
        let key = DataKey::Program(merchant.clone());
        let program = env
            .storage()
            .persistent()
            .get(&key)
            .ok_or(LoyaltyError::NotEnrolled)?;
        extend_persistent(env, &key);
        Ok(program)
    }

    fn validate_rate(points_per_unit: u32, decimals: u32) -> Result<(), LoyaltyError> {
        if points_per_unit == 0 || points_per_unit > 1_000 || decimals > 18 {
            return Err(LoyaltyError::InvalidRate);
        }
        Ok(())
    }
}

#[cfg(test)]
mod test;
