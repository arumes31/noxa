//! Native Windows DNS SRV lookup backed by `dnsapi.dll` (`DnsQuery_W` +
//! `DnsFree`).
//!
//! Respects Windows DNS client cache, Split-DNS / VPN adapters, NRPT rules,
//! and DoH settings without adding external resolver crates.

#[cfg(target_os = "windows")]
use std::sync::Arc;

use noxa_client::security::srv::SrvLookupFn;
#[cfg(target_os = "windows")]
use noxa_client::security::srv::{SrvLookupError, SrvRecord, sort_srv_records};

/// Maximum number of DNS records traversed in a single `DnsQuery_W` linked list
/// to guard against pathological/corrupted chains.
#[cfg(target_os = "windows")]
const MAX_DNS_RECORDS: usize = 256;

/// Returns the platform default [`SrvLookupFn`]: Win32 `DnsQuery_W` on Windows
/// and [`noxa_client::security::srv::default_srv_lookup`] on non-Windows targets.
#[must_use]
pub fn default_srv_lookup() -> SrvLookupFn {
    #[cfg(target_os = "windows")]
    {
        Arc::new(lookup_srv_windows)
    }
    #[cfg(not(target_os = "windows"))]
    {
        noxa_client::security::srv::default_srv_lookup()
    }
}

/// Builds the `_<service>._<proto>.<name>` DNS query label for SRV discovery.
#[cfg(any(target_os = "windows", test))]
pub(crate) fn format_srv_qname(service: &str, proto: &str, name: &str) -> Result<String, String> {
    let svc = service.trim().trim_start_matches('_');
    let pr = proto.trim().trim_start_matches('_');
    let host = name.trim().trim_end_matches('.');
    if svc.is_empty() || pr.is_empty() || host.is_empty() {
        return Err("invalid SRV query parameters".to_owned());
    }
    let qname = format!("_{svc}._{pr}.{host}");
    if qname.len() > 255
        || qname
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\0')
    {
        return Err("invalid SRV query name".to_owned());
    }
    Ok(qname)
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
pub fn lookup_srv_windows(
    service: &str,
    proto: &str,
    name: &str,
) -> Result<Vec<Option<SrvRecord>>, SrvLookupError> {
    use core::ffi::c_void;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        DNS_ERROR_RCODE_NAME_ERROR, DNS_INFO_NO_RECORDS, ERROR_SUCCESS,
    };
    use windows_sys::Win32::NetworkManagement::Dns::{
        DNS_QUERY_STANDARD, DNS_RECORDA, DNS_RECORDW, DNS_TYPE_SRV, DnsFree, DnsFreeRecordList,
        DnsQuery_W, DnsSectionAnswer,
    };

    let qname = format_srv_qname(service, proto, name).map_err(SrvLookupError::Other)?;
    let wide: Vec<u16> = qname.encode_utf16().chain(std::iter::once(0)).collect();

    struct RecordListGuard(*mut DNS_RECORDA);
    impl Drop for RecordListGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` was allocated by `DnsQuery_W` and has not been freed yet.
                unsafe {
                    DnsFree(self.0.cast::<c_void>(), DnsFreeRecordList);
                }
            }
        }
    }

    let mut raw_results: *mut DNS_RECORDA = ptr::null_mut();
    // SAFETY: `wide` is a valid NUL-terminated UTF-16 string and `raw_results`
    // is a valid out-pointer. `DnsQuery_W` writes a `DNS_RECORDW` linked list
    // (declared as `*mut DNS_RECORDA` in `windows-sys` metadata).
    let status = unsafe {
        DnsQuery_W(
            wide.as_ptr(),
            DNS_TYPE_SRV,
            DNS_QUERY_STANDARD,
            ptr::null_mut(),
            &mut raw_results,
            ptr::null_mut(),
        )
    };
    let _guard = RecordListGuard(raw_results);

    if status == DNS_ERROR_RCODE_NAME_ERROR || status == (DNS_INFO_NO_RECORDS as u32) {
        return Err(SrvLookupError::NotFound);
    }
    if status != ERROR_SUCCESS {
        return Err(SrvLookupError::Other(format!(
            "DnsQuery_W failed with Win32 status {status}"
        )));
    }

    let mut records = Vec::new();
    let mut cur = raw_results.cast::<DNS_RECORDW>();
    let mut visited = 0usize;
    while !cur.is_null() && visited < MAX_DNS_RECORDS {
        visited += 1;
        // SAFETY: `cur` points to a valid `DNS_RECORDW` node returned by `DnsQuery_W`
        // and kept alive by `_guard` for the duration of this loop.
        let rec = unsafe { &*cur };
        // Lowest two bits of `DNS_RECORD_FLAGS` encode the DNS section
        // (1 == Answer); ignore Authority/Additional sections.
        let section = unsafe { rec.Flags.DW } & 0x3;
        if rec.wType == DNS_TYPE_SRV && section == (DnsSectionAnswer as u32) {
            // SAFETY: `rec.wType == DNS_TYPE_SRV` guarantees the `SRV` union
            // variant is active.
            let srv = unsafe { rec.Data.SRV };
            let target = if srv.pNameTarget.is_null() {
                String::new()
            } else {
                // SAFETY: `pNameTarget` is a NUL-terminated UTF-16 string owned
                // by the `DNS_RECORDW` allocation from `DnsQuery_W`.
                unsafe { wide_ptr_to_string(srv.pNameTarget, 1024) }
            };
            records.push(SrvRecord {
                target,
                port: srv.wPort,
                priority: srv.wPriority,
                weight: srv.wWeight,
            });
        }
        cur = rec.pNext;
    }

    if records.is_empty() {
        return Err(SrvLookupError::NotFound);
    }

    sort_srv_records(&mut records);
    Ok(records.into_iter().map(Some).collect())
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
unsafe fn wide_ptr_to_string(ptr: *const u16, max_units: usize) -> String {
    let mut len = 0usize;
    while len < max_units {
        // SAFETY: Caller guarantees `ptr` points to a NUL-terminated UTF-16 buffer.
        let unit = unsafe { *ptr.add(len) };
        if unit == 0 {
            break;
        }
        len += 1;
    }
    // SAFETY: `len` units before the NUL terminator are readable.
    let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
    String::from_utf16_lossy(slice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_srv_qname_normalizes_and_rejects_invalid_inputs() {
        assert_eq!(
            format_srv_qname("noxa", "tcp", "wowcraft.pw").unwrap(),
            "_noxa._tcp.wowcraft.pw"
        );
        assert_eq!(
            format_srv_qname("_noxa", "_tcp", "wowcraft.pw.").unwrap(),
            "_noxa._tcp.wowcraft.pw"
        );
        assert!(format_srv_qname("", "tcp", "example.org").is_err());
        assert!(format_srv_qname("noxa", "", "example.org").is_err());
        assert!(format_srv_qname("noxa", "tcp", "").is_err());
        assert!(format_srv_qname("noxa", "tcp", "bad host").is_err());
    }

    #[cfg(target_os = "windows")]
    #[test]
    #[ignore = "requires live internet DNS access"]
    fn live_windows_dns_srv_lookup_wowcraft_pw() {
        let recs = lookup_srv_windows("noxa", "tcp", "wowcraft.pw")
            .expect("live _noxa._tcp.wowcraft.pw SRV lookup");
        assert!(!recs.is_empty());
        let first = recs[0].as_ref().expect("first SRV record");
        assert_eq!(first.port, 12333);
        assert!(
            first.target.to_ascii_lowercase().contains("wowcraft.pw"),
            "unexpected target: {:?}",
            first.target
        );
    }
}
