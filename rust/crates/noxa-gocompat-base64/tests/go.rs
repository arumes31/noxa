//! Checks `noxa_gocompat_base64` against values that come from running Go.

use noxa_gocompat_base64::{CorruptInputError, decode_std_strict};

#[test]
fn decodes_like_go() {
    // Expected values come from Go 1.27.5.
    assert_eq!(decode_std_strict(b"").unwrap(), b"");
    assert_eq!(decode_std_strict(b"Zm9vYg==").unwrap(), b"foob");
    assert_eq!(decode_std_strict(b"Zm9v\r\nYmE=\n").unwrap(), b"fooba");
    assert_eq!(decode_std_strict(b"Zm9vYg"), Err(CorruptInputError(4)));
    assert_eq!(decode_std_strict(b"Zm9vYh=="), Err(CorruptInputError(6)));
    assert_eq!(decode_std_strict(b"Zm9vYmF="), Err(CorruptInputError(7)));
    assert_eq!(decode_std_strict(b"Zm9v!"), Err(CorruptInputError(4)));
    assert_eq!(decode_std_strict(b"Zg==Zg=="), Err(CorruptInputError(4)));
    assert_eq!(decode_std_strict(b"Zg=x"), Err(CorruptInputError(2)));
    assert_eq!(decode_std_strict(b"Z"), Err(CorruptInputError(0)));
}
