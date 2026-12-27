use std::fs;
use std::io::Cursor;
use std::path::PathBuf;

#[test]
fn golden() {
    let text = include_str!("../../../golden/cmd-mkpatch/golden.txt");
    let dir = std::env::temp_dir().join(format!("noxa-cmd-mkpatch-golden-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let out_dir = std::env::var_os("NOXA_GOLDEN_OUT").map(PathBuf::from);
    let mut count = 0usize;

    for (index, line) in text.lines().enumerate() {
        let fields: Vec<&str> = line.split('\t').collect();
        let got = match fields[0] {
            "err" => {
                let args: Vec<String> = fields[1]
                    .split(',')
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                let res = match noxa_cmd_mkpatch::run(&args) {
                    Ok(()) => "ok".to_owned(),
                    Err(e) => e,
                };
                format!("err\t{}\t{res}", fields[1])
            }
            "patch" => {
                let name = fields[1];
                let old_rep: usize = fields[2].parse().unwrap();
                let old_pat = fields[3];
                let new_rep: usize = fields[4].parse().unwrap();
                let new_pat = fields[5];
                let old_bytes = old_pat.as_bytes().repeat(old_rep);
                let new_bytes = new_pat.as_bytes().repeat(new_rep);
                let old_p = dir.join(format!("{name}.old"));
                let new_p = dir.join(format!("{name}.new"));
                let out_p = dir.join(format!("{name}.patch"));
                fs::write(&old_p, &old_bytes).unwrap();
                fs::write(&new_p, &new_bytes).unwrap();
                let args = vec![
                    "-old".into(),
                    old_p.to_string_lossy().into_owned(),
                    "-new".into(),
                    new_p.to_string_lossy().into_owned(),
                    "-out".into(),
                    out_p.to_string_lossy().into_owned(),
                ];
                noxa_cmd_mkpatch::run(&args).unwrap();
                let patch = fs::read(&out_p).unwrap();
                let applied = noxa_updatepatch::apply(
                    &old_bytes,
                    Cursor::new(&patch),
                    new_bytes.len() as i64,
                )
                .unwrap();
                assert_eq!(applied, new_bytes);
                if let Some(verify_dir) = &out_dir {
                    fs::write(verify_dir.join(format!("{name}.old")), &old_bytes).unwrap();
                    fs::write(verify_dir.join(format!("{name}.new")), &new_bytes).unwrap();
                    fs::write(verify_dir.join(format!("{name}.patch")), &patch).unwrap();
                }
                format!("patch\t{name}\t{old_rep}\t{old_pat}\t{new_rep}\t{new_pat}\tok")
            }
            "tiny_err" => {
                let old_p = dir.join("tiny.old");
                let new_p = dir.join("tiny.new");
                let out_p = dir.join("tiny.patch");
                fs::write(&old_p, b"hello world v1").unwrap();
                fs::write(&new_p, b"hello world v2!").unwrap();
                let args = vec![
                    "-old".into(),
                    old_p.to_string_lossy().into_owned(),
                    "-new".into(),
                    new_p.to_string_lossy().into_owned(),
                    "-out".into(),
                    out_p.to_string_lossy().into_owned(),
                ];
                let err = noxa_cmd_mkpatch::run(&args).unwrap_err();
                assert!(
                    err.starts_with("verify patch: apply patch: "),
                    "unexpected tiny error: {err}"
                );
                "tiny_err\tverify patch: apply patch:".to_owned()
            }
            other => panic!("line {}: unknown kind {other}", index + 1),
        };
        assert_eq!(got, line, "line {}", index + 1);
        count += 1;
    }
    let _ = fs::remove_dir_all(&dir);
    println!("golden cmd-mkpatch: {count} lines");
}
