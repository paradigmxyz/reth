//! Shared framing for immutable lookup structures: magic/version, body, CRC32C.
use crate::{Error, Result, crc32c};

pub(crate) fn finish(out: &mut Vec<u8>) {
    out.extend_from_slice(&crc32c(out).to_le_bytes());
}

pub(crate) fn open<'a>(bytes: &'a [u8], magic: &[u8; 4]) -> Result<&'a [u8]> {
    let (body, trailer) = bytes
        .split_last_chunk::<4>()
        .ok_or(Error::Corrupt("missing CRC"))?;
    let data = body
        .strip_prefix(magic)
        .ok_or(Error::Corrupt("bad magic or version"))?;
    let expected = u32::from_le_bytes(*trailer);
    let actual = crc32c(body);
    if actual != expected {
        return Err(Error::ChecksumMismatch { expected, actual });
    }
    Ok(data)
}

pub(crate) fn take<const N: usize>(data: &mut &[u8]) -> Result<[u8; N]> {
    let (head, rest) = data
        .split_first_chunk()
        .ok_or(Error::Corrupt("truncated field"))?;
    *data = rest;
    Ok(*head)
}
