//! Repeats every line of rust/golden/version/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it. Go takes any bytes as a version and the port
//! takes text, so a line with a version that is not UTF-8 would fail here.

use noxa_version::{
    ClientMinimum, DECLARED_RELEASE, Metadata, client_recommended, compare, is_prerelease,
    is_release, parse,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/version/golden.txt"
);

fn text(hex: &str) -> String {
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
        .collect();
    String::from_utf8(bytes).expect("text")
}

fn h(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

fn result(got: Result<&str, noxa_version::Error>) -> String {
    match got {
        Ok(value) => format!("ok\t{}", h(value)),
        Err(error) => format!("error\t{}", h(&error.to_string())),
    }
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut read = 0;
    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("=>");
        let fields: Vec<String> = call.split('\t').skip(1).map(text).collect();
        let fields: Vec<&str> = fields.iter().map(String::as_str).collect();
        let got = match (call.split('\t').next().expect("call"), &fields[..]) {
            ("declared", []) => DECLARED_RELEASE.to_string(),
            ("parse", [v]) => {
                let (base, build) = parse(v);
                format!("{}\t{build}", h(base))
            }
            ("prerelease", [v]) => is_prerelease(v).to_string(),
            ("release", [v]) => is_release(v).to_string(),
            ("metadata", [v]) => {
                let metadata = Metadata {
                    version: v.to_string(),
                    build: "5".into(),
                    commit: "abc".into(),
                    build_date: "2026-01-01T00:00:00Z".into(),
                    dirty: true,
                };
                format!("{}\t{}", h(&metadata.to_string()), h(&metadata.short()))
            }
            ("compare", [a, b]) => compare(a, b).to_string(),
            ("minimum", [configured, server]) => {
                let minimum = ClientMinimum::new(configured, server);
                result(
                    minimum
                        .as_ref()
                        .map(ClientMinimum::required)
                        .map_err(|error| *error),
                )
            }
            ("rejection", [configured, server, client]) => {
                let minimum = ClientMinimum::new(configured, server).expect("minimum");
                h(&minimum.rejection(client))
            }
            ("recommended", [configured, server]) => result(client_recommended(configured, server)),
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(read, golden.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden version: {read} lines");
}
