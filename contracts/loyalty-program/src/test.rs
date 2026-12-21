extern crate std;

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    Env,
};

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
fn stress_test_high_point_volumes_and_many_accruals_and_merchants() {
    let s = setup();

    // 1) Half-max i128 spend returns clean Overflow without panicking.
    assert_eq!(
        s.client
            .try_accrue(&s.merchant, &s.merchant, &s.customer, &(i128::MAX / 2)),
        Err(Ok(LoyaltyError::Overflow))
    );

    // 2) 110 sequential accruals on one customer climb cleanly to Platinum.
    let mut expected_total: u64 = 0;
    for _ in 0..110 {
        let earned = s
            .client
            .accrue(&s.merchant, &s.merchant, &s.customer, &(25 * UNIT));
        assert!(earned >= 250);
        expected_total = expected_total.checked_add(earned).unwrap();
    }
    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, expected_total);
    assert_eq!(view.lifetime, expected_total);
    assert_eq!(view.tier, Tier::Platinum);
    assert_eq!(view.to_next_tier, 0);

    // 3) 55 independent merchants enrolled for the same customer stay isolated.
    for i in 1..=55u64 {
        let m = Address::generate(&s.env);
        s.client.enroll(&m, &10, &7);
        let pts = s.client.accrue(&m, &m, &s.customer, &((i as i128) * UNIT));
        assert_eq!(pts, i * 10);
        assert_eq!(s.client.get_account(&m, &s.customer).points, i * 10);
    }
    // Original merchant account balance remains unchanged.
    assert_eq!(
        s.client.get_account(&s.merchant, &s.customer).points,
        expected_total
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
fn unenrolled_merchant_is_rejected_but_inactive_merchant_accrues_nothing() {
    let s = setup();
    let other = Address::generate(&s.env);
    assert_eq!(
        s.client.try_accrue(&other, &other, &s.customer, &UNIT),
        Err(Ok(LoyaltyError::NotEnrolled))
    );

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

// ── Issue #325: high-volume / multi-tx / multi-merchant stress tests ─────────

#[test]
fn stress_high_volume_spending_handles_extreme_amounts_without_panic() {
    let s = setup();

    // Extreme i128::MAX / 2 must return a typed Overflow instead of trapping.
    assert_eq!(
        s.client
            .try_accrue(&s.merchant, &s.merchant, &s.customer, &(i128::MAX / 2)),
        Err(Ok(LoyaltyError::Overflow))
    );

    // Multi-million spend cleanly accrues millions of points and reaches Platinum.
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(1_000_000 * UNIT));
    assert_eq!(earned, 10_000_000);
    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, 10_000_000);
    assert_eq!(view.tier, Tier::Platinum);
}

#[test]
fn stress_over_hundred_accrual_transactions() {
    let s = setup();
    let mut total_earned: u64 = 0;
    for _ in 0..105 {
        total_earned += s.client.accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);
    }
    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, total_earned);
    assert_eq!(view.lifetime, total_earned);
    assert!(total_earned >= 1_050);
}

#[test]
fn stress_fifty_plus_merchants_per_customer() {
    let s = setup();
    let mut last_merchant = s.merchant.clone();
    for _ in 0..55 {
        let m = Address::generate(&s.env);
        s.client.enroll(&m, &10, &7);
        let pts = s.client.accrue(&m, &m, &s.customer, &(2 * UNIT));
        assert_eq!(pts, 20);
        assert_eq!(s.client.get_account(&m, &s.customer).points, 20);
        last_merchant = m;
    }
    // Original merchant remains isolated.
    assert_eq!(s.client.get_account(&s.merchant, &s.customer).points, 0);
    assert_eq!(s.client.get_account(&last_merchant, &s.customer).points, 20);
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
fn tier_downgrade_prevented_at_every_tier_boundary() {
    let s = setup();

    // Bronze -> Silver threshold (1,000 lifetime points).
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(100 * UNIT));
    let silver = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(silver.tier, Tier::Silver);
    assert_eq!(silver.points, SILVER_THRESHOLD);
    let remaining_silver = s.client.redeem(&s.merchant, &s.customer, &1);
    assert_eq!(remaining_silver, SILVER_THRESHOLD - 1);
    let after_silver = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(after_silver.tier, Tier::Silver);
    assert_eq!(
        after_silver.to_next_tier,
        GOLD_THRESHOLD - after_silver.lifetime
    );

    // Silver -> Gold threshold (5,000 lifetime points); spend down to 4,999.
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(400 * UNIT));
    let gold = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(gold.tier, Tier::Gold);
    assert!(gold.points >= GOLD_THRESHOLD);
    let spend_to_below_gold = gold.points - (GOLD_THRESHOLD - 1);
    let remaining_gold = s
        .client
        .redeem(&s.merchant, &s.customer, &spend_to_below_gold);
    assert_eq!(remaining_gold, GOLD_THRESHOLD - 1);
    let after_gold = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(after_gold.tier, Tier::Gold);
    assert_eq!(
        after_gold.to_next_tier,
        PLATINUM_THRESHOLD - after_gold.lifetime
    );

    // Gold -> Platinum threshold (20,000 lifetime points); spend down to 19,999.
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(1_500 * UNIT));
    let plat = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(plat.tier, Tier::Platinum);
    assert!(plat.points >= PLATINUM_THRESHOLD);
    let spend_to_below_plat = plat.points - (PLATINUM_THRESHOLD - 1);
    let remaining_plat = s
        .client
        .redeem(&s.merchant, &s.customer, &spend_to_below_plat);
    assert_eq!(remaining_plat, PLATINUM_THRESHOLD - 1);
    let after_plat = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(after_plat.tier, Tier::Platinum);
    assert_eq!(after_plat.to_next_tier, 0);
}

