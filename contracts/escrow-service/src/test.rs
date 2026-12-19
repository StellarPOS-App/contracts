extern crate std;

use super::*;
use soroban_sdk::{
    contract, contractimpl, contracttype,
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Address, Env,
};

pub(crate) const DAY: u64 = 24 * 60 * 60;

#[contracttype]
enum RegistryKey {
    Active,
}

#[contract]
struct MerchantRegistryMock;

#[contractimpl]
impl MerchantRegistryMock {
    pub fn init(env: Env, active: bool) {
        env.storage().instance().set(&RegistryKey::Active, &active);
    }

    pub fn is_active_merchant(env: Env, _owner: Address) -> bool {
        env.storage()
            .instance()
            .get(&RegistryKey::Active)
            .unwrap_or(false)
    }
}

pub(crate) struct Setup<'a> {
    pub env: Env,
    pub client: EscrowServiceClient<'a>,
    pub token: token::Client<'a>,
    pub asset: Address,
    pub buyer: Address,
    pub seller: Address,
    pub arbiter: Address,
}

pub(crate) fn setup() -> Setup<'static> {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = 1_000_000);

    let id = env.register(EscrowService, ());
    let client = EscrowServiceClient::new(&env, &id);
    client.initialize(&Address::generate(&env));

    let asset = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let buyer = Address::generate(&env);
    StellarAssetClient::new(&env, &asset).mint(&buyer, &10_000);

    Setup {
        token: token::Client::new(&env, &asset),
        client,
        asset,
        buyer,
        seller: Address::generate(&env),
        arbiter: Address::generate(&env),
        env,
    }
}

pub(crate) fn open(s: &Setup, amount: i128) -> u64 {
    let now = s.env.ledger().timestamp();
    s.client.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &amount,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    )
}

#[test]
fn create_moves_funds_into_escrow() {
    let s = setup();
    let id = open(&s, 1_000);
    assert_eq!(s.token.balance(&s.buyer), 9_000);
    assert_eq!(s.token.balance(&s.client.address), 1_000);
    let e = s.client.get_escrow(&id);
    assert_eq!(e.status, EscrowStatus::Funded);
    assert_eq!(e.remaining(), 1_000);
}

#[test]
fn create_checks_configured_merchant_registry() {
    let s = setup();
    let registry = s.env.register(MerchantRegistryMock, ());
    MerchantRegistryMockClient::new(&s.env, &registry).init(&false);
    s.client.set_registry(&registry);

    let now = s.env.ledger().timestamp();
    assert_eq!(
        s.client.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1_000,
            &(now + 3 * DAY),
            &(2 * DAY),
            &(now + 33 * DAY),
        ),
        Err(Ok(EscrowError::InactiveMerchant))
    );

    MerchantRegistryMockClient::new(&s.env, &registry).init(&true);
    assert!(s
        .client
        .try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1_000,
            &(now + 3 * DAY),
            &(2 * DAY),
            &(now + 33 * DAY),
        )
        .is_ok());
}

#[test]
fn create_rejects_contract_as_arbiter() {
    let s = setup();
    let now = s.env.ledger().timestamp();
    assert_eq!(
        s.client.try_create(
            &s.buyer,
            &s.seller,
            &s.client.address,
            &s.asset,
            &1_000,
            &(now + 3 * DAY),
            &(2 * DAY),
            &(now + 4 * DAY),
        ),
        Err(Ok(EscrowError::InvalidParties))
    );
}

#[test]
fn insured_escrow_funds_pool_and_covers_small_dispute_refund() {
    let s = setup();
    let now = s.env.ledger().timestamp();
    let id = s.client.create_insured(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &1_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );

    assert_eq!(s.client.insurance_balance(&s.asset), 10);
    assert_eq!(s.token.balance(&s.client.address), 1_010);
    s.client
        .raise_dispute(&s.buyer, &id, &DisputeReason::NonDelivery, &None);
    s.env.ledger().with_mut(|l| {
        l.timestamp = now + 3 * DAY;
        l.sequence_number = l
            .sequence_number
            .saturating_add((3 * DAY / LEDGER_CLOSE_SECONDS) as u32);
    });
    s.client.resolve_by_default(&id);

    assert_eq!(s.token.balance(&s.buyer), 9_990);
    assert_eq!(s.token.balance(&s.seller), 10);
    assert_eq!(s.client.insurance_balance(&s.asset), 0);
}

