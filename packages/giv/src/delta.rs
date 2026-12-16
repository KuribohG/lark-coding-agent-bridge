//! Fast pure-Rust binary delta compression (Git pack-delta wire format).
//!
//! Used by `ObjectStore` (`FLAG_DELTA`) during compaction and same-path updates to store
//! multi-version blobs and trees at a fraction of raw/zlib size with zero external crates.
//!
//! Wire format:
//!   varint(base_len) || varint(target_len) || instruction*
//!   - COPY instruction (`opcode & 0x80 != 0`):
//!       bits 0..=3 select little-endian base offset bytes (`off0..off3`)
//!       bits 4..=6 select little-endian copy length bytes (`len0..len2`, 0 => 0x10000)
//!   - INSERT instruction (`1..=127`):
//!       followed by `opcode` literal bytes to append to output.

use std::io;

const CHUNK_LEN: usize = 16;
const MIN_COPY_LEN: usize = 12;
const MAX_COPY_LEN: usize = 0x10000;
const MAX_DELTA_INPUT_BYTES: usize = 32 << 20;
const MAX_INDEX_ANCHORS: usize = 65_536;

fn encode_varint(mut n: usize, out: &mut Vec<u8>) {
    loop {
        let mut b = (n & 0x7f) as u8;
        n >>= 7;
        if n != 0 {
            b |= 0x80;
        }
        out.push(b);
        if n == 0 {
            break;
        }
    }
}

fn decode_varint(data: &[u8], pos: &mut usize) -> io::Result<usize> {
    let mut val = 0usize;
    let mut shift = 0u32;
    loop {
        if *pos >= data.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "truncated varint in delta header",
            ));
        }
        let b = data[*pos];
        *pos += 1;
        if shift >= usize::BITS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "varint overflow in delta header",
            ));
        }
        val |= ((b & 0x7f) as usize) << shift;
        if b & 0x80 == 0 {
            return Ok(val);
        }
        shift += 7;
    }
}

#[inline]
fn hash_chunk(chunk: &[u8]) -> usize {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    // Hash all 16 bytes using two unaligned u64 reads.
    let lo = u64::from_le_bytes(chunk[0..8].try_into().unwrap());
    let hi = u64::from_le_bytes(chunk[8..16].try_into().unwrap());
    h ^= lo;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    h ^= hi;
    h = h.wrapping_mul(0x0000_0100_0000_01b3);
    ((h >> 32) ^ h) as usize
}

fn emit_copy(mut off: usize, mut len: usize, out: &mut Vec<u8>) {
    while len > 0 {
        let chunk = len.min(MAX_COPY_LEN);
        let mut op = 0x80u8;
        let op_pos = out.len();
        out.push(0);
        if off & 0x0000_00ff != 0 {
            op |= 0x01;
            out.push((off & 0xff) as u8);
        }
        if off & 0x0000_ff00 != 0 {
            op |= 0x02;
            out.push(((off >> 8) & 0xff) as u8);
        }
        if off & 0x00ff_0000 != 0 {
            op |= 0x04;
            out.push(((off >> 16) & 0xff) as u8);
        }
        if off & 0xff00_0000 != 0 {
            op |= 0x08;
            out.push(((off >> 24) & 0xff) as u8);
        }
        let enc_len = if chunk == MAX_COPY_LEN { 0 } else { chunk };
        if enc_len & 0x0000_ff != 0 {
            op |= 0x10;
            out.push((enc_len & 0xff) as u8);
        }
        if enc_len & 0x00ff_00 != 0 {
            op |= 0x20;
            out.push(((enc_len >> 8) & 0xff) as u8);
        }
        if enc_len & 0xff00_00 != 0 {
            op |= 0x40;
            out.push(((enc_len >> 16) & 0xff) as u8);
        }
        out[op_pos] = op;
        off += chunk;
        len -= chunk;
    }
}

fn emit_insert(mut bytes: &[u8], out: &mut Vec<u8>) {
    while !bytes.is_empty() {
        let n = bytes.len().min(127);
        out.push(n as u8);
        out.extend_from_slice(&bytes[..n]);
        bytes = &bytes[n..];
    }
}

