use kura::router::{Choice, Hint, Medium, Node, Policy, Profile, Write};

const MIB: u64 = 1 << 20;
const SMALL: Write = Write {
    bytes: 4096,
    sync: false,
    hint: Hint::Auto,
};
const LARGE: Write = Write {
    bytes: 128 * MIB,
    ..SMALL
};

fn pool() -> [Node; 2] {
    let ssd = Node {
        id: 1,
        medium: Medium::Ssd,
        writable: true,
        write_load: 0,
        daily_left: u64::MAX,
        expires_ms: 100,
        available_bytes: u64::MAX,
        write_budget_bytes: u64::MAX,
        queue_us: 0,
        profile: Profile {
            bytes_per_second: 300 * MIB,
            setup_us: 200,
            sync_us: Some(500),
        },
    };
    let hdd = Node {
        id: 2,
        medium: Medium::Hdd,
        profile: Profile {
            bytes_per_second: 90 * MIB,
            setup_us: 1_000,
            sync_us: Some(20_000),
        },
        ..ssd
    };
    [ssd, hdd]
}

fn choose(nodes: &[Node], write: Write) -> Option<Choice> {
    Policy::default().choose(nodes, 99, 100 * MIB, write)
}

#[test]
fn big_files_spare_flash_when_the_ingress_is_the_bottleneck() {
    let nodes = pool();
    assert_eq!(choose(&nodes, SMALL).unwrap().id, 1);
    assert_eq!(choose(&nodes, LARGE).unwrap().id, 2);
    let fast = Policy::default()
        .choose(&nodes, 99, 400 * MIB, LARGE)
        .unwrap();
    assert_eq!(fast.id, 1);
    assert_eq!(fast.eta_us, 426_867);
    assert_eq!(
        choose(
            &nodes,
            Write {
                hint: Hint::Latency,
                ..LARGE
            }
        )
        .unwrap()
        .id,
        1
    );
}

#[test]
fn learned_commit_time_can_flip_a_borderline_bulk_choice() {
    let mut nodes = pool();
    nodes[0].profile = Profile {
        bytes_per_second: 90 * MIB,
        setup_us: 1_000,
        sync_us: Some(1_000),
    };
    nodes[1].profile.sync_us = Some(10_000);
    let pick = |nodes: &[Node], bytes| {
        let request = Write {
            bytes,
            sync: true,
            hint: Hint::Auto,
        };
        Policy::default()
            .choose_batch(nodes, 99, request, bytes)
            .unwrap()
            .medium
    };
    let borderline = 4 * MIB + 71;
    assert_eq!(pick(&nodes, borderline), Medium::Hdd);
    nodes[0].profile.observe_setup(20);
    nodes[0].profile.observe_sync(80);
    assert_eq!(pick(&nodes, borderline), Medium::Ssd);
    assert_eq!(pick(&nodes, 8 * MIB + 71), Medium::Hdd);
}

#[test]
fn queue_pressure_changes_the_next_placement() {
    let mut nodes = pool();
    nodes[0].queue_us = 2_500;
    assert_eq!(choose(&nodes, SMALL).unwrap().id, 1);
    nodes[0].queue_us = 10_000;
    assert_eq!(choose(&nodes, SMALL).unwrap().id, 2);
    assert_eq!(
        choose(
            &nodes,
            Write {
                sync: true,
                ..SMALL
            }
        )
        .unwrap()
        .id,
        1
    );
}

#[test]
fn passive_slowdown_and_recovery() {
    let mut nodes = pool();
    nodes[1].profile.observe_transfer(10 * MIB, 1_000_000);
    assert_eq!(nodes[1].profile.bytes_per_second, 50 * MIB);
    assert_eq!(choose(&nodes, LARGE).unwrap().id, 1);
    nodes[1].profile.observe_transfer(90 * MIB, 1_000_000);
    assert_eq!(nodes[1].profile.bytes_per_second, 60 * MIB);
    for _ in 0..8 {
        nodes[1].profile.observe_transfer(90 * MIB, 1_000_000);
    }
    assert_eq!(choose(&nodes, LARGE).unwrap().id, 2);
}

#[test]
fn no_unsafe_fallback_when_capacity_or_budget_runs_out() {
    let mut nodes = pool();
    nodes[0].write_budget_bytes = SMALL.bytes - 1;
    nodes[1].available_bytes = SMALL.bytes;
    assert_eq!(choose(&nodes, SMALL).unwrap().id, 2);
    nodes[1].available_bytes -= 1;
    assert!(choose(&nodes, SMALL).is_none());
}

