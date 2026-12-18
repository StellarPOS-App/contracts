extern crate std;

use super::*;
use soroban_sdk::{testutils::Address as _, Env};

const UNIT: i128 = 10_000_000;

struct Setup<'a> {
    env: Env,
    client: LoyaltyProgramClient<'a>,
    merchant: Address,
    customer: Address,
}

fn setup() -> Setup<'static> {
    let env = Env::default();
    env.mock_all_auths();
    let id = env.register(LoyaltyProgram, ());
    let client = LoyaltyProgramClient::new(&env, &id);
    client.initialize(&Address::generate(&env));
    let merchant = Address::generate(&env);
    // 10 points per whole unit spent.
    client.enroll(&merchant, &10, &7);
    Setup {
        customer: Address::generate(&env),
        merchant,
        client,
        env,
    }
}

#[test]
fn auth_frame_allows_authorized_merchant_and_rejects_forged_signer() {
    use soroban_sdk::{
        testutils::{MockAuth, MockAuthInvoke},
        IntoVal,
    };

    let env = Env::default();
    let id = env.register(LoyaltyProgram, ());
    let client = LoyaltyProgramClient::new(&env, &id);
    let admin = Address::generate(&env);
    let merchant = Address::generate(&env);
    let outsider = Address::generate(&env);

    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "initialize",
            args: (admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.initialize(&admin);

    env.mock_auths(&[MockAuth {
        address: &outsider,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "enroll",
            args: (merchant.clone(), 10u32, 7u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_enroll(&merchant, &10, &7).is_err());

    env.mock_auths(&[MockAuth {
        address: &merchant,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "enroll",
            args: (merchant.clone(), 10u32, 7u32).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    client.enroll(&merchant, &10, &7);
}

#[test]
fn merchant_accrues_points_for_in_store_sales() {
    let s = setup();
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(25 * UNIT));
    assert_eq!(earned, 250);

    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, 250);
    assert_eq!(view.lifetime, 250);
    assert_eq!(view.tier, Tier::Bronze);
    assert_eq!(view.to_next_tier, SILVER_THRESHOLD - 250);
}

#[test]
fn tiers_upgrade_automatically_and_boost_earning() {
    let s = setup();
    // 100 units -> 1,000 points -> Silver.
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(100 * UNIT));
    assert_eq!(
        s.client.get_account(&s.merchant, &s.customer).tier,
        Tier::Silver
    );

    // Silver earns 1.10x: 10 units -> 110 points.
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(10 * UNIT));
    assert_eq!(earned, 110);
}

#[test]
fn tier_bonus_rounds_half_up() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(500 * UNIT));
    assert_eq!(
        s.client.get_account(&s.merchant, &s.customer).tier,
        Tier::Gold
    );

    // Gold earns 1.25x: 70 base points plus a rounded 17.5-point bonus.
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(7 * UNIT));
    assert_eq!(earned, 88);
}

#[test]
fn redemption_spends_points_but_never_demotes_tier() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(500 * UNIT));
    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.tier, Tier::Gold);

    let remaining = s.client.redeem(&s.merchant, &s.customer, &view.points);
    assert_eq!(remaining, 0);
    let after = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(after.points, 0);
    assert_eq!(after.tier, Tier::Gold);
}

#[test]
fn merchant_can_freeze_and_unfreeze_customer_redemptions() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);

    s.client.freeze_account(&s.merchant, &s.customer);
    assert_eq!(
        s.client.try_redeem(&s.merchant, &s.customer, &1),
        Err(Ok(LoyaltyError::AccountFrozen))
    );

    s.client.unfreeze_account(&s.merchant, &s.customer);
    assert_eq!(s.client.redeem(&s.merchant, &s.customer, &1), 9);
}

#[test]
fn over_redemption_fails() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);
    assert_eq!(
        s.client.try_redeem(&s.merchant, &s.customer, &11),
        Err(Ok(LoyaltyError::InsufficientPoints))
    );
}

