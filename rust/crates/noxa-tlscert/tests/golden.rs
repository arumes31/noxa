//! Repeats every line of rust/golden/tlscert/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it.
//!
//! A certificate is never the same bytes twice, so the check goes both
//! ways (rust/tools/golden.sh sets both folders):
//!
//! - NOXA_GOLDEN_IN has the files Go made on this run for every make and
//!   load line. The port loads them. Without the folder the load and
//!   expires lines are not repeated and the count says so.
//! - NOXA_GOLDEN_OUT gets what the port made for every make line, for Go
//!   to read back, and handshakes.txt: what the port and a Go program
//!   (`go run gen.go -serve` and `-dial`) negotiated with each other.
//!
//! File modes are part of the lines, so the test is for Unix.
#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use noxa_tlscert::{Certificate, Error, KeyFileError, PairError, ensure, fingerprint_der};
use rustls::ServerConnection;
use rustls::crypto::SupportedKxGroup;
use rustls::pki_types::CertificateDer;
use x509_parser::prelude::{FromDer, GeneralName, ParsedExtension, X509Certificate};

mod common;
use common::{Scratch, client, handshake_in_memory, negotiated, server_config};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../..");
const GOLDEN: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../golden/tlscert/golden.txt"
);

fn unhex(text: &str) -> Vec<u8> {
    assert!(text.len().is_multiple_of(2), "odd hex {text}");
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).expect("clock");
    since.as_secs() as i64
}

/// How ensure is called on a folder: its arguments and the two files.
struct Layout {
    dir: PathBuf,
    cert_arg: Option<PathBuf>,
    key_arg: Option<PathBuf>,
    cert_file: PathBuf,
    key_file: PathBuf,
}

fn layout(name: &str, base: &Path) -> Layout {
    let (cert_file, key_file) = match name {
        "default" => {
            let dir = base.join("tls");
            return Layout {
                cert_file: dir.join("cert.pem"),
                key_file: dir.join("key.pem"),
                dir,
                cert_arg: None,
                key_arg: None,
            };
        }
        "explicit" => (base.join("tls/custom.crt"), base.join("tls/custom.key")),
        "separate" => (
            base.join("certs/cert.pem"),
            base.join("private/nested/key.pem"),
        ),
        _ => panic!("unknown layout {name}"),
    };
    Layout {
        dir: PathBuf::new(),
        cert_arg: Some(cert_file.clone()),
        key_arg: Some(key_file.clone()),
        cert_file,
        key_file,
    }
}

impl Layout {
    fn ensure(&self, hosts: &[&str]) -> Result<(Certificate, String), Error> {
        ensure(
            &self.dir,
            self.cert_arg.as_deref(),
            self.key_arg.as_deref(),
            hosts,
        )
    }

    /// The same words as describe of gen.go, from what x509-parser reads.
    /// Whoever calls this has loaded the pair with ensure.
    fn describe(&self, base: &Path, from: i64, to: i64) -> String {
        describe(base, &self.cert_file, &self.key_file, from, to)
    }
}

fn mode(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) => format!("{:o}", metadata.permissions().mode() & 0o777),
        Err(_) => "none".into(),
    }
}

/// The one PEM block of a file that is written exactly as Go writes it:
/// its type and its bytes.
fn go_block(data: &[u8]) -> (String, Vec<u8>) {
    let text = std::str::from_utf8(data).expect("PEM is text");
    let mut lines: Vec<&str> = text.split('\n').collect();
    assert_eq!(lines.pop(), Some(""), "no newline at the end");
    let kind = lines[0]
        .strip_prefix("-----BEGIN ")
        .and_then(|rest| rest.strip_suffix("-----"))
        .expect("first line");
    assert_eq!(lines.pop(), Some(&*format!("-----END {kind}-----")));
    let body = &lines[1..];
    for (at, line) in body.iter().enumerate() {
        let wanted = if at + 1 < body.len() { 64..=64 } else { 1..=64 };
        assert!(wanted.contains(&line.len()), "a line of {}", line.len());
    }
    let der = noxa_gocompat_base64::decode_std_strict(body.concat().as_bytes()).expect("base64");
    (kind.to_owned(), der)
}

