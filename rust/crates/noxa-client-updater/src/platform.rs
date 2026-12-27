//! Platform target matching, release channel resolution, executable layout,
//! version comparison, and Windows AMD64 PE32+ executable validation
//! (port of `client/updater_platform.go` and platform helpers in `client/updater.go`).

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::Error;

/// Release asset name for the shipped Windows AMD64 desktop client.
pub const CLIENT_ASSET_NAME: &str = "noxa-client-windows-amd64.exe";
/// Signed SHA-256 manifest filename in GitHub releases.
pub const CHECKSUMS_NAME: &str = "checksums.txt";
/// Detached Ed25519 signature filename for `checksums.txt`.
pub const CHECKSUMS_SIGNATURE_NAME: &str = "checksums.txt.sig";
/// Prefix of delta patch assets targeting the Windows AMD64 client.
pub const CLIENT_PATCH_PREFIX: &str = "noxa-client-windows-amd64-from-";
/// Temporary filename used for the downloaded delta patch inside the staging dir.
pub const CLIENT_PATCH_FILE: &str = "client.patch";

const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664;
const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
const IMAGE_FILE_DLL: u16 = 0x2000;
const PE32_PLUS_MAGIC: u16 = 0x20b;
const IMAGE_SUBSYSTEM_WINDOWS_GUI: u16 = 2;
const IMAGE_SUBSYSTEM_WINDOWS_CUI: u16 = 3;
const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
const DOS_HEADER_LEN: usize = 64;
const PE_SIGNATURE_LEN: usize = 4;
const COFF_HEADER_LEN: usize = 20;
const OPTIONAL_HEADER64_MIN_LEN: usize = 112;
const SECTION_HEADER_LEN: usize = 40;

/// Target OS and CPU architecture for update asset resolution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetPlatform {
    pub os: &'static str,
    pub arch: &'static str,
}

impl TargetPlatform {
    /// The default shipped desktop updater target (`windows`/`amd64`).
    pub const WINDOWS_AMD64: Self = Self {
        os: "windows",
        arch: "amd64",
    };

    /// Returns the runtime OS/arch in Go naming (`windows`/`linux`/`darwin`, `amd64`/`arm64`).
    #[must_use]
    pub fn current() -> Self {
        let os = match std::env::consts::OS {
            "macos" => "darwin",
            other => other,
        };
        let arch = match std::env::consts::ARCH {
            "x86_64" => "amd64",
            "aarch64" => "arm64",
            other => other,
        };
        Self { os, arch }
    }

    /// Returns the expected client binary asset name for this target.
    #[must_use]
    pub fn client_asset_name(self) -> String {
        if self == Self::WINDOWS_AMD64 {
            return CLIENT_ASSET_NAME.to_owned();
        }
        if self.os == "windows" {
            format!("noxa-client-{}-{}.exe", self.os, self.arch)
        } else {
            format!("noxa-client-{}-{}", self.os, self.arch)
        }
    }

    /// Returns the expected delta patch asset name from `running_version` for this target.
    #[must_use]
    pub fn client_patch_name(self, running_version: &str) -> String {
        if self == Self::WINDOWS_AMD64 {
            return client_patch_name(running_version);
        }
        format!(
            "noxa-client-{}-{}-from-{}.patch",
            self.os, self.arch, running_version
        )
    }

    /// Reports whether this target matches the shipped Windows AMD64 client.
    #[must_use]
    pub fn is_windows_amd64(self) -> bool {
        self == Self::WINDOWS_AMD64
    }
}

/// Update release track/channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReleaseChannel {
    /// Stable releases only (rejects prereleases unless explicitly opted in).
    #[default]
    Stable,
    /// Accepts both stable releases and prereleases.
    Prerelease,
}

impl ReleaseChannel {
    /// Resolves a channel name (`"stable"`, `"prerelease"`, `"beta"`, `"dev"`).
    pub fn parse(raw: &str) -> Result<Self, Error> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "stable" | "release" => Ok(Self::Stable),
            "prerelease" | "beta" | "dev" | "canary" => Ok(Self::Prerelease),
            other => Err(Error::msg(format!("unknown update channel {other:?}"))),
        }
    }

    /// Reports whether `candidate` is eligible as an upgrade over `current` on this channel.
    ///
    /// Uses `noxa_version::compare` for SemVer precedence (so downgrades, equal versions,
    /// build-metadata-only changes, and invalid version strings are always rejected).
    #[must_use]
    pub fn is_upgrade(self, candidate: &str, current: &str) -> bool {
        if !noxa_version::compare(candidate, current) {
            return false;
        }
        match self {
            Self::Stable => noxa_version::is_release(candidate),
            Self::Prerelease => true,
        }
    }
}