#[test]
fn merchant_can_correct_spendable_points_without_changing_lifetime() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(100 * UNIT));

    assert_eq!(
        s.client.correct_points(&s.merchant, &s.customer, &250),
        1_250
    );
    assert_eq!(
        s.client.correct_points(&s.merchant, &s.customer, &-100),
        1_150
    );

    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, 1_150);
    assert_eq!(view.lifetime, 1_000);
    assert_eq!(view.tier, Tier::Silver);
}

#[test]
fn point_correction_rejects_zero_and_overdrafts() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);

    assert_eq!(
        s.client.try_correct_points(&s.merchant, &s.customer, &0),
        Err(Ok(LoyaltyError::InvalidAmount))
    );
    assert_eq!(
        s.client.try_correct_points(&s.merchant, &s.customer, &-11),
        Err(Ok(LoyaltyError::InsufficientPoints))
    );
}

#[test]
fn only_merchant_or_registered_processor_can_accrue() {
    let s = setup();
    let stranger = Address::generate(&s.env);
    assert_eq!(
        s.client
            .try_accrue(&stranger, &s.merchant, &s.customer, &UNIT),
        Err(Ok(LoyaltyError::Unauthorized))
    );

    let processor = Address::generate(&s.env);
    s.client.set_processor(&processor);
    assert_eq!(
        s.client.accrue(&processor, &s.merchant, &s.customer, &UNIT),
        10
    );
}

#[test]
fn unenrolled_or_inactive_merchant_accrues_nothing() {
    let s = setup();
    let other = Address::generate(&s.env);
    assert_eq!(s.client.accrue(&other, &other, &s.customer, &UNIT), 0);

    s.client.configure(&s.merchant, &10, &7, &false);
    assert_eq!(
        s.client
            .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT),
        0
    );
}

#[test]
fn quote_matches_accrual() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(600 * UNIT));
    let quoted = s.client.quote(&s.merchant, &s.customer, &(10 * UNIT));
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(10 * UNIT));
    assert_eq!(quoted, earned);
    assert_eq!(earned, 125);
}

#[test]
fn transfer_points_moves_spendable_balance_without_changing_tiers() {
    let s = setup();
    let receiver = Address::generate(&s.env);
    // Sender reaches Silver (1,000 lifetime points); receiver earns 500 Bronze points.
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(100 * UNIT));
    s.client
        .accrue(&s.merchant, &s.merchant, &receiver, &(50 * UNIT));

    let remaining = s
        .client
        .transfer_points(&s.merchant, &s.customer, &receiver, &600);
    assert_eq!(remaining, 400);

    let sender_view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(sender_view.points, 400);
    assert_eq!(sender_view.lifetime, 1_000);
    assert_eq!(sender_view.tier, Tier::Silver);

    let receiver_view = s.client.get_account(&s.merchant, &receiver);
    assert_eq!(receiver_view.points, 1_100);
    // Lifetime stays at 500 so receiver remains Bronze despite >1,000 spendable points.
    assert_eq!(receiver_view.lifetime, 500);
    assert_eq!(receiver_view.tier, Tier::Bronze);

    assert_eq!(
        s.client
            .try_transfer_points(&s.merchant, &s.customer, &receiver, &0),
        Err(Ok(LoyaltyError::InvalidAmount))
    );
    assert_eq!(
        s.client
            .try_transfer_points(&s.merchant, &s.customer, &s.customer, &10),
        Err(Ok(LoyaltyError::InvalidAmount))
    );
    assert_eq!(
        s.client
            .try_transfer_points(&s.merchant, &s.customer, &receiver, &401),
        Err(Ok(LoyaltyError::InsufficientPoints))
    );

    s.client.freeze_account(&s.merchant, &receiver);
    assert_eq!(
        s.client
            .try_transfer_points(&s.merchant, &s.customer, &receiver, &10),
        Err(Ok(LoyaltyError::AccountFrozen))
    );
}

#[test]
fn rate_validation() {
    let s = setup();
    let m = Address::generate(&s.env);
    assert_eq!(
        s.client.try_enroll(&m, &0, &7),
        Err(Ok(LoyaltyError::InvalidRate))
    );
    assert_eq!(
        s.client.try_enroll(&m, &10, &19),
        Err(Ok(LoyaltyError::InvalidRate))
    );
    assert_eq!(
        s.client.try_enroll(&s.merchant, &10, &7),
        Err(Ok(LoyaltyError::AlreadyEnrolled))
    );
}

