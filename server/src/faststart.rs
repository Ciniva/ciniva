//! Safari's media loader stalls on MP4s whose `moov` index sits after the media data once that index is large (tens of
//! MB in long films with many tracks): it reads the index, requests the first media bytes, and never starts. The
//! library stream serves such files as if they were written with the index first: the chunk offsets in a rebuilt
//! `moov` point past it, and the rest of the file follows unchanged. The file on disk is never touched.

use axum::body::{Body, Bytes};
use futures::stream;
use once_cell::sync::Lazy;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::SystemTime,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt};

/// The bytes a client sees, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    File { offset: u64, len: u64 },
    Memory(Bytes),
}

impl Piece {
    fn len(&self) -> u64 {
        match self {
            Piece::File { len, .. } => *len,
            Piece::Memory(b) => b.len() as u64,
        }
    }
}

#[derive(Debug)]
pub struct Layout {
    pub size: u64,
    pub pieces: Vec<Piece>,
}

type Key = (u64, SystemTime, Option<usize>);

/// Rebuilt indexes can be tens of MB, so only the files played most recently keep theirs.
const KEEP: usize = 4;
static CACHE: Lazy<Mutex<Vec<(PathBuf, Key, Option<Arc<Layout>>)>>> = Lazy::new(Default::default);

/// The fast-start view of an MP4/MOV file, or `None` when it needs none: its index already comes first and no audio
/// track was chosen (or it can't be read as one). With `audio`, the stream index of an audio track, the index lists only
/// the video tracks and that one: Apple players read every listed track separately and re-fetch the same bytes for each,
/// which starves playback of files with many audio and subtitle tracks.
pub async fn layout(path: &Path, audio: Option<usize>) -> Option<Arc<Layout>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let meta = std::fs::metadata(&path).ok()?;
        let key = (meta.len(), meta.modified().ok()?, audio);
        {
            let mut cache = CACHE.lock().unwrap();
            if let Some(i) = cache.iter().position(|(p, k, _)| *p == path && *k == key) {
                let hit = cache.remove(i);
                let layout = hit.2.clone();
                cache.push(hit);
                return layout;
            }
        }
        let layout = build(&mut File::open(&path).ok()?, meta.len(), audio).map(Arc::new);
        let mut cache = CACHE.lock().unwrap();
        cache.retain(|(p, k, _)| *p != path || k.2 != audio);
        cache.push((path, key, layout.clone()));
        if cache.len() > KEEP {
            cache.remove(0);
        }
        layout
    })
    .await
    .ok()
    .flatten()
}

/// The layout's bytes `start..=end`, read as they are sent.
pub fn body(path: &Path, layout: Arc<Layout>, start: u64, end: u64) -> Body {
    const CHUNK: u64 = 512 * 1024;
    let path = path.to_path_buf();
    let state = (layout, start, None::<(u64, tokio::fs::File)>);
    let s = stream::unfold(state, move |(layout, pos, mut open)| {
        let path = path.clone();
        async move {
            if pos > end {
                return None;
            }
            let mut base = 0;
            let mut found = None;
            for piece in &layout.pieces {
                if pos < base + piece.len() {
                    found = Some((piece.clone(), pos - base));
                    break;
                }
                base += piece.len();
            }
            let (piece, within) = found?;
            let want = (piece.len() - within).min(end + 1 - pos).min(CHUNK);
            let chunk = match piece {
                Piece::Memory(b) => Ok(b.slice(within as usize..(within + want) as usize)),
                Piece::File { offset, .. } => {
                    let at = offset + within;
                    let read = async {
                        let file = match open.take() {
                            Some((next, f)) if next == at => f,
                            _ => {
                                let mut f = tokio::fs::File::open(&path).await?;
                                f.seek(SeekFrom::Start(at)).await?;
                                f
                            }
                        };
                        let mut buf = vec![0u8; want as usize];
                        let mut file = file;
                        file.read_exact(&mut buf).await?;
                        Ok::<_, std::io::Error>((Bytes::from(buf), file))
                    };
                    match read.await {
                        Ok((b, f)) => {
                            open = Some((at + want, f));
                            Ok(b)
                        }
                        Err(e) => Err(e),
                    }
                }
            };
            match chunk {
                Ok(b) => Some((Ok::<_, std::io::Error>(b), (layout, pos + want, open))),
                Err(e) => Some((Err(e), (layout, end + 1, None))),
            }
        }
    });
    Body::from_stream(s)
}

struct BoxHeader {
    kind: [u8; 4],
    start: u64,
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
    (size >= len && at + size <= limit).then_some(BoxHeader { kind, start: at, end: at + size })
}

