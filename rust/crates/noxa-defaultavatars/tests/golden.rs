//! Repeats every line of rust/golden/defaultavatars/golden.txt, which the
//! Go original printed (see gen.go there for the format). A line this test
//! does not know fails it.

use std::collections::HashMap;

use noxa_defaultavatars::{COUNT, get};
use sha2::{Digest, Sha256};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/defaultavatars/golden.txt"
);

fn sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

#[test]
fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut pictures: HashMap<&str, &str> = HashMap::new();
    let mut read = 0;
    for (at, line) in text.lines().enumerate() {
        let line_number = at + 1;
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["picture", number, sum, size] => {
                let path = format!("{}/portraits/{number}.webp", env!("CARGO_MANIFEST_DIR"));
                let copy = std::fs::read(path).expect("picture");
                assert_eq!(sha256(&copy), sum, "line {line_number}");
                assert_eq!(copy.len().to_string(), size, "line {line_number}");
                assert!(pictures.insert(number, sum).is_none(), "line {line_number}");
            }
            ["get", id, "=>", "error", "file does not exist"] => {
                assert!(get(unhex(id)).is_none(), "line {line_number}");
            }
            ["get", id, "=>", number, sum] => {
                let picture = get(unhex(id)).expect("picture");
                assert_eq!(sha256(picture), sum, "line {line_number}");
                assert_eq!(pictures.get(number), Some(&sum), "line {line_number}");
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        }
        read += 1;
    }
    assert_eq!(pictures.len(), COUNT);
    assert_eq!(read, text.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden defaultavatars: {read} lines");
}
