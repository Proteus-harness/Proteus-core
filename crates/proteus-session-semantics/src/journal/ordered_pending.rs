use im::OrdSet;
use std::cmp::Ordering;

/// Merge strictly ordered request keys with their ordered completion index.
/// Both inputs may independently contain keys absent from the other.
pub(super) fn ordered_pending_ids<'a, K: Copy + Ord + 'a>(
    requested: impl Iterator<Item = &'a K>,
    completed: &OrdSet<K>,
) -> Vec<K> {
    if completed.is_empty() {
        return requested.copied().collect();
    }
    // Restored checkpoints can have many completion keys not represented in
    // this request view. A sparse lookup need not walk that entire prefix.
    if requested
        .size_hint()
        .1
        .is_some_and(|upper| upper < completed.len() / 32)
    {
        return requested
            .filter(|id| !completed.contains(*id))
            .copied()
            .collect();
    }
    let mut completed = completed.iter().peekable();
    requested
        .filter(|requested| {
            loop {
                match completed.peek().map(|known| known.cmp(requested)) {
                    Some(Ordering::Less) => {
                        completed.next();
                    }
                    Some(Ordering::Equal) => {
                        completed.next();
                        break false;
                    }
                    _ => break true,
                }
            }
        })
        .copied()
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, cmp::Ordering};

    #[test]
    fn ordered_pending_ids_match_membership_for_interleaved_sparse_facts() {
        let requests: im::OrdMap<i32, ()> = [71, 5, 53, 30, 3, 22]
            .into_iter()
            .map(|key| (key, ()))
            .collect::<im::OrdMap<_, _>>();
        // Include unrelated completion IDs on both sides and in the middle:
        // projection of a decoded checkpoint must not assume a perfect subset.
        let completed: im::OrdSet<i32> = [100, 12, 71, 22, 1, 44]
            .into_iter()
            .collect::<im::OrdSet<_>>();
        assert_eq!(
            ordered_pending_ids(requests.keys(), &completed),
            [3, 5, 30, 53]
        );
        assert_eq!(
            ordered_pending_ids(requests.keys(), &im::OrdSet::new()),
            [3, 5, 22, 30, 53, 71]
        );
        assert!(ordered_pending_ids(std::iter::empty(), &completed).is_empty());
    }

    #[derive(Clone, Copy, Debug)]
    struct Counted<'a> {
        id: usize,
        comparisons: &'a Cell<usize>,
    }

    impl PartialEq for Counted<'_> {
        fn eq(&self, other: &Self) -> bool {
            self.cmp(other) == Ordering::Equal
        }
    }
    impl Eq for Counted<'_> {}
    impl PartialOrd for Counted<'_> {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }
    impl Ord for Counted<'_> {
        fn cmp(&self, other: &Self) -> Ordering {
            self.comparisons.set(self.comparisons.get() + 1);
            self.id.cmp(&other.id)
        }
    }

    #[test]
    fn sparse_requests_do_not_scan_the_completion_prefix() {
        const COMPLETIONS: usize = 50_000;
        let comparisons = Cell::new(0);
        let row = |id| Counted {
            id,
            comparisons: &comparisons,
        };
        let complete: OrdSet<_> = (0..COMPLETIONS).map(row).collect();
        let requested = [row(COMPLETIONS - 1), row(COMPLETIONS + 1)];
        comparisons.set(0);
        let pending = ordered_pending_ids(requested.iter(), &complete);
        let probes = comparisons.get();
        assert!(pending.into_iter().map(|key| key.id).eq([COMPLETIONS + 1]));
        println!("sparse requests: {probes} comparisons against {COMPLETIONS} completions");
        assert!(probes < 256, "sparse requests scanned old completion IDs");
    }

    #[test]
    fn interrupted_projection_does_not_search_the_completed_tree_for_each_request() {
        const REQUESTS: usize = 50_000;
        let comparisons = Cell::new(0);
        let row = |id| Counted {
            id,
            comparisons: &comparisons,
        };
        let requested: im::OrdMap<Counted<'_>, ()> = (0..REQUESTS)
            .rev()
            .map(|id| (row(id), ()))
            .collect::<im::OrdMap<_, _>>();
        let completed: im::OrdSet<Counted<'_>> = (0..REQUESTS)
            .filter(|id| id % 17 != 0)
            .map(row)
            .collect::<im::OrdSet<_>>();
        comparisons.set(0);
        let pending = ordered_pending_ids(requested.keys(), &completed);
        assert!(
            pending
                .into_iter()
                .map(|key| key.id)
                .eq((0..REQUESTS).step_by(17)),
            "pending IDs must remain ordered and complete"
        );
        let count = comparisons.get();
        println!("{REQUESTS} requests, {count} key comparisons");
        assert!(
            count < REQUESTS * 4,
            "historical projection repeated tree lookups"
        );
    }
}
