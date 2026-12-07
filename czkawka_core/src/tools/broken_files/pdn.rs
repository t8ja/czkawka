//! Pure-Rust Paint.NET (`.pdn`) integrity verifier and structural/chunk repair engine.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufWriter, Read, Write};
use std::path::Path;

use flate2::Compression;
use flate2::read::GzDecoder as ReadGzDecoder;
use flate2::write::{DeflateDecoder as WriteDeflateDecoder, GzDecoder as WriteGzDecoder, GzEncoder};

const PDN_MAGIC: &[u8; 4] = b"PDN3";
const GZIP_MAGIC: &[u8; 3] = b"\x1f\x8b\x08";
const NRBF_HEADER_SHORT: &[u8] = b"\x00\x01\x00\x00\x00\xff\xff\xff\xff";
const MAX_XML_LEN: usize = 16 * 1024 * 1024;
const MAX_PDN_PIXELS: u64 = 256_000_000;
const DEFAULT_CHUNK_SIZE: u32 = 65_536;

struct ParsedXmlHeader {
    magic_intact: bool,
    header_len_intact: bool,
    width: u32,
    height: u32,
    expected_layers: usize,
    xml_bytes: Vec<u8>,
    body_offset: usize,
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn read_u32_be(buf: &[u8], offset: usize) -> Option<u32> {
    let slice = buf.get(offset..offset.checked_add(4)?)?;
    let arr: [u8; 4] = slice.try_into().ok()?;
    Some(u32::from_be_bytes(arr))
}

fn extract_xml_u32_attr(xml: &[u8], attr: &str) -> Option<u32> {
    let text = String::from_utf8_lossy(xml);
    let head = match text.find('>') {
        Some(idx) => text.get(..=idx).unwrap_or(text.as_ref()),
        None => text.as_ref(),
    };
    find_attr_digits(head, attr).or_else(|| find_attr_digits(&text, attr))
}

fn find_attr_digits(haystack: &str, attr: &str) -> Option<u32> {
    let bytes = haystack.as_bytes();
    let needle = attr.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = find_subslice(bytes.get(start..)?, needle) {
        let idx = start + rel;
        let prev_ok = idx == 0 || !bytes.get(idx - 1).is_some_and(u8::is_ascii_alphanumeric);
        let mut cur = idx + needle.len();
        if prev_ok {
            while bytes.get(cur).is_some_and(u8::is_ascii_whitespace) {
                cur += 1;
            }
            if bytes.get(cur) == Some(&b'=') {
                cur += 1;
                while bytes.get(cur).is_some_and(u8::is_ascii_whitespace) {
                    cur += 1;
                }
                if let Some(&quote @ (b'"' | b'\'')) = bytes.get(cur) {
                    cur += 1;
                    let val_start = cur;
                    while let Some(&ch) = bytes.get(cur) {
                        if ch == quote {
                            break;
                        }
                        cur += 1;
                    }
                    if let Some(val_bytes) = bytes.get(val_start..cur)
                        && let Ok(s) = std::str::from_utf8(val_bytes)
                        && let Ok(v) = s.trim().parse::<u32>()
                    {
                        return Some(v);
                    }
                }
            }
        }
        start = idx + 1;
    }
    None
}

fn parse_or_carve_pdn_xml(buf: &[u8]) -> Result<ParsedXmlHeader, String> {
    if buf.len() < 16 {
        return Err("PDN file too short (< 16 bytes)".to_string());
    }
    let magic_intact = buf.get(..4) == Some(PDN_MAGIC.as_slice());
    let declared_len = match (buf.get(4), buf.get(5), buf.get(6)) {
        (Some(&b0), Some(&b1), Some(&b2)) => (b0 as usize) | ((b1 as usize) << 8) | ((b2 as usize) << 16),
        _ => 0,
    };

    let xml_start = if magic_intact {
        7
    } else {
        let limit = buf.len().min(1024 * 1024);
        find_subslice(buf.get(..limit).unwrap_or(buf), b"<pdnImage").ok_or_else(|| "Missing PDN3 magic and <pdnImage> header".to_string())?
    };

    let end_tag = b"</pdnImage>";
    let end_limit = buf.len().min(MAX_XML_LEN);
    let actual_end = buf
        .get(xml_start..end_limit)
        .and_then(|slice| find_subslice(slice, end_tag))
        .map(|rel| xml_start + rel + end_tag.len());

    let (xml_bytes, body_offset, header_len_intact) = if let Some(end_off) = actual_end {
        let actual_len = end_off - xml_start;
        let len_ok = xml_start == 7 && declared_len == actual_len;
        let xml = buf.get(xml_start..end_off).unwrap_or_default().to_vec();
        (xml, end_off, len_ok)
    } else if declared_len > 0 && declared_len <= MAX_XML_LEN && 7 + declared_len <= buf.len() {
        let xml = buf.get(7..7 + declared_len).unwrap_or_default().to_vec();
        (xml, 7 + declared_len, false)
    } else {
        return Err("Missing or truncated </pdnImage> XML header".to_string());
    };

    let width = extract_xml_u32_attr(&xml_bytes, "width").unwrap_or(0);
    let height = extract_xml_u32_attr(&xml_bytes, "height").unwrap_or(0);
    let expected_layers = extract_xml_u32_attr(&xml_bytes, "layers").unwrap_or(0) as usize;

    if width == 0 || height == 0 {
        return Err("PDN XML header missing valid width/height".to_string());
    }
    if u64::from(width) * u64::from(height) > MAX_PDN_PIXELS {
        return Err(format!("PDN dimensions {width}x{height} exceed safety limit"));
    }

    Ok(ParsedXmlHeader {
        magic_intact,
        header_len_intact,
        width,
        height,
        expected_layers,
        xml_bytes,
        body_offset,
    })
}

fn is_valid_memblock_header(buf: &[u8], pos: usize, total_layer_bytes: usize) -> Option<(u8, u32)> {
    let fmt_ver = *buf.get(pos)?;
    if fmt_ver != 0 && fmt_ver != 1 {
        return None;
    }
    let chunk_size = read_u32_be(buf, pos + 1)?;
    if !(1024..=32 * 1024 * 1024).contains(&chunk_size) {
        return None;
    }
    if fmt_ver == 0 {
        if buf.get(pos + 13..pos + 16) != Some(GZIP_MAGIC.as_slice()) {
            return None;
        }
        let chunk_num = read_u32_be(buf, pos + 5)?;
        let comp_size = read_u32_be(buf, pos + 9)? as usize;
        let num_chunks = total_layer_bytes.div_ceil(chunk_size as usize).max(1) as u32;
        let max_comp = (chunk_size as usize * 2).max(16 * 1024 * 1024);
        if chunk_num < num_chunks && (10..=max_comp).contains(&comp_size) {
            return Some((fmt_ver, chunk_size));
        }
        return None;
    }
    if pos > 0 && buf.get(pos - 1) == Some(&0x0B) && matches!(chunk_size, 65_536 | 131_072 | 262_144 | 524_288 | 1_048_576) {
        return Some((fmt_ver, chunk_size));
    }
    None
}

fn find_first_memblock(buf: &[u8], start: usize, total_layer_bytes: usize) -> Option<usize> {
    if is_valid_memblock_header(buf, start, total_layer_bytes).is_some() {
        return Some(start);
    }
    let mut pos = start;
    while let Some(slice) = buf.get(pos..) {
        let Some(rel) = find_subslice(slice, GZIP_MAGIC) else {
            break;
        };
        let gz_pos = pos + rel;
        if gz_pos >= 13 {
            let cand = gz_pos - 13;
            if cand >= start && is_valid_memblock_header(buf, cand, total_layer_bytes).is_some() {
                return Some(cand);
            }
        }
        pos = gz_pos + 1;
    }
    None
}

/// Strictly verify a Paint.NET (`.pdn`) file: magic, 24-bit XML length, XML header,
/// NRBF stream header, and full GZip decompression/CRC verification of all pixel chunks.
pub fn verify_pdn_file(path: &Path) -> Result<(), String> {
    let raw = fs::read(path).map_err(|e| format!("Failed to read \"{}\": {e}", path.to_string_lossy()))?;
    let hdr = parse_or_carve_pdn_xml(&raw)?;
    if !hdr.magic_intact {
        return Err("Corrupted PDN3 magic header".to_string());
    }
    if !hdr.header_len_intact {
        return Err("Corrupted PDN 24-bit XML header length prefix".to_string());
    }

    let body_slice = raw.get(hdr.body_offset..).ok_or_else(|| "Missing PDN body after XML header".to_string())?;
    let inflated_owner: Vec<u8>;
    let body: &[u8] = if body_slice.get(..2) == Some(&[0x1F, 0x8B]) {
        let mut dec = ReadGzDecoder::new(body_slice);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).map_err(|e| format!("Corrupted full-body GZip stream in PDN: {e}"))?;
        inflated_owner = out;
        &inflated_owner
    } else {
        body_slice
    };

