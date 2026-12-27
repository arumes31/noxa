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

    let mut files = Vec::new();
    for entry in fs::read_dir(&migrations_dir)
        .unwrap_or_else(|err| panic!("reading {}: {err}", migrations_dir.display()))
    {
        let entry = entry
            .unwrap_or_else(|err| panic!("reading entry in {}: {err}", migrations_dir.display()));
        let file_type = entry.file_type().unwrap_or_else(|err| {
            panic!("reading file type for {}: {err}", entry.path().display())
        });
        if file_type.is_dir() {
            continue;
        }
        let name = entry.file_name().into_string().unwrap_or_else(|os| {
            panic!("non-UTF-8 filename in {}: {os:?}", migrations_dir.display())
        });
        if name.ends_with(".sql") {
            files.push(name);
        }
    }
    // Match Go's sort.Strings (UTF-8 byte lexical order).
    files.sort_by(|a, b| a.as_bytes().cmp(b.as_bytes()));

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
        let rel_path = format!("/../../../internal/store/migrations/{filename}");
        writeln!(
            out,
            "    ({filename:?}, include_bytes!(concat!(env!(\"CARGO_MANIFEST_DIR\"), {rel_path:?}))),"
        )
        .unwrap();
    }
    writeln!(out, "];").unwrap();
}
