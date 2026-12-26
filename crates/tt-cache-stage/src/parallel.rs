use std::{
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    thread,
};

/// Work on files: more threads than this do not make it faster.
const MOST: usize = 8;

/// Does the work side by side, with the results in the order of `items`. Of several failures it returns the first in that order, so that the
/// message does not depend on chance. It starts no work after a failed item.
pub fn each<T: Sync, R: Send, E: Send>(items: &[T], work: impl Fn(&T) -> Result<R, E> + Sync) -> Result<Vec<R>, E> {
    let threads = thread::available_parallelism().map_or(1, usize::from).min(MOST).min(items.len());
    // most work is one look at a file: a thread takes several items at a time
    let batch = (items.len() / (threads.max(1) * 16)).clamp(1, 32);
    let (next, failed, results) = (AtomicUsize::new(0), AtomicUsize::new(usize::MAX), Mutex::new(Vec::with_capacity(items.len())));
    let run = || {
        let mut mine = Vec::new();
        loop {
            let first = next.fetch_add(batch, Relaxed);
            for (index, item) in items.iter().enumerate().skip(first).take(batch) {
                if index > failed.load(Relaxed) {
                    break;
                }
                let result = work(item);
                if result.is_err() {
                    failed.fetch_min(index, Relaxed);
                }
                mine.push((index, result));
            }
            if first + batch >= items.len() {
                break;
            }
        }
        results.lock().unwrap().append(&mut mine);
    };
    if threads < 2 {
        run();
    } else {
        thread::scope(|scope| (0..threads).for_each(|_| drop(scope.spawn(run))));
    }
    let mut results = results.into_inner().unwrap();
    results.sort_unstable_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, result)| result).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_order_and_the_first_failure() {
        let items: Vec<_> = (0..1000).collect();
        assert_eq!(each(&items, |n| Ok::<_, ()>(n * 2)).unwrap(), items.iter().map(|n| n * 2).collect::<Vec<_>>());
        for _ in 0..20 {
            assert_eq!(each(&items, |n| if n % 100 == 37 { Err(*n) } else { Ok(()) }), Err(37));
        }
        assert!(each(&[] as &[u8], |_| Ok::<_, ()>(1)).unwrap().is_empty());
    }
}