/// Encodes `target` as a binary delta relative to `base`.
///
/// Returns `None` if inputs are unsuitable or the resulting delta is not meaningfully smaller
/// than `target` (below 80% of target size and saving at least 32 bytes).
pub fn encode_delta(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if base.len() < CHUNK_LEN
        || target.len() < 64
        || base.len() > MAX_DELTA_INPUT_BYTES
        || target.len() > MAX_DELTA_INPUT_BYTES
    {
        return None;
    }
    let max_out = target.len().saturating_mul(4) / 5;
    if max_out + 32 > target.len() {
        return None;
    }
    let max_out = max_out.min(target.len().saturating_sub(32));

    // Adaptive stride keeps hash table construction strictly bounded O(min(base_len, 65536)).
    let stride = ((base.len() / MAX_INDEX_ANCHORS).max(CHUNK_LEN)).min(256);
    let anchor_count = (base.len() - CHUNK_LEN) / stride + 1;
    let table_cap = (anchor_count * 2).next_power_of_two().clamp(64, 1 << 17);
    let mask = table_cap - 1;
    // 2-way set-associative table (stores up to 2 recent offsets per bucket) to avoid chain overhead.
    let mut table = vec![[u32::MAX; 2]; table_cap];

    let mut pos = 0usize;
    while pos + CHUNK_LEN <= base.len() {
        let idx = hash_chunk(&base[pos..pos + CHUNK_LEN]) & mask;
        let slot = &mut table[idx];
        slot[1] = slot[0];
        slot[0] = pos as u32;
        pos += stride;
    }

    let mut out = Vec::with_capacity(max_out.min(4096));
    encode_varint(base.len(), &mut out);
    encode_varint(target.len(), &mut out);

    let mut tpos = 0usize;
    let mut lit_start = 0usize;

    while tpos + CHUNK_LEN <= target.len() {
        let idx = hash_chunk(&target[tpos..tpos + CHUNK_LEN]) & mask;
        let candidates = table[idx];
        let mut best_off = 0usize;
        let mut best_len = 0usize;
        let mut best_back = 0usize;

        for &cand in &candidates {
            if cand == u32::MAX {
                continue;
            }
            let boff = cand as usize;
            if base[boff..boff + CHUNK_LEN] != target[tpos..tpos + CHUNK_LEN] {
                continue;
            }
            // Extend backward into pending literals so stride misalignment still yields full matches.
            let max_back = boff.min(tpos - lit_start);
            let mut back = 0usize;
            while back < max_back && base[boff - 1 - back] == target[tpos - 1 - back] {
                back += 1;
            }
            // Extend forward in 8-byte words then bytes.
            let mut fwd = CHUNK_LEN;
            let max_fwd = (base.len() - boff).min(target.len() - tpos);
            while fwd + 8 <= max_fwd
                && base[boff + fwd..boff + fwd + 8] == target[tpos + fwd..tpos + fwd + 8]
            {
                fwd += 8;
            }
            while fwd < max_fwd && base[boff + fwd] == target[tpos + fwd] {
                fwd += 1;
            }
            let total = back + fwd;
            if total > best_len {
                best_len = total;
                best_off = boff - back;
                best_back = back;
            }
        }

        if best_len >= MIN_COPY_LEN {
            let match_start = tpos - best_back;
            if match_start > lit_start {
                emit_insert(&target[lit_start..match_start], &mut out);
            }
            emit_copy(best_off, best_len, &mut out);
            tpos = match_start + best_len;
            lit_start = tpos;
            if out.len() > max_out {
                return None;
            }
        } else {
            tpos += 1;
            if out.len() + (tpos - lit_start) > max_out {
                return None;
            }
        }
    }

    if lit_start < target.len() {
        emit_insert(&target[lit_start..], &mut out);
    }
    if out.len() > max_out {
        return None;
    }
    Some(out)
}

/// Large blobs use aligned COPYs so readers can fetch the same window of
/// the base exactly once, even through a chain of small overwrites.
pub(crate) const MAX_BLOCK_BLOB: usize = 256 << 20;
pub(crate) const MAX_BLOCK_DELTA: usize = 1 << 20;