fn build(f: &mut (impl Read + Seek), size: u64, audio: Option<usize>) -> Option<Layout> {
    let mut top = Vec::new();
    let mut at = 0;
    while let Some(b) = header(f, at, size) {
        at = b.end;
        top.push(b);
    }
    let moov = top.iter().find(|b| &b.kind == b"moov")?;
    let mdat = top.iter().position(|b| &b.kind == b"mdat")?;
    if top.iter().any(|b| &b.kind == b"moof") {
        return None;
    }
    let at_end = moov.start > top[mdat].start;
    if !at_end && audio.is_none() {
        return None;
    }
    let insert_at = if at_end {
        // Before any padding that leads up to the media, so a player reading from the start reaches the index first.
        let mut first = mdat;
        while first > 0 && matches!(&top[first - 1].kind, b"free" | b"skip" | b"wide") {
            first -= 1;
        }
        top[first].start
    } else {
        moov.start
    };
    let old_len = moov.end - moov.start;
    let mut raw = vec![0u8; old_len as usize];
    f.seek(SeekFrom::Start(moov.start)).ok()?;
    f.read_exact(&mut raw).ok()?;
    let patches = crate::mp4tag::find_in(f, size).unwrap_or_default();
    crate::mp4tag::patch(&mut raw, moov.start, &patches);
    if let Some(audio) = audio {
        match only_tracks(&raw, audio) {
            Some(fewer) => raw = fewer,
            None if !at_end => return None,
            None => {}
        }
    }

    let entries = count_offsets(&raw);
    // A 32-bit table becomes 64-bit only if its offsets would overflow; decide with the largest shift it could see.
    let worst = old_len + 4 * entries;
    let (moov_start, moov_end) = (moov.start, moov.end);
    let shift = |offset: u64, new_len: u64| -> u64 {
        let o = offset as i128;
        let moved = if offset >= moov_end {
            o + new_len as i128 - old_len as i128
        } else if offset >= insert_at {
            o + new_len as i128
        } else {
            o
        };
        moved.max(0) as u64
    };
    let promote = |offset: u64| shift(offset, worst) > u32::MAX as u64;
    let sized = rewrite(&raw, &|_| 0, &promote)?;
    let new_len = sized.len() as u64;
    let rebuilt = rewrite(&raw, &|o| shift(o, new_len), &promote)?;
    if rebuilt.len() as u64 != new_len {
        return None;
    }

    let mut pieces = vec![Piece::File { offset: 0, len: insert_at }, Piece::Memory(Bytes::from(rebuilt)), Piece::File {
        offset: insert_at,
        len: moov_start - insert_at,
    }];
    if moov_end < size {
        pieces.push(Piece::File { offset: moov_end, len: size - moov_end });
    }
    pieces.retain(|p| p.len() > 0);
    Some(Layout { size: size - old_len + new_len, pieces })
}

const CONTAINERS: &[&[u8; 4]] = &[b"moov", b"trak", b"mdia", b"minf", b"stbl"];

fn handler(trak: &[u8]) -> Option<[u8; 4]> {
    let find = |b: &[u8], kind: &[u8; 4]| boxes(b)?.into_iter().find(|(k, ..)| *k == kind).map(|(_, at, head, size)| (at + head, at + size));
    let (ms, me) = find(trak, b"mdia")?;
    let (hs, he) = find(&trak[ms..me], b"hdlr")?;
    trak.get(ms + hs + 8..(ms + he).min(ms + hs + 12)).and_then(|h| h.try_into().ok())
}

/// `moov` listing only its video tracks and the audio track at stream index `audio`; `None` when that is not an audio
/// track or nothing would be left out.
fn only_tracks(moov: &[u8], audio: usize) -> Option<Vec<u8>> {
    let (kind, at, head, size) = *boxes(moov)?.first()?;
    if kind != b"moov" {
        return None;
    }
    let body = &moov[at + head..at + size];
    let mut out = Vec::with_capacity(body.len());
    let (mut index, mut chosen, mut dropped) = (0, false, false);
    for (kind, at, head, size) in boxes(body)? {
        let b = &body[at..at + size];
        if kind == b"trak" {
            let h = handler(&body[at + head..at + size]);
            let keep = h == Some(*b"vide") || (index == audio && h == Some(*b"soun"));
            chosen |= index == audio && keep;
            dropped |= !keep;
            index += 1;
            if !keep {
                continue;
            }
        }
        out.extend_from_slice(b);
    }
    if !chosen || !dropped {
        return None;
    }
    let mut boxed = Vec::with_capacity(out.len() + 8);
    write_box(&mut boxed, b"moov", &out);
    Some(boxed)
}

