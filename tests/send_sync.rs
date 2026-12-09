//! Compile-time checks that the public error and value types are
//! `Send + Sync`. Embedders need to hand results to another thread or
//! convert them to `anyhow::Error`, both of which require `Send + Sync`.

use flare::{BudgetError, CapabilityError, FlareError, UserRaisedError, Value};

fn assert_send<T: Send>() {}
fn assert_sync<T: Sync>() {}

#[test]
fn public_errors_and_values_are_send_sync() {
    assert_send::<Value>();
    assert_sync::<Value>();
    assert_send::<FlareError>();
    assert_sync::<FlareError>();
    assert_send::<BudgetError>();
    assert_sync::<BudgetError>();
    assert_send::<CapabilityError>();
    assert_sync::<CapabilityError>();
    assert_send::<UserRaisedError>();
    assert_sync::<UserRaisedError>();
}
