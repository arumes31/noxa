use std::fs;
use std::io::Cursor;

#[test]
fn mkpatch_output_applies_to_new_file() {
    let dir = std::env::temp_dir().join(format!("noxa-mkpatch-test-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let old_file = b"old executable section ".repeat(50_000);
    let mid = old_file.len() / 2;
    let mut new_file = Vec::with_capacity(old_file.len() + 12);
    new_file.extend_from_slice(&old_file[..mid]);
    new_file.extend_from_slice(b"changed code");
    new_file.extend_from_slice(&old_file[mid..]);

    let old_path = dir.join("old");
    let new_path = dir.join("new");
    let out_path = dir.join("p.patch");
    fs::write(&old_path, &old_file).unwrap();
    fs::write(&new_path, &new_file).unwrap();

    noxa_cmd_mkpatch::run(&[
        "-old".into(),
        old_path.to_string_lossy().into_owned(),
        "-new".into(),
        new_path.to_string_lossy().into_owned(),
        "-out".into(),
        out_path.to_string_lossy().into_owned(),
    ])
    .unwrap();

    let patch = fs::read(&out_path).unwrap();
    let got =
        noxa_updatepatch::apply(&old_file, Cursor::new(&patch), new_file.len() as i64).unwrap();
    assert_eq!(got, new_file);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let err = noxa_cmd_mkpatch::run(&["-old".into(), old_path.to_string_lossy().into_owned()])
        .unwrap_err();
    assert!(err.contains("usage:"));

    let _ = fs::remove_dir_all(&dir);
}
