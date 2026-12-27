use std::env;
use std::fs;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let migrations_dir = manifest_dir.join("../../../internal/store/migrations");
    let migrations_dir = fs::canonicalize(&migrations_dir).unwrap_or_else(|err| {
        panic!(
            "cannot resolve migrations directory {}: {err}",
            migrations_dir.display()
        )
    });

    println!("cargo:rerun-if-changed={}", migrations_dir.display());

    let mut files: Vec<String> = fs::read_dir(&migrations_dir)
        .unwrap_or_else(|err| panic!("reading {}: {err}", migrations_dir.display()))
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let file_type = entry.file_type().ok()?;
            if file_type.is_dir() {
                return None;
            }
            let name = entry.file_name().into_string().ok()?;
            if name.ends_with(".sql") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    files.sort();

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let out_file = out_dir.join("embedded_migrations.rs");
    let mut out = fs::File::create(&out_file).expect("create embedded_migrations.rs");

    writeln!(
        out,
        "pub(crate) const RAW_EMBEDDED_MIGRATIONS: &[(&str, &[u8])] = &["
    )
    .unwrap();
    for filename in &files {
        let full = migrations_dir.join(filename);
        println!("cargo:rerun-if-changed={}", full.display());
        writeln!(
            out,
            "    ({filename:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../../internal/store/migrations/{filename}\"))),"
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
}
