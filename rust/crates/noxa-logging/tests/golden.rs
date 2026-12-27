//! Repeats every line of rust/golden/logging/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it.

use std::collections::HashMap;

use noxa_logging::{Config, Level, Sampler, Value, encode, encode_console, new};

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

fn level(name: &str) -> Level {
    let found = Level::ALL.into_iter().find(|level| level.name() == name);
    found.expect("level")
}

/// One field of an entry line: the key and the value in its kind.
enum Spec {
    Str(Vec<u8>),
    Error(Vec<u8>),
    Int(i64),
    Uint(u64),
    Bool(bool),
    Float(f64),
}

fn field(spec: &str) -> (Vec<u8>, Spec) {
    let parts: Vec<&str> = spec.split(':').collect();
    let value = match parts[..] {
        [_, "s", value] => Spec::Str(unhex(value)),
        [_, "e", value] => Spec::Error(unhex(value)),
        [_, "i", value] => Spec::Int(value.parse().expect("int")),
        [_, "u", value] => Spec::Uint(value.parse().expect("uint")),
        [_, "b", value] => Spec::Bool(value.parse().expect("bool")),
        [_, "f", bits] => Spec::Float(f64::from_bits(u64::from_str_radix(bits, 16).expect("bits"))),
        _ => panic!("not a field: {spec}"),
    };
    (unhex(parts[0]), value)
}

#[test]
fn every_line_of_the_golden_file() {
    let text = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut samplers: HashMap<&str, (Config, Option<Sampler>)> = HashMap::new();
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
                    .map(Level::name)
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
            ["entry", nanos, name, message, specs, "=>", caller, want] => {
                let specs: Vec<(Vec<u8>, Spec)> = specs
                    .split(',')
                    .filter(|spec| !spec.is_empty())
                    .map(field)
                    .collect();
                let fields: Vec<(&[u8], Value)> = specs
                    .iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Spec::Str(text) => Value::Str(text),
                            Spec::Error(text) => Value::Error(text),
                            Spec::Int(number) => Value::Int(*number),
                            Spec::Uint(number) => Value::Uint(*number),
                            Spec::Bool(value) => Value::Bool(*value),
                            Spec::Float(number) => Value::Float(*number),
                        };
                        (&key[..], value)
                    })
                    .collect();
                let nanos = nanos.parse().expect("nanos");
                let got = encode(level(name), nanos, &unhex(caller), &unhex(message), &fields);
                assert_eq!(got, unhex(want), "line {line_number}");
            }
            [
                "dev_entry",
                nanos,
                offset,
                name,
                message,
                specs,
                "=>",
                caller,
                want,
            ] => {
                let specs: Vec<(Vec<u8>, Spec)> = specs
                    .split(',')
                    .filter(|spec| !spec.is_empty())
                    .map(field)
                    .collect();
                let fields: Vec<(&[u8], Value)> = specs
                    .iter()
                    .map(|(key, value)| {
                        let value = match value {
                            Spec::Str(text) => Value::Str(text),
                            Spec::Error(text) => Value::Error(text),
                            Spec::Int(number) => Value::Int(*number),
                            Spec::Uint(number) => Value::Uint(*number),
                            Spec::Bool(value) => Value::Bool(*value),
                            Spec::Float(number) => Value::Float(*number),
                        };
                        (&key[..], value)
                    })
                    .collect();
                let nanos = nanos.parse().expect("nanos");
                let offset = offset.parse().expect("offset");
                let got = encode_console(
                    level(name),
                    nanos,
                    offset,
                    &unhex(caller),
                    &unhex(message),
                    &fields,
                );
                assert_eq!(got, unhex(want), "line {line_number}");
            }
            ["sampler", id, dev, name] => {
                let config = new(dev.parse().expect("dev"), name).expect("config");
                samplers.insert(id, (config, config.sampling.map(Sampler::new)));
            }
            ["sample", id, nanos, name, message, "=>", want] => {
                let (config, sampler) = &samplers[id];
                let (level, nanos) = (level(name), nanos.parse().expect("nanos"));
                let written = config.enabled(level)
                    && sampler
                        .as_ref()
                        .is_none_or(|s| s.check(level, &unhex(message), nanos));
                let got = if written { "written" } else { "dropped" };
                assert_eq!(got, want, "line {line_number}");
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        }
        read += 1;
    }
    assert_eq!(read, text.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden logging: {read} lines");
}
