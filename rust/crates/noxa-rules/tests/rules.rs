//! The tests of internal/rules/rules_test.go. Its settings map and the
//! paths behind the database are in tests/golden.rs.

use noxa_rules::hash;

#[test]
fn hash_identifies_the_wording() {
    assert_ne!(hash("be nice"), hash("be nicer"));
    assert_eq!(hash("be nice"), hash("be nice"));
    assert_eq!(hash("be nice").len(), 64);
    for blank in ["", "   ", "\n\t"] {
        assert_eq!(hash(blank), "", "blank rules {blank:?} produced a hash");
    }
}
