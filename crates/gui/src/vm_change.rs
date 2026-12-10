//! Pointer-identity change gate for `Arc` watch payloads shared by
//! every screen: a republished identical Arc (same allocation) is a
//! no-op update. Neutral home — features and the shell both depend on
//! it directly, so no feature imports the shell for this gate.

use std::sync::Arc;

/// Whether the payload changed between publishes: a different Arc
/// allocation, or a `Some` <-> `None` transition.
pub fn arc_payload_changed<T>(prev: &Option<Arc<T>>, next: &Option<Arc<T>>) -> bool {
    match (prev, next) {
        (Some(a), Some(b)) => !Arc::ptr_eq(a, b),
        (None, None) => false,
        (Some(_), None) | (None, Some(_)) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Given the previous and next watch payloads in each combination
    // When arc_payload_changed gates them
    // Then only a different Arc allocation (or Some<->None transition)
    // counts as changed; the identical Arc and None->None do not.
    #[test]
    fn arc_payload_changed_truth_table() {
        let a = Arc::new(1u8);
        let b = Arc::new(1u8);
        assert!(!arc_payload_changed::<u8>(&None, &None));
        assert!(!arc_payload_changed(&Some(a.clone()), &Some(a.clone())));
        assert!(arc_payload_changed(&Some(a.clone()), &Some(b.clone())));
        assert!(arc_payload_changed(&Some(a), &None));
        assert!(arc_payload_changed(&None, &Some(b)));
    }
}