#[test]
fn points_and_tier_expire_after_inactivity() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(500 * UNIT));
    assert_eq!(
        s.client.get_account(&s.merchant, &s.customer).tier,
        Tier::Gold
    );

    s.env
        .ledger()
        .with_mut(|l| l.timestamp += DEFAULT_EXPIRY_PERIOD);

    let expired = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(expired.points, 0);
    assert_eq!(expired.lifetime, 0);
    assert_eq!(expired.tier, Tier::Bronze);
    assert_eq!(expired.to_next_tier, SILVER_THRESHOLD);

    // Expired points cannot be redeemed.
    assert_eq!(
        s.client.try_redeem(&s.merchant, &s.customer, &1),
        Err(Ok(LoyaltyError::InsufficientPoints))
    );

    // The next purchase starts from Bronze and stores a fresh clock.
    let earned = s
        .client
        .accrue(&s.merchant, &s.merchant, &s.customer, &(10 * UNIT));
    assert_eq!(earned, 100);
    let after = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(after.points, 100);
    assert_eq!(after.lifetime, 100);
    assert_eq!(after.tier, Tier::Bronze);
}

#[test]
fn activity_extends_the_expiry_clock() {
    let s = setup();
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);

    let almost_due = DEFAULT_EXPIRY_PERIOD - 10;
    s.env
        .ledger()
        .with_mut(|l| l.timestamp = almost_due);
    assert_eq!(s.client.redeem(&s.merchant, &s.customer, &1), 9);

    // One second before a full period after the redemption: still alive.
    s.env.ledger().with_mut(|l| {
        l.timestamp = almost_due + DEFAULT_EXPIRY_PERIOD - 1;
    });
    assert_eq!(s.client.get_account(&s.merchant, &s.customer).points, 9);

    // Exactly one period after the redemption: expired.
    s.env.ledger().with_mut(|l| {
        l.timestamp = almost_due + DEFAULT_EXPIRY_PERIOD;
    });
    let expired = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(expired.points, 0);
    assert_eq!(expired.lifetime, 0);
}

#[test]
fn expiry_period_is_configurable_and_can_be_disabled() {
    let s = setup();
    assert_eq!(s.client.expiry_period(), DEFAULT_EXPIRY_PERIOD);

    s.client.set_expiry_period(&1_000);
    assert_eq!(s.client.expiry_period(), 1_000);
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);

    s.env.ledger().with_mut(|l| l.timestamp += 999);
    assert_eq!(s.client.get_account(&s.merchant, &s.customer).points, 10);
    s.env.ledger().with_mut(|l| l.timestamp += 1);
    assert_eq!(s.client.get_account(&s.merchant, &s.customer).points, 0);

    // Zero disables expiry entirely.
    s.client
        .accrue(&s.merchant, &s.merchant, &s.customer, &UNIT);
    s.client.set_expiry_period(&0);
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += DEFAULT_EXPIRY_PERIOD * 10);
    let view = s.client.get_account(&s.merchant, &s.customer);
    assert_eq!(view.points, 10);
    assert_eq!(view.lifetime, 10);
}
