//! Apple players refuse HEVC tagged `hev1`/`dvhe` (parameter sets in-band) but play the same stream tagged `hvc1`, or
//! `dvh1` for Dolby Vision, which also turns on their Dolby Vision processing. The library stream rewrites those four
//! bytes of the sample entry on the way out; the file on disk is never touched.

use axum::body::{Body, Bytes};
use futures::StreamExt;
use once_cell::sync::Lazy;
use std::{
    collections::HashMap,
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::Mutex,
    time::SystemTime,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Patch {
    pub offset: u64,
    pub tag: [u8; 4],
}

type Key = (u64, SystemTime);
type Entry = (Key, Vec<Patch>);

static CACHE: Lazy<Mutex<HashMap<PathBuf, Entry>>> = Lazy::new(Default::default);

/// The tag rewrites for an MP4/MOV file, cached until the file changes.
pub async fn patches(path: &Path) -> Vec<Patch> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).ok()?;
        let key = (meta.len(), meta.modified().ok()?);
        if let Some((k, p)) = CACHE.lock().unwrap().get(&path) {
            if *k == key {
                return Some(p.clone());
            }
        }
        let p = find(&mut File::open(&path).ok()?, meta.len()).unwrap_or_default();
        CACHE.lock().unwrap().insert(path, (key, p.clone()));
        Some(p)
    })
    .await
    .ok()
    .flatten()
    .unwrap_or_default()
}

/// Rewrites the patched bytes that fall inside `buf`, which holds the file's bytes from `pos` on.
pub fn patch(buf: &mut [u8], pos: u64, patches: &[Patch]) {
    let len = buf.len() as u64;
    for p in patches {
        for (k, byte) in p.tag.iter().enumerate() {
            let at = p.offset + k as u64;
            if at >= pos && at < pos + len {
                buf[(at - pos) as usize] = *byte;
            }
        }
    }
}

/// `body` carries the file's bytes from `start` on; the patched bytes are replaced wherever they pass by.
pub fn apply(body: Body, start: u64, patches: Vec<Patch>) -> Body {
    let mut pos = start;
    let stream = body.into_data_stream().map(move |chunk| {
        chunk.map(|b| {
            let len = b.len() as u64;
            let hit = patches.iter().any(|p| p.offset < pos + len && p.offset + 4 > pos);
            let out = if hit {
                let mut v = b.to_vec();
                patch(&mut v, pos, &patches);
                Bytes::from(v)
            } else {
                b
            };
            pos += len;
            out
        })
    });
    Body::from_stream(stream)
}

struct BoxHeader {
    kind: [u8; 4],
    body: u64,
    end: u64,
}

fn header(f: &mut (impl Read + Seek), at: u64, limit: u64) -> Option<BoxHeader> {
    if at + 8 > limit {
        return None;
    }
    let mut h = [0u8; 16];
    f.seek(SeekFrom::Start(at)).ok()?;
    f.read_exact(&mut h[..8]).ok()?;
    let size = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
    let kind = h[4..8].try_into().unwrap();
    let (size, len) = match size {
        0 => (limit - at, 8),
        1 => {
            f.read_exact(&mut h[8..16]).ok()?;
            (u64::from_be_bytes(h[8..16].try_into().unwrap()), 16)
        }
        n => (n, 8),
    };
    (size >= len && at + size <= limit).then_some(BoxHeader { kind, body: at + len, end: at + size })
}

fn children(f: &mut (impl Read + Seek), from: u64, to: u64) -> Vec<BoxHeader> {
    let mut out = Vec::new();
    let mut at = from;
    while let Some(b) = header(f, at, to) {
        at = b.end;
        out.push(b);
    }
    out
}

fn child(f: &mut (impl Read + Seek), parent: &BoxHeader, kind: &[u8; 4]) -> Option<BoxHeader> {
    children(f, parent.body, parent.end).into_iter().find(|b| &b.kind == kind)
}

pub fn find_in(f: &mut (impl Read + Seek), size: u64) -> Option<Vec<Patch>> {
    find(f, size)
}