    let nrbf_window = body.get(..body.len().min(64)).unwrap_or(body);
    let nrbf_start = find_subslice(nrbf_window, NRBF_HEADER_SHORT).ok_or_else(|| "Missing MS-NRBF SerializedStreamHeader in PDN".to_string())?;

    let total_layer_bytes = (hdr.width as usize)
        .checked_mul(hdr.height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| "PDN layer byte size overflow".to_string())?;

    let expected_layers = hdr.expected_layers.max(1);
    let Some(mut cur) = find_first_memblock(body, nrbf_start, total_layer_bytes) else {
        return Err("No valid deferred pixel MemoryBlock found in PDN".to_string());
    };

    let mut scratch = Vec::new();
    for layer_idx in 0..expected_layers {
        let Some((fmt_ver, chunk_size)) = is_valid_memblock_header(body, cur, total_layer_bytes) else {
            return Err(format!("Missing or corrupted MemoryBlock header for layer {layer_idx} at offset 0x{cur:X}"));
        };
        cur += 5;
        let cs = chunk_size as usize;
        let num_chunks = total_layer_bytes.div_ceil(cs).max(1);

        if fmt_ver == 1 {
            let end = cur.checked_add(total_layer_bytes).ok_or_else(|| "PDN raw layer overflow".to_string())?;
            if end > body.len() {
                return Err(format!("Truncated uncompressed pixel data for layer {layer_idx}"));
            }
            cur = end;
            continue;
        }

        let mut seen = vec![false; num_chunks];
        for _ in 0..num_chunks {
            let chunk_num = read_u32_be(body, cur).ok_or_else(|| format!("Truncated chunk header in layer {layer_idx}"))? as usize;
            let comp_size = read_u32_be(body, cur + 4).ok_or_else(|| format!("Truncated chunk size in layer {layer_idx}"))? as usize;
            let gz_start = cur + 8;
            let gz_end = gz_start
                .checked_add(comp_size)
                .filter(|&e| e <= body.len())
                .ok_or_else(|| format!("Truncated GZip pixel chunk {chunk_num} in layer {layer_idx}"))?;

            if chunk_num >= num_chunks {
                return Err(format!("Out-of-range chunk index {chunk_num} in layer {layer_idx}"));
            }
            let expected_len = if chunk_num + 1 == num_chunks { total_layer_bytes - chunk_num * cs } else { cs };

            let gz_slice = body.get(gz_start..gz_end).ok_or_else(|| "Chunk slice out of bounds".to_string())?;
            scratch.clear();
            let mut dec = ReadGzDecoder::new(gz_slice);
            dec.read_to_end(&mut scratch)
                .map_err(|e| format!("Corrupted GZip pixel chunk {chunk_num} in layer {layer_idx}: {e}"))?;
            if scratch.len() != expected_len {
                return Err(format!(
                    "Decompressed chunk {chunk_num} in layer {layer_idx} has {} bytes (expected {expected_len})",
                    scratch.len()
                ));
            }
            if let Some(slot) = seen.get_mut(chunk_num) {
                *slot = true;
            }
            cur = gz_end;
        }

        if seen.iter().any(|&ok| !ok) {
            return Err(format!("Missing pixel chunks in layer {layer_idx}"));
        }
    }

