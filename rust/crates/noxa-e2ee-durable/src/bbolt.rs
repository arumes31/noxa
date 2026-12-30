//! Read-only parser for the bbolt files written by the Go client (<= v0.7.50).
//!
//! Works on an in-memory copy, never writes, and treats every offset, count and
//! page number as untrusted. Only top-level buckets with plain values are
//! supported because the Go store never nested buckets.

use std::collections::HashSet;

const MAGIC: u32 = 0xED0C_DAED;
const VERSION: u32 = 2;
const PAGE_HEADER: usize = 16;
const META_LEN: usize = 64;
const ELEMENT: usize = 16;
const BUCKET_HEADER: usize = 16;
const FLAG_BRANCH: u16 = 0x01;
const FLAG_LEAF: u16 = 0x02;
const LEAF_IS_BUCKET: u32 = 0x01;
const MIN_PAGE_SHIFT: usize = 10;
const MAX_PAGE_SHIFT: usize = 16;
const MAX_DEPTH: usize = 32;

/// Bytes from the start of a file that [`is_bbolt`] needs to see.
pub(crate) const PROBE_LEN: usize = (1 << MAX_PAGE_SHIFT) + PAGE_HEADER + META_LEN;

pub(crate) type Pairs<'a> = Vec<(&'a [u8], &'a [u8])>;

fn bytes(data: &[u8], at: usize, len: usize) -> Result<&[u8], String> {
    at.checked_add(len)
        .and_then(|end| data.get(at..end))
        .ok_or_else(|| "data runs past the end of its page".to_owned())
}

fn u16_at(data: &[u8], at: usize) -> Result<u16, String> {
    let b = bytes(data, at, 2)?;
    Ok(u16::from_le_bytes([b[0], b[1]]))
}