fn describe(base: &Path, cert_file: &Path, key_file: &Path, from: i64, to: i64) -> String {
    let mut out = Vec::new();
    let mut add = |name: &str, value: String| out.push(format!("{name}={value}"));

    let (cert_kind, cert_der) = go_block(&fs::read(cert_file).expect("certificate file"));
    let (key_kind, key_der) = go_block(&fs::read(key_file).expect("key file"));
    add("cert", format!("{cert_kind} (as Go writes it)"));
    add("key", format!("{key_kind} (as Go writes it)"));
    add("modes", format!("{}/{}", mode(cert_file), mode(key_file)));
    let cert_dir = cert_file.parent().expect("parent");
    let key_dir = key_file.parent().expect("parent");
    let dirs: Vec<String> = [cert_dir, key_dir, key_dir.parent().expect("parent")]
        .into_iter()
        .filter(|dir| *dir != base)
        .map(mode)
        .collect();
    add("dirs", dirs.join("/"));
    let mut others = 0;
    for dir in [cert_dir, key_dir] {
        for entry in fs::read_dir(dir).expect("folder") {
            let path = entry.expect("entry").path();
            if path != cert_file && path != key_file {
                others += 1;
            }
        }
    }
    add("other files", others.to_string());

    let (rest, leaf) = X509Certificate::from_der(&cert_der).expect("leaf");
    assert!(rest.is_empty());
    add("version", (leaf.version().0 + 1).to_string());
    let serial = leaf.raw_serial();
    assert!(
        serial[0] & 0x80 == 0 && leaf.serial.bits() <= 128,
        "serial {serial:02x?}"
    );
    add("serial", "positive, at most 128 bits".into());
    let signature = leaf.signature_algorithm.algorithm.to_id_string();
    assert_eq!(signature, "1.2.840.10045.4.3.2");
    assert_eq!(
        leaf.tbs_certificate.signature.algorithm.to_id_string(),
        signature
    );
    add("signature", "ECDSA-SHA256".into());
    add("issuer", hex(leaf.issuer().as_raw()));
    add("subject", hex(leaf.subject().as_raw()));
    let mut parts: Vec<String> = leaf
        .subject()
        .iter_attributes()
        .map(|attribute| {
            let name = match &*attribute.attr_type().to_id_string() {
                "2.5.4.3" => "CN",
                "2.5.4.10" => "O",
                other => panic!("attribute {other}"),
            };
            format!("{name}={}", attribute.as_str().expect("text"))
        })
        .collect();
    parts.reverse();
    add("subject text", parts.join(","));
    let lifetime = 10 * 365 * 24 * 3600;
    let (not_before, not_after) = (
        leaf.validity().not_before.timestamp(),
        leaf.validity().not_after.timestamp(),
    );
    assert!(
        (from - 3600..=to - 3600).contains(&not_before)
            && (from + lifetime..=to + lifetime).contains(&not_after),
        "valid {not_before} to {not_after}, made between {from} and {to}"
    );
    add("valid", "now - 1h to now + 10 * 365 days".into());
    let public = leaf.public_key();
    assert_eq!(
        public.algorithm.algorithm.to_id_string(),
        "1.2.840.10045.2.1"
    );
    let curve = public.algorithm.parameters.as_ref().expect("curve");
    assert_eq!(
        curve.as_oid().expect("curve").to_id_string(),
        "1.2.840.10045.3.1.7"
    );
    add("public key", "ECDSA P-256".into());
    let usage = leaf.key_usage().expect("key usage").expect("key usage");
    add("key usage", usage.value.flags.to_string());
    let extended = leaf
        .extended_key_usage()
        .expect("extended key usage")
        .expect("extended key usage")
        .value;
    let flags = [
        (extended.any, 0),
        (extended.server_auth, 1),
        (extended.client_auth, 2),
        (extended.code_signing, 3),
        (extended.email_protection, 4),
        (extended.time_stamping, 8),
        (extended.ocsp_signing, 9),
    ];
    assert!(extended.other.is_empty());
    let usages: Vec<String> = flags
        .iter()
        .filter(|(set, _)| *set)
        .map(|(_, id)| id.to_string())
        .collect();
    add("extended key usage", usages.join(","));
    let constraints = leaf.basic_constraints().expect("basic constraints");
    let is_ca = constraints.as_ref().is_some_and(|found| found.value.ca);
    add("ca", format!("{},{is_ca}", constraints.is_some()));
    let (mut names, mut addresses) = (Vec::new(), Vec::new());
    if let Some(found) = leaf.subject_alternative_name().expect("names") {
        for name in &found.value.general_names {
            match name {
                GeneralName::DNSName(name) => {
                    names.push(noxa_gocompat_strconv::quote(name.as_bytes()));
                }
                GeneralName::IPAddress(address) => addresses.push(hex(address)),
                other => panic!("name {other:?}"),
            }
        }
    }
    names.extend(addresses);
    add("names", names.join(","));
    let mut extensions: Vec<String> = leaf
        .extensions()
        .iter()
        .map(|extension| {
            assert!(!matches!(
                extension.parsed_extension(),
                ParsedExtension::ParseError { .. }
            ));
            format!(
                "{}:{}:{}",
                extension.oid.to_id_string(),
                extension.critical,
                hex(extension.value)
            )
        })
        .collect();
    extensions.sort();
    add("extensions", extensions.join(";"));

    // SEC1 for P-256 as Go marshals it: version 1, the 32 bytes of the key,
    // the curve, and the public key as it is in the certificate.
    let point = &public.subject_public_key.data;
    assert_eq!(point.len(), 65);
    assert_eq!(key_der.len(), 121, "the key is not SEC1 as Go writes it");
    let mut sec1 = unhex("30770201010420");
    sec1.extend(&key_der[7..39]);
    sec1.extend(unhex("a00a06082a8648ce3d030107a144034200"));
    sec1.extend(&point[..]);
    assert_eq!(
        hex(&key_der),
        hex(&sec1),
        "the key is not SEC1 as Go writes it"
    );
    add("key form", "SEC1 as Go writes it".into());
    add("pair", "the key of the certificate".into());
    out.join(" ")
}