    Ok(())
}

fn salvage_gzip_chunk(raw_slice: &[u8], expected_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(expected_len);
    {
        let mut dec = WriteGzDecoder::new(&mut out);
        for step in raw_slice.chunks(2048) {
            if dec.write_all(step).is_err() {
                break;
            }
            if dec.get_ref().len() >= expected_len {
                break;
            }
        }
        let _ = dec.flush();
    }
    if out.is_empty()
        && let Some(raw_deflate) = raw_slice.get(10..)
    {
        let mut dec = WriteDeflateDecoder::new(&mut out);
        for step in raw_deflate.chunks(2048) {
            if dec.write_all(step).is_err() {
                break;
            }
            if dec.get_ref().len() >= expected_len {
                break;
            }
        }
        let _ = dec.flush();
    }
    out.truncate(expected_len);
    if out.len() < expected_len {
        out.resize(expected_len, 0);
    }
    out
}

/// Repair a corrupted Paint.NET (`.pdn`) file into `dst` (fixing broken `PDN3`/XML length prefixes
/// and salvaging/re-encoding truncated or CRC-damaged GZip pixel strips), then verify `dst`.
pub fn repair_pdn_file(src: &Path, dst: &Path) -> Result<String, String> {
    let raw = fs::read(src).map_err(|e| format!("Failed to read \"{}\": {e}", src.to_string_lossy()))?;
    let hdr = parse_or_carve_pdn_xml(&raw)?;

    let body_slice = raw.get(hdr.body_offset..).ok_or_else(|| "Missing PDN body after XML header".to_string())?;
    let is_full_gz = body_slice.get(..2) == Some(&[0x1F, 0x8B]);
    let inflated_owner: Vec<u8>;
    let body: &[u8] = if is_full_gz {
        let mut out = Vec::new();
        {
            let mut dec = WriteGzDecoder::new(&mut out);
            for chunk in body_slice.chunks(65_536) {
                if dec.write_all(chunk).is_err() {
                    break;
                }
            }
            let _ = dec.flush();
        }
        inflated_owner = out;
        &inflated_owner
    } else {
        body_slice
    };

    let nrbf_window = body.get(..body.len().min(64)).unwrap_or(body);
    let nrbf_start = find_subslice(nrbf_window, NRBF_HEADER_SHORT).ok_or_else(|| "Cannot locate MS-NRBF header in PDN body".to_string())?;

    let total_layer_bytes = (hdr.width as usize)
        .checked_mul(hdr.height as usize)
        .and_then(|p| p.checked_mul(4))
        .ok_or_else(|| "PDN layer byte size overflow".to_string())?;
    let expected_layers = hdr.expected_layers.max(1);

    let first_mb = find_first_memblock(body, nrbf_start, total_layer_bytes).ok_or_else(|| "No salvageable pixel MemoryBlocks found in PDN".to_string())?;
    let nrbf_prefix_and_graph = body.get(..first_mb).ok_or_else(|| "Invalid NRBF slice bounds".to_string())?;

    let mut cur = first_mb;
    let mut rebuilt_deferred: Vec<u8> = Vec::new();
    let mut salvaged_chunks: usize = 0;

    for _layer_idx in 0..expected_layers {
        let (fmt_ver, chunk_size) = match is_valid_memblock_header(body, cur, total_layer_bytes) {
            Some(v) => {
                cur += 5;
                v
            }
            None => match find_first_memblock(body, cur, total_layer_bytes) {
                Some(next) => {
                    let v = is_valid_memblock_header(body, next, total_layer_bytes).unwrap_or((0, DEFAULT_CHUNK_SIZE));
                    cur = next + 5;
                    v
                }
                None => (0, DEFAULT_CHUNK_SIZE),
            },
        };

        let cs = chunk_size as usize;
        let num_chunks = total_layer_bytes.div_ceil(cs).max(1);
        let mut chunks_data: BTreeMap<usize, Vec<u8>> = BTreeMap::new();

        if fmt_ver == 1 {
            for c_idx in 0..num_chunks {
                let exp_len = if c_idx + 1 == num_chunks { total_layer_bytes - c_idx * cs } else { cs };
                let avail = body.len().saturating_sub(cur).min(exp_len);
                let mut raw_chunk = body.get(cur..cur + avail).unwrap_or_default().to_vec();
                if raw_chunk.len() < exp_len {
                    raw_chunk.resize(exp_len, 0);
                    salvaged_chunks += 1;
                }
                chunks_data.insert(c_idx, raw_chunk);
                cur += avail;
            }
        } else {
            let mut read_count = 0usize;
            while read_count < num_chunks && cur + 11 <= body.len() {
                if read_count > 0 && is_valid_memblock_header(body, cur, total_layer_bytes).is_some() {
                    break;
                }
                let Some(chunk_num) = read_u32_be(body, cur).map(|v| v as usize) else {
                    break;
                };
                let Some(comp_size) = read_u32_be(body, cur + 4).map(|v| v as usize) else {
                    break;
                };
                let gz_pos = cur + 8;
                if chunk_num < num_chunks && body.get(gz_pos..gz_pos + 3) == Some(GZIP_MAGIC.as_slice()) {
                    let exp_len = if chunk_num + 1 == num_chunks { total_layer_bytes - chunk_num * cs } else { cs };
                    let gz_end = body.len().min(gz_pos.saturating_add(comp_size));
                    let gz_slice = body.get(gz_pos..gz_end).unwrap_or_default();
                    let mut dec = ReadGzDecoder::new(gz_slice);
                    let mut plain = Vec::with_capacity(exp_len);
                    let ok = dec.read_to_end(&mut plain).is_ok() && plain.len() == exp_len;
                    if ok {
                        chunks_data.insert(chunk_num, plain);
                    } else {
                        chunks_data.insert(chunk_num, salvage_gzip_chunk(gz_slice, exp_len));
                        salvaged_chunks += 1;
                    }
                    cur = gz_end;
                    read_count += 1;
                } else {
                    break;
                }
            }
        }

        rebuilt_deferred.push(0u8); // formatVersion = 0 (gzipped)
        rebuilt_deferred.extend_from_slice(&chunk_size.to_be_bytes());
        for c_idx in 0..num_chunks {
            let exp_len = if c_idx + 1 == num_chunks { total_layer_bytes - c_idx * cs } else { cs };
            let plain = chunks_data.remove(&c_idx).unwrap_or_else(|| {
                salvaged_chunks += 1;
                vec![0u8; exp_len]
            });
            let mut enc = GzEncoder::new(Vec::new(), Compression::default());
            enc.write_all(&plain).map_err(|e| format!("Failed to re-compress PDN chunk: {e}"))?;
            let gz = enc.finish().map_err(|e| format!("Failed to finish PDN chunk gzip: {e}"))?;
            rebuilt_deferred.extend_from_slice(&(c_idx as u32).to_be_bytes());
            rebuilt_deferred.extend_from_slice(&(gz.len() as u32).to_be_bytes());
            rebuilt_deferred.extend_from_slice(&gz);
        }
    }

    let xml_len = hdr.xml_bytes.len();
    let out_file = File::create(dst).map_err(|e| format!("Failed to create repaired PDN \"{}\": {e}", dst.to_string_lossy()))?;
    let mut writer = BufWriter::new(out_file);
    writer.write_all(PDN_MAGIC).map_err(|e| format!("Write PDN magic failed: {e}"))?;
    writer
        .write_all(&[(xml_len & 0xFF) as u8, ((xml_len >> 8) & 0xFF) as u8, ((xml_len >> 16) & 0xFF) as u8])
        .map_err(|e| format!("Write PDN xml length failed: {e}"))?;
    writer.write_all(&hdr.xml_bytes).map_err(|e| format!("Write PDN xml failed: {e}"))?;

    if is_full_gz {
        let mut enc = GzEncoder::new(&mut writer, Compression::default());
        enc.write_all(nrbf_prefix_and_graph)
            .and_then(|()| enc.write_all(&rebuilt_deferred))
            .and_then(|()| enc.finish())
            .map_err(|e| format!("Write gzipped PDN body failed: {e}"))?;
    } else {
        writer
            .write_all(nrbf_prefix_and_graph)
            .and_then(|()| writer.write_all(&rebuilt_deferred))
            .map_err(|e| format!("Write PDN body failed: {e}"))?;
    }
    writer.flush().map_err(|e| format!("Flush repaired PDN failed: {e}"))?;
    drop(writer);

    verify_pdn_file(dst).map_err(|e| format!("Repaired PDN failed post-repair verification: {e}"))?;
    Ok(format!("repaired PDN natively ({salvaged_chunks} chunk(s) salvaged)"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_valid_pdn(width: u32, height: u32) -> Vec<u8> {
        let xml = format!(r#"<pdnImage width="{width}" height="{height}" layers="1"><custom/></pdnImage>"#).into_bytes();
        let mut out = Vec::new();
        out.extend_from_slice(PDN_MAGIC);
        let len = xml.len();
        out.extend_from_slice(&[(len & 0xFF) as u8, ((len >> 8) & 0xFF) as u8, ((len >> 16) & 0xFF) as u8]);
        out.extend_from_slice(&xml);
        // Body prefix + minimal NRBF header + MessageEnd
        out.extend_from_slice(&[0x00, 0x01]);
        out.extend_from_slice(NRBF_HEADER_SHORT);
        out.extend_from_slice(&[0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0B]);

        let raw_pixels = vec![0x7Fu8; (width * height * 4) as usize];
        let mut enc = GzEncoder::new(Vec::new(), Compression::default());
        enc.write_all(&raw_pixels).unwrap();
        let gz = enc.finish().unwrap();

        out.push(0u8);
        out.extend_from_slice(&DEFAULT_CHUNK_SIZE.to_be_bytes());
        out.extend_from_slice(&0u32.to_be_bytes());
        out.extend_from_slice(&(gz.len() as u32).to_be_bytes());
        out.extend_from_slice(&gz);
        out
    }

    #[test]
    fn test_pdn_verify_and_repair_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.pdn");
        let bad = dir.path().join("bad.pdn");
        let fixed = dir.path().join("fixed.pdn");

        let valid_bytes = build_minimal_valid_pdn(16, 16);
        fs::write(&good, &valid_bytes).unwrap();
        assert_eq!(verify_pdn_file(&good), Ok(()));

        // Corrupt XML length prefix and truncate trailing 6 bytes of the GZip pixel chunk.
        let mut corrupted = valid_bytes;
        corrupted[4] = corrupted[4].wrapping_add(42);
        corrupted.truncate(corrupted.len() - 6);
        fs::write(&bad, &corrupted).unwrap();
        assert!(verify_pdn_file(&bad).is_err());

        let summary = repair_pdn_file(&bad, &fixed).unwrap();
        assert!(summary.contains("repaired PDN"));
        assert_eq!(verify_pdn_file(&fixed), Ok(()));
    }
}