#[test]
fn stale_or_failed_paths_are_excluded() {
    let mut nodes = pool();
    nodes[0].expires_ms = 99;
    nodes[1].writable = false;
    assert!(choose(&nodes, SMALL).is_none());
    assert!(choose(&[], SMALL).is_none());
    assert!(Policy::default().choose(&pool(), 99, 0, SMALL).is_none());
}

#[test]
fn sync_is_a_hard_requirement_and_samples_are_independent() {
    let mut node = pool()[0];
    node.profile.sync_us = None;
    node.profile.observe_sync(50);
    node.profile.observe_setup(400);
    node.profile.observe_transfer(0, 1);
    node.profile.observe_transfer(42, 0);
    assert_eq!(node.profile.setup_us, 300);
    assert_eq!(node.profile.bytes_per_second, 300 * MIB);
    assert!(
        choose(
            &[node],
            Write {
                sync: true,
                ..SMALL
            }
        )
        .is_none()
    );
    assert!(choose(&[node], SMALL).is_some());
}

#[test]
fn ties_are_stable_even_at_extreme_sizes() {
    let mut a = pool()[1];
    a.queue_us = u64::MAX;
    a.profile.bytes_per_second = 1;
    let b = Node { id: 3, ..a };
    let huge = Write {
        bytes: u64::MAX,
        ..LARGE
    };
    let selected = choose(&[b, a], huge).unwrap();
    assert_eq!(selected.id, a.id);
    assert!(selected.eta_us > u128::from(u64::MAX));
    assert_eq!(Some(selected), choose(&[a, b], huge));
}

#[test]
fn batch_uses_backlog_to_keep_slow_sync_off_the_critical_path() {
    let mut nodes = pool();
    assert_eq!(Policy::default().choose_batch(&nodes, 100, SMALL, 0), None);
    nodes[0].queue_us = 65_000;
    nodes[0].profile.bytes_per_second = 250 * MIB;
    nodes[1].profile.bytes_per_second = 40 * MIB;
    let policy = Policy::default();
    let next = Write {
        bytes: 16 * MIB,
        sync: true,
        hint: Hint::Auto,
    };
    let pick = |nodes: &[Node], job, left| policy.choose_batch(nodes, 99, job, left).unwrap().id;
    // Flash can drain a short tail before the first HDD commit, but a
    // larger backlog allows both paths to contribute.
    assert_eq!(pick(&nodes, next, 5 * next.bytes), 1);
    assert_eq!(pick(&nodes, next, 12 * next.bytes), 2);
    assert_eq!(pick(&nodes, SMALL, 12 * next.bytes), 1);
    nodes[0].write_budget_bytes = next.bytes;
    assert_eq!(pick(&nodes, next, 2 * next.bytes), 2);
    nodes[0].write_budget_bytes = 0;
    assert_eq!(pick(&nodes, SMALL, 0), 2);
    nodes[1].writable = false;
    assert_eq!(policy.choose_batch(&nodes, 99, SMALL, 0), None);
}

#[test]
fn same_medium_balancing_respects_latency_and_queue() {
    for mut busy in pool() {
        busy.write_load = 100;
        let mut light = Node {
            id: 3,
            write_load: 10,
            ..busy
        };
        light.profile.setup_us += 450;
        assert_eq!(choose(&[busy, light], SMALL).unwrap().id, light.id);
        assert_eq!(choose(&[light, busy], SMALL).unwrap().id, light.id);
        light.queue_us = 1;
        assert_eq!(choose(&[busy, light], SMALL).unwrap().id, busy.id);
        light.queue_us = 0;
        light.profile.setup_us += 40_000;
        assert_eq!(choose(&[busy, light], SMALL).unwrap().id, busy.id);
    }
}

#[test]
fn ssd_daily_target_yields_bulk_but_never_disables_the_last_disk() {
    let mut nodes = pool();
    let choose = |nodes: &[Node], req| {
        Policy::default()
            .choose(nodes, 99, 400 * MIB, req)
            .map(|c| c.id)
    };
    nodes[0].daily_left = LARGE.bytes;
    assert_eq!(choose(&nodes, LARGE), Some(1));
    nodes[0].daily_left -= 1;
    assert_eq!(choose(&nodes, LARGE), Some(2));
    nodes[0].daily_left = 0;
    assert_eq!(choose(&nodes, SMALL), Some(1));
    let second = Node {
        id: 3,
        daily_left: LARGE.bytes,
        ..nodes[0]
    };
    assert_eq!(choose(&[nodes[0], second], SMALL), Some(3));
    nodes[1].writable = false;
    assert_eq!(choose(&nodes, LARGE), Some(1));
    nodes[0].write_budget_bytes = 0;
    assert_eq!(choose(&nodes, LARGE), None);
}