pub(crate) fn encode_blocks(base: &[u8], target: &[u8]) -> Option<Vec<u8>> {
    if base.len().max(target.len()) > MAX_BLOCK_BLOB {
        return None;
    }
    let mut out = Vec::new();
    encode_varint(base.len(), &mut out);
    encode_varint(target.len(), &mut out);
    let budget = MAX_BLOCK_DELTA.min(target.len() / 8);
    for (i, block) in target.chunks(MAX_COPY_LEN).enumerate() {
        let start = i * MAX_COPY_LEN;
        let old = base.get(start..).unwrap_or_default();
        let common = old.len().min(block.len());
        if old[..common] == block[..common] {
            emit_copy(start, common, &mut out);
            emit_insert(&block[common..], &mut out);
        } else {
            let left = old.iter().zip(block).take_while(|(a, b)| a == b).count();
            let right = old[left..common]
                .iter()
                .rev()
                .zip(block[left..common].iter().rev())
                .take_while(|(a, b)| a == b)
                .count();
            emit_copy(start, left, &mut out);
            emit_insert(&block[left..common - right], &mut out);
            emit_copy(start + common - right, right, &mut out);
            emit_insert(&block[common..], &mut out);
        }
        if out.len() > budget {
            return None;
        }
    }
    Some(out)
}

/// Applies a binary delta produced by either encoder.
pub fn apply_delta(base: &[u8], delta: &[u8]) -> io::Result<Vec<u8>> {
    apply_window(base, base.len(), delta, 0, usize::MAX)
}

/// Validate the complete instruction stream, emitting only the requested
/// window. The supplied base slice begins at the same logical offset.
pub(crate) fn apply_window(
    base: &[u8],
    full_len: usize,
    delta: &[u8],
    start: usize,
    size: usize,
) -> io::Result<Vec<u8>> {
    let mut pos = 0usize;
    let base_len = decode_varint(delta, &mut pos)?;
    let target_len = decode_varint(delta, &mut pos)?;
    if base_len != full_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("delta base size mismatch: expected {base_len}, got {}", full_len),
        ));
    }
    if target_len > MAX_BLOCK_BLOB {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("delta target size {target_len} exceeds safety limit"),
        ));
    }
    let stop = start.saturating_add(size).min(target_len);
    let mut out = Vec::with_capacity(stop.saturating_sub(start));
    let mut cursor = 0usize;
    while pos < delta.len() {
        let op = delta[pos];
        pos += 1;
        if op & 0x80 != 0 {
            let mut off = 0usize;
            let mut len = 0usize;
            if op & 0x01 != 0 {
                off |= *delta.get(pos).ok_or_else(truncated)? as usize;
                pos += 1;
            }
            if op & 0x02 != 0 {
                off |= (*delta.get(pos).ok_or_else(truncated)? as usize) << 8;
                pos += 1;
            }
            if op & 0x04 != 0 {
                off |= (*delta.get(pos).ok_or_else(truncated)? as usize) << 16;
                pos += 1;
            }
            if op & 0x08 != 0 {
                off |= (*delta.get(pos).ok_or_else(truncated)? as usize) << 24;
                pos += 1;
            }
            if op & 0x10 != 0 {
                len |= *delta.get(pos).ok_or_else(truncated)? as usize;
                pos += 1;
            }
            if op & 0x20 != 0 {
                len |= (*delta.get(pos).ok_or_else(truncated)? as usize) << 8;
                pos += 1;
            }
            if op & 0x40 != 0 {
                len |= (*delta.get(pos).ok_or_else(truncated)? as usize) << 16;
                pos += 1;
            }
            if len == 0 {
                len = MAX_COPY_LEN;
            }
            let end = off.checked_add(len).ok_or_else(out_of_bounds)?;
            if end > base_len || cursor.saturating_add(len) > target_len {
                return Err(out_of_bounds());
            }
            let left = cursor.max(start);
            let right = (cursor + len).min(stop);
            if left < right {
                let from = (off + (left - cursor)).checked_sub(start).ok_or_else(out_of_bounds)?;
                out.extend_from_slice(base.get(from..from + (right - left)).ok_or_else(out_of_bounds)?);
            }
            cursor += len;
        } else if op != 0 {
            let len = op as usize;
            let end = pos.checked_add(len).ok_or_else(truncated)?;
            if end > delta.len() || cursor.saturating_add(len) > target_len {
                return Err(out_of_bounds());
            }
            let left = cursor.max(start);
            let right = (cursor + len).min(stop);
            if left < right {
                out.extend_from_slice(&delta[pos + (left - cursor)..pos + (right - cursor)]);
            }
            cursor += len;
            pos = end;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid zero opcode in delta stream",
            ));
        }
    }
    if cursor != target_len {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("delta output size mismatch: expected {target_len}, got {}", cursor),
        ));
    }
    Ok(out)
}