fn boxes(b: &[u8]) -> Option<Vec<(&[u8; 4], usize, usize, usize)>> {
    let mut out = Vec::new();
    let mut at = 0;
    while at + 8 <= b.len() {
        let size = u32::from_be_bytes(b[at..at + 4].try_into().unwrap()) as usize;
        let kind: &[u8; 4] = b[at + 4..at + 8].try_into().unwrap();
        let (size, head) = match size {
            0 => (b.len() - at, 8),
            1 if at + 16 <= b.len() => (u64::from_be_bytes(b[at + 8..at + 16].try_into().unwrap()) as usize, 16),
            n => (n, 8),
        };
        if size < head || at + size > b.len() {
            return None;
        }
        out.push((kind, at, head, size));
        at += size;
    }
    (at == b.len()).then_some(out)
}

fn count_offsets(b: &[u8]) -> u64 {
    let Some(list) = boxes(b) else { return 0 };
    let mut n = 0;
    for (kind, at, head, size) in list {
        let body = &b[at + head..at + size];
        if CONTAINERS.contains(&kind) {
            n += count_offsets(body);
        } else if (kind == b"stco" || kind == b"co64") && body.len() >= 8 {
            n += u32::from_be_bytes(body[4..8].try_into().unwrap()) as u64;
        }
    }
    n
}

fn write_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    let len = body.len() as u64 + 8;
    if len <= u32::MAX as u64 {
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(kind);
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(&(len + 8).to_be_bytes());
    }
    out.extend_from_slice(body);
}

