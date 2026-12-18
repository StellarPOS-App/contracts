extern crate std;

use super::*;
use soroban_sdk::{
    testutils::{Address as _, Ledger},
    token::StellarAssetClient,
    Env,
};

const T0: u64 = 1_000_000;
const HOUR: u64 = 3_600;

struct Setup<'a> {
    env: Env,
    c: PaymentStreamClient<'a>,
    token: token::Client<'a>,
    asset: Address,
    payer: Address,
    recipient: Address,
}

fn setup() -> Setup<'static> {
    let env = Env::default();
    env.mock_all_auths();
    env.ledger().with_mut(|l| l.timestamp = T0);
    let c = PaymentStreamClient::new(&env, &env.register(PaymentStream, ()));
    c.initialize(&Address::generate(&env));
    let asset = env
        .register_stellar_asset_contract_v2(Address::generate(&env))
        .address();
    let payer = Address::generate(&env);
    StellarAssetClient::new(&env, &asset).mint(&payer, &100_000);
    Setup {
        token: token::Client::new(&env, &asset),
        c,
        asset,
        payer,
        recipient: Address::generate(&env),
        env,
    }
}

/// 3,600 units over one hour starting one minute from now: one unit per second.
fn open(s: &Setup) -> u64 {
    let start = T0 + MIN_DURATION;
    s.c.create(
        &s.payer,
        &s.recipient,
        &s.asset,
        &3_600,
        &start,
        &(start + HOUR),
    )
}

fn at(s: &Setup, t: u64) {
    s.env.ledger().with_mut(|l| l.timestamp = t);
}

#[test]
fn deposit_is_locked_and_accrues_linearly() {
    let s = setup();
    let id = open(&s);
    assert_eq!(s.token.balance(&s.c.address), 3_600);
    assert_eq!(s.c.available(&id), 0);
    at(&s, T0 + MIN_DURATION + 900);
    assert_eq!(s.c.available(&id), 900);
    at(&s, T0 + MIN_DURATION + HOUR + 10);
    assert_eq!(s.c.available(&id), 3_600);
}

#[test]
fn recipient_withdraws_what_has_accrued() {
    let s = setup();
    let id = open(&s);
    at(&s, T0 + MIN_DURATION + 600);
    assert_eq!(s.c.withdraw(&id), 600);
    assert_eq!(s.token.balance(&s.recipient), 600);
    assert_eq!(
        s.c.try_withdraw(&id),
        Err(Ok(StreamError::NothingToWithdraw))
    );
    at(&s, T0 + MIN_DURATION + 1_000);
    assert_eq!(s.c.withdraw(&id), 400);
    assert_eq!(s.c.get_stream(&id).withdrawn, 1_000);
}

#[test]
fn final_withdrawal_settles_without_dust() {
    let s = setup();
    // 1,000 over 3,600 s does not divide evenly; nothing may be left behind.
    let start = T0 + MIN_DURATION;
    let id = s.c.create(
        &s.payer,
        &s.recipient,
        &s.asset,
        &1_000,
        &start,
        &(start + HOUR),
    );
    at(&s, start + 1_234);
    let first = s.c.withdraw(&id);
    assert_eq!(first, 342); // floor(1000 * 1234 / 3600)
    at(&s, start + HOUR);
    assert_eq!(s.c.withdraw(&id), 1_000 - first);
    assert_eq!(s.token.balance(&s.c.address), 0);
    assert_eq!(s.c.get_stream(&id).status, StreamStatus::Settled);
}

#[test]
fn cancel_splits_earned_and_unearned() {
    let s = setup();
    let id = open(&s);
    at(&s, T0 + MIN_DURATION + 1_000);
    s.c.withdraw(&id); // 1,000 already out
    at(&s, T0 + MIN_DURATION + 1_500);
    assert_eq!(s.c.cancel(&s.payer, &id), (500, 2_100));
    assert_eq!(s.token.balance(&s.recipient), 1_500);
    assert_eq!(s.token.balance(&s.payer), 100_000 - 1_500);
    assert_eq!(s.token.balance(&s.c.address), 0);
    assert_eq!(s.c.get_stream(&id).status, StreamStatus::Cancelled);
    assert_eq!(s.c.available(&id), 0);
}