/// Returns the release asset name that patches `running_version` for Windows AMD64.
#[must_use]
pub fn client_patch_name(running_version: &str) -> String {
    format!("{CLIENT_PATCH_PREFIX}{running_version}.patch")
}

/// Reports whether `release_tag` is strictly newer than `running_version` per SemVer.
///
/// Build metadata does not affect precedence; invalid versions return `false`.
#[must_use]
pub fn is_newer_version(release_tag: &str, running_version: &str) -> bool {
    noxa_version::compare(release_tag, running_version)
}

/// Layout of files participating in an in-place executable replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallLayout {
    pub install_dir: PathBuf,
    pub target_exe: PathBuf,
    pub staged_exe: PathBuf,
}

impl InstallLayout {
    /// Derives the install directory and staged sibling path for `target_exe`.
    pub fn from_executable(target_exe: impl AsRef<Path>) -> Result<Self, Error> {
        let target_exe = target_exe.as_ref().to_path_buf();
        let install_dir = target_exe
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| Error::msg("executable path has no parent directory"))?
            .to_path_buf();
        let file_name = target_exe
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| Error::msg("executable path has no valid file name"))?;
        let staged_exe = install_dir.join(format!(".{file_name}.new"));
        Ok(Self {
            install_dir,
            target_exe,
            staged_exe,
        })
    }
}

/// Validates that `file` is a structurally sound Windows AMD64 PE32+ executable
/// (not a DLL, ELF, ARM64 image, or truncated binary).
///
/// Port of `validateClientExecutable` in `client/updater_platform.go`.
pub fn validate_client_executable(file: &mut File) -> Result<(), Error> {
    let file_size = file
        .metadata()
        .map_err(|e| Error::InvalidExecutable(format!("stat executable: {e}")))?
        .len();
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::InvalidExecutable(format!("read DOS header: {e}")))?;
    let mut dos_header = [0u8; DOS_HEADER_LEN];
    file.read_exact(&mut dos_header)
        .map_err(|e| Error::InvalidExecutable(format!("read DOS header: {e}")))?;

    let pe_offset = parse_dos_header(&dos_header)?;
    let coff_start = pe_offset
        .checked_add(PE_SIGNATURE_LEN as u64)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: offset overflow".into()))?;
    let opt_start = coff_start
        .checked_add(COFF_HEADER_LEN as u64)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: offset overflow".into()))?;
    if opt_start > file_size {
        return Err(Error::InvalidExecutable(
            "read PE headers: unexpected EOF".into(),
        ));
    }

    let mut sig_and_coff = [0u8; PE_SIGNATURE_LEN + COFF_HEADER_LEN];
    file.seek(SeekFrom::Start(pe_offset))
        .map_err(|e| Error::InvalidExecutable(format!("read PE headers: {e}")))?;
    file.read_exact(&mut sig_and_coff)
        .map_err(|e| Error::InvalidExecutable(format!("read PE headers: {e}")))?;

    let coff = parse_pe_sig_and_coff(&sig_and_coff)?;
    let opt_len = usize::from(coff.size_of_optional_header);
    let sections_len = usize::from(coff.number_of_sections) * SECTION_HEADER_LEN;
    let total_table = opt_len + sections_len;
    let table_end = opt_start
        .checked_add(total_table as u64)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: header size overflow".into()))?;
    if table_end > file_size {
        return Err(Error::InvalidExecutable(
            "read PE headers: truncated optional header or section table".into(),
        ));
    }

    let mut table = vec![0u8; total_table];
    file.read_exact(&mut table)
        .map_err(|e| Error::InvalidExecutable(format!("read PE headers: {e}")))?;

    validate_optional_and_sections(
        pe_offset,
        &coff,
        &table[..opt_len],
        &table[opt_len..],
        file_size,
    )?;
    file.seek(SeekFrom::Start(0))
        .map_err(|e| Error::InvalidExecutable(format!("rewind executable: {e}")))?;
    Ok(())
}

