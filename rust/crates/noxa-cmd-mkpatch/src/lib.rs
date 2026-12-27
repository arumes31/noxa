//! Binary delta update patch generator CLI: port of `cmd/mkpatch`.

use std::fs;
use std::io::{Cursor, Write};
use std::path::PathBuf;

/// Runs the `mkpatch` CLI with `args` (excluding argv[0]).
pub fn run(args: &[String]) -> Result<(), String> {
    let mut old_path = String::new();
    let mut new_path = String::new();
    let mut out_path = String::new();
    let mut positional = Vec::new();
    let mut i = 0usize;
    let mut after_dd = false;

    while i < args.len() {
        let arg = &args[i];
        if after_dd || !arg.starts_with('-') || arg == "-" {
            after_dd = true;
            positional.push(arg.clone());
            i += 1;
            continue;
        }
        if arg == "--" {
            after_dd = true;
            i += 1;
            continue;
        }
        let stripped = if let Some(rest) = arg.strip_prefix("--") {
            rest
        } else {
            &arg[1..]
        };
        if stripped.is_empty() || stripped.starts_with('-') || stripped.starts_with('=') {
            return Err(format!("bad flag syntax: {arg}"));
        }
        let (name, inline_val) = match stripped.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (stripped, None),
        };
        let value = match name {
            "old" | "new" | "out" => {
                if let Some(v) = inline_val {
                    i += 1;
                    v.to_owned()
                } else if i + 1 < args.len() {
                    let v = args[i + 1].clone();
                    i += 2;
                    v
                } else {
                    return Err(format!("flag needs an argument: -{name}"));
                }
            }
            "h" | "help" => return Err("flag: help requested".to_owned()),
            _ => return Err(format!("flag provided but not defined: -{name}")),
        };
        match name {
            "old" => old_path = value,
            "new" => new_path = value,
            "out" => out_path = value,
            _ => unreachable!(),
        }
    }

    if old_path.is_empty() || new_path.is_empty() || out_path.is_empty() || !positional.is_empty() {
        return Err("usage: mkpatch -old OLD -new NEW -out PATCH".to_owned());
    }

    let old_file = fs::read(&old_path).map_err(|e| format!("open {old_path}: {e}"))?;
    let new_file = fs::read(&new_path).map_err(|e| format!("open {new_path}: {e}"))?;
    let patch = noxa_updatepatch::create(&old_file, &new_file).map_err(|e| e.to_string())?;
    let new_len = i64::try_from(new_file.len()).map_err(|e| format!("verify patch: {e}"))?;
    let got = noxa_updatepatch::apply(&old_file, Cursor::new(&patch), new_len)
        .map_err(|e| format!("verify patch: {e}"))?;
    if got != new_file {
        return Err(format!("verify patch: output differs from {new_path}"));
    }

    let cleaned = noxa_gocompat_filepath::clean(&out_path);
    let out = PathBuf::from(&cleaned);
    let mut file = {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        opts.open(&out)
            .map_err(|e| format!("open {cleaned}: {e}"))?
    };
    file.write_all(&patch)
        .map_err(|e| format!("write {cleaned}: {e}"))?;
    Ok(())
}
