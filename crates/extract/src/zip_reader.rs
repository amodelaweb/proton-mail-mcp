//! A minimal ZIP reader for Office documents. It reads the central directory, never writes to disk, and hands out
//! entries by exact name. Archives come from mail, so every size is capped: the number of entries, the bytes one entry
//! may inflate to and the bytes all reads together may inflate to. Declared sizes are not trusted; inflation itself is
//! stopped at the cap, which is what defeats a zip bomb.

use std::collections::HashMap;

use flate2::{Decompress, FlushDecompress, Status};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy)]
pub struct ZipLimits {
    pub max_entries: usize,
    pub max_entry_bytes: usize,
    pub max_total_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ZipErrorReason {
    Invalid,
    TooLarge,
    Unsupported,
}

#[derive(Debug, Clone, thiserror::Error)]
#[error("{message}")]
pub struct ZipError {
    pub reason: ZipErrorReason,
    pub message: String,
}

impl ZipError {
    fn new(reason: ZipErrorReason, message: impl Into<String>) -> Self {
        Self {
            reason,
            message: message.into(),
        }
    }
}

fn invalid(message: impl Into<String>) -> ZipError {
    ZipError::new(ZipErrorReason::Invalid, message)
}

struct Entry {
    method: u16,
    encrypted: bool,
    compressed_size: usize,
    uncompressed_size: usize,
    local_offset: usize,
}

pub struct ZipArchive<'a> {
    buf: &'a [u8],
    limits: ZipLimits,
    /// Usable entry names, in central-directory order.
    pub names: Vec<String>,
    entries: HashMap<String, Entry>,
    inflated_total: usize,
}

const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const CENTRAL_SIGNATURE: u32 = 0x0201_4b50;
const LOCAL_SIGNATURE: u32 = 0x0403_4b50;

fn u16_at(buf: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([buf[at], buf[at + 1]])
}

fn u32_at(buf: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// A name is usable only as a plain relative path: no absolute path, drive, backslash, NUL or ".." segment.
fn is_safe_name(name: &str) -> bool {
    let b = name.as_bytes();
    let drive = b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':';
    if name.is_empty()
        || name.starts_with('/')
        || name.contains('\\')
        || name.contains('\0')
        || drive
    {
        return false;
    }
    !name.split('/').any(|segment| segment == "..")
}

pub fn open_zip(buf: &[u8], limits: ZipLimits) -> Result<ZipArchive<'_>, ZipError> {
    // The end-of-central-directory record is 22 bytes plus a comment of at most 65535.
    let mut eocd = None;
    if buf.len() >= 22 {
        let low = (buf.len() - 22).saturating_sub(0xffff);
        eocd = (low..=buf.len() - 22)
            .rev()
            .find(|&i| u32_at(buf, i) == EOCD_SIGNATURE);
    }
    let eocd = eocd.ok_or_else(|| invalid("The file is not a valid ZIP archive."))?;
    let count = u16_at(buf, eocd + 10);
    let cd_size = u32_at(buf, eocd + 12);
    let cd_offset = u32_at(buf, eocd + 16);
    if count == 0xffff || cd_size == 0xffff_ffff || cd_offset == 0xffff_ffff {
        return Err(ZipError::new(
            ZipErrorReason::Unsupported,
            "The archive uses ZIP64, which is not supported.",
        ));
    }
    let count = usize::from(count);
    if count > limits.max_entries {
        return Err(ZipError::new(
            ZipErrorReason::TooLarge,
            format!(
                "The archive has {count} entries, above the limit of {}.",
                limits.max_entries
            ),
        ));
    }
    if cd_offset as usize + cd_size as usize > eocd {
        return Err(invalid("The archive's central directory is out of bounds."));
    }

    let damaged = || invalid("The archive's central directory is damaged.");
    let mut names = Vec::new();
    let mut entries = HashMap::new();
    let mut pos = cd_offset as usize;
    for _ in 0..count {
        if pos + 46 > eocd || u32_at(buf, pos) != CENTRAL_SIGNATURE {
            return Err(damaged());
        }
        let flags = u16_at(buf, pos + 8);
        let name_end = pos + 46 + usize::from(u16_at(buf, pos + 28));
        if name_end > eocd {
            return Err(damaged());
        }
        let raw_name = &buf[pos + 46..name_end];
        let name = if flags & 0x800 != 0 {
            String::from_utf8_lossy(raw_name).into_owned()
        } else {
            raw_name.iter().map(|&b| char::from(b)).collect()
        };
        // The first entry of a name wins; a later duplicate cannot replace what was already listed.
        if is_safe_name(&name) && !entries.contains_key(&name) {
            entries.insert(
                name.clone(),
                Entry {
                    method: u16_at(buf, pos + 10),
                    encrypted: flags & 1 == 1,
                    compressed_size: u32_at(buf, pos + 20) as usize,
                    uncompressed_size: u32_at(buf, pos + 24) as usize,
                    local_offset: u32_at(buf, pos + 42) as usize,
                },
            );
            names.push(name);
        }
        pos = name_end + usize::from(u16_at(buf, pos + 30)) + usize::from(u16_at(buf, pos + 32));
    }
    Ok(ZipArchive {
        buf,
        limits,
        names,
        entries,
        inflated_total: 0,
    })
}