/// Validates an in-memory Windows AMD64 PE32+ executable byte slice.
pub fn validate_client_executable_bytes(bytes: &[u8]) -> Result<(), Error> {
    if bytes.len() < DOS_HEADER_LEN {
        return Err(Error::InvalidExecutable(
            "read DOS header: unexpected EOF".into(),
        ));
    }
    let dos_header: [u8; DOS_HEADER_LEN] = bytes[..DOS_HEADER_LEN]
        .try_into()
        .expect("slice length checked");
    let pe_offset = parse_dos_header(&dos_header)?;
    let pe_off = usize::try_from(pe_offset)
        .map_err(|_| Error::InvalidExecutable("read PE headers: offset overflow".into()))?;
    let opt_start = pe_off
        .checked_add(PE_SIGNATURE_LEN + COFF_HEADER_LEN)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: offset overflow".into()))?;
    if opt_start > bytes.len() {
        return Err(Error::InvalidExecutable(
            "read PE headers: unexpected EOF".into(),
        ));
    }
    let coff = parse_pe_sig_and_coff(&bytes[pe_off..opt_start])?;
    let opt_len = usize::from(coff.size_of_optional_header);
    let sections_len = usize::from(coff.number_of_sections) * SECTION_HEADER_LEN;
    let opt_end = opt_start
        .checked_add(opt_len)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: header size overflow".into()))?;
    let table_end = opt_end
        .checked_add(sections_len)
        .ok_or_else(|| Error::InvalidExecutable("read PE headers: header size overflow".into()))?;
    if table_end > bytes.len() {
        return Err(Error::InvalidExecutable(
            "read PE headers: truncated optional header or section table".into(),
        ));
    }
    validate_optional_and_sections(
        pe_offset,
        &coff,
        &bytes[opt_start..opt_end],
        &bytes[opt_end..table_end],
        bytes.len() as u64,
    )
}

fn parse_dos_header(dos: &[u8; DOS_HEADER_LEN]) -> Result<u64, Error> {
    if dos[0] != b'M' || dos[1] != b'Z' {
        return Err(Error::InvalidExecutable(
            "missing DOS executable header".into(),
        ));
    }
    let pe_offset = u64::from(u32::from_le_bytes([
        dos[0x3c], dos[0x3d], dos[0x3e], dos[0x3f],
    ]));
    if pe_offset < DOS_HEADER_LEN as u64 {
        return Err(Error::InvalidExecutable(
            "PE header overlaps DOS header".into(),
        ));
    }
    Ok(pe_offset)
}

struct CoffHeader {
    machine: u16,
    number_of_sections: u16,
    size_of_optional_header: u16,
    characteristics: u16,
}

fn parse_pe_sig_and_coff(buf: &[u8]) -> Result<CoffHeader, Error> {
    if buf.len() < PE_SIGNATURE_LEN + COFF_HEADER_LEN || &buf[..4] != b"PE\0\0" {
        return Err(Error::InvalidExecutable(
            "read PE headers: invalid PE signature".into(),
        ));
    }
    let c = &buf[4..];
    Ok(CoffHeader {
        machine: u16::from_le_bytes([c[0], c[1]]),
        number_of_sections: u16::from_le_bytes([c[2], c[3]]),
        size_of_optional_header: u16::from_le_bytes([c[16], c[17]]),
        characteristics: u16::from_le_bytes([c[18], c[19]]),
    })
}

