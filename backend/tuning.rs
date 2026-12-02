//! Per-direction sequential transfer sizing. No allocation or synthetic writes.
const SAMPLES: usize = 5;
const RECHECK: usize = 256;

#[derive(Clone, Default)]
struct Candidate {
    size: usize,
    times: [u64; SAMPLES],
    count: usize,
}

#[derive(Clone)]
pub struct Tuner {
    candidates: [Candidate; 5],
    len: usize,
    target: Option<u64>,
    used: usize,
    recommended: Option<usize>,
    measured: usize,
}

impl Tuner {
    pub(crate) fn new(
        align: usize,
        preferred: usize,
        limit: usize,
        target: Option<u64>,
    ) -> Option<Self> {
        if align == 0 || preferred == 0 || limit < align || target == Some(0) {
            return None;
        }
        let limit = limit - limit % align;
        let mut t = Self {
            candidates: Default::default(),
            len: 0,
            target,
            used: 0,
            recommended: None,
            measured: 0,
        };
        for hint in [
            preferred / 4,
            preferred,
            preferred.saturating_mul(2),
            preferred.saturating_mul(4),
            limit,
        ] {
            let size = hint.clamp(align, limit) / align * align;
            if t.len == 0 || t.candidates[t.len - 1].size != size {
                t.candidates[t.len].size = size;
                t.len += 1;
            }
        }
        Some(t)
    }

    pub fn candidates(&self) -> impl Iterator<Item = usize> + '_ {
        self.candidates[..self.len].iter().map(|c| c.size)
    }
    /// Most recent choice for the largest contiguous set of sampled sizes.
    /// Smaller caller requests can learn a useful profile without exercising the maximum.
    pub fn recommended(&self) -> Option<usize> {
        self.recommended
    }

    fn better(&self, a: &Candidate, b: &Candidate) -> bool {
        // Samples stay sorted. Rank compliant candidates by median time/byte.
        let worst_a = a.times[SAMPLES - 1];
        let worst_b = b.times[SAMPLES - 1];
        if let Some(target) = self.target {
            match (worst_a <= target, worst_b <= target) {
                (true, false) => return true,
                (false, true) => return false,
                (false, false) if worst_a != worst_b => return worst_a < worst_b,
                _ => {}
            }
        }
        (a.times[SAMPLES / 2] as u128) * (b.size as u128)
            < (b.times[SAMPLES / 2] as u128) * (a.size as u128)
    }

    pub(crate) fn next(&self, available: usize) -> (usize, bool) {
        if self.measured > 0
            && (self.measured == self.len || available < self.candidates[self.measured].size)
            && let Some(n) = self.recommended
            && n <= available
        {
            return (n, false);
        }
        let active = &self.candidates[..self.len];
        let end = active.partition_point(|c| c.size <= available);
        if end == 0 {
            return (available, false);
        }
        let eligible = &active[..end];
        let mut best = &eligible[0];
        for c in &eligible[1..] {
            if c.count < best.count
                || (c.count == SAMPLES && best.count == SAMPLES && self.better(c, best))
            {
                best = c;
            }
        }
        (best.size, best.count < SAMPLES)
    }

    pub(crate) fn observe(&mut self, size: usize, ns: Option<u64>) {
        if let Some(ns) = ns {
            let c = self.candidates[..self.len]
                .iter_mut()
                .find(|c| c.size == size)
                .expect("only candidate-sized calls are sampled");
            c.times[c.count] = ns.max(1);
            c.count += 1;
            c.times[..c.count].sort_unstable();
            let measured = self.candidates[..self.len]
                .iter()
                .take_while(|c| c.count == SAMPLES)
                .count();
            if measured > self.measured {
                self.measured = measured;
                let mut best = &self.candidates[0];
                for c in &self.candidates[1..measured] {
                    if self.better(c, best) {
                        best = c;
                    }
                }
                self.recommended = Some(best.size);
            }
        } else if self.measured > 0 && size >= self.candidates[0].size {
            self.used += 1;
            if self.used >= RECHECK {
                for c in &mut self.candidates[..self.len] {
                    c.count = 0;
                }
                self.used = 0;
                self.measured = 0;
            }
        }
    }
}
