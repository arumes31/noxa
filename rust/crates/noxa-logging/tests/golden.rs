//! Repeats every line of rust/golden/logging/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it.

use noxa_logging::{Level, new};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/logging/golden.txt"
);

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn name(level: Level) -> &'static str {
    match level {
        Level::Debug => "debug",
        Level::Info => "info",
        Level::Warn => "warn",
        Level::Error => "error",
        Level::DPanic => "dpanic",
        Level::Panic => "panic",
        Level::Fatal => "fatal",
    }
}

#[test]
fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut read = 0;
    for (at, line) in text.lines().enumerate() {
        let line_number = at + 1;
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["new", dev, level, "=>", "ok", enabled] => {
                let dev: bool = dev.parse().expect("dev");
                let config = new(dev, unhex(level)).expect("config");
                let got: Vec<&str> = Level::ALL
                    .into_iter()
                    .filter(|&level| config.enabled(level))
                    .map(name)
                    .collect();
                assert_eq!(got.join(","), enabled, "line {line_number}");
                assert_eq!(config.development, dev, "line {line_number}");
            }
            ["new", dev, level, "=>", "error", error] => {
                let got = new(dev.parse().expect("dev"), unhex(level)).expect_err("error");
                assert_eq!(
                    got.to_string().into_bytes(),
                    unhex(error),
                    "line {line_number}"
                );
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        }
        read += 1;
    }
    assert_eq!(read, text.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden logging: {read} lines");
}
