//! Repeats every line of rust/golden/rules/golden.txt, which the Go
//! original printed (see gen.go there for the format). A line this test
//! does not know fails it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use noxa_rules::{Acceptance, SETTING_KEY, Service, Settings, StoreError, hash};

const GOLDEN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../golden/rules/golden.txt");

#[derive(Clone, Default)]
struct Store {
    values: Arc<Mutex<HashMap<String, String>>>,
    fail: Arc<AtomicBool>,
}

impl Settings for Store {
    async fn get_server_setting(&self, key: &str) -> Result<(String, u32), StoreError> {
        if self.fail.load(Ordering::Relaxed) {
            return Err("settings down".into());
        }
        Ok((
            self.values
                .lock()
                .expect("lock")
                .get(key)
                .cloned()
                .unwrap_or_default(),
            0,
        ))
    }

    async fn set_server_setting(
        &self,
        key: &str,
        value: &str,
        key_id: u32,
    ) -> Result<(), StoreError> {
        if self.fail.load(Ordering::Relaxed) {
            return Err("settings down".into());
        }
        assert_eq!(key_id, 0, "the rules are stored in the clear");
        self.values
            .lock()
            .expect("lock")
            .insert(key.into(), value.into());
        Ok(())
    }
}

#[derive(Clone, Default)]
struct Table {
    accepted: Arc<Mutex<HashMap<i64, String>>>,
    fail: Arc<AtomicBool>,
}

impl Table {
    fn check(&self) -> Result<(), StoreError> {
        if self.fail.load(Ordering::Relaxed) {
            Err("db down".into())
        } else {
            Ok(())
        }
    }
}

impl Acceptance for Table {
    async fn accepted(&self, user_id: i64) -> Result<Option<String>, StoreError> {
        self.check()?;
        Ok(self.accepted.lock().expect("lock").get(&user_id).cloned())
    }

    async fn accept(&self, user_id: i64, hash: &str) -> Result<(), StoreError> {
        self.check()?;
        self.accepted
            .lock()
            .expect("lock")
            .insert(user_id, hash.into());
        Ok(())
    }

    async fn count(&self, hash: &str) -> Result<usize, StoreError> {
        self.check()?;
        Ok(self
            .accepted
            .lock()
            .expect("lock")
            .values()
            .filter(|accepted| *accepted == hash)
            .count())
    }
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
        .collect()
}

fn text(hex: &str) -> String {
    String::from_utf8(unhex(hex)).expect("text")
}

fn h(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

/// A result as gen.go prints it.
fn result<T>(got: Result<T, noxa_rules::Error>, ok: impl Fn(T) -> Vec<String>) -> String {
    match got {
        Ok(value) => [vec!["ok".to_string()], ok(value)].concat().join("\t"),
        Err(error) => format!("error\t{}", h(&error.to_string())),
    }
}

#[tokio::test]
async fn every_line_of_the_golden_file() {
    let golden = std::fs::read_to_string(GOLDEN).expect("golden file");
    let (store, table) = (Store::default(), Table::default());
    let service = Service::new(store.clone(), table.clone());
    let mut read = 0;
    for (at, line) in golden.lines().enumerate() {
        let line_number = at + 1;
        let (call, want) = line.split_once("\t=>\t").unwrap_or((line, ""));
        let fields: Vec<&str> = call.split('\t').collect();
        let got = match fields[..] {
            ["hash", value] => hash(unhex(value)),
            ["fail", "settings", on] => {
                store.fail.store(on.parse().expect("on"), Ordering::Relaxed);
                String::new()
            }
            ["fail", "db", on] => {
                table.fail.store(on.parse().expect("on"), Ordering::Relaxed);
                String::new()
            }
            ["set", value] => result(service.set(&text(value)).await, |()| vec![]),
            ["text"] => result(service.text().await, |(value, hash)| vec![h(&value), hash]),
            ["pending", user] => result(service.pending(user.parse().expect("user")).await, |p| {
                vec![h(&p.text), p.hash, p.pending.to_string()]
            }),
            ["accept", user, hash] => result(
                service
                    .accept(user.parse().expect("user"), &text(hash))
                    .await,
                |()| vec![],
            ),
            ["count"] => result(service.accepted_count().await, |n| vec![n.to_string()]),
            ["inspect"] => result(service.inspect().await, |(value, hash, n)| {
                vec![h(&value), hash, n.to_string()]
            }),
            _ => panic!("line {line_number}: not a line this test knows"),
        };
        assert_eq!(got, want, "line {line_number}: {call}");
        read += 1;
    }
    assert_eq!(
        store
            .values
            .lock()
            .expect("lock")
            .get(SETTING_KEY)
            .map(String::as_str),
        Some("")
    );
    assert_eq!(read, golden.bytes().filter(|&byte| byte == b'\n').count());
    println!("golden rules: {read} lines");
}
