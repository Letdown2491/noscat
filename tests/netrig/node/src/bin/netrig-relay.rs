//! netrig relay: an in-memory Nostr relay (nostr-relay-builder) on
//! RELAY_ADDR (default 0.0.0.0:7777), for the island scenarios
//! (`island.sh`). It keeps everything and runs until killed.

use std::net::SocketAddr;

use nostr_relay_builder::prelude::{LocalRelay, RelayBuilder};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let addr: SocketAddr = std::env::var("RELAY_ADDR").unwrap_or_else(|_| "0.0.0.0:7777".into()).parse()?;
    let relay = LocalRelay::new(RelayBuilder::default().addr(addr.ip()).port(addr.port()));
    relay.run().await?;
    println!("relay on {}", relay.url().await);
    std::future::pending::<()>().await;
    Ok(())
}
