//! Checks `noxa_gocompat_png` against what Go 1.27.5 says about the files of
//! `corpus.txt`, which `corpus.go` prints.

use noxa_gocompat_png::{decode_config, decodes};

#[test]
fn accepts_what_go_accepts() {
    let mut different = Vec::new();
    for (number, line) in include_str!("corpus.txt").lines().enumerate() {
        let mut fields = line.split(' ');
        let (hex, config, decoded) = (
            fields.next().unwrap(),
            fields.next().unwrap(),
            fields.next().unwrap(),
        );
        let byte = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
        let file: Vec<u8> = (0..hex.len()).step_by(2).map(byte).collect();
        let ours =
            decode_config(&file).map_or("-".to_owned(), |c| format!("{}x{}", c.width, c.height));
        // "?": Go was not asked, it would allocate a huge picture.
        let ours_decoded = if decodes(&file) { "1" } else { "0" };
        if ours != config || (decoded != "?" && ours_decoded != decoded) {
            different.push(format!(
                "line {}: Go {config} {decoded}, here {ours} {ours_decoded}",
                number + 1
            ));
        }
    }
    assert!(
        different.is_empty(),
        "{} differ, first: {:?}",
        different.len(),
        &different[..different.len().min(10)]
    );
}
