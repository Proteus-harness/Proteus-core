use super::*;
use serde_json::json;

#[test]
fn buffered_frame_does_not_embed_invariant_receive_configuration() {
    let permit = size_of::<ReceivePermit>();
    let frame = size_of::<BufferedFrame>();
    eprintln!("receive token: {permit} bytes, queued frame: {frame} bytes");
    assert_eq!(
        permit,
        2 * size_of::<usize>(),
        "permit inlines the session configuration"
    );
}

#[test]
fn receiving_a_frame_releases_credit_and_wakes_the_shared_reader() {
    let wake = crate::ProcessWake::default();
    let budget = ReceiveBudget::with_backpressure(ReceiveLimits::new(2, 32), Some(wake.clone()));
    let observer = budget.clone();
    let value = json!({"progress": 1});
    let frame = BufferedFrame::new(value.clone(), budget.reserve(16).unwrap());
    let active = observer.reserve(16).unwrap();
    let before = wake.revision();
    drop(budget);
    assert_eq!(frame.into_value(), value);
    assert_eq!(wake.revision(), before.wrapping_add(1));
    let recycled = observer.reserve(16).unwrap();
    drop(active);
    drop(recycled);
    assert_eq!(wake.revision(), before.wrapping_add(3));
    assert!(observer.reserve(32).is_ok());
}
