//! Advisory placement for new, bounded, whole-file writes. No I/O or allocation.
//! A decision is not a reservation. The caller owns admission and file identity.
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Medium {
    Ssd,
    Hdd,
}

/// Estimate for one path from a particular writer to a storage node.
#[derive(Clone, Copy, Debug)]
pub struct Profile {
    /// Sustained payload throughput excluding queue, setup and sync time.
    pub bytes_per_second: u64,
    pub setup_us: u64,
    /// None if the path cannot provide an explicit commit barrier.
    pub sync_us: Option<u64>,
}

// Give regressions half the weight, improvements a quarter. Round towards
// the sample so small differences eventually converge.
fn smooth(old: u64, sample: u64, worse: bool) -> u64 {
    let step = old.abs_diff(sample).div_ceil(if worse { 2 } else { 4 });
    if sample > old { old + step } else { old - step }
}

impl Profile {
    /// Feed a successful, sustained transfer window, never an individual tiny write.
    pub fn observe_transfer(&mut self, bytes: u64, elapsed_us: u64) {
        if bytes == 0 || elapsed_us == 0 {
            return;
        }
        let rate = (u128::from(bytes) * 1_000_000 / u128::from(elapsed_us))
            .clamp(1, u128::from(u64::MAX)) as u64;
        let old = self.bytes_per_second;
        self.bytes_per_second = if old == 0 {
            rate
        } else {
            smooth(old, rate, rate < old)
        };
    }

    pub fn observe_setup(&mut self, elapsed_us: u64) {
        self.setup_us = smooth(self.setup_us, elapsed_us, elapsed_us > self.setup_us);
    }

