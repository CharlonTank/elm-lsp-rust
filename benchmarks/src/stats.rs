//! How sure a difference between the arms is. The task is the unit of all of it, as the sessions
//! of one task are not independent of each other. The same records always give the same figures.

/// How many times the tasks are drawn again for an interval, and what the draws start from
pub const DRAWS: usize = 4000;
const SEED: u32 = 1;

/// The fewest tasks that get an interval. A few of them give a handful of changes, however
/// often they are drawn.
const MIN_TASKS: usize = 10;

/// What the baseline and the other arm took for a task, all its sessions together
pub type Sums = [f64; 2];

/// Numbers from 0 up to 1, the same ones on every machine (mulberry32)
struct Random(u32);

impl Random {
    fn next(&mut self) -> f64 {
        self.0 = self.0.wrapping_add(0x6d2b_79f5);
        let mut mixed = (self.0 ^ self.0 >> 15).wrapping_mul(self.0 | 1);
        mixed ^= mixed.wrapping_add((mixed ^ mixed >> 7).wrapping_mul(mixed | 61));
        f64::from(mixed ^ mixed >> 14) / 2f64.powi(32)
    }

    fn pick<T: Copy>(&mut self, from: &[T]) -> T {
        from[(self.next() * from.len() as f64) as usize]
    }
}

pub fn total(tasks: impl Iterator<Item = Sums>) -> Sums {
    tasks.fold([0.0, 0.0], |[a, b], [c, d]| [a + c, b + d])
}

/// How much more than the baseline the other arm took, in percent, so that less is a minus.
/// None where the baseline took nothing.
pub fn change([without, with]: Sums) -> Option<f64> {
    (without > 0.0).then_some(100.0 * (with - without) / without)
}

/// The value below which a share of the sorted values lies, read between the two nearest
fn quantile(sorted: &[f64], share: f64) -> f64 {
    let at = (sorted.len() - 1) as f64 * share;
    let below = sorted[at as usize];
    below + (sorted[at.ceil() as usize] - below) * at.fract()
}

/// Where the change lies in 95 of 100 draws of as many tasks. None where there are too few, or
/// where the baseline took nothing in one of the draws: the others would hide it.
pub fn interval(tasks: &[Sums]) -> Option<[f64; 2]> {
    if tasks.len() < MIN_TASKS {
        return None;
    }
    let mut random = Random(SEED);
    let draws = (0..DRAWS).map(|_| change(total(tasks.iter().map(|_| random.pick(tasks)))));
    let mut changes = draws.collect::<Option<Vec<f64>>>()?;
    changes.sort_by(f64::total_cmp);
    Some([quantile(&changes, 0.025), quantile(&changes, 0.975)])
}

/// How likely a split as uneven as this one is, or a more uneven one, where a coin decides
/// for each task which arm solves it more often: the exact sign test with two sides
pub fn chance(baseline_more: usize, other_more: usize) -> f64 {
    let tosses = baseline_more + other_more;
    let mut ways = 0.5f64.powi(tosses as i32);
    let mut tail = ways;
    for heads in 1..=baseline_more.min(other_more) {
        ways *= (tosses - heads + 1) as f64 / heads as f64;
        tail += ways;
    }
    (2.0 * tail).min(1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_quantile_lies_between_its_neighbours() {
        assert_eq!(quantile(&[0.0, 10.0, 20.0, 30.0, 40.0], 0.025), 1.0);
        assert_eq!(quantile(&[7.0], 0.975), 7.0);
    }

    #[test]
    fn the_draws_are_the_same_everywhere() {
        let mut random = Random(SEED);
        let first = [random.next(), random.next()];
        assert_eq!(first, [0.6270739405881613, 0.002735721180215478]);
    }

    #[test]
    fn an_interval_needs_enough_tasks_and_something_to_compare_with() {
        let even = [[100.0, 60.0]; MIN_TASKS];
        let bounds = interval(&even).unwrap();
        assert!(bounds.iter().all(|bound| (bound + 40.0).abs() < 1e-9));
        assert_eq!(interval(&even[1..]), None);
        let mut idle = [[0.0, 5.0]; MIN_TASKS];
        idle[9] = [100.0, 50.0];
        assert_eq!(interval(&idle), None);
        assert_eq!(change([0.0, 5.0]), None);

        // Tasks that differ spread it around the change of -28 %. Another program, which draws
        // in the same way, gives these bounds too.
        let task = |at| [100.0 + 10.0 * at as f64, 40.0 + 13.0 * (at * 5 % 12) as f64];
        let bounds = interval(&(0..12).map(task).collect::<Vec<Sums>>()).unwrap();
        for (bound, expected) in bounds.iter().zip([-44.43298969072165, -10.219101123595484]) {
            assert!((bound - expected).abs() < 1e-9, "{bounds:?}");
        }
    }

    #[test]
    fn the_sign_test_gives_what_is_worked_out_by_hand() {
        for (one, other, expected) in [
            (0, 6, 2.0 / 64.0),
            (10, 2, 2.0 * 79.0 / 4096.0),
            (3, 3, 1.0),
            (0, 0, 1.0),
        ] {
            let found = chance(one, other);
            assert!((found - expected).abs() < 1e-12, "{one} {other}: {found}");
        }
    }
}
