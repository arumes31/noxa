//! Packs local WAV sound and localized EN/DE speech cues from
//! `client/frontend/src/assets/{sounds,speech}` into a single compressed binary
//! archive (`$OUT_DIR/embedded_audio_cues.bin`) so standalone `noxa-client.exe`
//! builds play all UI sounds and voice announcements without external files.
//! On Windows targets, also compiles and links a Win32 resource object carrying
//! `client/build/windows/icon.ico`, PerMonitorV2 DPI manifest, and version info.
//! `NOXA_CRATE_NOTICES` names the file of `tools/notices.sh`, seen from `rust/`;
//! builds that ship must set it.

use std::env;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use flate2::Compression;
use flate2::write::DeflateEncoder;

fn collect_wavs(root: &Path, current: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(entries) = fs::read_dir(current) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
    children.sort();
    for path in children {
        if path.is_dir() {
            println!("cargo:rerun-if-changed={}", path.display());
            collect_wavs(root, &path, out);
        } else if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
            && let Ok(rel) = path.strip_prefix(root)
        {
            let rel_str = rel
                .components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/");
            println!("cargo:rerun-if-changed={}", path.display());
            out.push((rel_str, path));
        }
    }
}

fn find_windows_rc_exe() -> Option<PathBuf> {
    if let Ok(rc) = env::var("RC")
        && !rc.is_empty()
    {
        return Some(PathBuf::from(rc));
    }
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits_bin = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    let entries = fs::read_dir(kits_bin).ok()?;
    let mut versions: Vec<PathBuf> = entries
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    versions.sort();
    versions.reverse();
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        _ => "x64",
    };
    for ver_dir in versions {
        let cand = ver_dir.join(arch).join("rc.exe");
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

fn embed_windows_resources(manifest_dir: &Path, out_dir: &Path) {
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let icon_path = manifest_dir.join("../../../client/build/windows/icon.ico");
    println!("cargo:rerun-if-changed={}", icon_path.display());
    if !icon_path.is_file() {
        println!(
            "cargo:warning=icon.ico not found at {}; skipping Windows icon resource",
            icon_path.display()
        );
        return;
    }
    let Some(rc_exe) = find_windows_rc_exe() else {
        println!("cargo:warning=Windows rc.exe not found; skipping Windows icon/manifest resource");
        return;
    };

    let manifest_xml = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity version="1.0.0.0" processorArchitecture="*" name="noXa.Desktop" type="win32"/>
  <description>noXa Desktop Client</description>
  <dependency>
    <dependentAssembly>
      <assemblyIdentity type="win32" name="Microsoft.Windows.Common-Controls" version="6.0.0.0" processorArchitecture="*" publicKeyToken="6595b64144ccf1df" language="*"/>
    </dependentAssembly>
  </dependency>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2</dpiAwareness>
    </windowsSettings>
  </application>
</assembly>
"#;
    let manifest_path = out_dir.join("noxa-client.exe.manifest");
    fs::write(&manifest_path, manifest_xml).expect("write noxa-client.exe.manifest");

    let pkg_ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.7.1".to_owned());
    let parts: Vec<u16> = pkg_ver
        .split(['.', '-', '+'])
        .take(3)
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .collect();
    let (v0, v1, v2) = (
        parts.first().copied().unwrap_or(0),
        parts.get(1).copied().unwrap_or(7),
        parts.get(2).copied().unwrap_or(1),
    );
    let icon_rc = icon_path.to_string_lossy().replace('\\', "\\\\");
    let manifest_rc = manifest_path.to_string_lossy().replace('\\', "\\\\");
    let rc_src = format!(
        r#"1 ICON "{icon_rc}"
1 24 "{manifest_rc}"

1 VERSIONINFO
FILEVERSION {v0},{v1},{v2},0
PRODUCTVERSION {v0},{v1},{v2},0
FILEFLAGSMASK 0x3fL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "noXa"
      VALUE "FileDescription", "noXa Desktop Client"
      VALUE "FileVersion", "{pkg_ver}"
      VALUE "InternalName", "noxa-client"
      VALUE "OriginalFilename", "noxa-client.exe"
      VALUE "ProductName", "noXa"
      VALUE "ProductVersion", "{pkg_ver}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );
    let rc_path = out_dir.join("noxa-client.rc");
    let res_path = out_dir.join("noxa-client.res");
    fs::write(&rc_path, rc_src).expect("write noxa-client.rc");

    let status = Command::new(&rc_exe)
        .arg("/nologo")
        .arg("/fo")
        .arg(&res_path)
        .arg(&rc_path)
        .status()
        .unwrap_or_else(|e| panic!("failed to spawn {}: {e}", rc_exe.display()));
    assert!(
        status.success(),
        "rc.exe failed compiling {}",
        rc_path.display()
    );
    println!(
        "cargo:rustc-link-arg-bin=noxa-client={}",
        res_path.display()
    );
}

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let assets_root = manifest_dir.join("../../../client/frontend/src/assets");

    let mut files = Vec::new();
    for sub in ["sounds", "speech"] {
        let dir = assets_root.join(sub);
        println!("cargo:rerun-if-changed={}", dir.display());
        if dir.is_dir() {
            collect_wavs(&assets_root, &dir, &mut files);
        }
    }
    files.sort_by(|a, b| a.0.cmp(&b.0));

    let archive_path = out_dir.join("embedded_audio_cues.bin");
    let file = File::create(&archive_path).expect("create embedded_audio_cues.bin");
    let mut w = BufWriter::new(file);

    let count = u32::try_from(files.len()).expect("audio asset count fits u32");
    w.write_all(&count.to_le_bytes()).expect("write count");

    for (rel, path) in files {
        let raw = fs::read(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        let mut enc = DeflateEncoder::new(Vec::new(), Compression::new(6));
        enc.write_all(&raw).expect("deflate wav");
        let comp = enc.finish().expect("finish deflate");

        let rel_bytes = rel.as_bytes();
        let rel_len = u16::try_from(rel_bytes.len()).expect("rel path fits u16");
        let raw_len = u32::try_from(raw.len()).expect("raw wav fits u32");
        let comp_len = u32::try_from(comp.len()).expect("compressed wav fits u32");

        w.write_all(&rel_len.to_le_bytes()).expect("write rel_len");
        w.write_all(rel_bytes).expect("write rel");
        w.write_all(&raw_len.to_le_bytes()).expect("write raw_len");
        w.write_all(&comp_len.to_le_bytes())
            .expect("write comp_len");
        w.write_all(&comp).expect("write comp");
    }
    w.flush().expect("flush embedded_audio_cues.bin");

    println!("cargo:rerun-if-env-changed=NOXA_CRATE_NOTICES");
    let notices = match env::var("NOXA_CRATE_NOTICES") {
        Ok(path) if !path.is_empty() => {
            let path = manifest_dir.join("../..").join(path);
            println!("cargo:rerun-if-changed={}", path.display());
            fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        }
        _ => "Third-party Rust crates: only release builds list them here.\n".to_owned(),
    };
    fs::write(out_dir.join("crate_notices.txt"), notices).expect("write crate_notices.txt");

    embed_windows_resources(&manifest_dir, &out_dir);
}