fn truncated() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "truncated delta instruction")
}

fn out_of_bounds() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "delta copy/insert out of bounds")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aligned_windows_cover_edits_growth_and_truncation() {
        let base: Vec<_> = (0..(MAX_COPY_LEN * 3 + 153)).map(|i| (i % 251) as u8).collect();
        for len in [base.len() - 1234, base.len(), base.len() + 1000] {
            let mut data = base.clone();
            data.resize(len, 71);
            data[MAX_COPY_LEN - 15..MAX_COPY_LEN + 101].fill(29);
            data[len - 17..].fill(89);
            let mut delta = encode_blocks(&base, &data).unwrap();
            assert_eq!(apply_delta(&base, &delta).unwrap(), data);
            for start in [0, MAX_COPY_LEN - 99, MAX_COPY_LEN + 23, len - 21, len, len + 15] {
                let window = &base[start.min(base.len())..(start + 201).min(base.len())];
                assert_eq!(
                    apply_window(window, base.len(), &delta, start, 201).unwrap(),
                    data[start.min(len)..(start + 201).min(len)]
                );
            }
            delta.pop();
            assert!(apply_window(&base[..10], base.len(), &delta, 0, 10).is_err());
        }
        assert!(encode_blocks(&base, &vec![0; base.len()]).is_none());
    }

    #[test]
    fn roundtrip_single_edit_in_large_file() {
        let mut base = Vec::new();
        for i in 0..8000 {
            base.extend_from_slice(format!("line {i:06}: the quick brown fox jumps over the lazy dog\n").as_bytes());
        }
        let mut target = base.clone();
        let mid = target.len() / 2;
        target.splice(mid..mid + 20, b"INSERTED_MIDDLE_EDIT_PAYLOAD_1234567890".iter().copied());
        target.extend_from_slice(b"trailing new line at eof\n");

        let delta = encode_delta(&base, &target).expect("delta should compress well");
        assert!(
            delta.len() < 512,
            "expected tiny delta for single edit in ~440 KiB file, got {} bytes",
            delta.len()
        );
        let reconstructed = apply_delta(&base, &delta).unwrap();
        assert_eq!(reconstructed, target);
    }

    #[test]
    fn handles_multi_64k_copies_and_rejects_corrupt_deltas() {
        let base: Vec<u8> = (0..200_000u32)
            .map(|i| ((i.wrapping_mul(31) ^ (i >> 5)) & 0xff) as u8)
            .collect();
        let mut target = b"PREFIX_HEADER_0123456789".to_vec();
        target.extend_from_slice(&base[17..199_500]);
        target.extend_from_slice(b"SUFFIX_FOOTER");

        let delta = encode_delta(&base, &target).expect("expected delta");
        assert_eq!(apply_delta(&base, &delta).unwrap(), target);

        // Corrupt base length / zero opcode / truncated stream must fail cleanly.
        assert!(apply_delta(&base[..10], &delta).is_err());
        let mut bad = delta.clone();
        bad.push(0);
        assert!(apply_delta(&base, &bad).is_err());
        assert!(apply_delta(&base, &delta[..delta.len() - 3]).is_err());
    }

    #[test]
    fn returns_none_for_unrelated_data() {
        let base: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(17) & 0xff) as u8).collect();
        let target: Vec<u8> = (0..4096u32).map(|i| ((i.wrapping_mul(251) + 73) & 0xff) as u8).collect();
        assert!(encode_delta(&base, &target).is_none());
    }
}
