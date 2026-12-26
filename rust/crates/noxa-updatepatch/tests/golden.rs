//! Repeats every line of rust/golden/updatepatch/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it.
//!
//! With NOXA_GOLDEN_OUT set to a folder, the patch made for the n-th create
//! line that is ok is written there as `<n>.patch`, for Go to apply
//! (rust/tools/golden.sh).

use std::collections::HashMap;
use std::path::PathBuf;

use noxa_updatepatch::{ApplyError, Error, apply, create};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/updatepatch/golden.txt"
);

/// The texts of Go's zstd package that the port repeats.
const PORTED: [&str; 5] = [
    "window size exceeded",
    "decompressed size exceeds configured limit",
    "invalid input: window size was too small",
    "unknown dictionary",
    "unexpected EOF",
];

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

/// The bytes a file spec stands for.
fn file(spec: &str, old: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    if spec == "-" {
        return out;
    }
    for part in spec.split('+') {
        let fields: Vec<&str> = part.split(':').collect();
        let number = |at: usize| fields[at].parse::<usize>().expect("number");
        match fields[0] {
            "hex" => out.extend(unhex(fields[1])),
            "gen" => {
                let (mut state, end) = (number(1) as u64, out.len() + number(2));
                while out.len() < end {
                    state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                    let mut z = state;
                    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                    out.extend((z ^ (z >> 31)).to_le_bytes());
                }
                out.truncate(end);
            }
            "zero" => out.resize(out.len() + number(1), 0),
            "old" => out.extend(&old[number(1)..number(2)]),
            _ => panic!("unknown part {part}"),
        }
    }
    out
}

/// Compares an error with the two halves Go printed.
fn same_error(error: &Error, own: &str, library: &str, line: usize) {
    match error {
        Error::Apply(ApplyError::Zstd(_)) => {
            assert_eq!(own, "apply patch: ", "line {line}");
            assert!(
                !PORTED.contains(&library) && !library.is_empty(),
                "line {line}: Go says {library:?}, the port {error}"
            );
        }
        Error::Apply(inner) => {
            assert_eq!(own, "apply patch: ", "line {line}");
            assert_eq!(inner.to_string(), library, "line {line}");
        }
        _ => {
            assert_eq!(error.to_string(), own, "line {line}");
            assert_eq!(library, "", "line {line}");
        }
    }
}

#[test]
fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let out = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let mut olds: HashMap<&str, Vec<u8>> = HashMap::new();
    let (mut read, mut created) = (0, 0);
    for (at, line) in text.lines().enumerate() {
        let line_number = at + 1;
        let fields: Vec<&str> = line.split('\t').collect();
        let old = olds
            .entry(fields[1])
            .or_insert_with(|| file(fields[1], &[]));
        match fields[..] {
            ["create", _, new, "=>", "ok"] => {
                let new = file(new, old);
                let patch = create(old, &new).expect("create");
                assert_eq!(
                    create(old, &new).expect("create"),
                    patch,
                    "line {line_number}"
                );
                // Whether the limits Go allows for its own patch hold for this
                // one too is for Go to say (gen.go -verify).
                let got = apply(old, &patch[..], i64::MAX).expect("apply");
                assert!(got == new, "line {line_number}: another file");
                // At the exact size as the limit a new file under 1 KiB is
                // refused, as Go refuses its own patch there.
                let exact = apply(old, &patch[..], new.len().max(1) as i64);
                assert_eq!(exact.is_ok(), new.len() >= 1024, "line {line_number}");
                created += 1;
                if let Some(out) = &out {
                    std::fs::write(out.join(format!("{created}.patch")), &patch).expect("write");
                }
            }
            ["create", _, new, "=>", "error", own, library] => {
                let error = create(old, &file(new, old)).expect_err("create");
                same_error(&error, own, library, line_number);
            }
            ["apply", _, limit, patch, "=>", "ok", new] => {
                let got = apply(old, &unhex(patch)[..], limit.parse().expect("limit"));
                match got {
                    Ok(got) => assert!(got == file(new, old), "line {line_number}: another file"),
                    Err(error) => panic!("line {line_number}: {error}"),
                }
            }
            ["apply", _, limit, patch, "=>", "error", own, library] => {
                let got = apply(old, &unhex(patch)[..], limit.parse().expect("limit"));
                match got {
                    Ok(_) => panic!("line {line_number}: Go says {own}{library}, the port is ok"),
                    Err(error) => same_error(&error, own, library, line_number),
                }
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        }
        read += 1;
    }
    assert_eq!(read, text.bytes().filter(|&byte| byte == b'\n').count());
    assert!(read > 0);
    println!("golden updatepatch: {read} lines");
}