/// The beginnings of Go's texts for what src/strict.rs checks.
const OWN_CHECKS: &[&str] = &[
    "x509: invalid version",
    "x509: malformed version",
    "x509: malformed serial number",
    "x509: negative serial number",
    "x509: inner and outer",
    "x509: malformed subjectPublicKey",
    "x509: certificate contains duplicate extension",
    "x509: RSA",
    "x509: invalid RSA",
    "x509: invalid ECDSA",
    "x509: unsupported elliptic curve",
    "x509: Ed25519",
    "x509: wrong Ed25519",
    "x509: ML-DSA",
    "x509: invalid DSA",
    "x509: zero or negative DSA",
];

/// Compares an error with the two halves Go printed. The first half is
/// the text of the package. The second is compared where the port decides
/// the same thing itself; where a library or the system does, the kind of
/// error must be the same and the text is not Go's.
fn same_error(error: &Error, own: &str, inner: &str, dir: &Path, line: usize) {
    let text = error.to_string();
    assert!(
        text.starts_with(own),
        "line {line}: Go says {own:?}, the port {text:?}"
    );
    let inner = inner.replace("<dir>", &dir.to_string_lossy());
    let rest = &text[own.len()..];
    let system = |error: &std::io::Error| {
        let kind = match inner.rsplit(": ").next().expect("text") {
            "no such file or directory" => std::io::ErrorKind::NotFound,
            "is a directory" => std::io::ErrorKind::IsADirectory,
            other => panic!("line {line}: system error {other:?}"),
        };
        assert_eq!(error.kind(), kind, "line {line}: Go says {inner:?}");
    };
    match error {
        Error::CertificateMissing(error)
        | Error::KeyMissing(error)
        | Error::ReadCertificate(error) => system(error),
        Error::ReadKey(KeyFileError::Io(error)) => system(error),
        Error::ReadKey(_) | Error::NoChain => assert_eq!(rest, inner, "line {line}"),
        // What the port checks itself (src/strict.rs) has Go's text; what
        // x509-parser refuses has its own after "x509: ".
        Error::Pair(PairError::Certificate(_)) | Error::ParseLeaf(_) => {
            if rest != inner {
                assert!(
                    inner.starts_with("x509: ")
                        && rest.starts_with("x509: ")
                        && !OWN_CHECKS.iter().any(|own| inner.starts_with(own)),
                    "line {line}: Go says {inner:?}, the port {rest:?}"
                );
            }
        }
        // Go names what its ASN.1 reader found, or says that the key is of
        // a kind crypto/tls does not use; the port has one text for a key
        // it cannot use and the reason of rustls after it.
        Error::Pair(PairError::Key(_)) => assert!(
            inner.starts_with("tls: failed to parse private key: ")
                || inner == "tls: found unknown private key type in PKCS#8 wrapping",
            "line {line}: Go says {inner:?}"
        ),
        Error::Pair(_) => assert_eq!(rest, inner, "line {line}"),
        Error::Generate(_) => assert!(
            inner.starts_with("x509: ") && inner.ends_with(" cannot be encoded as an IA5String"),
            "line {line}: Go says {inner:?}"
        ),
        other => panic!("line {line}: {other} is not an error Go has a line for"),
    }
}

