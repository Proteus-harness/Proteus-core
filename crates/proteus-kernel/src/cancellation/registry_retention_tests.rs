use super::*;

#[test]
fn idle_parent_does_not_hold_its_previous_large_child_table() {
    let parent = CancellationToken::new();
    let mut children: Vec<_> = (0..512).map(|_| parent.child_token()).collect();
    let peak = parent.inner.children.lock().unwrap().capacity();
    let last = children.pop().unwrap();
    drop(children);
    assert_eq!(parent.inner.children.lock().unwrap().len(), 1);
    assert!(!last.is_cancelled());
    drop(last);
    let registry = parent.inner.children.lock().unwrap();
    assert!(registry.is_empty());
    let capacity = registry.capacity();
    eprintln!("512-child registry: {peak} slots at peak, {capacity} slots idle");
    assert!(capacity <= 32, "empty parent retained a bulk child table");
    drop(registry);
    assert!(!parent.is_cancelled());

    // A later launch still registers normally and gets the parent signal.
    let next = parent.child_token();
    parent.cancel();
    assert!(next.is_cancelled());
}

#[test]
fn ordinary_small_idle_registry_keeps_capacity_for_repeated_use() {
    let parent = CancellationToken::new();
    let children: Vec<_> = (0..4).map(|_| parent.child_token()).collect();
    let expected = parent.inner.children.lock().unwrap().capacity();
    drop(children);
    for _ in 0..4 {
        assert_eq!(parent.inner.children.lock().unwrap().capacity(), expected);
        drop(parent.child_token());
    }
}