/// `b` with every chunk offset mapped through `map`; `stco` tables that `promote` says would overflow become `co64`.
fn rewrite(b: &[u8], map: &dyn Fn(u64) -> u64, promote: &dyn Fn(u64) -> bool) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(b.len());
    for (kind, at, head, size) in boxes(b)? {
        let body = &b[at + head..at + size];
        if CONTAINERS.contains(&kind) {
            let inner = rewrite(body, map, promote)?;
            write_box(&mut out, kind, &inner);
        } else if kind == b"stco" || kind == b"co64" {
            let wide = kind == b"co64";
            let width = if wide { 8 } else { 4 };
            let n = u32::from_be_bytes(body.get(4..8)?.try_into().unwrap()) as usize;
            let table = body.get(8..8 + n * width)?;
            let offsets: Vec<u64> = table
                .chunks_exact(width)
                .map(|c| if wide { u64::from_be_bytes(c.try_into().unwrap()) } else { u32::from_be_bytes(c.try_into().unwrap()) as u64 })
                .collect();
            let to_wide = wide || offsets.iter().any(|o| promote(*o));
            let mut nb = body[..8].to_vec();
            for o in offsets {
                let m = map(o);
                if to_wide {
                    nb.extend_from_slice(&m.to_be_bytes());
                } else {
                    nb.extend_from_slice(&(m as u32).to_be_bytes());
                }
            }
            write_box(&mut out, if to_wide { b"co64" } else { b"stco" }, &nb);
        } else {
            out.extend_from_slice(&b[at..at + size]);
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

    fn stco(offsets: &[u32]) -> Vec<u8> {
        let mut b = vec![0, 0, 0, 0];
        b.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for o in offsets {
            b.extend_from_slice(&o.to_be_bytes());
        }
        fbox(b"stco", &b)
    }

    fn moov(offsets: &[u32]) -> Vec<u8> {
        let stbl = fbox(b"stbl", &[fbox(b"stsz", &[0; 12]), stco(offsets)].concat());
        fbox(b"moov", &fbox(b"trak", &fbox(b"mdia", &fbox(b"minf", &stbl))))
    }

    fn served(data: &[u8], layout: &Layout) -> Vec<u8> {
        let mut out = Vec::new();
        for p in &layout.pieces {
            match p {
                Piece::File { offset, len } => out.extend_from_slice(&data[*offset as usize..(*offset + *len) as usize]),
                Piece::Memory(b) => out.extend_from_slice(b),
            }
        }
        out
    }

    #[test]
    fn index_at_the_end_moves_to_the_front_with_shifted_offsets() {
        let ftyp = fbox(b"ftyp", b"isom\0\0\0\0");
        let media: Vec<u8> = (0..64u8).collect();
        let mdat_at = ftyp.len() as u32;
        let chunks = [mdat_at + 8, mdat_at + 40];
        let data = [ftyp.clone(), fbox(b"mdat", &media), moov(&chunks)].concat();
        let layout = build(&mut Cursor::new(&data), data.len() as u64, None).unwrap();
        assert_eq!(layout.size, data.len() as u64);
        let out = served(&data, &layout);
        assert_eq!(out.len(), data.len());
        let moov_len = moov(&chunks).len();
        assert_eq!(&out[..ftyp.len()], &ftyp[..]);
        assert_eq!(&out[ftyp.len() + 4..ftyp.len() + 8], b"moov");
        let shifted = moov(&[chunks[0] + moov_len as u32, chunks[1] + moov_len as u32]);
        assert_eq!(&out[ftyp.len()..ftyp.len() + moov_len], &shifted[..]);
        for c in chunks {
            let at = c as usize + moov_len;
            assert_eq!(out[at], data[c as usize]);
        }
    }

    #[test]
    fn index_goes_before_padding_ahead_of_the_media() {
        let ftyp = fbox(b"ftyp", b"isom\0\0\0\0");
        let pad = fbox(b"free", &[0; 40]);
        let mdat_at = (ftyp.len() + pad.len()) as u32;
        let data = [ftyp.clone(), pad.clone(), fbox(b"mdat", &[7; 32]), moov(&[mdat_at + 8])].concat();
        let layout = build(&mut Cursor::new(&data), data.len() as u64, None).unwrap();
        let out = served(&data, &layout);
        let moov_len = moov(&[0]).len();
        assert_eq!(&out[ftyp.len() + 4..ftyp.len() + 8], b"moov");
        assert_eq!(&out[ftyp.len() + moov_len + 4..ftyp.len() + moov_len + 8], b"free");
        assert_eq!(&out[ftyp.len()..ftyp.len() + moov_len], &moov(&[mdat_at + 8 + moov_len as u32])[..]);
    }

    fn trak(handler: &[u8; 4], offsets: &[u32]) -> Vec<u8> {
        let mut hdlr = vec![0u8; 8];
        hdlr.extend_from_slice(handler);
        hdlr.extend_from_slice(&[0u8; 12]);
        let stbl = fbox(b"stbl", &stco(offsets));
        fbox(b"trak", &fbox(b"mdia", &[fbox(b"hdlr", &hdlr), fbox(b"minf", &stbl)].concat()))
    }

    #[test]
    fn a_chosen_audio_track_leaves_the_others_out() {
        let ftyp = fbox(b"ftyp", b"isom\0\0\0\0");
        let tracks = |off: u32| [trak(b"vide", &[off]), trak(b"soun", &[off + 1]), trak(b"soun", &[off + 2]), trak(b"sbtl", &[off + 3])].concat();
        let full = fbox(b"moov", &tracks(0));
        let mdat_at = (ftyp.len() + full.len()) as u32;
        let data = [ftyp.clone(), fbox(b"moov", &tracks(mdat_at + 8)), fbox(b"mdat", &[5; 16])].concat();
        let layout = build(&mut Cursor::new(&data), data.len() as u64, Some(2)).unwrap();
        let out = served(&data, &layout);
        let kept = [trak(b"vide", &[0]), trak(b"soun", &[0])].concat();
        let shrink = (full.len() - fbox(b"moov", &kept).len()) as u32;
        let want = fbox(b"moov", &[trak(b"vide", &[mdat_at + 8 - shrink]), trak(b"soun", &[mdat_at + 10 - shrink])].concat());
        assert_eq!(&out[ftyp.len()..ftyp.len() + want.len()], &want[..]);
        assert_eq!(&out[ftyp.len() + want.len() + 4..ftyp.len() + want.len() + 8], b"mdat");
        assert_eq!(out.len() as u64, layout.size);
        assert!(build(&mut Cursor::new(&data), data.len() as u64, Some(3)).is_none());
    }

    #[test]
    fn index_already_first_is_left_alone() {
        let data = [fbox(b"ftyp", b"isom\0\0\0\0"), moov(&[100]), fbox(b"mdat", &[0; 16])].concat();
        assert!(build(&mut Cursor::new(&data), data.len() as u64, None).is_none());
    }

    #[test]
    fn offsets_that_would_overflow_become_64_bit() {
        let raw = moov(&[u32::MAX - 10]);
        let promote = |o: u64| o + 100 > u32::MAX as u64;
        let out = rewrite(&raw, &|o| o + 100, &promote).unwrap();
        assert_eq!(out.len(), raw.len() + 4);
        let at = out.windows(4).position(|w| w == b"co64").unwrap();
        let value = u64::from_be_bytes(out[at + 12..at + 20].try_into().unwrap());
        assert_eq!(value, u32::MAX as u64 + 90);
    }
}