fn ids(groups: &[&'static dyn SupportedKxGroup]) -> String {
    let ids: Vec<String> = groups
        .iter()
        .map(|group| u16::from(group.name()).to_string())
        .collect();
    ids.join(",")
}

/// Offers a rustls client sends as listed, and the group both servers
/// answer.
const AS_LISTED: [(&str, &str); 4] = [
    ("=23,29", "23"),
    ("=29,23", "29"),
    ("=29,4588", "4588"),
    ("=4588,29,23", "4588"),
];

const WAIT: Option<Duration> = Some(Duration::from_secs(60));

fn go(arguments: &[&str]) -> Command {
    let mut command = Command::new("go");
    command
        .arg("run")
        .arg("rust/golden/tlscert/gen.go")
        .args(arguments)
        .current_dir(ROOT)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped());
    command
}

/// The port's client against a Go server that has the pair in `dir`: for
/// each offer "<the client's group> <the server's group>" or "refused".
fn against_go_server(dir: &Path, offers: &[&str]) -> Vec<String> {
    let (_, fingerprint) = ensure(dir, None, None, &[]).expect("Go's pair");
    let mut server = go(&["-serve", &dir.to_string_lossy()])
        .spawn()
        .expect("go run gen.go -serve");
    let mut port = String::new();
    BufReader::new(server.stdout.take().expect("stdout"))
        .read_line(&mut port)
        .expect("the port of the Go server");
    let port: u16 = port.trim().parse().expect("the port of the Go server");
    let mut results = Vec::new();
    for offer in offers {
        let stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream.set_read_timeout(WAIT).expect("timeout");
        let mut tls = rustls::StreamOwned::new(client(offer, &fingerprint), stream);
        let mut theirs = String::new();
        // Go ends the connection after its line; whether that reads as an
        // end or as an error, the line is there after a handshake.
        let _ = tls.read_to_string(&mut theirs);
        results.push(if tls.conn.is_handshaking() {
            "refused".to_owned()
        } else {
            let group = negotiated(tls.conn.negotiated_key_exchange_group());
            format!("{group} {}", theirs.trim())
        });
    }
    drop(server.stdin.take());
    server.wait().expect("the Go server ends");
    results
}