#[test]
fn gas_benchmarks_create_escrow_within_thresholds() {
    let s = setup();
    let now = s.env.ledger().timestamp();
    s.client.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &1_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );

    let budget = s.env.cost_estimate().budget();
    let cpu = budget.cpu_instruction_cost();
    let memory = budget.memory_bytes_cost();
    std::println!("create_escrow cpu={cpu} memory={memory}");
    assert!(cpu <= 50_000_000, "create_escrow CPU regression: {cpu}");
    assert!(
        memory <= 5_000_000,
        "create_escrow memory regression: {memory}"
    );
}

#[test]
fn buyer_release_pays_seller() {
    let s = setup();
    let id = open(&s, 1_000);
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    s.client.release(&id);
    assert_eq!(s.token.balance(&s.seller), 1_000);
    assert_eq!(s.client.get_escrow(&id).status, EscrowStatus::Released);
    assert_eq!(
        s.client.try_release(&id),
        Err(Ok(EscrowError::InvalidStatus))
    );
}

#[test]
fn partial_releases_add_up() {
    let s = setup();
    let id = open(&s, 1_000);
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    assert_eq!(s.client.release_partial(&id, &300), 700);
    assert_eq!(s.client.release_partial(&id, &700), 0);
    assert_eq!(s.token.balance(&s.seller), 1_000);
    assert_eq!(s.client.get_escrow(&id).status, EscrowStatus::Released);
}

#[test]
fn partial_release_cannot_exceed_remaining() {
    let s = setup();
    let id = open(&s, 1_000);
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    s.client.release_partial(&id, &600);
    assert_eq!(
        s.client.try_release_partial(&id, &401),
        Err(Ok(EscrowError::InvalidAmount))
    );
}

#[test]
fn partial_release_and_partial_refund_track_partially_released_status() {
    let s = setup();
    let now = s.env.ledger().timestamp();
    let id = s.client.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &1_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);

    // Partial release moves status to PartiallyReleased and updates remaining.
    assert_eq!(s.client.partial_release(&id, &300), 700);
    let mid = s.client.get_escrow(&id);
    assert_eq!(mid.status, EscrowStatus::PartiallyReleased);
    assert_eq!(mid.released, 300);
    assert_eq!(mid.remaining(), 700);

    // Partial release exceeding remaining fails.
    assert_eq!(
        s.client.try_partial_release(&id, &701),
        Err(Ok(EscrowError::InvalidAmount))
    );

    // Seller partially refunds 200 to buyer for a returned item.
    assert_eq!(s.client.partial_refund(&id, &200), 500);
    let after_refund = s.client.get_escrow(&id);
    assert_eq!(after_refund.status, EscrowStatus::PartiallyReleased);
    assert_eq!(after_refund.refunded, 200);
    assert_eq!(s.token.balance(&s.buyer), 9_200);

    // Final release settles the remaining 500 to seller.
    assert_eq!(s.client.partial_release(&id, &500), 0);
    assert_eq!(s.client.get_escrow(&id).status, EscrowStatus::Released);
    assert_eq!(s.token.balance(&s.seller), 800);
}

#[test]
fn seller_claims_only_after_release_time() {
    let s = setup();
    let id = open(&s, 1_000);
    assert_eq!(s.client.try_claim(&id), Err(Ok(EscrowError::ReleaseNotDue)));
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += 3 * DAY + SETTLEMENT_GRACE_PERIOD + 1);
    s.client.claim(&id);
    assert_eq!(s.token.balance(&s.seller), 1_000);
}

#[test]
fn seller_refund_returns_remainder_even_while_paused() {
    let s = setup();
    let id = open(&s, 1_000);
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    s.client.release_partial(&id, &250);
    s.client.pause();
    s.client.refund(&id);
    assert_eq!(s.token.balance(&s.buyer), 9_750);
    assert_eq!(s.token.balance(&s.seller), 250);
    assert_eq!(s.client.get_escrow(&id).status, EscrowStatus::Refunded);
}

