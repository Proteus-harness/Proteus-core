use super::*;
use crate::receive::ReceiveBudget;

fn buffer_batch(
    queue: &mut Vec<BufferedFrame>,
    budget: &ReceiveBudget,
    count: usize,
) -> Vec<Value> {
    let values: Vec<_> = (0..count)
        .map(|sequence| json!({"jsonrpc":"2.0", "method":"progress", "params":{"sequence":sequence}}))
        .collect();
    queue.extend(values.iter().map(|value| {
        let permit = budget
            .reserve(80)
            .expect("ordinary notification has receive credit");
        BufferedFrame::new(value.clone(), permit)
    }));
    values
}

#[test]
fn bulk_drain_releases_storage_and_keeps_later_batches_ordered() {
    let budget = ReceiveBudget::new(ReceiveLimits::new(128, 128 * 80));
    let mut queue = Vec::new();
    let first = buffer_batch(&mut queue, &budget, 128);
    assert_eq!(drain_buffered_notifications(&mut queue), first);
    let retained_bytes = queue.capacity() * size_of::<BufferedFrame>();
    eprintln!(
        "bulk notification storage after drain: {} slots ({retained_bytes} bytes)",
        queue.capacity()
    );
    assert_eq!(
        retained_bytes, 0,
        "bulk empty queue kept its old allocation"
    );
    assert!(drain_buffered_notifications(&mut queue).is_empty());

    // A second normal burst with the same credit budget still fits.
    let second = buffer_batch(&mut queue, &budget, 128);
    assert_eq!(drain_buffered_notifications(&mut queue), second);
    assert_eq!(queue.capacity(), 0);
}

#[test]
fn small_drain_reuses_empty_storage() {
    let budget = ReceiveBudget::new(ReceiveLimits::new(128, 128 * 80));
    let mut queue = Vec::new();
    for _ in 0..2 {
        let values = buffer_batch(&mut queue, &budget, 3);
        let before = queue.as_ptr();
        let capacity = queue.capacity();
        assert_eq!(drain_buffered_notifications(&mut queue), values);
        assert_eq!(queue.as_ptr(), before);
        assert_eq!(queue.capacity(), capacity);
    }
}
