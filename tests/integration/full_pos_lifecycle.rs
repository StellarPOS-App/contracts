//! Full end-to-end POS transaction lifecycle integration test.
//!
//! Exercises cross-contract interactions across:
//! 1. `merchant-registry` (register + approve merchant)
//! 2. `payment-processor` (process payment + verify order/receipt)
//! 3. `loyalty-program` (accrue points + check tier/balance)
//! 4. `escrow-service` (create + partial_release + release settlement)

extern crate std;

use escrow_service::{EscrowService, EscrowServiceClient, EscrowStatus, MIN_ESCROW_LOCK_PERIOD};
use loyalty_program::{LoyaltyProgram, LoyaltyProgramClient, Tier};
use merchant_registry::{MerchantRegistry, MerchantRegistryClient};
use payment_processor::{PaymentProcessor, PaymentProcessorClient};
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::{Client as TokenClient, StellarAssetClient},
    vec, Address, Env, String,
};

const UNIT: i128 = 10_000_000;

#[test]
fn full_pos_lifecycle() {
    let env = Env::default();
    env.mock_all_auths();

    let admin = Address::generate(&env);
    let treasury = Address::generate(&env);
    let merchant = Address::generate(&env);
    let settlement = Address::generate(&env);
    let customer = Address::generate(&env);
    let arbiter = Address::generate(&env);

    // Register token and fund the customer.
    let sac = env.register_stellar_asset_contract_v2(admin.clone());
    let asset = sac.address();
    let token = TokenClient::new(&env, &asset);
    StellarAssetClient::new(&env, &asset).mint(&customer, &(500 * UNIT));

    // 1. Register and approve merchant.
    let registry_id = env.register(MerchantRegistry, ());
    let registry = MerchantRegistryClient::new(&env, &registry_id);
    registry.initialize(&admin);
    registry.register(
        &merchant,
        &String::from_str(&env, "Stellar Coffee"),
        &settlement,
        &vec![&env, asset.clone()],
    );
    registry.approve(&merchant);
    assert!(registry.is_active(&merchant));

    // 2. Initialize payment processor and loyalty program.
    let pp_id = env.register(PaymentProcessor, ());
    let pp = PaymentProcessorClient::new(&env, &pp_id);
    pp.initialize(&admin, &registry_id, &treasury, &250);

    let loyalty_id = env.register(LoyaltyProgram, ());
    let loyalty = LoyaltyProgramClient::new(&env, &loyalty_id);
    loyalty.initialize(&admin);
    loyalty.add_processor(&pp_id);
    loyalty.create_program(&merchant, &10, &UNIT);
    pp.set_loyalty(&loyalty_id);

    // Process a POS payment and verify receipt state.
    let order_ref = String::from_str(&env, "POS-ORDER-0001");
    let payment_amount = 100 * UNIT;
    let payment_id = pp.pay(&customer, &merchant, &asset, &payment_amount, &order_ref);
    let payment = pp.get_payment(&payment_id);
    assert_eq!(payment.order_ref, order_ref);
    assert_eq!(payment.amount, payment_amount);
    assert_eq!(payment.merchant, merchant);
    assert_eq!(payment.payer, customer);

    // 3. Verify loyalty points accrued from the purchase.
    let account = loyalty.get_account(&merchant, &customer);
    assert_eq!(account.points, 1_000);
    assert_eq!(account.lifetime, 1_000);
    assert_eq!(account.tier, Tier::Silver);

    // 4. Settle follow-up escrow milestone and final release.
    let escrow_id_contract = env.register(EscrowService, ());
    let escrow = EscrowServiceClient::new(&env, &escrow_id_contract);
    escrow.initialize(&admin);
    let now = env.ledger().timestamp();
    let escrow_amount = 50 * UNIT;
    let eid = escrow.create(
        &customer,
        &settlement,
        &arbiter,
        &asset,
        &escrow_amount,
        &(now + MIN_ESCROW_LOCK_PERIOD),
        &0,
        &(now + 10 * MIN_ESCROW_LOCK_PERIOD),
    );
    env.ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);

    assert_eq!(escrow.partial_release(&eid, &(20 * UNIT)), 30 * UNIT);
    assert_eq!(escrow.get_escrow(&eid).status, EscrowStatus::PartiallyReleased);
    assert_eq!(escrow.partial_release(&eid, &(30 * UNIT)), 0);
    assert_eq!(escrow.get_escrow(&eid).status, EscrowStatus::Released);

    // Verify final token balances (2.5% fee on 100 UNIT = 2.5 UNIT).
    let fee = 25 * UNIT / 10;
    assert_eq!(token.balance(&treasury), fee);
    assert_eq!(token.balance(&settlement), (payment_amount - fee) + escrow_amount);
    assert_eq!(token.balance(&customer), 500 * UNIT - payment_amount - escrow_amount);
}
