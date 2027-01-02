//! Synthetic replay. No devices, network traffic, or filesystem writes.
use kura::router::{Hint, Medium, Node, Policy, Profile, Write};
use std::{hint::black_box, mem::size_of, time::Instant};

const MIB: u64 = 1 << 20;

fn main() {
    let flash = Node {
        id: 1,
        medium: Medium::Ssd,
        writable: true,
        write_load: 0,
        daily_left: u64::MAX,
        expires_ms: 10_000,
        available_bytes: 100 * 1024 * MIB,
        write_budget_bytes: 20 * 1024 * MIB,
        queue_us: 0,
        profile: Profile {
            bytes_per_second: 300 * MIB,
            setup_us: 200,
            sync_us: Some(800),
        },
    };
    let disk = Node {
        id: 2,
        medium: Medium::Hdd,
        write_budget_bytes: u64::MAX,
        profile: Profile {
            bytes_per_second: 85 * MIB,
            setup_us: 3000,
            sync_us: Some(15000),
        },
        ..flash
    };
    let policy = Policy::default();
    let bulk = Write {
        bytes: 128 * MIB,
        sync: true,
        hint: Hint::Auto,
    };
    let tiny = Write {
        bytes: 4096,
        ..bulk
    };
    let route = |nodes: &[Node], write| policy.choose(nodes, 100, 90 * MIB, write);
    let mut nodes = [flash, disk];
    println!("Synthetic workload, no actual I/O");
    println!("4 KiB: {:?}", route(&nodes, tiny));
    println!("128 MiB: {:?}", route(&nodes, bulk));
    nodes[1].profile.observe_transfer(15 * MIB, 1_000_000);
    println!("128 MiB after HDD slowdown: {:?}", route(&nodes, bulk));
    nodes[0].write_budget_bytes = 0;
    println!(
        "128 MiB after SSD budget exhausted: {:?}",
        route(&nodes, bulk)
    );
    nodes[1].expires_ms = 100;
    println!("128 MiB after HDD expires: {:?}", route(&nodes, bulk));

    println!("Snapshot: {} bytes/node", size_of::<Node>());
    for count in [2, 16, 256, 1024] {
        let pool: Vec<_> = (0..count)
            .map(|id| Node {
                id,
                ..if id % 2 == 0 { flash } else { disk }
            })
            .collect();
        let rounds = 2_000_000 / count;
        let start = Instant::now();
        for _ in 0..rounds {
            black_box(route(black_box(&pool), black_box(bulk)));
        }
        println!(
            "{count} nodes: {:.1} ns/decision",
            start.elapsed().as_nanos() as f64 / rounds as f64
        );
    }
}
