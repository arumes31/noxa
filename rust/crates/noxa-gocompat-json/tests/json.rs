//! `noxa_gocompat_json` against Go 1.27.5. The answers here were printed
//! by Go; the wide comparison is recorded from Go in `rust/admission-rs`.

use noxa_gocompat_json::{
    Decode, MarshalError, RawMessage, Shape, Slice, compact, decode_struct, equal_fold,
    marshal_raw, shape, valid, write_string,
};

fn marshal(raw: &[u8], depth: usize) -> Result<String, String> {
    let mut out = Vec::new();
    match marshal_raw(&mut out, Some(raw), depth) {
        Ok(()) => Ok(String::from_utf8_lossy(&out).into_owned()),
        Err(MarshalError(e)) => Err(e.to_string()),
    }
}

#[test]
fn valid_like_go() {
    for (text, want) in [
        (&b""[..], false),
        (b" ", false),
        (b"\t\n\r 1\t\n\r ", true),
        (b"\x0c1", false),
        (b"\xef\xbb\xbf1", false),
        (b"1 2", false),
        (b"-0", true),
        (b"01", false),
        (b"1.", false),
        (b"1e999", true),
        (b"\"\\ud800\"", true),
        (b"\"\xff\"", true),
        (b"\"\x7f\"", true),
        (b"\"\x1f\"", false),
        (b"\"\\x41\"", false),
        (b"{\"a\":1,\"a\":2}", true),
        (b"{\"a\":1,}", false),
        (b"[1,]", false),
        (b"nul", false),
    ] {
        assert_eq!(valid(text), want, "{}", String::from_utf8_lossy(text));
    }
}

#[test]
fn depth_like_go() {
    let nested = |n: usize| [vec![b'['; n], vec![b']'; n]].concat();
    assert!(valid(&nested(10000)));
    assert!(!valid(&nested(10001)));
    assert!(marshal(&nested(9999), 2).is_ok());
    assert_eq!(marshal(&nested(10000), 2), Err("exceeded max depth".into()));
    assert!(marshal(&nested(9998), 3).is_ok());
    assert_eq!(marshal(&nested(9999), 3), Err("exceeded max depth".into()));
}