fn validate_optional_and_sections(
    pe_offset: u64,
    coff: &CoffHeader,
    opt: &[u8],
    sections: &[u8],
    file_size: u64,
) -> Result<(), Error> {
    if coff.machine != IMAGE_FILE_MACHINE_AMD64
        || (coff.characteristics & IMAGE_FILE_EXECUTABLE_IMAGE) == 0
        || (coff.characteristics & IMAGE_FILE_DLL) != 0
    {
        return Err(Error::InvalidExecutable(
            "expected an AMD64 executable image, not a DLL".into(),
        ));
    }
    if opt.len() < OPTIONAL_HEADER64_MIN_LEN {
        return Err(Error::InvalidExecutable(
            "expected PE32+ optional header".into(),
        ));
    }
    let magic = u16::from_le_bytes([opt[0], opt[1]]);
    if magic != PE32_PLUS_MAGIC {
        return Err(Error::InvalidExecutable(
            "expected PE32+ optional header".into(),
        ));
    }
    let address_of_entry_point = u32::from_le_bytes([opt[16], opt[17], opt[18], opt[19]]);
    let section_alignment = u32::from_le_bytes([opt[32], opt[33], opt[34], opt[35]]);
    let file_alignment = u32::from_le_bytes([opt[36], opt[37], opt[38], opt[39]]);
    let size_of_image = u32::from_le_bytes([opt[56], opt[57], opt[58], opt[59]]);
    let size_of_headers = u32::from_le_bytes([opt[60], opt[61], opt[62], opt[63]]);
    let subsystem = u16::from_le_bytes([opt[68], opt[69]]);
    let number_of_rva_and_sizes = u32::from_le_bytes([opt[108], opt[109], opt[110], opt[111]]);
    let data_dir_bytes = u64::from(number_of_rva_and_sizes)
        .checked_mul(8)
        .and_then(|n| n.checked_add(OPTIONAL_HEADER64_MIN_LEN as u64))
        .ok_or_else(|| {
            Error::InvalidExecutable("PE32+ data directory table overflows optional header".into())
        })?;
    if data_dir_bytes > opt.len() as u64 {
        return Err(Error::InvalidExecutable(
            "PE32+ data directory table exceeds optional header size".into(),
        ));
    }

    if subsystem != IMAGE_SUBSYSTEM_WINDOWS_GUI && subsystem != IMAGE_SUBSYSTEM_WINDOWS_CUI {
        return Err(Error::InvalidExecutable(
            "expected a Windows GUI or console executable".into(),
        ));
    }
    if !(512..=65536).contains(&file_alignment) || !file_alignment.is_power_of_two() {
        return Err(Error::InvalidExecutable("invalid file alignment".into()));
    }
    // AMD64 pages are 4 KiB. Subpage images require identical alignments.
    if section_alignment < file_alignment
        || (section_alignment < 4096 && section_alignment != file_alignment)
    {
        return Err(Error::InvalidExecutable("invalid section alignment".into()));
    }
    // DOS stub, PE signature, COFF header, optional header, and section table
    // must all fit inside the declared (file-aligned) headers.
    let header_end = pe_offset
        .saturating_add(PE_SIGNATURE_LEN as u64)
        .saturating_add(COFF_HEADER_LEN as u64)
        .saturating_add(u64::from(coff.size_of_optional_header))
        .saturating_add(u64::from(coff.number_of_sections) * (SECTION_HEADER_LEN as u64));
    if u64::from(size_of_headers) < header_end || !size_of_headers.is_multiple_of(file_alignment) {
        return Err(Error::InvalidExecutable(
            "declared headers do not cover the aligned header table".into(),
        ));
    }
    if size_of_headers == 0 || u64::from(size_of_headers) > file_size {
        return Err(Error::InvalidExecutable(
            "truncated executable headers".into(),
        ));
    }

    let mut entry_backed = false;
    for chunk in sections.as_chunks::<SECTION_HEADER_LEN>().0 {
        let name_end = chunk[..8].iter().position(|&b| b == 0).unwrap_or(8);
        let name = String::from_utf8_lossy(&chunk[..name_end]);
        let virtual_address = u32::from_le_bytes([chunk[12], chunk[13], chunk[14], chunk[15]]);
        let raw_size = u32::from_le_bytes([chunk[16], chunk[17], chunk[18], chunk[19]]);
        let raw_offset = u32::from_le_bytes([chunk[20], chunk[21], chunk[22], chunk[23]]);
        let characteristics = u32::from_le_bytes([chunk[36], chunk[37], chunk[38], chunk[39]]);

        if raw_size == 0 {
            continue; // uninitialized data does not occupy file bytes
        }
        let section_end = u64::from(raw_offset) + u64::from(raw_size);
        if raw_offset < size_of_headers || section_end > file_size {
            return Err(Error::InvalidExecutable(format!(
                "invalid or truncated section {name:?}"
            )));
        }
        let entry = u64::from(address_of_entry_point);
        let start = u64::from(virtual_address);
        if entry >= start
            && entry - start < u64::from(raw_size)
            && entry < u64::from(size_of_image)
            && (characteristics & IMAGE_SCN_MEM_EXECUTE) != 0
        {
            entry_backed = true;
        }
    }
    if address_of_entry_point == 0 || !entry_backed {
        return Err(Error::InvalidExecutable(
            "entry point is not backed by executable section data".into(),
        ));
    }
    Ok(())
}