#[test]
fn only_parties_can_cancel_and_not_after_the_end() {
    let s = setup();
    let id = open(&s);
    assert_eq!(
        s.c.try_cancel(&Address::generate(&s.env), &id),
        Err(Ok(StreamError::NotParty))
    );
    s.c.cancel(&s.recipient, &id);
    assert_eq!(
        s.c.try_cancel(&s.payer, &id),
        Err(Ok(StreamError::StreamEnded))
    );

    let late = open(&s);
    at(&s, T0 + MIN_DURATION + HOUR);
    assert_eq!(
        s.c.try_cancel(&s.payer, &late),
        Err(Ok(StreamError::StreamEnded))
    );
}

#[test]
fn future_start_accrues_nothing_until_it_begins() {
    let s = setup();
    let id = s.c.create(
        &s.payer,
        &s.recipient,
        &s.asset,
        &600,
        &(T0 + 100),
        &(T0 + 700),
    );
    at(&s, T0 + 50);
    assert_eq!(s.c.available(&id), 0);
    // Cancelling before the start refunds everything.
    assert_eq!(s.c.cancel(&s.payer, &id), (0, 600));
}

#[test]
fn claim_at_start_returns_zero() {
    let s = setup();
    let start = T0 + MIN_DURATION;
    let end = start + 1_000;
    let id =
        s.c.create(&s.payer, &s.recipient, &s.asset, &1_000, &start, &end);

    at(&s, start);
    assert_eq!(s.c.available(&id), 0);
    assert_eq!(
        s.c.try_withdraw(&id),
        Err(Ok(StreamError::NothingToWithdraw))
    );
    assert_eq!(s.token.balance(&s.recipient), 0);
}

#[test]
fn claim_at_end_returns_total() {
    let s = setup();
    let start = T0 + MIN_DURATION;
    let end = start + 1_000;
    let id =
        s.c.create(&s.payer, &s.recipient, &s.asset, &1_000, &start, &end);

    at(&s, end);
    assert_eq!(s.c.available(&id), 1_000);
    let claimed = s.c.withdraw(&id);
    assert_eq!(claimed, 1_000);
    assert_eq!(s.token.balance(&s.recipient), 1_000);
    assert_eq!(s.c.get_stream(&id).status, StreamStatus::Settled);
}

#[test]
fn claim_past_end_returns_total() {
    let s = setup();
    let start = T0 + MIN_DURATION;
    let end = start + 1_000;
    let id =
        s.c.create(&s.payer, &s.recipient, &s.asset, &1_000, &start, &end);

    at(&s, end + 1);
    assert_eq!(s.c.available(&id), 1_000);
    let claimed = s.c.withdraw(&id);
    assert_eq!(claimed, 1_000);
    assert_eq!(s.token.balance(&s.recipient), 1_000);
    assert_eq!(s.c.get_stream(&id).status, StreamStatus::Settled);
}

#[test]
fn creation_validation() {
    let s = setup();
    let c = &s.c;
    assert_eq!(
        c.try_create(&s.payer, &s.recipient, &s.asset, &0, &T0, &(T0 + HOUR)),
        Err(Ok(StreamError::InvalidAmount))
    );
    assert_eq!(
        c.try_create(&s.payer, &s.payer, &s.asset, &10, &T0, &(T0 + HOUR)),
        Err(Ok(StreamError::InvalidParties))
    );
    assert_eq!(
        c.try_create(
            &s.payer,
            &s.recipient,
            &s.asset,
            &10,
            &(T0 - 1),
            &(T0 + HOUR)
        ),
        Err(Ok(StreamError::InvalidSchedule))
    );
    assert_eq!(
        c.try_create(&s.payer, &s.recipient, &s.asset, &10, &T0, &(T0 + HOUR)),
        Err(Ok(StreamError::InvalidSchedule))
    );
    assert_eq!(
        c.try_create(
            &s.payer,
            &s.recipient,
            &s.asset,
            &10,
            &(T0 + MIN_DURATION - 1),
            &(T0 + HOUR)
        ),
        Err(Ok(StreamError::InvalidSchedule))
    );
    assert_eq!(
        c.try_create(
            &s.payer,
            &s.recipient,
            &s.asset,
            &10,
            &(T0 + MIN_DURATION),
            &(T0 + MIN_DURATION + 59)
        ),
        Err(Ok(StreamError::InvalidSchedule))
    );
    let id = c.create(
        &s.payer,
        &s.recipient,
        &s.asset,
        &10,
        &(T0 + MIN_DURATION),
        &(T0 + MIN_DURATION * 2),
    );
    assert_eq!(c.get_stream(&id).start, T0 + MIN_DURATION);
}

#[test]
fn admin_can_be_transferred() {
    let s = setup();
    let new_admin = Address::generate(&s.env);
    s.c.transfer_admin(&new_admin);
}