#[test]
fn marshal_raw_like_go() {
    for (raw, want) in [
        (
            &b"{\"a\" : \"<>&\xe2\x80\xa8\" , \"b\":[ 1 ,2 ]}"[..],
            r#"{"a":"\u003c\u003e\u0026\u2028","b":[1,2]}"#,
        ),
        (b" 1 ", "1"),
        (br#""\u00e9\/\u003c""#, r#""\u00e9\/\u003c""#),
        (b"1.0e+02", "1.0e+02"),
        (b"-0", "-0"),
        (br#"{"a":1,"a":2}"#, r#"{"a":1,"a":2}"#),
    ] {
        assert_eq!(marshal(raw, 1).as_deref(), Ok(want));
    }
    let mut out = Vec::new();
    marshal_raw(&mut out, None, 1).unwrap();
    assert_eq!(out, b"null");
    assert_eq!(
        compact(b"{ \"a\" : \"<\" }", 1, false).unwrap(),
        b"{\"a\":\"<\"}"
    );
}

#[test]
fn errors_like_go() {
    for (raw, want) in [
        (
            &b"x"[..],
            "invalid character 'x' looking for beginning of value",
        ),
        (
            b"{\"a\":}",
            "invalid character '}' looking for beginning of value",
        ),
        (b"", "unexpected end of JSON input"),
        (
            b"[1,]",
            "invalid character ']' looking for beginning of value",
        ),
        (b"{\"a\":1}x", "invalid character 'x' after top-level value"),
        (b"\"\x01\"", "invalid character '\\x01' in string"),
        (b"tru", "unexpected end of JSON input"),
        (b"01", "invalid character '1' after top-level value"),
        (b"\"abc", "unexpected end of JSON input"),
        (b"{\"a\" 1}", "invalid character '1' after object key"),
        (b"-", "unexpected end of JSON input"),
        (b"\"\\x\"", "invalid escape sequence `\\x` in string"),
        (
            b"\xff",
            "invalid character '\\xff' looking for beginning of value",
        ),
        (b"[1 2]", "invalid character '2' after array value"),
        (
            b"{1}",
            "invalid character '1' looking for beginning of object key string",
        ),
        (b"}", "invalid character '}' looking for beginning of value"),
        (
            b"{\"a\":1 \"b\":2}",
            "invalid character '\"' after object key:value pair",
        ),
        (
            b"{\"a\":1,}",
            "invalid character '}' looking for beginning of object key string",
        ),
        (
            b"trux",
            "invalid character 'x' in literal true (expecting 'e')",
        ),
        (
            b"[nul]",
            "invalid character ']' in literal null (expecting 'l')",
        ),
        (b"\"\\u12", "unexpected end of JSON input"),
        (b"\"\\u12\"", "invalid escape sequence `\\u12\"` in string"),
        (
            b"\"\\u12\xc3\xa9\"",
            "invalid escape sequence `\\u12\u{e9}` in string",
        ),
        (
            b"\"\\\xc3\xa9\"",
            "invalid escape sequence \"\\\\\\xc3\" in string",
        ),
        (b"\"\\`\"", "invalid escape sequence \"\\\\`\" in string"),
        (
            b"\"\\u 123\"",
            "invalid escape sequence \"\\\\u 123\" in string",
        ),
        (
            b"\"\\uD800\\u12\"",
            "invalid escape sequence `\\u12\"` in string",
        ),
        (
            b"\xc3\xa9",
            "invalid character '\u{e9}' looking for beginning of value",
        ),
        (
            b"[1,\xe2\x80\xa8]",
            "invalid character '\\u2028' looking for beginning of value",
        ),
        (b"-x", "invalid character 'x' in numeric literal"),
        (b"1e+x", "invalid character 'x' in numeric literal"),
        (
            b"'",
            "invalid character '\\'' looking for beginning of value",
        ),
        (
            b"\x7f",
            "invalid character '\\x7f' looking for beginning of value",
        ),
        (
            b"\x0c1",
            "invalid character '\\f' looking for beginning of value",
        ),
    ] {
        assert_eq!(
            marshal(raw, 1),
            Err(want.into()),
            "{}",
            String::from_utf8_lossy(raw)
        );
    }
    assert_eq!(
        marshal_raw(&mut Vec::new(), Some(b"x"), 1)
            .unwrap_err()
            .to_string(),
        "json: error calling MarshalJSON for type *jsontext.Value: invalid character 'x' looking for beginning of value"
    );
}

#[test]
fn strings_like_go() {
    let decode = |text: &[u8]| {
        let mut s = String::from("keep");
        s.decode(text).map(|()| s)
    };
    assert_eq!(decode(br#""\ud800\u0000<""#).unwrap(), "\u{fffd}\0<");
    assert_eq!(decode(b"\"\xff\xfe\"").unwrap(), "\u{fffd}\u{fffd}");
    assert_eq!(decode(b"\"\xe2\x82\"").unwrap(), "\u{fffd}\u{fffd}");
    assert_eq!(
        decode(b"\"\xed\xa0\x80\"").unwrap(),
        "\u{fffd}\u{fffd}\u{fffd}"
    );
    assert_eq!(decode(br#""\ud83d\ude00""#).unwrap(), "\u{1f600}");
    assert_eq!(decode(br#""\ude00\ud83d""#).unwrap(), "\u{fffd}\u{fffd}");
    assert_eq!(decode(br#""\ud800\u0041""#).unwrap(), "\u{fffd}A");
    assert_eq!(
        decode(br#""\b\f\n\r\t\"\\\/""#).unwrap(),
        "\u{8}\u{c}\n\r\t\"\\/"
    );
    assert_eq!(decode(b"null").unwrap(), "keep");
    assert!(decode(b"1").is_err());

    let mut out = Vec::new();
    write_string(&mut out, "\u{7f}\0<>&\u{2028}\u{2029}\"\\/\u{8}\u{c}\u{e9}");
    assert_eq!(
        out,
        "\"\u{7f}\\u0000\\u003c\\u003e\\u0026\\u2028\\u2029\\\"\\\\/\\b\\f\u{e9}\"".as_bytes()
    );
}

#[test]
fn values_like_go() {
    let int = |text: &[u8]| {
        let mut n = 7i64;
        n.decode(text).map(|()| n)
    };
    assert_eq!(int(b"-0"), Ok(0));
    assert_eq!(int(b"null"), Ok(7));
    assert_eq!(int(b"9223372036854775807"), Ok(i64::MAX));
    assert_eq!(int(b"-9223372036854775808"), Ok(i64::MIN));
    for bad in [
        &b"9223372036854775808"[..],
        b"1.0",
        b"1e2",
        b"0.0",
        b"\"1\"",
        b"true",
        b"[]",
    ] {
        assert!(int(bad).is_err(), "{}", String::from_utf8_lossy(bad));
    }

    let mut list = vec![String::from("old")];
    list.decode(b"[null, \"a\"]").unwrap();
    assert_eq!(list, ["old", "a"]);
    list.decode(b"[\"b\"]").unwrap();
    assert_eq!(list, ["b"]);
    let mut fresh: Vec<String> = Vec::new();
    fresh.decode(b"[null, \"a\"]").unwrap();
    assert_eq!(fresh, ["", "a"]);
    list.decode(b"null").unwrap();
    assert!(list.is_empty());
    assert!(list.decode(b"{}").is_err());

    let mut raw: RawMessage = None;
    raw.decode(b"  [1 , 2]  ").unwrap();
    assert_eq!(raw.as_deref(), Some(&b"[1 , 2]"[..]));
    raw.decode(b"null").unwrap();
    assert_eq!(raw.as_deref(), Some(&b"null"[..]));
    for bad in [&b"[]x"[..], b"01", b"1 2", b"{}}"] {
        assert!(raw.decode(bad).is_err(), "{}", String::from_utf8_lossy(bad));
        assert_eq!(raw.as_deref(), Some(&b"null"[..]));
    }

    assert_eq!(
        shape(b" { \"a\" : [1, {\"b\":2}] , \"\\u0061\":\"x\" , \"c\":{} } ").unwrap(),
        Shape::Object(vec![
            ("a".into(), &b"[1, {\"b\":2}]"[..]),
            ("a".into(), b"\"x\""),
            ("c".into(), b"{}"),
        ])
    );
    assert_eq!(
        shape(b"[[], 1 ,\"s\"]").unwrap(),
        Shape::Array(vec![&b"[]"[..], b"1", b"\"s\""])
    );
    assert_eq!(shape(b"[]").unwrap(), Shape::Array(vec![]));
    assert_eq!(shape(b" 1.5 ").unwrap(), Shape::Number(b"1.5"));
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Dual {
    lower: i64,
    upper: i64,
    k: i64,
    s: i64,
}

decode_struct!(Dual {
    lower: "foo",
    upper: "Foo",
    k: "k",
    s: "s",
});

#[test]
fn case_insensitive_struct_fields_like_go() {
    let parse = |src: &[u8]| {
        let mut d = Dual::default();
        d.decode(src).map(|()| d)
    };
    assert_eq!(
        parse(br#"{"foo":1}"#),
        Ok(Dual {
            lower: 1,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"Foo":2}"#),
        Ok(Dual {
            upper: 2,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"FOO":3}"#),
        Ok(Dual {
            lower: 3,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"fOo":4}"#),
        Ok(Dual {
            lower: 4,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"K":5}"#),
        Ok(Dual {
            k: 5,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"\u212a":6}"#),
        Ok(Dual {
            k: 6,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"\u017f":7}"#),
        Ok(Dual {
            s: 7,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"foo":1,"Foo":2}"#),
        Ok(Dual {
            lower: 1,
            upper: 2,
            ..Default::default()
        })
    );
    assert_eq!(
        parse(br#"{"FOO":3,"foo":4}"#),
        Ok(Dual {
            lower: 4,
            ..Default::default()
        })
    );
    assert!(parse(br#"{"unknown":1}"#).is_err());

    assert!(equal_fold("k", "\u{212a}"));
    assert!(equal_fold("s", "\u{017f}"));
    assert!(equal_fold("\u{03c2}", "\u{03c3}"));
    assert!(equal_fold("\u{00b5}", "\u{03bc}"));
    assert!(equal_fold("\u{00df}", "\u{1e9e}"));
    assert!(!equal_fold("\u{00df}", "SS"));
    assert!(!equal_fold("\u{0130}", "i"));
}

#[derive(Debug, Default, PartialEq, Eq)]
struct Item {
    a: i64,
    b: String,
}

decode_struct!(Item { a: "a", b: "b" });

#[test]
fn slice_capacity_reuse_like_go() {
    let mut s = Slice::<Item>::default();
    assert!(s.is_nil());
    assert_eq!((s.len(), s.cap()), (0, 0));

    s.decode(br#"[{"a":1,"b":"x"},{"a":2,"b":"y"}]"#).unwrap();
    assert!(!s.is_nil());
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 1,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
        ]
    );
    assert_eq!((s.len(), s.cap()), (2, 2));

    // Shorter non-empty array shrinks length while preserving backing elements.
    s.decode(br#"[{"a":9}]"#).unwrap();
    assert_eq!(
        s.as_slice(),
        &[Item {
            a: 9,
            b: "x".into()
        }]
    );
    assert_eq!((s.len(), s.cap()), (1, 2));

    // Growing back within capacity reuses the previously truncated element.
    s.decode(br#"[{},{}]"#).unwrap();
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 9,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
        ]
    );

    // Growing past capacity keeps reused elements and zero-initializes new ones.
    s.decode(br#"[{},{},{}]"#).unwrap();
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 9,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
            Item { a: 0, b: "".into() },
        ]
    );

    // Manual reslice (`s = s[:0]`) also preserves backing capacity.
    s.truncate(0);
    assert_eq!((s.len(), s.cap()), (0, 3));
    s.decode(br#"[{},{}]"#).unwrap();
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 9,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
        ]
    );

    // Error mid-array leaves earlier decoded elements and keeps length.
    assert!(s.decode(br#"[{"a":42},{"a":"bad"}]"#).is_err());
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 42,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
        ]
    );

    // Empty JSON array `[]` allocates a fresh non-nil empty slice (cap 0),
    // dropping the prior backing array as Go 1.27.5 does.
    s.decode(b"[]").unwrap();
    assert!(!s.is_nil());
    assert_eq!((s.len(), s.cap()), (0, 0));
    s.decode(br#"[{},{}]"#).unwrap();
    assert_eq!(s.as_slice(), &[Item::default(), Item::default()]);

    // JSON `null` resets to nil (cap 0).
    s.decode(br#"[{"a":5,"b":"z"}]"#).unwrap();
    s.decode(b"null").unwrap();
    assert!(s.is_nil());
    assert_eq!((s.len(), s.cap()), (0, 0));
    s.decode(br#"[{}]"#).unwrap();
    assert_eq!(s.as_slice(), &[Item::default()]);

    // Mid-array error from len=3 -> 2 truncates length to 2 and from len=3 -> 3
    // continues decoding remaining elements, matching Go 1.27.5 encoding/json.
    s.decode(br#"[{"a":1,"b":"x"},{"a":2,"b":"y"},{"a":3,"b":"z"}]"#)
        .unwrap();
    assert!(s.decode(br#"[{"a":42},{"a":"bad"}]"#).is_err());
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 42,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
        ]
    );
    s.decode(br#"[{"a":1,"b":"x"},{"a":2,"b":"y"},{"a":3,"b":"z"}]"#)
        .unwrap();
    assert!(s.decode(br#"[{"a":10},{"a":"bad"},{"a":30}]"#).is_err());
    assert_eq!(
        s.as_slice(),
        &[
            Item {
                a: 10,
                b: "x".into()
            },
            Item {
                a: 2,
                b: "y".into()
            },
            Item {
                a: 30,
                b: "z".into()
            },
        ]
    );
}

#[test]
fn equal_fold_matches_go_simple_fold_edge_cases() {
    use noxa_gocompat_json::equal_fold;
    // Turkish dotless ı (U+0131) does NOT fold to ASCII i/I in Go SimpleFold.
    assert!(!equal_fold("i", "\u{0131}"));
    assert!(!equal_fold("I", "\u{0131}"));
    assert!(!equal_fold("identity", "\u{0131}dentity"));
    // Kelvin sign (U+212A) folds to K/k, long s (U+017F) folds to S/s.
    assert!(equal_fold("k", "\u{212A}"));
    assert!(equal_fold("K", "\u{212A}"));
    assert!(equal_fold("s", "\u{017F}"));
    assert!(equal_fold("S", "\u{017F}"));
    // Multi-char uppercase fallback pairs that Go SimpleFold DOES match.
    assert!(equal_fold("\u{0390}", "\u{1FD3}"));
    assert!(equal_fold("\u{03B0}", "\u{1FE3}"));
    assert!(equal_fold("\u{FB05}", "\u{FB06}"));
}
