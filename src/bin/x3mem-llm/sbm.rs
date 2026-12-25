//! Placement optimizers for a chain of tensor groups with a VRAM budget.
//!
//! `sbm` is our own open implementation of ballistic Simulated Bifurcation,
//! following the algorithm Toshiba published. It is not Toshiba's product
//! (SQBM+). The VRAM budget is handled with an adaptive multiplier and a
//! repair step. `greedy` and `exact` exist to check its answers.

pub struct Problem {
    /// Milliseconds saved per token when group i lives on the GPU (may be < 0).
    pub gain: Vec<f64>,
    /// VRAM bytes group i needs.
    pub weight: Vec<u64>,
    pub capacity: u64,
    /// Cost in ms of each CPU/GPU boundary between neighbouring groups.
    pub switch: f64,
}

impl Problem {
    fn used(&self, x: &[bool]) -> u64 {
        x.iter().zip(&self.weight).filter(|p| *p.0).map(|p| p.1).sum()
    }

    /// Lower is better; infinite when the budget is exceeded.
    pub fn cost(&self, x: &[bool]) -> f64 {
        if self.used(x) > self.capacity {
            return f64::INFINITY;
        }
        let gain: f64 = x.iter().zip(&self.gain).filter(|p| *p.0).map(|p| p.1).sum();
        let cuts = x.windows(2).filter(|w| w[0] != w[1]).count();
        cuts as f64 * self.switch - gain
    }

