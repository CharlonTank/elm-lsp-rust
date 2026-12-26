//! Work that is the same for many items, spread over a few threads.

/// The threads that `in_parallel` starts at most. Parsing a file takes
/// little time, and each thread holds what it builds until it is taken in.
const MAX_THREADS: usize = 8;

/// The stack of each thread. Syntax trees are walked by recursion, which
/// the main thread's 8 MiB hold to about 15,000 levels of nesting.
const STACK_SIZE: usize = 64 * 1024 * 1024;

/// `f` of each item, in the order of the items. The items are shared out
/// over a few threads, and worked out on the calling thread where there is
/// one item, one core, or the system starts no thread.
pub fn in_parallel<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(MAX_THREADS)
        .min(items.len());
    if threads <= 1 {
        return items.iter().map(f).collect();
    }
    let per_thread = items.len().div_ceil(threads);
    let f = &f;
    std::thread::scope(|scope| {
        let workers: Vec<_> = items
            .chunks(per_thread)
            .map(|chunk| {
                let worker = std::thread::Builder::new()
                    .stack_size(STACK_SIZE)
                    .spawn_scoped(scope, move || chunk.iter().map(f).collect::<Vec<_>>());
                (chunk, worker.ok())
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|(chunk, worker)| match worker {
                Some(worker) => worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
                None => chunk.iter().map(f).collect(),
            })
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_results_keep_the_order_of_the_items() {
        assert!(in_parallel(&Vec::<usize>::new(), |n| *n).is_empty());
        assert_eq!(in_parallel(&[7], |n| n + 1), vec![8]);
        let items: Vec<usize> = (0..1000).collect();
        assert_eq!(
            in_parallel(&items, |n| n * 2),
            (0..1000).map(|n| n * 2).collect::<Vec<_>>()
        );
    }

    #[test]
    fn a_panic_of_one_item_reaches_the_caller() {
        let items: Vec<usize> = (0..100).collect();
        let outcome = std::panic::catch_unwind(|| {
            in_parallel(&items, |n| {
                assert_ne!(*n, 57, "item 57");
                *n
            })
        });
        assert!(outcome.is_err());
    }

    #[test]
    fn a_worker_holds_deep_recursion() {
        fn depth(n: usize) -> usize {
            let frame = [n; 32];
            if n == 0 {
                frame[1]
            } else {
                depth(n - 1) + frame[2] - frame[3] + 1
            }
        }
        // Far more than the default stack of a spawned thread holds
        let items = vec![50_000; 4];
        assert_eq!(in_parallel(&items, |n| depth(*n)), vec![50_000; 4]);
    }
}
