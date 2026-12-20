//! Shared by the tests of all crates here.

/// A relay for the test. It picks its port at random, and another test may
/// have it.
pub async fn mock_relay() -> nostr_relay_builder::MockRelay {
    for _ in 0..20 {
        if let Ok(r) = nostr_relay_builder::MockRelay::run().await {
            return r;
        }
    }
    panic!("no port for a mock relay");
}