#[test]
fn pause_blocks_new_escrows() {
    let s = setup();
    s.client.pause();
    let now = s.env.ledger().timestamp();
    assert_eq!(
        s.client.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1,
            &(now + DAY),
            &DAY,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::Paused))
    );
}

#[test]
fn creation_validation() {
    let s = setup();
    let now = s.env.ledger().timestamp();
    let c = &s.client;
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &0,
            &(now + DAY),
            &DAY,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidAmount))
    );
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.buyer,
            &s.arbiter,
            &s.asset,
            &1,
            &(now + DAY),
            &DAY,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidParties))
    );
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.seller,
            &s.seller,
            &s.asset,
            &1,
            &(now + DAY),
            &DAY,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidParties))
    );
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1,
            &now,
            &DAY,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidSchedule))
    );
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1,
            &(now + DAY),
            &60,
            &(now + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidSchedule))
    );
}

#[test]
fn pay_direct_bypasses_escrow_when_both_parties_agree() {
    let s = setup();
    s.client.pay_direct(&s.buyer, &s.seller, &s.asset, &1_500);

    assert_eq!(s.token.balance(&s.buyer), 8_500);
    assert_eq!(s.token.balance(&s.seller), 1_500);
    // Contract neither custodies funds nor writes an escrow record
    assert_eq!(s.token.balance(&s.client.address), 0);
    assert_eq!(s.client.escrow_count(), 0);
}

#[test]
fn auth_frame_rejects_missing_auth_and_accepts_signed_admin() {
    use soroban_sdk::{
        testutils::{MockAuth, MockAuthInvoke},
        IntoVal,
    };

    let env = Env::default();
    let id = env.register(EscrowService, ());
    let client = EscrowServiceClient::new(&env, &id);
    let admin = Address::generate(&env);
    let attacker = Address::generate(&env);

    // Forged signer attempting initialize must fail without mock_all_auths.
    env.mock_auths(&[MockAuth {
        address: &attacker,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "initialize",
            args: (admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_initialize(&admin).is_err());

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
}

#[test]
fn pay_direct_validates_inputs_and_respects_pause() {
    let s = setup();
    assert_eq!(
        s.client.try_pay_direct(&s.buyer, &s.seller, &s.asset, &0),
        Err(Ok(EscrowError::InvalidAmount))
    );
    assert_eq!(
        s.client.try_pay_direct(&s.buyer, &s.buyer, &s.asset, &100),
        Err(Ok(EscrowError::InvalidParties))
    );
    s.client.pause();
    assert_eq!(
        s.client.try_pay_direct(&s.buyer, &s.seller, &s.asset, &100),
        Err(Ok(EscrowError::Paused))
    );
}

#[test]
fn lock_has_a_floor_and_is_snapshotted_at_funding() {
    let s = setup();
    let c = &s.client;
    assert_eq!(c.min_lock_period(), MIN_ESCROW_LOCK_PERIOD);
    assert_eq!(
        c.try_set_min_lock_period(&(MIN_ESCROW_LOCK_PERIOD - 1)),
        Err(Ok(EscrowError::InvalidSchedule))
    );

    let lock = MIN_ESCROW_LOCK_PERIOD * 2;
    c.set_min_lock_period(&lock);
    let now = s.env.ledger().timestamp();
    assert_eq!(
        c.try_create(
            &s.buyer,
            &s.seller,
            &s.arbiter,
            &s.asset,
            &1_000,
            &(now + lock - 1),
            &DAY,
            &(now + lock + 10 * DAY),
        ),
        Err(Ok(EscrowError::InvalidSchedule))
    );

    let id = c.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &1_000,
        &(now + lock),
        &DAY,
        &(now + lock + 10 * DAY),
    );
    c.set_min_lock_period(&MIN_ESCROW_LOCK_PERIOD);
    s.env.ledger().with_mut(|l| l.timestamp += lock - 1);
    assert_eq!(c.try_claim(&id), Err(Ok(EscrowError::ReleaseNotDue)));
    assert_eq!(c.try_release(&id), Err(Ok(EscrowError::ReleaseNotDue)));
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += 1 + SETTLEMENT_GRACE_PERIOD);
    c.claim(&id);
}

#[test]
fn each_escrow_pays_out_its_original_funding_asset() {
    let s = setup();
    let first = open(&s, 1_000);
    let second_asset = s
        .env
        .register_stellar_asset_contract_v2(Address::generate(&s.env))
        .address();
    StellarAssetClient::new(&s.env, &second_asset).mint(&s.buyer, &2_000);
    let now = s.env.ledger().timestamp();
    let second = s.client.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &second_asset,
        &2_000,
        &(now + DAY),
        &DAY,
        &(now + 10 * DAY),
    );
    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    s.client.release(&first);
    let second_token = token::Client::new(&s.env, &second_asset);
    assert_eq!(s.token.balance(&s.seller), 1_000);
    assert_eq!(second_token.balance(&s.seller), 0);
    s.client.refund(&second);
}