    /// Sampling cannot grant a capability the node did not advertise.
    pub fn observe_sync(&mut self, elapsed_us: u64) {
        if let Some(old) = self.sync_us {
            self.sync_us = Some(smooth(old, elapsed_us, elapsed_us > old));
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Node {
    pub id: u64,
    pub medium: Medium,
    /// False for offline, read-only, unhealthy or incorrectly mounted paths.
    pub writable: bool,
    /// Exclusive expiry on the router's local monotonic clock.
    pub expires_ms: u64,
    /// After quota, free-space reserve and outstanding allocations.
    pub available_bytes: u64,
    /// Remaining allowance for new writes, or u64::MAX for no limit.
    pub write_budget_bytes: u64,
    /// Compare only within one medium. SSD uses capacity-normalized
    /// committed bytes, HDD uses the number of commit groups.
    pub write_load: u64,
    /// Soft SSD target. Never excludes the last eligible volume.
    pub daily_left: u64,
    pub queue_us: u64,
    pub profile: Profile,
}

#[derive(Clone, Copy, Debug)]
pub enum Hint {
    Auto,
    Latency,
    Bulk,
}

#[derive(Clone, Copy, Debug)]
pub struct Write {
    /// Declared size or a guaranteed upper bound.
    pub bytes: u64,
    pub sync: bool,
    pub hint: Hint,
}

#[derive(Clone, Copy, Debug)]
pub struct Policy {
    pub small_bytes: u64,
    pub ssd_slack_us: u64,
    pub hdd_slack_percent: u8,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            small_bytes: 1 << 20,
            ssd_slack_us: 2_000,
            hdd_slack_percent: 20,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Choice {
    pub id: u64,
    pub medium: Medium,
    pub eta_us: u128,
}

// Track the fastest and least-used candidates in one pass. An unusually
// slow or queued disk must not delay the pool just to equalize counters.
#[derive(Default)]
struct Candidates {
    fast: Option<(u64, Choice)>,
    light: Option<(u64, Choice)>,
}

impl Candidates {
    fn add(&mut self, node: &Node, eta_us: u128) {
        let c = Choice {
            id: node.id,
            medium: node.medium,
            eta_us,
        };
        if self
            .fast
            .is_none_or(|(_, f)| (eta_us, c.id) < (f.eta_us, f.id))
        {
            self.fast = Some((node.write_load, c));
        }
        if node.queue_us == 0
            && self
                .light
                .is_none_or(|(load, l)| (node.write_load, eta_us, c.id) < (load, l.eta_us, l.id))
        {
            self.light = Some((node.write_load, c));
        }
    }

    fn pick(self) -> Option<Choice> {
        let (used, fast) = self.fast?;
        let Some((load, light)) = self.light else {
            return Some(fast);
        };
        // Give a new peer a chance to replace its conservative initial
        // sync estimate. Thereafter bound the extra latency per operation.
        let slack = match light.medium {
            Medium::Ssd if load == 0 => 2_000,
            Medium::Ssd => 1_000,
            Medium::Hdd if load < 4 => 11_000,
            Medium::Hdd => 3_000,
        };
        Some(
            if load < used && light.eta_us <= fast.eta_us + fast.eta_us / 10 + slack {
                light
            } else {
                fast
            },
        )
    }
}

impl Policy {
    /// Batch input rates are already capped per path. A positive queue
    /// marks a reserved stream. Compare one new transfer on an idle path
    /// with the time to drain *all* remaining large bytes on a busy path.
    /// This allows useful parallelism without adding a long final HDD sync.
    pub fn choose_batch(
        &self,
        nodes: &[Node],
        now_ms: u64,
        write: Write,
        remaining_bulk: u64,
    ) -> Option<Choice> {
        if write.bytes <= self.small_bytes {
            return self
                .choose(
                    nodes.iter().filter(|n| n.medium == Medium::Ssd),
                    now_ms,
                    u64::MAX,
                    write,
                )
                .or_else(|| self.choose(nodes, now_ms, u64::MAX, write));
        }
        let Some(free) = self.choose(
            nodes.iter().filter(|n| n.queue_us == 0),
            now_ms,
            u64::MAX,
            write,
        ) else {
            return self.choose(nodes, now_ms, u64::MAX, write);
        };
        let queued = self.choose(
            nodes.iter().filter(|n| n.queue_us != 0),
            now_ms,
            u64::MAX,
            Write {
                bytes: remaining_bulk.max(write.bytes),
                ..write
            },
        );
        match queued {
            Some(drain) if drain.eta_us + u128::from(self.ssd_slack_us) < free.eta_us => {
                // Return the ETA of this file, not that of the whole batch.
                self.choose(
                    nodes.iter().filter(|n| n.id == drain.id),
                    now_ms,
                    u64::MAX,
                    write,
                )
            }
            _ => Some(free),
        }
    }

    /// Scan distinct node IDs once. Pass the writer's available ingress rate
    /// (bytes/s), not the sum of node link speeds. Zero means no path.
    pub fn choose<'a>(
        &self,
        nodes: impl IntoIterator<Item = &'a Node>,
        now_ms: u64,
        ingress_bytes_per_second: u64,
        write: Write,
    ) -> Option<Choice> {
        let prefer_ssd = match write.hint {
            Hint::Auto => write.bytes <= self.small_bytes,
            Hint::Latency => true,
            Hint::Bulk => false,
        };
        let mut flash = Candidates::default();
        let mut reserve = Candidates::default();
        let mut disk = Candidates::default();
        for node in nodes {
            let rate = ingress_bytes_per_second.min(node.profile.bytes_per_second);
            if !node.writable
                || now_ms >= node.expires_ms
                || rate == 0
                || write.bytes > node.available_bytes
                || write.bytes > node.write_budget_bytes
            {
                continue;
            }
            let sync_us = if write.sync {
                let Some(cost) = node.profile.sync_us else {
                    continue;
                };
                cost
            } else {
                0
            };
            let eta_us = u128::from(node.queue_us)
                + u128::from(node.profile.setup_us)
                + (u128::from(write.bytes) * 1_000_000).div_ceil(u128::from(rate))
                + u128::from(sync_us);
            match node.medium {
                Medium::Ssd if write.bytes > node.daily_left => reserve.add(node, eta_us),
                Medium::Ssd => flash.add(node, eta_us),
                Medium::Hdd => disk.add(node, eta_us),
            }
        }
        let hdd = disk.pick();
        let ssd = flash.pick().or_else(|| {
            if prefer_ssd || hdd.is_none() {
                reserve.pick()
            } else {
                None
            }
        });
        match (ssd, hdd) {
            (Some(s), Some(h)) => {
                let use_ssd = if prefer_ssd {
                    s.eta_us <= h.eta_us + u128::from(self.ssd_slack_us)
                } else {
                    h.eta_us * 100 > s.eta_us * (100 + u128::from(self.hdd_slack_percent))
                };
                Some(if use_ssd { s } else { h })
            }
            _ => ssd.or(hdd),
        }
    }
}