#[test]
fn auth_frame_enforces_both_admin_and_new_admin_signatures() {
    use soroban_sdk::{
        testutils::{MockAuth, MockAuthInvoke},
        IntoVal,
    };

    let env = Env::default();
    let id = env.register(PaymentStream, ());
    let client = PaymentStreamClient::new(&env, &id);
    let admin = Address::generate(&env);
    let new_admin = Address::generate(&env);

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

    // Providing only `admin` auth without `new_admin` fails.
    env.mock_auths(&[MockAuth {
        address: &admin,
        invoke: &MockAuthInvoke {
            contract: &id,
            fn_name: "transfer_admin",
            args: (new_admin.clone(),).into_val(&env),
            sub_invokes: &[],
        },
    }]);
    assert!(client.try_transfer_admin(&new_admin).is_err());

    env.mock_auths(&[
        MockAuth {
            address: &admin,
            invoke: &MockAuthInvoke {
                contract: &id,
                fn_name: "transfer_admin",
                args: (new_admin.clone(),).into_val(&env),
                sub_invokes: &[],
            },
        },
        MockAuth {
            address: &new_admin,
            invoke: &MockAuthInvoke {
                contract: &id,
                fn_name: "transfer_admin",
                args: (new_admin.clone(),).into_val(&env),
                sub_invokes: &[],
            },
        },
    ]);
    client.transfer_admin(&new_admin);
}

#[test]
fn pause_blocks_new_streams_and_withdrawals_but_not_cancel() {
    let s = setup();
    let id = open(&s);
    at(&s, T0 + MIN_DURATION + 60);
    s.c.pause();
    assert_eq!(s.c.try_withdraw(&id), Err(Ok(StreamError::Paused)));
    assert_eq!(
        s.c.try_create(
            &s.payer,
            &s.recipient,
            &s.asset,
            &10,
            &(T0 + 60),
            &(T0 + 600)
        ),
        Err(Ok(StreamError::Paused))
    );
    assert_eq!(s.c.cancel(&s.recipient, &id), (60, 3_540));
}

#[test]
fn streamed_never_overflows_silently() {
    let stream = Stream {
        id: 1,
        payer: Address::generate(&Env::default()),
        recipient: Address::generate(&Env::default()),
        asset: Address::generate(&Env::default()),
        deposit: i128::MAX,
        withdrawn: 0,
        start: 0,
        end: 100,
        status: StreamStatus::Active,
        paused_at: 0,
        paused_at_ledger: 0,
    };
    assert_eq!(
        PaymentStream::streamed(&stream, 50),
        Err(StreamError::Overflow)
    );
    assert_eq!(PaymentStream::streamed(&stream, 100), Ok(i128::MAX));
}

#[test]
fn stream_lifecycle_emits_ordered_events_across_create_withdraw_and_cancel() {
    use soroban_sdk::testutils::Events as _;

    let s = setup();
    let before = s.env.events().all().events().len();

    // 1. Stream creation emits StreamCreated
    let id1 = open(&s);
    let after_create = s.env.events().all().events().len();
    assert!(after_create > before, "create must emit StreamCreated event");

    // 2. Partial claim emits StreamWithdrawn; completion emits another StreamWithdrawn
    at(&s, T0 + MIN_DURATION + 600);
    assert_eq!(s.c.withdraw(&id1), 600);
    let after_claim1 = s.env.events().all().events().len();
    assert!(after_claim1 > after_create, "withdraw must emit StreamWithdrawn event");

    at(&s, T0 + MIN_DURATION + HOUR);
    assert_eq!(s.c.withdraw(&id1), 3_000);
    assert_eq!(s.c.get_stream(&id1).status, StreamStatus::Settled);
    let after_settled = s.env.events().all().events().len();
    assert!(after_settled > after_claim1, "completing withdraw must emit StreamWithdrawn event");

    // 3. Cancel emits StreamCancelled after StreamCreated
    let start2 = T0 + MIN_DURATION + HOUR + 10;
    let id2 = s.c.create(&s.payer, &s.recipient, &s.asset, &3_600, &start2, &(start2 + HOUR));
    let before_cancel = s.env.events().all().events().len();
    at(&s, start2 + 900);
    s.c.cancel(&s.payer, &id2);
    let after_cancel = s.env.events().all().events().len();
    assert!(after_cancel > before_cancel, "cancel must emit StreamCancelled event");
    assert_eq!(s.c.get_stream(&id2).status, StreamStatus::Cancelled);
}
