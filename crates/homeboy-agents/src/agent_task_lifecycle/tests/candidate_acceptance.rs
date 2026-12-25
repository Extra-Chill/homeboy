//! The typed `candidate_acceptance` field.

use super::*;

#[test]
fn candidate_acceptance_is_typed_or_refused() {
    assert_typed_or_refused(
        "candidate_acceptance",
        &[
            "candidate_adoption_replacements",
            "candidate_preserved",
            "cook_dispatch_acceptance_receipts",
        ],
        json!({ "candidate_preserved": true }),
        "candidate acceptance",
        |record| {
            record
                .candidate_acceptance_mut(&SealedWrite::for_test())
                .candidate_preserved = false
        },
    );
}