fn u32_at(data: &[u8], at: usize) -> Result<u32, String> {
    let b = bytes(data, at, 4)?;
    Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

fn u64_at(data: &[u8], at: usize) -> Result<u64, String> {
    Ok(u64::from(u32_at(data, at)?) | (u64::from(u32_at(data, at + 4)?) << 32))
}

fn usize_at(data: &[u8], at: usize) -> Result<usize, String> {
    usize::try_from(u32_at(data, at)?).map_err(|_| "length out of range".to_owned())
}

/// Offsets at which bbolt may have placed a meta page: page 0, or page 1 for
/// every supported page size.
fn meta_offsets() -> impl Iterator<Item = usize> {
    std::iter::once(0).chain((MIN_PAGE_SHIFT..=MAX_PAGE_SHIFT).map(|shift| 1 << shift))
}

/// Reports whether `head` (the first [`PROBE_LEN`] bytes) carries a bbolt meta
/// page, valid or not.
pub(crate) fn is_bbolt(head: &[u8]) -> bool {
    meta_offsets().any(|at| u32_at(head, at + PAGE_HEADER) == Ok(MAGIC))
}

#[derive(Clone, Copy)]
struct Meta {
    page_size: usize,
    root: u64,
    pages: u64,
    txid: u64,
}

fn parse_meta(data: &[u8], page_at: usize) -> Option<Meta> {
    let m = bytes(data, page_at.checked_add(PAGE_HEADER)?, META_LEN).ok()?;
    if u32_at(m, 0).ok()? != MAGIC || u32_at(m, 4).ok()? != VERSION {
        return None;
    }
    let mut fnv = 0xcbf2_9ce4_8422_2325_u64;
    for b in &m[..META_LEN - 8] {
        fnv = (fnv ^ u64::from(*b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    if fnv != u64_at(m, META_LEN - 8).ok()? {
        return None;
    }
    let page_size = usize_at(m, 8).ok()?;
    if !page_size.is_power_of_two()
        || !(1 << MIN_PAGE_SHIFT..=1 << MAX_PAGE_SHIFT).contains(&page_size)
        || (page_at != 0 && page_at != page_size)
    {
        return None;
    }
    Some(Meta {
        page_size,
        root: u64_at(m, 16).ok()?,
        pages: u64_at(m, 40).ok()?,
        txid: u64_at(m, 48).ok()?,
    })
}

struct Reader<'a> {
    data: &'a [u8],
    meta: Meta,
    seen: HashSet<u64>,
}

impl<'a> Reader<'a> {
    fn page(&mut self, id: u64) -> Result<&'a [u8], String> {
        let page_size = self.meta.page_size;
        let at = usize::try_from(id)
            .ok()
            .filter(|_| (2..self.meta.pages).contains(&id))
            .and_then(|id| id.checked_mul(page_size))
            .ok_or_else(|| format!("page {id} is out of range"))?;
        let header = bytes(self.data, at, PAGE_HEADER)?;
        if u64_at(header, 0)? != id {
            return Err(format!("page {id} is not where it belongs"));
        }
        let span = u64::from(u32_at(header, 12)?) + 1;
        if span > self.meta.pages - id {
            return Err(format!("page {id} is too long"));
        }
        for used in id..id + span {
            if !self.seen.insert(used) {
                return Err(format!("page {used} is used twice"));
            }
        }
        let len = usize::try_from(span)
            .ok()
            .and_then(|span| span.checked_mul(page_size))
            .ok_or_else(|| format!("page {id} is too long"))?;
        bytes(self.data, at, len)
    }

    /// Collects the leaf elements below page `id` as `(flags, key, value)`.
    fn walk(
        &mut self,
        id: u64,
        depth: usize,
        out: &mut Vec<(u32, &'a [u8], &'a [u8])>,
    ) -> Result<(), String> {
        if depth > MAX_DEPTH {
            return Err("tree is too deep".to_owned());
        }
        let page = self.page(id)?;
        match u16_at(page, 8)? {
            FLAG_LEAF => leaf(page, out),
            FLAG_BRANCH => {
                let count = usize::from(u16_at(page, 10)?);
                if count == 0 {
                    return Err(format!("branch page {id} is empty"));
                }
                for i in 0..count {
                    let child = u64_at(page, PAGE_HEADER + i * ELEMENT + 8)?;
                    self.walk(child, depth + 1, out)?;
                }
                Ok(())
            }
            _ => Err(format!("page {id} has an unexpected type")),
        }
    }
}

fn leaf<'a>(page: &'a [u8], out: &mut Vec<(u32, &'a [u8], &'a [u8])>) -> Result<(), String> {
    let count = usize::from(u16_at(page, 10)?);
    for i in 0..count {
        let element = PAGE_HEADER + i * ELEMENT;
        let key_at = element
            .checked_add(usize_at(page, element + 4)?)
            .ok_or("length out of range")?;
        let key_len = usize_at(page, element + 8)?;
        let key = bytes(page, key_at, key_len)?;
        let value = bytes(page, key_at + key_len, usize_at(page, element + 12)?)?;
        // Also catches a lost or swapped page, which would break the order.
        if out.last().is_some_and(|(_, previous, _)| *previous >= key) {
            return Err("keys are out of order".to_owned());
        }
        out.push((u32_at(page, element)?, key, value));
    }
    Ok(())
}

/// Reads every top-level bucket of a complete bbolt file image in key order.
pub(crate) fn read(data: &[u8]) -> Result<Vec<(&[u8], Pairs<'_>)>, String> {
    // Like bbolt: the newest meta page whose checksum is right wins, so a
    // commit torn by a crash falls back to the last completed transaction.
    let first = meta_offsets().find_map(|at| parse_meta(data, at));
    let second = first.and_then(|m| parse_meta(data, m.page_size));
    let meta = [first, second]
        .into_iter()
        .flatten()
        .max_by_key(|m| m.txid)
        .ok_or("no valid header")?;
    let needed = usize::try_from(meta.pages)
        .ok()
        .and_then(|pages| pages.checked_mul(meta.page_size));
    if needed.is_none_or(|needed| needed > data.len()) {
        return Err("the file is cut short".to_owned());
    }

    let mut reader = Reader {
        data,
        meta,
        seen: HashSet::new(),
    };
    let mut roots = Vec::new();
    reader.walk(meta.root, 0, &mut roots)?;
    // Only a file that never had a commit may be empty. Otherwise the root page
    // is damaged, or the newest header is and the older one predates the data.
    let never_used = meta.txid <= 1 && parse_meta(data, 0).is_some() && second.is_some();
    if roots.is_empty() && !never_used {
        return Err("its contents are missing".to_owned());
    }
    let mut buckets = Vec::with_capacity(roots.len());
    for (flags, name, header) in roots {
        if flags != LEAF_IS_BUCKET {
            return Err("unexpected value outside a bucket".to_owned());
        }
        let mut items = Vec::new();
        match u64_at(header, 0)? {
            // A small bucket is stored inline, as a page right after its header.
            0 => {
                let page = bytes(
                    header,
                    BUCKET_HEADER,
                    header.len().saturating_sub(BUCKET_HEADER),
                )?;
                if u16_at(page, 8)? != FLAG_LEAF {
                    return Err("inline bucket has an unexpected type".to_owned());
                }
                leaf(page, &mut items)?;
            }
            root => reader.walk(root, 0, &mut items)?,
        }
        if items.iter().any(|(flags, ..)| *flags != 0) {
            return Err("unexpected nested bucket".to_owned());
        }
        buckets.push((name, items.into_iter().map(|(_, k, v)| (k, v)).collect()));
    }
    Ok(buckets)
}