    /// Drop the least valuable groups until it fits, then flip while it helps.
    fn repair(&self, x: &mut [bool]) {
        let density = |i: usize| self.gain[i] / self.weight[i].max(1) as f64;
        while self.used(x) > self.capacity {
            let worst = (0..x.len())
                .filter(|&i| x[i])
                .min_by(|&a, &b| density(a).total_cmp(&density(b)));
            match worst {
                Some(i) => x[i] = false,
                None => break,
            }
        }
        // A flip only changes its own gain, weight and two boundaries, so each
        // one is priced in O(1) instead of recomputing the whole cost.
        let mut used = self.used(x);
        loop {
            let mut improved = false;
            for i in 0..x.len() {
                let on = !x[i];
                let total = if on { used + self.weight[i] } else { used - self.weight[i] };
                if total > self.capacity {
                    continue;
                }
                let mut delta = if on { -self.gain[i] } else { self.gain[i] };
                for j in [i.checked_sub(1), (i + 1 < x.len()).then_some(i + 1)].into_iter().flatten() {
                    delta += if x[j] == on { -self.switch } else { self.switch };
                }
                if delta < -1e-12 {
                    x[i] = on;
                    used = total;
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }
}

pub fn greedy(p: &Problem) -> Vec<bool> {
    let mut order: Vec<usize> = (0..p.gain.len()).filter(|&i| p.gain[i] > 0.0).collect();
    let density = |i: usize| p.gain[i] / p.weight[i].max(1) as f64;
    order.sort_by(|&a, &b| density(b).total_cmp(&density(a)));
    let mut x = vec![false; p.gain.len()];
    let mut used = 0;
    for i in order {
        if used + p.weight[i] <= p.capacity {
            used += p.weight[i];
            x[i] = true;
        }
    }
    if p.cost(&x) > 0.0 {
        x.fill(false);
    }
    x
}

/// Dynamic programming with the budget rounded to 1/4096 (weights round up).
pub fn exact(p: &Problem) -> Vec<bool> {
    const UNITS: usize = 4096;
    let n = p.gain.len();
    let unit = (p.capacity / UNITS as u64).max(1);
    let cap = (p.capacity / unit) as usize;
    let inf = f64::INFINITY;
    let mut best = vec![[inf; 2]; cap + 1];
    best[0][0] = 0.0;
    let mut from = vec![vec![[0u8; 2]; cap + 1]; n];
    for i in 0..n {
        let mut next = vec![[inf; 2]; cap + 1];
        let w = p.weight[i].div_ceil(unit) as usize;
        for u in 0..=cap {
            for prev in 0..2 {
                let base = best[u][prev];
                if base == inf {
                    continue;
                }
                for bit in 0..2 {
                    let v = u + if bit == 1 { w } else { 0 };
                    if v > cap {
                        continue;
                    }
                    let cut = if i > 0 && bit != prev { p.switch } else { 0.0 };
                    let c = base + cut - if bit == 1 { p.gain[i] } else { 0.0 };
                    if c < next[v][bit] {
                        next[v][bit] = c;
                        from[i][v][bit] = prev as u8;
                    }
                }
            }
        }
        best = next;
    }
    let (mut u, mut bit) = (0, 0);
    for v in 0..=cap {
        for b in 0..2 {
            if best[v][b] < best[u][bit] {
                (u, bit) = (v, b);
            }
        }
    }
    let mut x = vec![false; n];
    for i in (0..n).rev() {
        x[i] = bit == 1;
        let prev = from[i][u][bit] as usize;
        if x[i] {
            u -= p.weight[i].div_ceil(unit) as usize;
        }
        bit = prev;
    }
    x
}

fn run(p: &Problem, seed: u64, steps: usize) -> Vec<bool> {
    let n = p.gain.len();
    let scale = p.gain.iter().fold(p.switch.max(1e-9), |m, g| m.max(g.abs()));
    let cap = p.capacity.max(1) as f64;
    let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut random = move || {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng as f64 / u64::MAX as f64) * 0.2 - 0.1
    };
    let mut pos: Vec<f64> = (0..n).map(|_| random()).collect();
    let mut mom: Vec<f64> = (0..n).map(|_| random()).collect();
    let (dt, c0) = (0.1, 0.5);
    let mut lambda = 0.0;
    let mut best = vec![false; n];
    let mut best_cost = p.cost(&best);
    for step in 0..steps {
        let pump = step as f64 / steps as f64;
        let bits: Vec<f64> = pos.iter().map(|&q| (q + 1.0) / 2.0).collect();
        for i in 0..n {
            let mut grad = -p.gain[i] / scale + lambda * p.weight[i] as f64 / cap;
            let near = [i.checked_sub(1), (i + 1 < n).then_some(i + 1)];
            for j in near.into_iter().flatten() {
                grad += p.switch / scale * (1.0 - 2.0 * bits[j]);
            }
            mom[i] += dt * (-(1.0 - pump) * pos[i] - c0 * grad);
        }
        let mut used = 0.0;
        for i in 0..n {
            pos[i] += dt * mom[i];
            if pos[i].abs() > 1.0 {
                pos[i] = pos[i].signum();
                mom[i] = 0.0;
            }
            used += (pos[i] + 1.0) / 2.0 * p.weight[i] as f64;
        }
        lambda = (lambda + 0.05 * (used - cap) / cap).max(0.0);
        if step % 100 == 99 || step + 1 == steps {
            let mut x: Vec<bool> = pos.iter().map(|&q| q > 0.0).collect();
            p.repair(&mut x);
            let c = p.cost(&x);
            if c < best_cost {
                best_cost = c;
                best = x;
            }
        }
    }
    best
}

/// Independent bSB runs, one per thread; the cheapest answer wins.
pub fn sbm(p: &Problem, restarts: usize, steps: usize) -> Vec<bool> {
    std::thread::scope(|s| {
        let runs: Vec<_> = (0..restarts.max(1))
            .map(|k| s.spawn(move || run(p, k as u64 + 1, steps)))
            .collect();
        runs.into_iter()
            .filter_map(|t| t.join().ok())
            .min_by(|a, b| p.cost(a).total_cmp(&p.cost(b)))
            .unwrap_or_else(|| vec![false; p.gain.len()])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn problem() -> Problem {
        Problem {
            gain: (0..24).map(|i| if i % 2 == 0 { 5.0 } else { 1.0 }).collect(),
            weight: (0..24).map(|i| if i % 2 == 0 { 100 } else { 400 }).collect(),
            capacity: 900,
            switch: 0.3,
        }
    }

    #[test]
    fn respects_budget_and_is_near_exact() {
        let p = problem();
        let best = p.cost(&exact(&p));
        assert!(best < 0.0);
        for x in [greedy(&p), sbm(&p, 4, 1000)] {
            assert!(p.cost(&x).is_finite());
            assert!(p.cost(&x) >= best - 1e-9);
        }
        assert!(p.cost(&sbm(&p, 4, 1000)) <= best * 0.9);
    }

    #[test]
    fn slow_gpu_takes_nothing() {
        let mut p = problem();
        p.gain.iter_mut().for_each(|g| *g = -*g);
        for x in [greedy(&p), exact(&p), sbm(&p, 2, 500)] {
            assert!(x.iter().all(|b| !b));
        }
    }
}
