//! Repeats every line of rust/golden/client-internal-wintoast/golden.txt,
//! which the Go original printed (see gen.go there for the format). A line
//! this test does not know fails it.

use std::sync::Arc;

use noxa_client_internal_wintoast::{
    AppData, ERR_UNSUPPORTED, Error, Toast, UserData, clear, register, remove, set_callback, show,
};

const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/client-internal-wintoast/golden.txt"
);

fn unhex(text: &str) -> String {
    let bytes: Vec<u8> = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect();
    String::from_utf8(bytes).expect("utf-8")
}

fn hex_str(text: &str) -> String {
    text.bytes().map(|b| format!("{b:02x}")).collect()
}

fn format_err(res: Result<(), Error>) -> String {
    match res {
        Ok(()) => "ok".to_string(),
        Err(err) => {
            let is_unsupported = matches!(err, Error::Unsupported);
            format!("error\t{is_unsupported}\t{}", hex_str(&err.to_string()))
        }
    }
}

#[test]
fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let mut read = 0usize;
    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").expect("separator");
        let fields: Vec<&str> = call.split('\t').collect();
        let got = match fields[..] {
            ["err_unsupported"] => hex_str(ERR_UNSUPPORTED),
            ["set_callback", "nil"] => {
                set_callback(None);
                "ok".to_string()
            }
            ["set_callback", "fn"] => {
                set_callback(Some(Arc::new(|_, _, _| {})));
                "ok".to_string()
            }
            ["register", app_id, display, clsid, exe, icon] => {
                let data = AppData {
                    app_id: unhex(app_id),
                    display_name: unhex(display),
                    clsid: unhex(clsid),
                    executable: unhex(exe),
                    icon_path: unhex(icon),
                };
                format_err(register(&data))
            }
            ["show", app_id, xml, tag, group] => {
                let toast = Toast {
                    xml: unhex(xml),
                    tag: unhex(tag),
                    group: unhex(group),
                };
                format_err(show(&unhex(app_id), &toast))
            }
            ["remove", app_id, group, tag] => {
                format_err(remove(&unhex(app_id), &unhex(group), &unhex(tag)))
            }
            ["clear", app_id] => format_err(clear(&unhex(app_id))),
            ["userdata", key, value] => {
                let ud = UserData {
                    key: unhex(key),
                    value: unhex(value),
                };
                format!("{}\t{}", hex_str(&ud.key), hex_str(&ud.value))
            }
            _ => panic!("line {line_number}: not a line this test knows: {line}"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(read, golden.bytes().filter(|&b| b == b'\n').count());
    assert!(read > 0);
    println!("golden client-internal-wintoast: {read} lines");
}
