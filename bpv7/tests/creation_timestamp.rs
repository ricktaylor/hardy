use std::{collections::BTreeSet, thread};

use hardy_bpv7::creation_timestamp::CreationTimestamp;

// A stateless scheme fails the moment two reads land on the same instant.
#[test]
fn now_issues_strictly_monotonic_pairs() {
    let mut last = CreationTimestamp::now();
    for _ in 0..10_000 {
        let next = CreationTimestamp::now();
        assert!(
            next > last,
            "every issued pair must exceed its predecessor: {next:?} !> {last:?}"
        );
        last = next;
    }
}

// Uniqueness is the atomic's guarantee, not the clock resolution's.
#[test]
fn now_never_issues_the_same_pair_twice_across_threads() {
    let issued: Vec<CreationTimestamp> = thread::scope(|s| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                s.spawn(|| {
                    (0..10_000)
                        .map(|_| CreationTimestamp::now())
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|h| h.join().expect("issuer thread panicked"))
            .collect()
    });

    let total = issued.len();
    let unique: BTreeSet<_> = issued.into_iter().collect();
    assert_eq!(unique.len(), total, "an issued pair was duplicated");
}