fn find(f: &mut (impl Read + Seek), size: u64) -> Option<Vec<Patch>> {
    let moov = children(f, 0, size).into_iter().find(|b| &b.kind == b"moov")?;
    let mut out = Vec::new();
    for trak in children(f, moov.body, moov.end).into_iter().filter(|b| &b.kind == b"trak") {
        let Some(mdia) = child(f, &trak, b"mdia") else { continue };
        let Some(hdlr) = child(f, &mdia, b"hdlr") else { continue };
        let mut handler = [0u8; 4];
        if f.seek(SeekFrom::Start(hdlr.body + 8)).is_err() || f.read_exact(&mut handler).is_err() || &handler != b"vide" {
            continue;
        }
        let Some(stsd) = child(f, &mdia, b"minf").and_then(|m| child(f, &m, b"stbl")).and_then(|s| child(f, &s, b"stsd")) else { continue };
        for entry in children(f, stsd.body + 8, stsd.end) {
            if &entry.kind != b"hev1" && &entry.kind != b"dvhe" {
                continue;
            }
            // A visual sample entry has 78 bytes of fields before its child boxes.
            let dolby = children(f, entry.body + 78, entry.end).iter().any(|b| matches!(&b.kind, b"dvcC" | b"dvvC"));
            let tag = if dolby || &entry.kind == b"dvhe" { *b"dvh1" } else { *b"hvc1" };
            out.push(Patch { offset: entry.body - 4, tag });
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn fbox(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut v = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        v.extend_from_slice(kind);
        v.extend_from_slice(body);
        v
    }

    fn file(entry: &[u8; 4], extra: &[u8]) -> Vec<u8> {
        let mut sample = vec![0u8; 78];
        sample.extend(fbox(b"hvcC", &[1, 2, 3]));
        sample.extend_from_slice(extra);
        let mut stsd = vec![0, 0, 0, 0, 0, 0, 0, 1];
        stsd.extend(fbox(entry, &sample));
        let stbl = fbox(b"stbl", &fbox(b"stsd", &stsd));
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(b"vide");
        hdlr.extend_from_slice(&[0u8; 12]);
        let mut mdia = fbox(b"hdlr", &hdlr);
        mdia.extend(fbox(b"minf", &stbl));
        let mut out = fbox(b"ftyp", b"isom\0\0\0\0");
        out.extend(fbox(b"mdat", &[9u8; 64]));
        out.extend(fbox(b"moov", &fbox(b"trak", &fbox(b"mdia", &mdia))));
        out
    }

    fn found(data: &[u8]) -> Vec<Patch> {
        find(&mut Cursor::new(data), data.len() as u64).unwrap()
    }

    #[test]
    fn hev1_becomes_hvc1() {
        let data = file(b"hev1", &[]);
        let p = found(&data);
        assert_eq!(p.len(), 1);
        assert_eq!(&data[p[0].offset as usize..][..4], b"hev1");
        assert_eq!(&p[0].tag, b"hvc1");
    }

    #[test]
    fn dolby_vision_becomes_dvh1() {
        assert_eq!(&found(&file(b"hev1", &fbox(b"dvcC", &[0; 24])))[0].tag, b"dvh1");
        assert_eq!(&found(&file(b"dvhe", &[]))[0].tag, b"dvh1");
    }

    #[test]
    fn hvc1_is_left_alone() {
        assert!(found(&file(b"hvc1", &[])).is_empty());
        assert!(found(&file(b"dvh1", &[])).is_empty());
    }

    #[tokio::test]
    async fn patches_across_chunks_from_any_start() {
        let data = file(b"hev1", &[]);
        let p = found(&data);
        let mut want = data.clone();
        want[p[0].offset as usize..][..4].copy_from_slice(b"hvc1");
        for start in [0usize, p[0].offset as usize + 2] {
            for size in [1usize, 3, 5, 1024] {
                let chunks: Vec<Result<Bytes, std::io::Error>> = data[start..].chunks(size).map(|c| Ok(Bytes::copy_from_slice(c))).collect();
                let body = apply(Body::from_stream(futures::stream::iter(chunks)), start as u64, p.clone());
                let got = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                assert_eq!(&got[..], &want[start..]);
            }
        }
    }
}
