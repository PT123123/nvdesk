//! Diagnostics: print icon-list metrics (spacing, lattice, sample icons).
#![cfg(windows)]

use nvdesk_bridge::icons::{peek_spacing_candidates, snapshot_icons};

fn main() {
    match peek_spacing_candidates() {
        Ok(candidates) => println!("spacing candidates = {candidates:?}"),
        Err(e) => println!("candidates ERR: {e:#}"),
    }
    match snapshot_icons() {
        Ok(snap) => {
            println!("icons={} spacing={:?} lattice={:?} client={:?} client_origin_screen={:?}",
                snap.icons.len(), snap.spacing, snap.lattice, snap.client, snap.client_origin_screen);
            for icon in snap.icons.iter().take(12) {
                println!("  [{}] {:?} @ ({},{})  x%150={} y%244={}",
                    icon.index, icon.label, icon.x, icon.y, icon.x % 150, icon.y % 244);
            }
        }
        Err(e) => println!("ERR: {e:#}"),
    }
}
// style probe appended below main via second binary? No — rewrite inline.