/// A Go client against the port's server with a pair the port made: for
/// each offer "<the client's group> <the server's group>" or "refused".
fn against_go_client(offers: &[&str]) -> Vec<String> {
    let scratch = Scratch::new();
    let (cert, _) = ensure(&scratch.0, None, None, &[]).expect("pair");
    let config = server_config(&cert);
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen");
    let address = listener.local_addr().expect("address").to_string();
    let count = offers.len();
    let server = std::thread::spawn(move || {
        for _ in 0..count {
            let (stream, _) = listener.accept().expect("accept");
            stream.set_read_timeout(WAIT).expect("timeout");
            let connection = ServerConnection::new(config.clone()).expect("server");
            let mut tls = rustls::StreamOwned::new(connection, stream);
            while tls.conn.is_handshaking() {
                if tls.conn.complete_io(&mut tls.sock).is_err() {
                    break;
                }
            }
            if tls.conn.is_handshaking() {
                continue;
            }
            let group = negotiated(tls.conn.negotiated_key_exchange_group());
            let _ = writeln!(tls, "{group}");
            tls.conn.send_close_notify();
            let _ = tls.conn.complete_io(&mut tls.sock);
        }
    });
    let cert_file = scratch.0.join("cert.pem");
    let cert_file = cert_file.to_string_lossy();
    let mut arguments = vec!["-dial", &address, "-cert", &cert_file];
    arguments.extend(offers);
    let output = go(&arguments).output().expect("go run gen.go -dial");
    assert!(output.status.success(), "go run gen.go -dial failed");
    server.join().expect("server");
    let text = String::from_utf8(output.stdout).expect("text");
    text.lines().map(str::to_owned).collect()
}

