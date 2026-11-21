//! Restore icons from the latest snapshot (used after diagnostic runs).
#![cfg(windows)]
fn main() {
    match nvdesk_bridge::icons::restore_icons() {
        Ok(n) => println!("restored {n} icons"),
        Err(e) => println!("ERR: {e:#}"),
    }
}
