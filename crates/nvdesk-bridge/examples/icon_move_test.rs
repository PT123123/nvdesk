//! Single-icon move primitive test: move, read back immediately / after 1s / 3s.
#![cfg(windows)]

use nvdesk_bridge::icons::{snapshot_icons, IconMover};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (index, x, y): (i32, i32, i32) = match args.len() {
        3 => (args[0].parse().unwrap(), args[1].parse().unwrap(), args[2].parse().unwrap()),
        _ => {
            println!("usage: icon_move_test <index> <x> <y>");
            return;
        }
    };
    let snap = snapshot_icons().unwrap();
    let Some(icon) = snap.icons.iter().find(|i| i.index == index) else {
        println!("index {index} not found");
        return;
    };
    println!("target: [{}] {:?} currently at ({},{})", icon.index, icon.label, icon.x, icon.y);
    println!("spacing={:?} lattice={:?}", snap.spacing, snap.lattice);
    let mover = IconMover::open().unwrap();
    let after = mover.move_icon(index, x, y).unwrap();
    println!("after move: ({},{})  match={}", after.0, after.1, after == (x, y));
    std::thread::sleep(std::time::Duration::from_secs(1));
    let snap2 = snapshot_icons().unwrap();
    let icon2 = snap2.icons.iter().find(|i| i.index == index).unwrap();
    println!("after 1s: ({},{})  match={}", icon2.x, icon2.y, (icon2.x, icon2.y) == (x, y));
    std::thread::sleep(std::time::Duration::from_secs(2));
    let snap3 = snapshot_icons().unwrap();
    let icon3 = snap3.icons.iter().find(|i| i.index == index).unwrap();
    println!("after 3s: ({},{})  match={}", icon3.x, icon3.y, (icon3.x, icon3.y) == (x, y));
}