#[test]
fn pause_halts_accrual() {
    let s = setup();
    s.client.pause();
    assert_eq!(
        s.client
            .try_accrue(&s.merchant, &s.merchant, &s.customer, &UNIT),
        Err(Ok(LoyaltyError::Paused))
    );
}

#[test]
fn several_processors_can_accrue_and_revocation_is_immediate() {
    let s = setup();
    let old = Address::generate(&s.env);
    let new = Address::generate(&s.env);
    s.client.add_processor(&old);
    s.client.add_processor(&new);
    s.client.add_processor(&new); // no-op
    assert_eq!(s.client.processors().len(), 2);

    assert_eq!(s.client.accrue(&old, &s.merchant, &s.customer, &UNIT), 10);
    assert_eq!(s.client.accrue(&new, &s.merchant, &s.customer, &UNIT), 10);

    s.client.remove_processor(&old);
    assert_eq!(
        s.client.try_accrue(&old, &s.merchant, &s.customer, &UNIT),
        Err(Ok(LoyaltyError::Unauthorized))
    );
    assert_eq!(s.client.accrue(&new, &s.merchant, &s.customer, &UNIT), 10);
    assert_eq!(
        s.client.try_remove_processor(&old),
        Err(Ok(LoyaltyError::ProcessorNotFound))
    );
}

#[test]
fn processor_allowlist_is_capped() {
    let s = setup();
    for _ in 0..MAX_PROCESSORS {
        s.client.add_processor(&Address::generate(&s.env));
    }
    assert_eq!(
        s.client.try_add_processor(&Address::generate(&s.env)),
        Err(Ok(LoyaltyError::TooManyProcessors))
    );
}

#[test]
fn set_processor_still_works_as_an_alias() {
    let s = setup();
    let p = Address::generate(&s.env);
    s.client.set_processor(&p);
    assert_eq!(s.client.processors(), soroban_sdk::vec![&s.env, p.clone()]);
    assert_eq!(s.client.accrue(&p, &s.merchant, &s.customer, &UNIT), 10);
}

#[test]
fn processor_written_by_the_old_version_is_still_honored() {
    let s = setup();
    let legacy = Address::generate(&s.env);
    // Simulate storage left by the pre-allowlist contract.
    s.env.as_contract(&s.client.address, || {
        s.env.storage().instance().set(&DataKey::Processor, &legacy);
    });
    assert_eq!(
        s.client.accrue(&legacy, &s.merchant, &s.customer, &UNIT),
        10
    );

    // The first change migrates it into the allowlist.
    let new = Address::generate(&s.env);
    s.client.add_processor(&new);
    assert_eq!(s.client.processors().len(), 2);
    s.client.remove_processor(&legacy);
    assert_eq!(s.client.processors(), soroban_sdk::vec![&s.env, new]);
}

#[test]
fn tier_downgrade_prevented_across_all_boundaries() {
    let s = setup();
    let cases = [
        (SILVER_THRESHOLD, Tier::Silver, GOLD_THRESHOLD - SILVER_THRESHOLD),
        (GOLD_THRESHOLD, Tier::Gold, PLATINUM_THRESHOLD - GOLD_THRESHOLD),
        (PLATINUM_THRESHOLD, Tier::Platinum, 0),
    ];

    for (threshold, expected_tier, expected_to_next) in cases {
        let customer = Address::generate(&s.env);
        let amount = (threshold as i128 / 10) * UNIT;
        s.client.accrue(&s.processor, &s.merchant, &customer, &amount);

        let before = s.client.get_account(&s.merchant, &customer);
        assert_eq!(before.tier, expected_tier);
        assert_eq!(before.lifetime, threshold);

        // Redeem down to exactly 1 point below the tier threshold.
        s.client.redeem(&s.merchant, &customer, &1);
        let after = s.client.get_account(&s.merchant, &customer);
        assert_eq!(after.points, threshold - 1);
        assert_eq!(after.lifetime, threshold);
        assert_eq!(after.tier, expected_tier);
        assert_eq!(after.to_next_tier, expected_to_next);
    }
}