#[test]
fn dispute_evidence_stored_in_separate_key_and_loaded_on_demand() {
    let s = setup();
    let id = open(&s, 1_000);
    assert_eq!(s.client.get_escrow(&id).dispute_id, None);
    assert!(s.client.get_dispute_evidence(&id).items.is_empty());

    let h1 = BytesN::from_array(&s.env, &[0xAA; 32]);
    let h2 = BytesN::from_array(&s.env, &[0xBB; 32]);
    s.client.raise_dispute(
        &s.buyer,
        &id,
        &dispute::DisputeReason::Defective,
        &Some(h1.clone()),
    );
    s.client.submit_evidence(&s.seller, &id, &h2);

    let escrow = s.client.get_escrow(&id);
    assert_eq!(escrow.dispute_id, Some(id));

    let evidence = s.client.get_dispute_evidence(&id);
    assert_eq!(evidence.dispute_id, id);
    assert_eq!(evidence.items.len(), 2);
    assert_eq!(evidence.items.get(0).unwrap().hash, h1);
    assert_eq!(evidence.items.get(1).unwrap().hash, h2);
    assert_eq!(s.client.get_evidence(&id), evidence.items);
}

#[test]
fn concurrent_escrows_for_same_merchant_do_not_interfere() {
    let s = setup();
    let buyer2 = Address::generate(&s.env);
    let buyer3 = Address::generate(&s.env);
    let sac = StellarAssetClient::new(&s.env, &s.asset);
    sac.mint(&buyer2, &5_000);
    sac.mint(&buyer3, &5_000);

    let now = s.env.ledger().timestamp();
    let e1 = s.client.create(
        &s.buyer,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &1_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );
    let e2 = s.client.create(
        &buyer2,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &2_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );
    let e3 = s.client.create(
        &buyer3,
        &s.seller,
        &s.arbiter,
        &s.asset,
        &3_000,
        &(now + 3 * DAY),
        &(2 * DAY),
        &(now + 33 * DAY),
    );
    let e4 = open(&s, 1_500);
    assert_eq!(s.client.escrow_count(), 4);

    // Raise dispute on e2 while releasing e1 partially and refunding e3.
    s.client.raise_dispute(
        &buyer2,
        &e2,
        &dispute::DisputeReason::WrongItem,
        &Some(BytesN::from_array(&s.env, &[1u8; 32])),
    );
    s.client.refund(&e3);

    s.env
        .ledger()
        .with_mut(|l| l.timestamp += MIN_ESCROW_LOCK_PERIOD);
    assert_eq!(s.client.release_partial(&e1, &400), 600);
    s.client.resolve(&e2, &2_500); // 25% to buyer2 (500), 75% to seller (1_500)
    s.client.release(&e4);

    assert_eq!(s.client.get_escrow(&e1).status, EscrowStatus::Funded);
    assert_eq!(s.client.get_escrow(&e1).remaining(), 600);
    assert_eq!(s.client.get_escrow(&e2).status, EscrowStatus::Resolved);
    assert_eq!(s.client.get_escrow(&e3).status, EscrowStatus::Refunded);
    assert_eq!(s.client.get_escrow(&e4).status, EscrowStatus::Released);

    assert_eq!(s.token.balance(&s.seller), 400 + 1_500 + 1_500);
    assert_eq!(s.token.balance(&buyer2), 3_500);
    assert_eq!(s.token.balance(&buyer3), 5_000);
    assert_eq!(s.token.balance(&s.client.address), 600);
}