#[test]
fn every_line_of_the_golden_file() {
    let text = fs::read_to_string(GOLDEN).expect("golden file");
    let input = std::env::var_os("NOXA_GOLDEN_IN").map(PathBuf::from);
    let output = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    assert!(
        output.is_none() || input.is_some(),
        "NOXA_GOLDEN_OUT without NOXA_GOLDEN_IN: the files Go made are missing"
    );
    let scratch = Scratch::new();
    let mut loaded: HashMap<&str, Certificate> = HashMap::new();
    let mut offers = Vec::new();
    let (mut read, mut left_out, mut made) = (0, 0, 0);
    let (own, own_fingerprint) = ensure(&scratch.0.join("own"), None, None, &[]).expect("pair");

    for (at, line) in text.lines().enumerate() {
        let line_number = at + 1;
        let fields: Vec<&str> = line.split('\t').collect();
        match fields[..] {
            ["fingerprint", bytes, "=>", want] => {
                assert_eq!(fingerprint_der(&unhex(bytes)), want, "line {line_number}");
            }
            ["curves", "=>", want] => {
                assert_eq!(ids(&noxa_tlscert::curve_preferences()), want);
                assert_eq!(ids(&noxa_tlscert::provider().kx_groups), want);
            }
            ["make", layout_name, hosts, "=>", ..] => {
                made += 1;
                let name = format!("{layout_name}-{made}");
                let hosts: Vec<String> = match hosts {
                    "-" => Vec::new(),
                    list => list
                        .split(',')
                        .map(|host| String::from_utf8(unhex(host)).expect("host"))
                        .collect(),
                };
                let hosts: Vec<&str> = hosts.iter().map(String::as_str).collect();
                let base = output.as_ref().unwrap_or(&scratch.0).join(&name);
                fs::create_dir(&base).expect("folder");
                let files = layout(layout_name, &base);
                let from = now();
                let result = files.ensure(&hosts);
                let to = now() + 1;
                match fields[4..] {
                    ["ok", want] => {
                        let (_, fingerprint) = result.expect("ensure");
                        let got = files.describe(&base, from, to);
                        assert_eq!(got, want, "line {line_number}");
                        // The second call loads the pair and changes nothing.
                        let (_, again) = files.ensure(&hosts).expect("ensure again");
                        assert_eq!(again, fingerprint, "line {line_number}");
                        assert_eq!(files.describe(&base, from, to), want);
                        fs::write(base.join("made"), format!("{from} {to} {fingerprint}\n"))
                            .expect("write");

                        // The pair Go made for this line.
                        if let Some(input) = &input {
                            let base = input.join(&name);
                            let files = layout(layout_name, &base);
                            let record = fs::read_to_string(base.join("made")).expect("Go's pair");
                            let record: Vec<&str> = record.split_whitespace().collect();
                            let from = record[0].parse().expect("time");
                            let to = record[1].parse().expect("time");
                            let (_, fingerprint) = files.ensure(&hosts).expect("Go's pair");
                            assert_eq!(fingerprint, record[2], "line {line_number}");
                            let got = files.describe(&base, from, to);
                            assert_eq!(got, want, "line {line_number}: Go's pair");
                        }
                    }
                    ["error", own, inner, left] => {
                        let error = result.expect_err("ensure");
                        same_error(&error, own, inner, &base, line_number);
                        let files = fs::read_dir(&base).expect("folder").count();
                        assert_eq!(format!("files left: {files}"), left, "line {line_number}");
                    }
                    _ => panic!("line {line_number}: not a line this test knows"),
                }
            }
            ["load", name, "=>", ..] => {
                let Some(input) = &input else {
                    left_out += 1;
                    continue;
                };
                let dir = input.join(name);
                let result = ensure(&dir, None, None, &["other.test"]);
                match fields[3..] {
                    ["ok", want] => {
                        let (cert, fingerprint) =
                            result.unwrap_or_else(|error| panic!("line {line_number}: {error}"));
                        let record = fs::read_to_string(dir.join("fingerprint")).expect("Go's");
                        assert_eq!(fingerprint, record, "line {line_number}");
                        let leaf = cert.leaf().expect("leaf");
                        let signer = rustls::crypto::aws_lc_rs::sign::any_supported_type(&cert.key)
                            .expect("key");
                        let key = match signer.algorithm() {
                            rustls::SignatureAlgorithm::ECDSA => "*ecdsa.PrivateKey",
                            rustls::SignatureAlgorithm::RSA => "*rsa.PrivateKey",
                            rustls::SignatureAlgorithm::ED25519 => "ed25519.PrivateKey",
                            other => panic!("line {line_number}: key {other:?}"),
                        };
                        let names = leaf.subject_alternative_name().expect("names");
                        let names: Vec<&str> = names
                            .iter()
                            .flat_map(|found| &found.value.general_names)
                            .filter_map(|name| match name {
                                GeneralName::DNSName(name) => Some(*name),
                                _ => None,
                            })
                            .collect();
                        // Go reads the extensions of a version 3
                        // certificate only; x509-parser of any (rust/MAP.md).
                        let names = if leaf.version().0 == 2 {
                            names
                        } else {
                            Vec::new()
                        };
                        let got = format!(
                            "chain={} subject={} names={} signer={key}",
                            cert.chain.len(),
                            hex(leaf.subject().as_raw()),
                            names.join(",")
                        );
                        assert_eq!(got, want, "line {line_number}");
                        assert_eq!(fingerprint_der(&cert.chain[0]), fingerprint);
                        drop(leaf);
                        loaded.insert(name, cert);
                    }
                    ["error", own, inner] => match result {
                        Ok(_) => panic!("line {line_number}: Go says {own}{inner}, the port loads"),
                        Err(error) => same_error(&error, own, inner, &dir, line_number),
                    },
                    _ => panic!("line {line_number}: not a line this test knows"),
                }
            }
            ["expires", name, nanoseconds, "=>", want] => {
                let Some(cert) = loaded.get(name) else {
                    assert!(input.is_none(), "line {line_number}: no such pair");
                    left_out += 1;
                    continue;
                };
                let not_after = cert.not_after().expect("not after");
                let leaf = cert.leaf().expect("leaf");
                assert_eq!(not_after, leaf.validity().not_after.to_datetime());
                let nanoseconds: i64 = nanoseconds.parse().expect("nanoseconds");
                let deadline = not_after + time::Duration::nanoseconds(nanoseconds);
                let got = cert.expires_by(deadline).expect("expires by");
                assert_eq!(got.to_string(), want, "line {line_number}");
            }
            ["leaf", name, chain, "=>", "error", own_text, inner] => {
                let chain: Vec<CertificateDer<'static>> = match name {
                    "no chain" => Vec::new(),
                    _ => chain
                        .split(',')
                        .map(|der| CertificateDer::from(unhex(der)))
                        .collect(),
                };
                let cert = Certificate {
                    chain,
                    key: own.key.clone_key(),
                };
                let errors = [
                    cert.leaf().expect_err("leaf"),
                    cert.not_after().expect_err("not after"),
                    cert.expires_by(time::OffsetDateTime::now_utc())
                        .expect_err("expires by"),
                    cert.fingerprint().expect_err("fingerprint"),
                ];
                for error in &errors {
                    same_error(error, own_text, inner, Path::new(""), line_number);
                }
            }
            ["handshake", offer, "=>", want] => {
                let got = handshake_in_memory(offer, &own, &own_fingerprint);
                assert_eq!(got, want, "line {line_number}: the port with itself");
                offers.push((offer, want));
            }
            _ => panic!("line {line_number}: not a line this test knows"),
        }
        read += 1;
    }
    let lines = text.bytes().filter(|&byte| byte == b'\n').count();
    assert_eq!(read + left_out, lines);
    assert!(read > 0);

    // A client of rustls sends its groups as they are listed, with a key
    // share for the first one, where a Go client sends them in an order of
    // its own. Both servers take the hybrid group when it is listed, and
    // otherwise the first group of the list.
    for (offer, want) in AS_LISTED {
        let got = handshake_in_memory(offer, &own, &own_fingerprint);
        assert_eq!(got, want, "the port with itself, the client lists {offer}");
    }

    // The port and Go with each other, each side once as the server.
    if let Some(input) = &input {
        let listed =
            against_go_server(&input.join("handshake"), &AS_LISTED.map(|(offer, _)| offer));
        let want = AS_LISTED.map(|(_, group)| format!("{group} {group}"));
        assert_eq!(listed, want, "go server, port client, groups as listed");

        let list: Vec<&str> = offers.iter().map(|(offer, _)| *offer).collect();
        let mut report = String::new();
        for (side, results) in [
            (
                "go server, port client",
                against_go_server(&input.join("handshake"), &list),
            ),
            ("port server, go client", against_go_client(&list)),
        ] {
            assert_eq!(results.len(), offers.len(), "{side}");
            for ((offer, want), got) in offers.iter().zip(&results) {
                let want = match *want {
                    "refused" => "refused".to_owned(),
                    group => format!("{group} {group}"),
                };
                assert_eq!(*got, want, "{side}, the client offers {offer}");
                report += &format!("{side}\t{offer}\t{got}\n");
            }
        }
        if let Some(output) = &output {
            fs::write(output.join("handshakes.txt"), report).expect("write");
        }
    }

    if left_out == 0 {
        println!("golden tlscert: {read} lines");
    } else {
        println!(
            "golden tlscert: {read} of {lines} lines; the others need the files Go makes (rust/tools/golden.sh)"
        );
    }
}
