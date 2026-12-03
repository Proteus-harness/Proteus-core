//! How much of an incoming UTF-8 delta is already present at its byte offset.
#[derive(Debug, Eq, PartialEq)]
pub(super) enum OverlapError {
    Gap,
    Conflict,
}

pub(super) fn matching_overlap(
    published: &str,
    offset: usize,
    incoming: &str,
) -> Result<usize, OverlapError> {
    let tail = published.get(offset..).ok_or(OverlapError::Gap)?;
    let shared = tail.len().min(incoming.len());
    // One side ends at `shared`. Identical UTF-8 bytes therefore end on a
    // character boundary on the other side too, so callers can slice there.
    if tail.as_bytes()[..shared] == incoming.as_bytes()[..shared] {
        Ok(shared)
    } else {
        Err(OverlapError::Conflict)
    }
}
