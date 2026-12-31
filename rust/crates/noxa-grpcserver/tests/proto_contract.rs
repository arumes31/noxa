//! Compares the hand-written protobuf types with the published `.proto` files:
//! same messages, field names, numbers, types and labels.

use std::collections::BTreeMap;

/// Message name to its fields, each as `number name label type`.
type Messages = BTreeMap<String, Vec<String>>;

/// Drops comments and options that do not change the wire format.
fn proto_messages(text: &str) -> Messages {
    let mut messages = Messages::new();
    let mut enums = Vec::new();
    let mut open: Vec<(String, String)> = Vec::new();
    let clean: String = text
        .lines()
        .map(|line| line.split("//").next().unwrap_or_default())
        .collect::<Vec<_>>()
        .join(" ");
    let mut statement = String::new();
    for c in clean.chars() {
        match c {
            '{' => {
                let words: Vec<&str> = statement.split_whitespace().collect();
                let (kind, name) = (words[0].to_owned(), words[1].to_owned());
                if kind == "message" {
                    assert!(open.is_empty(), "nested message {name}: extend this parser");
                    messages.insert(name.clone(), Vec::new());
                } else if kind == "enum" {
                    enums.push(name.clone());
                }
                open.push((kind, name));
                statement.clear();
            }
            '}' => {
                open.pop();
                statement.clear();
            }
            ';' => {
                let in_oneof = open.last().is_some_and(|(kind, _)| kind == "oneof");
                if let Some((kind, message)) = open.first()
                    && kind == "message"
                    && !statement.trim_start().starts_with("reserved")
                {
                    let declaration = statement.split('[').next().unwrap_or_default();
                    let (left, number) = declaration.split_once('=').expect("field number");
                    let mut words: Vec<&str> = left.split_whitespace().collect();
                    let name = words.pop().expect("field name");
                    let label = match words[0] {
                        "repeated" | "optional" => words.remove(0),
                        _ if in_oneof => "oneof",
                        _ => "",
                    };
                    messages
                        .get_mut(message)
                        .expect("open message")
                        .push(format!(
                            "{} {name} {label} {}",
                            number.trim(),
                            words.concat()
                        ));
                }
                statement.clear();
            }
            _ => statement.push(c),
        }
    }
    for fields in messages.values_mut() {
        for field in fields.iter_mut() {
            let (rest, kind) = field.rsplit_once(' ').expect("type");
            let kind = if enums.iter().any(|e| e == kind) {
                "enum"
            } else if kind.chars().next().is_some_and(char::is_uppercase) {
                "message"
            } else {
                kind
            };
            *field = format!("{rest} {kind}");
        }
        fields.sort();
    }
    messages
}

fn snake_case(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_uppercase() && !out.is_empty() {
            out.push('_');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// Reads the `#[prost(...)]` attributes of every struct in a Rust source file.
fn rust_messages(text: &str) -> Messages {
    let mut messages = Messages::new();
    let mut current = String::new();
    let mut attribute = String::new();
    let mut in_attribute = false;
    for line in text.lines().map(str::trim) {
        if let Some(rest) = line.strip_prefix("pub struct ") {
            current = rest
                .split(|c: char| !c.is_alphanumeric())
                .next()
                .unwrap_or_default()
                .to_owned();
            messages.insert(current.clone(), Vec::new());
        } else if line.starts_with("#[prost(") || in_attribute {
            attribute.push_str(line);
            in_attribute = !line.ends_with(']');
        } else if attribute.starts_with("#[prost(oneof") {
            // The variants follow with their own attributes.
            attribute.clear();
        } else if !attribute.is_empty() {
            let variant = !line.starts_with("pub ");
            let name = if variant {
                snake_case(line.split('(').next().unwrap_or_default())
            } else {
                let field = line.trim_start_matches("pub ").split(':').next();
                field.unwrap_or_default().to_owned()
            };
            let inner = attribute
                .trim_start_matches("#[prost(")
                .trim_end_matches(")]");
            let tag = inner
                .split_once("tag = \"")
                .and_then(|(_, t)| t.split('"').next())
                .expect("tag");
            let label = ["repeated", "optional"]
                .into_iter()
                .find(|label| inner.split(',').any(|part| part.trim() == *label))
                .unwrap_or_default();
            let kind = if let Some((_, map)) = inner.split_once("map = \"") {
                let map = map.split('"').next().unwrap_or_default();
                format!("map<{}>", map.replace(' ', ""))
            } else {
                match inner.split([',', '=', ' ']).next().unwrap_or_default() {
                    "enumeration" => "enum".to_owned(),
                    kind => kind.to_owned(),
                }
            };
            // A single message field is always `optional` for prost.
            let label = match (kind.as_str(), label) {
                _ if variant => "oneof",
                ("message", "optional") => "",
                _ => label,
            };
            messages.get_mut(&current).expect("struct").push(format!(
                "{tag} {} {label} {kind}",
                name.trim_start_matches("r#")
            ));
            attribute.clear();
        }
    }
    messages.values_mut().for_each(|fields| fields.sort());
    messages
}

/// RPCs the server answers with "unimplemented" (as the Go server did), so
/// their messages have no Rust type.
const UNIMPLEMENTED: [&str; 6] = [
    "CancelFileTransfer",
    "CreateChannel",
    "DeleteChannel",
    "GetFileTransferStatus",
    "QueryPermissions",
    "StartFileTransfer",
];

/// Event payloads that are declared but never sent; roles-v1 sends snapshots.
const NEVER_SENT: [&str; 7] = [
    "UserJoined",
    "UserLeft",
    "ChannelCreated",
    "ChannelDeleted",
    "UserMoved",
    "UserKicked",
    "UserBanned",
];

#[test]
fn types_match_the_proto_files() {
    let mut proto = proto_messages(include_str!("../../../../proto/control.proto"));
    proto.extend(proto_messages(include_str!(
        "../../../../proto/events.proto"
    )));
    proto.retain(|name, _| !UNIMPLEMENTED.iter().any(|rpc| name.starts_with(rpc)));
    for payload in NEVER_SENT {
        proto.remove(&format!("{payload}Event")).expect(payload);
        let field = format!(" {} ", snake_case(payload));
        let event = proto.get_mut("Event").expect("Event");
        event.retain(|declared| !declared.contains(&field));
    }
    let mut rust = rust_messages(include_str!("../src/proto.rs"));
    rust.extend(rust_messages(include_str!(
        "../../noxa-integrationevents/src/proto.rs"
    )));
    assert!(!proto.is_empty());
    for (name, fields) in &proto {
        assert_eq!(rust.get(name), Some(fields), "message {name}");
    }
    assert_eq!(rust.len(), proto.len());
}