impl ZipArchive<'_> {
    /// The entry's bytes, or `None` when there is no usable entry of that name. Errors past a limit.
    pub fn read(&mut self, name: &str) -> Result<Option<Vec<u8>>, ZipError> {
        let Some(entry) = self.entries.get(name) else {
            return Ok(None);
        };
        if entry.encrypted || (entry.method != 0 && entry.method != 8) {
            return Ok(None);
        }
        let limits = self.limits;
        let budget = limits
            .max_entry_bytes
            .min(limits.max_total_bytes.saturating_sub(self.inflated_total));
        if entry.uncompressed_size > budget {
            return Err(too_large(name, limits));
        }
        let buf = self.buf;
        let local = entry.local_offset;
        if local + 30 > buf.len() || u32_at(buf, local) != LOCAL_SIGNATURE {
            return Err(invalid(format!("The archive entry {name} is damaged.")));
        }
        let start = local
            + 30
            + usize::from(u16_at(buf, local + 26))
            + usize::from(u16_at(buf, local + 28));
        let end = start + entry.compressed_size;
        if end > buf.len() {
            return Err(invalid(format!(
                "The archive entry {name} is out of bounds."
            )));
        }
        let raw = &buf[start..end];
        let data = if entry.method == 0 {
            if raw.len() > budget {
                return Err(too_large(name, limits));
            }
            raw.to_vec()
        } else {
            inflate_capped(raw, budget).map_err(|over| {
                if over {
                    too_large(name, limits)
                } else {
                    invalid(format!(
                        "The archive entry {name} could not be decompressed."
                    ))
                }
            })?
        };
        self.inflated_total += data.len();
        Ok(Some(data))
    }
}

/// Raw deflate, stopped as soon as the output passes `budget`. `Err(true)`: over budget; `Err(false)`: corrupt data.
fn inflate_capped(raw: &[u8], budget: usize) -> Result<Vec<u8>, bool> {
    let mut inflater = Decompress::new(false);
    let mut out = Vec::with_capacity(
        budget
            .min(raw.len().saturating_mul(4))
            .saturating_add(1)
            .min(budget + 1),
    );
    loop {
        if out.len() == out.capacity() {
            out.reserve((out.len() + 1).min(budget + 1 - out.len()).max(1));
        }
        let (before_in, before_out) = (inflater.total_in(), inflater.total_out());
        let input = &raw[usize::try_from(before_in)
            .unwrap_or(raw.len())
            .min(raw.len())..];
        let status = inflater
            .decompress_vec(input, &mut out, FlushDecompress::Finish)
            .map_err(|_| false)?;
        if out.len() > budget {
            return Err(true);
        }
        if status == Status::StreamEnd {
            return Ok(out);
        }
        let stalled = inflater.total_in() == before_in && inflater.total_out() == before_out;
        // No progress with room left to write: the stream ended before its end marker.
        if stalled && out.len() < out.capacity() {
            return Err(false);
        }
    }
}

fn too_large(name: &str, limits: ZipLimits) -> ZipError {
    ZipError::new(
        ZipErrorReason::TooLarge,
        format!(
            "The archive entry {name} decompresses to more than allowed ({} bytes per entry, {} bytes in all); it may be a zip bomb.",
            limits.max_entry_bytes, limits.max_total_bytes
        ),
    )
}
