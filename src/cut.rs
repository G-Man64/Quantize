//! MP4/MKV box & sample parser, soft-clipping loudness curve, and lossless Smart-Cut engine.
//! Full Smart-Cut (partial leading-GOP re-encode + multi-track audio remix) is wired in Phase 4.

#![allow(dead_code)]

use crate::audio::{MAX_PARTS, PARTS};
use crate::media::{Rate, Shape};
use crate::mp4::{bx, u16b, u32b, zeros, MATRIX};
use crate::stems::{Pcm, Stems};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::atomic::AtomicBool;

fn bad(t: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, t.to_string())
}

#[derive(Clone, Copy)]
pub(crate) struct Sample {
    pub at: u64,
    pub size: u32,
    pub dts: u64,
    pub len: u32,
    pub shift: i32,
    pub key: bool,
    pub sets: bool,
}

pub(crate) const OWN: u64 = 1 << 63;

#[derive(Clone)]
pub(crate) struct Track {
    pub video: bool,
    pub part: Option<usize>,
    pub name: String,
    pub disabled: bool,
    pub scale: u32,
    pub size: (u32, u32),
    pub hdlr: Vec<u8>,
    pub head: Vec<u8>,
    pub stsd: Vec<u8>,
    pub tkhd_matrix: [u32; 9],
    pub samples: Vec<Sample>,
    pub zero: i64,
    pub own: Vec<u8>,
    /// Its number among the audio streams of the file, as FFmpeg counts them. Streams that are skipped here count too.
    pub audio_idx: i32,
    pub sets: Vec<u8>,
}

fn be32(d: &[u8], i: usize) -> io::Result<u32> {
    d.get(i..i + 4).map(|b| u32::from_be_bytes(b.try_into().unwrap())).ok_or(bad("short box"))
}
fn version(d: &[u8]) -> io::Result<u8> {
    d.first().copied().ok_or(bad("empty box"))
}
fn be64(d: &[u8], i: usize) -> io::Result<u64> {
    Ok((be32(d, i)? as u64) << 32 | be32(d, i + 4)? as u64)
}

fn boxes(d: &[u8]) -> Vec<([u8; 4], &[u8], &[u8])> {
    let (mut v, mut i) = (vec![], 0);
    while i + 8 <= d.len() {
        let mut n = u32::from_be_bytes(d[i..i + 4].try_into().unwrap()) as usize;
        let mut h = 8;
        if n == 1 && i + 16 <= d.len() {
            n = u64::from_be_bytes(d[i + 8..i + 16].try_into().unwrap()) as usize;
            h = 16;
        } else if n == 0 {
            n = d.len() - i;
        }
        if n < h || n > d.len() - i {
            break;
        }
        v.push((d[i + 4..i + 8].try_into().unwrap(), &d[i..i + n], &d[i + h..i + n]));
        i += n;
    }
    v
}

fn find<'a>(d: &'a [u8], name: &[u8; 4]) -> Option<(&'a [u8], &'a [u8])> {
    boxes(d).into_iter().find(|b| b.0 == *name).map(|b| (b.1, b.2))
}

fn need<'a>(d: &'a [u8], name: &[u8; 4]) -> io::Result<&'a [u8]> {
    find(d, name).map(|b| b.1).ok_or_else(|| bad(&format!("no {}", String::from_utf8_lossy(name))))
}

fn element(f: &mut io::BufReader<&File>, at: u64, end: u64) -> io::Result<(u32, u64, u64)> {
    let now = f.stream_position()?;
    f.seek_relative(at as i64 - now as i64)?;
    let mut number = |keep: bool| -> io::Result<(u64, u64)> {
        let mut b = [0u8];
        f.read_exact(&mut b)?;
        let n = b[0].leading_zeros() as u64 + 1;
        if n > 8 {
            return Err(bad("mkv"));
        }
        let mut v = if keep || n == 8 { b[0] as u64 * keep as u64 } else { (b[0] & (0xff >> n)) as u64 };
        let mut ones = b[0] | (0xffu32 << (8 - n)) as u8 == 0xff;
        for _ in 1..n {
            f.read_exact(&mut b)?;
            v = v << 8 | b[0] as u64;
            ones &= b[0] == 0xff;
        }
        Ok((if ones && !keep { u64::MAX } else { v }, n))
    };
    let (id, a) = number(true)?;
    let (len, b) = number(false)?;
    let from = at + a + b;
    Ok((id as u32, from, len.min(end.saturating_sub(from))))
}

fn small(d: &[u8]) -> Vec<(u32, &[u8])> {
    let (mut v, mut i) = (vec![], 0);
    while i + 1 < d.len() {
        let a = d[i].leading_zeros() as usize + 1;
        let id = d[i..(i + a).min(d.len())].iter().fold(0u32, |x, b| x << 8 | *b as u32);
        i += a;
        let Some(b) = d.get(i).map(|x| x.leading_zeros() as usize + 1).filter(|b| *b <= 8 && i + b <= d.len()) else { break };
        let n = d[i..i + b].iter().fold(0u64, |x, y| x << 8 | *y as u64) & !(1u64 << (7 * b));
        i += b;
        let end = i.saturating_add(n as usize).min(d.len());
        v.push((id, &d[i..end]));
        i = end;
    }
    v
}

fn mkv_track(d: &[u8]) -> Option<(u64, Track)> {
    let e = small(d);
    let get = |id: u32| e.iter().find(|x| x.0 == id).map(|x| x.1);
    let uint = |v: &[u8]| v.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    let part = |outer: u32, id: u32| get(outer).and_then(|o| small(o).into_iter().find(|x| x.0 == id).map(|x| x.1.to_vec()));
    let nr = uint(get(0xD7)?);
    let private = get(0x63A2).unwrap_or(&[]);
    let (mut stsd, mut head, mut hdlr) = (vec![], vec![], vec![]);
    let (video, sample, config) = match get(0x86)? {
        _ if get(0x83) == Some(&[2]) && get(0x86) != Some(b"A_AAC") => (false, b"none", b"none"),
        b"V_AV1" => (true, b"av01", b"av1C"),
        b"V_MPEG4/ISO/AVC" => (true, b"avc1", b"avcC"),
        b"V_MPEGH/ISO/HEVC" => (true, b"hvc1", b"hvcC"),
        b"A_AAC" => (false, b"mp4a", b"esds"),
        _ => return None,
    };
    bx(&mut hdlr, b"hdlr", |m| {
        zeros(m, 8);
        m.extend_from_slice(if video { b"vide" } else { b"soun" });
        zeros(m, 13);
    });
    let (mut scale, mut size) = (90000, (0, 0));
    if video {
        let (w, h) = (uint(&part(0xE0, 0xB0)?) as u32, uint(&part(0xE0, 0xBA)?) as u32);
        size = (w << 16, h << 16);
        bx(&mut head, b"vmhd", |m| { u32b(m, 1); zeros(m, 8); });
        bx(&mut stsd, b"stsd", |m| {
            u32b(m, 0); u32b(m, 1);
            bx(m, sample, |m| {
                zeros(m, 6); u16b(m, 1); zeros(m, 16);
                u16b(m, w as u16); u16b(m, h as u16);
                u32b(m, 0x480000); u32b(m, 0x480000); u32b(m, 0);
                u16b(m, 1); zeros(m, 32); u16b(m, 24); u16b(m, 0xffff);
                bx(m, config, |m| m.extend_from_slice(private));
            });
        });
    } else {
        let rate = match part(0xE1, 0xB5) {
            Some(v) if v.len() == 8 => f64::from_be_bytes(v.try_into().unwrap()),
            Some(v) if v.len() == 4 => f32::from_be_bytes(v.try_into().unwrap()) as f64,
            _ => 8000.0,
        };
        scale = rate as u32;
        let channels = part(0xE1, 0x9F).map_or(1, |v| uint(&v));
        bx(&mut head, b"smhd", |m| zeros(m, 8));
        if sample != b"none" {
            bx(&mut stsd, b"stsd", |m| {
                u32b(m, 0); u32b(m, 1);
                bx(m, sample, |m| {
                    zeros(m, 6); u16b(m, 1); zeros(m, 8);
                    u16b(m, channels as u16); u16b(m, 16); u32b(m, 0); u32b(m, scale << 16);
                    bx(m, config, |m| {
                        let n = private.len() as u8;
                        u32b(m, 0);
                        m.extend_from_slice(&[3, 23 + n, 0, 1, 0, 4, 15 + n, 0x40, 0x15, 0, 0, 0]);
                        zeros(m, 8);
                        m.extend_from_slice(&[5, n]);
                        m.extend_from_slice(private);
                        m.extend_from_slice(&[6, 1, 2]);
                    });
                });
            });
        }
    }
    Some((nr, Track { video, part: None, name: String::new(), disabled: false, scale: scale.max(1), size, hdlr, head, stsd, tkhd_matrix: MATRIX, samples: vec![], zero: 0, own: vec![], audio_idx: 0, sets: vec![] }))
}

fn mkv(f: &File) -> io::Result<Vec<Track>> {
    let end = f.metadata()?.len();
    let mut rd = io::BufReader::with_capacity(1 << 16, f);
    let (seg_id, seg, n) = {
        let (_, a, n) = element(&mut rd, 0, end)?;
        element(&mut rd, a + n, end)?
    };
    if seg_id != 0x18538067 {
        return Err(bad("no mkv segment"));
    }
    let mut unit = 1_000_000u64;
    let mut list: Vec<(u64, Track)> = vec![];
    let read = |rd: &mut io::BufReader<&File>, at: u64, n: u64| -> io::Result<Vec<u8>> {
        let now = rd.stream_position()?;
        rd.seek_relative(at as i64 - now as i64)?;
        let mut v = vec![0; n.min(1 << 20) as usize];
        rd.read_exact(&mut v)?;
        Ok(v)
    };
    let uint = |v: &[u8]| v.iter().fold(0u64, |a, b| a << 8 | *b as u64);
    let mut at = seg;
    let mut cluster = 0u64;
    let mut audio_idx = 0;
    let stop = seg + n;
    while at + 2 < stop {
        let Ok((id, from, n)) = element(&mut rd, at, stop) else { break };
        at = from + n;
        match id {
            0x1549A966 | 0x1F43B675 | 0xA0 => at = from,
            0x2AD7B1 => unit = uint(&read(&mut rd, from, n)?).max(1),
            0xE7 => cluster = uint(&read(&mut rd, from, n)?),
            0x1654AE6B => {
                let d = read(&mut rd, from, n)?;
                for (_, t) in small(&d).into_iter().filter(|e| e.0 == 0xAE) {
                    if let Some(mut found) = mkv_track(t) {
                        found.1.audio_idx = audio_idx;
                        list.push(found);
                    }
                    audio_idx += small(t).iter().any(|e| e.0 == 0x83 && e.1 == [2]) as i32;
                }
            }
            0xA3 | 0xA1 => {
                let h = read(&mut rd, from, n.min(8))?;
                let k = h.first().map_or(8, |x| x.leading_zeros() as usize + 1);
                if h.len() < k + 3 { break; }
                let nr = uint(&h[..k]) & !(1 << (7 * k));
                let time = cluster as i64 + i16::from_be_bytes([h[k], h[k + 1]]) as i64;
                if let Some((_, t)) = list.iter_mut().find(|t| t.0 == nr) {
                    if h[k + 2] & 0x06 != 0 && !t.foreign() { return Err(bad("mkv lacing")); }
                    let head = k as u64 + 3;
                    t.samples.push(Sample { at: from + head, size: (n - head) as u32, dts: time.max(0) as u64, len: 0, shift: 0, key: id == 0xA1 || h[k + 2] & 0x80 != 0, sets: false });
                }
            }
            0xFB => {
                if let Some(s) = list.iter_mut().filter_map(|t| t.1.samples.last_mut()).max_by_key(|s| s.at) {
                    s.key = false;
                }
            }
            _ => {}
        }
    }
    let mut out = vec![];
    for (_, mut t) in list {
        if t.samples.is_empty() { continue; }
        let scale = t.scale as u64;
        let show: Vec<u64> = t.samples.iter().map(|s| (s.dts as u128 * unit as u128 * scale as u128 / 1_000_000_000) as u64).collect();
        let mut dts = show.clone();
        dts.sort();
        let n = dts.len();
        for i in 0..n {
            let s = &mut t.samples[i];
            if t.video {
                let len = if i + 1 < n { dts[i + 1] - dts[i] } else if n > 1 { dts[i] - dts[i - 1] } else { scale / 60 };
                (s.dts, s.len, s.shift) = (dts[i], len as u32, (show[i] as i64 - dts[i] as i64) as i32);
            } else {
                (s.dts, s.len, s.key) = (i as u64 * 1024, 1024, true);
            }
        }
        if !t.video { t.zero = -(show[0] as i64); }
        out.push(t);
    }
    Ok(out)
}

pub(crate) fn index(f: &mut File) -> io::Result<(Vec<u8>, Vec<Track>)> {
    let end = f.metadata()?.len();
    let mut four = [0u8; 4];
    f.read_exact(&mut four)?;
    if four == [0x1A, 0x45, 0xDF, 0xA3] {
        let mut ftyp = vec![];
        bx(&mut ftyp, b"ftyp", |m| {
            m.extend_from_slice(b"isom");
            u32b(m, 0x200);
            m.extend_from_slice(b"isomiso2mp41");
        });
        return Ok((ftyp, mkv(f)?));
    }
    let (mut at, mut ftyp, mut moov) = (0u64, vec![], None);
    while at + 8 <= end {
        let mut h = [0u8; 16];
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut h[..8])?;
        let mut n = u32::from_be_bytes(h[..4].try_into().unwrap()) as u64;
        if n == 1 {
            f.read_exact(&mut h[8..])?;
            n = u64::from_be_bytes(h[8..].try_into().unwrap());
        } else if n == 0 {
            n = end - at;
        }
        if n < 8 || n > end - at { break; }
        match &h[4..8] {
            b"moof" => return Err(bad("fragmented file")),
            b"ftyp" | b"moov" if n < 1 << 28 => {
                let mut b = vec![0; n as usize];
                f.seek(SeekFrom::Start(at))?;
                f.read_exact(&mut b)?;
                if &h[4..8] == b"ftyp" { ftyp = b } else { moov = Some(b) }
            }
            _ => {}
        }
        at += n;
    }
    let moov = moov.ok_or(bad("no index"))?;
    let moov = need(&moov, b"moov")?;
    let mvhd = need(moov, b"mvhd")?;
    let movie = be32(mvhd, if version(mvhd)? == 1 { 20 } else { 12 })?.max(1);
    let mut v = vec![];
    let mut audio_idx = 0;
    for t in boxes(moov).into_iter().filter(|b| &b.0 == b"trak") {
        if let Some(mut found) = track(t.2, movie, end)? {
            found.audio_idx = audio_idx;
            v.push(found);
        }
        let kind = find(t.2, b"mdia").and_then(|m| find(m.1, b"hdlr")).and_then(|h| h.1.get(8..12));
        audio_idx += (kind == Some(b"soun")) as i32;
    }
    // Assign part indices for disabled alternate audio tracks:
    // If all alternate tracks match canonical Auto names (Game/Voice/Microphone), keep their 0/1/2 slots;
    // otherwise assign sequential 0..MAX_PARTS so custom tracks (Games/VOIP/Media/Mic/etc.) map 1:1.
    let all_canonical = v.iter().filter(|t| !t.video && t.disabled).all(|t| PARTS.iter().any(|p| *p == t.name));
    if !all_canonical {
        let mut next = 0usize;
        for t in &mut v {
            if !t.video && t.disabled && next < MAX_PARTS {
                t.part = Some(next);
                next += 1;
            }
        }
    }
    Ok((ftyp, v))
}

fn track(t: &[u8], movie: u32, size: u64) -> io::Result<Option<Track>> {
    let mdia = need(t, b"mdia")?;
    let (hdlr, h) = find(mdia, b"hdlr").ok_or(bad("no hdlr"))?;
    let video = match h.get(8..12) {
        Some(b"vide") => true,
        Some(b"soun") => false,
        _ => return Ok(None),
    };
    let mdhd = need(mdia, b"mdhd")?;
    let scale = be32(mdhd, if version(mdhd)? == 1 { 20 } else { 12 })?.max(1);
    let minf = need(mdia, b"minf")?;
    let head = find(minf, if video { b"vmhd" } else { b"smhd" }).ok_or(bad("no media header"))?.0.to_vec();
    let stbl = need(minf, b"stbl")?;
    let stsd = find(stbl, b"stsd").ok_or(bad("no stsd"))?.0.to_vec();
    let tkhd = need(t, b"tkhd")?;
    let m = if version(tkhd)? == 1 { 52 } else { 40 };
    let mut tkhd_matrix = MATRIX;
    for (i, x) in tkhd_matrix.iter_mut().enumerate() {
        *x = be32(tkhd, m + 4 * i)?;
    }

    let z = need(stbl, b"stsz")?;
    let (same, count) = (be32(z, 4)?, be32(z, 8)? as usize);
    if count == 0 { return Ok(None); }
    if same as u64 * count as u64 > size { return Err(bad("more samples than data")); }
    let mut samples = Vec::with_capacity(count.min(z.len() / 4 + 1));
    for i in 0..count {
        let size = if same > 0 { same } else { be32(z, 12 + 4 * i)? };
        samples.push(Sample { at: 0, size, dts: 0, len: 0, shift: 0, key: true, sets: false });
    }
    let (co, wide) = match find(stbl, b"stco") {
        Some(b) => (b.1, false),
        None => (need(stbl, b"co64")?, true),
    };
    let sc = need(stbl, b"stsc")?;
    let (runs, chunks) = (be32(sc, 4)? as usize, be32(co, 4)? as usize);
    let (mut i, mut run) = (0, 0);
    for c in 0..chunks {
        while run + 1 < runs && be32(sc, 8 + 12 * (run + 1))? as usize <= c + 1 { run += 1; }
        let mut at = if wide { be64(co, 8 + 8 * c)? } else { be32(co, 8 + 4 * c)? as u64 };
        for _ in 0..be32(sc, 8 + 12 * run + 4)? {
            let Some(s) = samples.get_mut(i) else { break };
            s.at = at;
            at += s.size as u64;
            i += 1;
        }
    }
    if i < count { return Err(bad("samples without a place")); }
    if samples.iter().any(|s| s.at.saturating_add(s.size as u64) > size) {
        return Err(bad("samples after the end of the file"));
    }
    let tt = need(stbl, b"stts")?;
    let (mut i, mut dts) = (0, 0u64);
    for k in 0..be32(tt, 4)? as usize {
        let (n, d) = (be32(tt, 8 + 8 * k)?, be32(tt, 12 + 8 * k)?);
        for _ in 0..n {
            let Some(s) = samples.get_mut(i) else { break };
            (s.dts, s.len) = (dts, d);
            dts += d as u64;
            i += 1;
        }
    }
    if let Some((_, ct)) = find(stbl, b"ctts") {
        let mut i = 0;
        for k in 0..be32(ct, 4)? as usize {
            let (n, d) = (be32(ct, 8 + 8 * k)?, be32(ct, 12 + 8 * k)? as i32);
            for _ in 0..n {
                let Some(s) = samples.get_mut(i) else { break };
                s.shift = d;
                i += 1;
            }
        }
    }
    if let Some((_, ss)) = find(stbl, b"stss") {
        samples.iter_mut().for_each(|s| s.key = false);
        for k in 0..be32(ss, 4)? as usize {
            if let Some(s) = samples.get_mut((be32(ss, 8 + 4 * k)? as usize).wrapping_sub(1)) {
                s.key = true;
            }
        }
    }
    let mut zero = 0i64;
    if let Some((_, e)) = find(t, b"edts").and_then(|b| find(b.1, b"elst")) {
        let long = version(e)? == 1;
        let step = if long { 20 } else { 12 };
        for k in 0..be32(e, 4)? as usize {
            let p = 8 + step * k;
            let (len, at) = if long { (be64(e, p)?, be64(e, p + 8)? as i64) } else { (be32(e, p)? as u64, be32(e, p + 4)? as i32 as i64) };
            if at >= 0 { zero += at; break; }
            zero -= (len as f64 * scale as f64 / movie as f64) as i64;
        }
    }
    let frame = if video { (be32(tkhd, m + 36)?, be32(tkhd, m + 40)?) } else { (0, 0) };
    let hdlr_bytes = h.get(24..).unwrap_or(&[]).split(|b| *b == 0).next().unwrap_or(&[]);
    let udta_str = find(t, b"udta")
        .and_then(|(_, u)| find(u, b"name"))
        .map(|(_, n)| {
            let trimmed = n.split(|b| *b == 0).next().unwrap_or(n);
            String::from_utf8_lossy(trimmed).trim().to_string()
        })
        .filter(|s| !s.is_empty());
    let name_str = udta_str.unwrap_or_else(|| String::from_utf8_lossy(hdlr_bytes).into_owned());
    let disabled = !video && be32(tkhd, 0).map_or(false, |f| f & 1 == 0);
    let part = PARTS.iter().position(|p| *p == name_str).filter(|_| disabled);
    Ok(Some(Track { video, part, name: name_str, disabled, scale, size: frame, hdlr: hdlr.to_vec(), head, stsd, tkhd_matrix, samples, zero, own: vec![], audio_idx: 0, sets: vec![] }))
}

impl Track {
    pub fn foreign(&self) -> bool {
        !self.video && self.stsd.is_empty()
    }
    pub fn time(&self, s: &Sample) -> f64 {
        (s.dts as i64 + s.shift as i64 - self.zero) as f64 / self.scale as f64
    }
}

/// Louder or quieter. Loud parts go softly to the limit, they do not crackle.
pub fn louder(x: f32, gain: f32) -> f32 {
    let v = x * gain;
    let a = v.abs();
    if a <= 0.8 { v } else { v.signum() * (0.8 + 0.2 * ((a - 0.8) / 0.2).tanh()) }
}

/// The bitrate of sound that is encoded without a limit.
pub const MAX_SOUND: u32 = crate::audio::AAC_BITRATE;

/// Audio remix configuration for Smart-Cut and Discord Share.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Sound {
    pub gain: f32,
    pub parts: [f32; MAX_PARTS],
    pub only_mix: bool,
    pub no_video: bool,
    pub bitrate: u32,
}

impl Sound {
    pub const SAME: Sound = Sound { gain: 1.0, parts: [1.0; MAX_PARTS], only_mix: false, no_video: false, bitrate: 0 };
    pub fn changed(&self) -> bool {
        (self.gain - 1.0).abs() > 0.005 || self.parts.iter().any(|&p| (p - 1.0).abs() > 0.005) || self.bitrate > 0
    }
}

/// Check whether an AVCC sample (or its leading prefix) already contains an inline H.264 SPS NAL unit (type 7).
fn avcc_prefix_has_sps(buf: &[u8]) -> bool {
    let mut i = 0usize;
    for _ in 0..4 {
        if i + 5 > buf.len() {
            break;
        }
        let len = u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]) as usize;
        let nal_type = buf[i + 4] & 0x1f;
        if nal_type == 7 {
            return true;
        }
        if nal_type == 1 || nal_type == 5 || len == 0 {
            return false;
        }
        let Some(next) = i.checked_add(4).and_then(|v| v.checked_add(len)) else { break };
        i = next;
    }
    false
}

/// Extract SPS and PPS NAL units from an `stsd` box's `avcC` as 4-byte-length-prefixed AVCC bytes.
fn avcc_sets(stsd: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let Some(pos) = stsd.windows(4).position(|w| w == b"avcC") else { return out };
    let d = &stsd[pos + 4..];
    if d.len() < 7 { return out; }
    let mut i = 5usize;
    let n_sps = (d[i] & 0x1f) as usize;
    i += 1;
    for _ in 0..n_sps {
        if i + 2 > d.len() { return out; }
        let len = u16::from_be_bytes([d[i], d[i + 1]]) as usize;
        i += 2;
        if i + len > d.len() { return out; }
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(&d[i..i + len]);
        i += len;
    }
    if i >= d.len() { return out; }
    let n_pps = d[i] as usize;
    i += 1;
    for _ in 0..n_pps {
        if i + 2 > d.len() { return out; }
        let len = u16::from_be_bytes([d[i], d[i + 1]]) as usize;
        i += 2;
        if i + len > d.len() { return out; }
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(&d[i..i + len]);
        i += len;
    }
    out
}

/// Encode stereo 48kHz float PCM into an AAC `Track`.
fn make_aac_track(pcm_f32: &[f32], br: u32, name: String, part: Option<usize>, disabled: bool) -> io::Result<Track> {
    use crate::audio::{Aac, FRAME, RATE};
    use crate::mp4::mp4a;

    let mut aac = Aac::with(br).map_err(|e| bad(&e))?;
    let mut own = Vec::new();
    let mut samples = Vec::new();
    let mut buf16 = [0i16; FRAME as usize * 2];
    let mut dts = 0u64;
    for chunk in pcm_f32.chunks(FRAME as usize * 2) {
        buf16.fill(0);
        for (dst, &s) in buf16.iter_mut().zip(chunk.iter()) {
            *dst = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        }
        let _ = aac.encode(&buf16, &mut |enc| {
            let at = own.len() as u64 | OWN;
            own.extend_from_slice(enc);
            samples.push(Sample { at, size: enc.len() as u32, dts, len: FRAME as u32, shift: 0, key: true, sets: false });
            dts += FRAME as u64;
        });
    }
    let mut hdlr = Vec::new();
    bx(&mut hdlr, b"hdlr", |m| {
        zeros(m, 8);
        m.extend_from_slice(b"soun");
        zeros(m, 12);
        m.extend_from_slice(name.as_bytes());
        m.push(0);
    });
    let mut head = Vec::new();
    bx(&mut head, b"smhd", |m| zeros(m, 8));
    let mut stsd = Vec::new();
    bx(&mut stsd, b"stsd", |m| {
        u32b(m, 0);
        u32b(m, 1);
        mp4a(m, br);
    });
    Ok(Track {
        video: false,
        part,
        name,
        disabled,
        scale: RATE as u32,
        size: (0, 0),
        hdlr,
        head,
        stsd,
        tkhd_matrix: MATRIX,
        samples,
        zero: 0,
        own,
        audio_idx: 0,
        sets: vec![],
    })
}

/// The independent sounds of the given audio streams over `[a, b]`, the same that the preview plays.
fn stems(src: &Path, idx: &[Option<i32>; MAX_PARTS], a: f64, b: f64) -> ([Pcm; MAX_PARTS], Stems) {
    // More than the cut itself, so a short cut finds the same copies as the preview of the whole clip
    const AROUND: f64 = 20.0;
    let from = (a - AROUND).max(0.0);
    let (mut parts, found) = crate::media::decode_stems(src, idx, from, b + AROUND, &AtomicBool::new(false));
    let sample = |t: f64| ((t - from) * crate::audio::RATE as f64) as usize * 2;
    for p in parts.iter_mut().flatten() {
        p.truncate(sample(b));
        p.drain(..sample(a).min(p.len()));
    }
    (parts, found)
}

fn mix(parts: &[Pcm; MAX_PARTS], how: &Sound, skip: &[bool; MAX_PARTS]) -> Vec<f32> {
    let mut m = vec![0.0f32; parts.iter().enumerate().filter(|(k, _)| !skip[*k]).filter_map(|(_, v)| v.as_ref()).map(|v| v.len()).max().unwrap_or(0)];
    for (k, (v, g)) in parts.iter().zip(how.parts).enumerate() {
        if skip[k] {
            continue;
        }
        for (dst, &s) in m.iter_mut().zip(v.iter().flatten()) {
            *dst += s * g;
        }
    }
    m.iter_mut().for_each(|s| *s = louder(*s, how.gain));
    m
}

/// Build mixed + optional per-track AAC `Track`s for any FFmpeg-readable media file over `[a, b]`.
fn decode_and_build_audio_tracks(src: &Path, a: f64, b: f64, how: &Sound) -> io::Result<Vec<Track>> {
    use crate::audio::AAC_BITRATE;

    let br = if how.bitrate > 0 { how.bitrate } else { AAC_BITRATE };
    let ff_tracks = crate::media::probe_audio_tracks(src);
    if ff_tracks.is_empty() {
        return Ok(vec![]);
    }
    let n = ff_tracks.len().min(MAX_PARTS);
    let (decoded, found) = stems(src, &std::array::from_fn(|k| ff_tracks.get(k).map(|t| t.audio_idx)), a, b);
    let mix_pcm = mix(&decoded, how, &found.only_mix);
    if mix_pcm.is_empty() {
        return Ok(vec![]);
    }

    let mut out_tracks = Vec::new();
    if !how.only_mix && n >= 2 {
        for (k, dec) in decoded.iter().enumerate().filter(|(k, _)| !found.only_mix[*k]) {
            if let Some(ref v) = dec {
                let g = how.parts[k] * how.gain;
                let scaled: Vec<f32> = v.iter().map(|&s| louder(s, g)).collect();
                let tr = make_aac_track(&scaled, br, ff_tracks[k].name.clone(), Some(k), true)?;
                if !tr.samples.is_empty() {
                    out_tracks.push(tr);
                }
            }
        }
    }
    let mix_name = if n == 1 { ff_tracks[0].name.clone() } else { "Full Mix".to_string() };
    let mix_tr = make_aac_track(&mix_pcm, br, mix_name, None, false)?;
    if !mix_tr.samples.is_empty() {
        out_tracks.push(mix_tr);
    }
    Ok(out_tracks)
}

/// Universal FFmpeg cut/export fallback for formats outside lossless MP4/MKV smart-cut
/// (WebM, AVI, FLV, TS, M2TS, WMV, MPG, OGV, laced MKV, fragmented MP4, etc.).
fn cut_via_ffmpeg(src: &Path, out: &Path, a: f64, b: f64, how: &Sound) -> io::Result<()> {
    let (w, h, fps, dur, _) = crate::media::probe(src).ok_or_else(|| bad("cannot probe media file"))?;
    let a = a.max(0.0);
    let b = b.min(dur.max(0.1));
    if b <= a + 0.05 {
        return Err(bad("clip too short"));
    }

    let audio_tracks = decode_and_build_audio_tracks(src, a, b, how)?;
    if how.no_video {
        if audio_tracks.is_empty() {
            return Err(bad("no audio tracks"));
        }
        let mut ftyp = Vec::new();
        bx(&mut ftyp, b"ftyp", |m| {
            m.extend_from_slice(b"isom");
            u32b(m, 0x200);
            m.extend_from_slice(b"isomiso2mp41");
        });
        let mut src_f = File::open(src)?;
        return write_tracks(&mut src_f, out, &ftyp, &audio_tracks);
    }

    let even = |v: u32| (v & !1).max(2);
    let (dw, dh) = (even(w), even(h));
    let dfps = fps.round().clamp(10.0, 240.0) as u32;
    let bytes = std::fs::metadata(src)?.len() as f64;
    let target_bps = (bytes * 12.0 / dur.max(1.0))
        .max(dw as f64 * dh as f64 * dfps as f64 * 0.14)
        .clamp(2_000_000.0, 80_000_000.0) as u32;

    let tmp_vid = out.with_extension(format!("ffvid-{}.mp4", std::process::id()));
    if let Err(e) = crate::media::encode_video(src, &tmp_vid, (a, b), Shape { w: dw, h: dh, fps: dfps }, Rate::Fast(target_bps), false, &|_| true) {
        let _ = std::fs::remove_file(&tmp_vid);
        return Err(bad(&format!("transcode failed: {e:?}")));
    }

    let mut vf = File::open(&tmp_vid)?;
    let (ftyp, mut tracks) = index(&mut vf)?;
    tracks.retain(|t| t.video);
    tracks.extend(audio_tracks);
    let res = write_tracks(&mut vf, out, &ftyp, &tracks);
    let _ = std::fs::remove_file(&tmp_vid);
    res
}

/// Lossless Smart-Cut: byte-for-byte H.264 stream copy + partial leading-GOP re-encode
/// between `a` and the first keyframe (`clean_start`) + multi-track AAC audio remix + faststart `moov`.
/// Automatically falls back to universal FFmpeg transcode for WebM, AVI, FLV, TS, laced MKV, etc.
pub fn cut(src: &Path, out: &Path, a: f64, b: f64, how: &Sound) -> io::Result<()> {
    use crate::audio::{Aac, AAC_BITRATE, FRAME, RATE};
    use crate::mp4::mp4a;

    let mut f = File::open(src)?;
    let (ftyp, mut tracks) = match index(&mut f) {
        Ok(res) => res,
        Err(_) => return cut_via_ffmpeg(src, out, a, b, how),
    };
    if tracks.is_empty() || (!how.no_video && !tracks.iter().any(|t| t.video)) {
        return cut_via_ffmpeg(src, out, a, b, how);
    }

    let a = a.max(0.0);
    let mut b = b;
    if let Some(v) = tracks.iter().find(|t| t.video) {
        if let Some(last) = v.samples.last() {
            let max_t = (last.dts as f64 + last.len as f64) / v.scale as f64;
            b = b.min(max_t);
        }
    }
    if b <= a + 0.05 {
        return Err(bad("clip too short"));
    }

    let has_quantize_parts = tracks.iter().filter(|t| !t.video && t.part.is_some()).count() >= 2;
    let enabled_audio_count = tracks.iter().filter(|t| !t.video && t.part.is_none()).count();
    let is_external_multi = !has_quantize_parts && enabled_audio_count >= 2;

    if how.no_video {
        tracks.retain(|t| !t.video);
    }
    // The streams of the parts and of the full mix, before any track is dropped
    let part_idx: [Option<i32>; MAX_PARTS] = std::array::from_fn(|p| tracks.iter().find(|t| !t.video && t.part == Some(p)).map(|t| t.audio_idx));
    if how.only_mix && has_quantize_parts {
        tracks.retain(|t| t.video || t.part.is_none());
    }

    let mut temp_lead: Option<std::path::PathBuf> = None;

    // 1. Trim video track (byte-for-byte copy after first keyframe >= a; re-encode partial leading GOP if needed)
    for t in tracks.iter_mut().filter(|t| t.video) {
        let first_idx = t.samples.iter().position(|s| t.time(s) >= a - 0.002).unwrap_or(0);
        let end_idx = t.samples.iter().position(|s| t.time(s) >= b - 0.001).unwrap_or(t.samples.len());
        let first_key = (first_idx..end_idx).find(|&i| t.samples[i].key);

        let mut kept: Vec<Sample> = Vec::new();
        if let Some(fk) = first_key {
            if fk > first_idx && t.stsd.get(20..24) == Some(b"avc1") {
                // Smart-Cut: re-encode ONLY [a .. time(fk)] via GPU hardware encoder so ZERO pre-cut frames remain!
                let key_t = t.time(&t.samples[fk]);
                let lead_p = out.with_extension("lead.mp4");
                if crate::share::again(src, &lead_p, a, key_t).is_ok() {
                    if let Ok(mut lf) = File::open(&lead_p) {
                        if let Ok((_, ltracks)) = index(&mut lf) {
                            if let Some(lv) = ltracks.into_iter().find(|x| x.video && !x.samples.is_empty()) {
                                let lead_sets = avcc_sets(&lv.stsd);
                                let orig_sets = avcc_sets(&t.stsd);
                                let nom_len = t.samples.get(fk).map_or(1, |s| s.len).max(1);
                                for (li, ls) in lv.samples.into_iter().enumerate() {
                                    let mut buf = vec![0u8; ls.size as usize];
                                    lf.seek(SeekFrom::Start(ls.at))?;
                                    lf.read_exact(&mut buf)?;
                                    let own_at = t.own.len() as u64 | OWN;
                                    let mut sz = ls.size;
                                    if (li == 0 || ls.key) && !lead_sets.is_empty() && !avcc_prefix_has_sps(&buf) {
                                        t.own.extend_from_slice(&lead_sets);
                                        sz += lead_sets.len() as u32;
                                    }
                                    t.own.extend_from_slice(&buf);
                                    let scaled_len = ((ls.len as f64 * t.scale as f64 / lv.scale as f64).round() as u32).max(nom_len);
                                    kept.push(Sample { at: own_at, size: sz, dts: 0, len: scaled_len, shift: 0, key: ls.key, sets: false });
                                }
                                // Prepend original SPS/PPS to EVERY copied keyframe (not just the first!) so
                                // random seeks (Dolphin/ffmpegthumbs thumbnails, scrubbing, looping) past `fk`
                                // never decode copied IDR frames using `lead_sets` (which produced solid grey frames).
                                if fk < end_idx && !orig_sets.is_empty() {
                                    t.sets = orig_sets;
                                    let mut hdr = [0u8; 64];
                                    for mut s in t.samples[fk..end_idx].iter().copied() {
                                        if s.key {
                                            let nread = (s.size as usize).min(hdr.len());
                                            f.seek(SeekFrom::Start(s.at))?;
                                            f.read_exact(&mut hdr[..nread])?;
                                            s.sets = !avcc_prefix_has_sps(&hdr[..nread]);
                                        }
                                        kept.push(s);
                                    }
                                } else {
                                    kept.extend_from_slice(&t.samples[fk..end_idx]);
                                }
                            }
                        }
                    }
                    temp_lead = Some(lead_p);
                }
            }
            if kept.is_empty() {
                // Fallback if no partial GOP or non-H.264: start at nearest keyframe <= first_idx
                let k0 = (0..=first_idx).rev().find(|&i| t.samples[i].key).unwrap_or(0);
                kept.extend_from_slice(&t.samples[k0..end_idx]);
                for s in kept.iter_mut().take(first_idx - k0) {
                    s.len = 1; // sub-ms display time so player starts cleanly at `a`
                }
            }
        } else {
            let k0 = (0..=first_idx).rev().find(|&i| t.samples[i].key).unwrap_or(0);
            kept.extend_from_slice(&t.samples[k0..end_idx]);
        }
        let mut dts = 0u64;
        for s in &mut kept {
            s.dts = dts;
            dts += s.len as u64;
        }
        t.samples = kept;
        t.zero = 0;
    }

    // 2. Trim or remix audio tracks
    let remix = how.changed() || tracks.iter().any(|t| t.foreign()) || (is_external_multi && how.only_mix);
    if remix && !has_quantize_parts {
        // Pre-existing single- or multi-track file (OBS/ShadowPlay MP4/MKV, etc.):
        // decode all audio streams via FFmpeg, apply per-track `how.parts[k]` + `how.gain`, and emit clean AAC tracks.
        tracks.retain(|t| t.video);
        tracks.extend(decode_and_build_audio_tracks(src, a, b, how)?);
    } else if remix {
        let br = if how.bitrate > 0 { how.bitrate } else { AAC_BITRATE };
        let (decoded_parts, found) = stems(src, &part_idx, a, b);
        let mix_pcm = Some(mix(&decoded_parts, how, &found.only_mix)).filter(|m| !m.is_empty());

        for t in tracks.iter_mut().filter(|t| !t.video) {
            let pcm_opt = match t.part {
                Some(p) if p < MAX_PARTS => decoded_parts[p].as_ref().map(|v| {
                    let g = how.parts[p] * how.gain;
                    v.iter().map(|&s| louder(s, g)).collect::<Vec<f32>>()
                }),
                None => mix_pcm.clone(),
                _ => None,
            };
            let Some(pcm_f32) = pcm_opt else { t.samples.clear(); continue };
            let mut aac = Aac::with(br).map_err(|e| bad(&e))?;
            t.own.clear();
            t.samples.clear();
            t.scale = RATE as u32;
            t.zero = 0;
            // Rebuild AAC stsd
            t.stsd.clear();
            bx(&mut t.stsd, b"stsd", |m| { u32b(m, 0); u32b(m, 1); mp4a(m, br); });
            let mut buf16 = [0i16; FRAME as usize * 2];
            let mut dts = 0u64;
            for chunk in pcm_f32.chunks(FRAME as usize * 2) {
                buf16.fill(0);
                for (dst, &s) in buf16.iter_mut().zip(chunk.iter()) {
                    *dst = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
                }
                let _ = aac.encode(&buf16, &mut |enc| {
                    let at = t.own.len() as u64 | OWN;
                    t.own.extend_from_slice(enc);
                    t.samples.push(Sample { at, size: enc.len() as u32, dts, len: FRAME as u32, shift: 0, key: true, sets: false });
                    dts += FRAME as u64;
                });
            }
        }
    } else {
        for t in tracks.iter_mut().filter(|t| !t.video) {
            let (zero, scale) = (t.zero, t.scale as f64);
            t.samples.retain(|s| {
                let ts = (s.dts as i64 + s.shift as i64 - zero) as f64 / scale;
                ts >= a - 0.025 && ts < b
            });
            let mut dts = 0u64;
            for s in &mut t.samples {
                s.dts = dts;
                dts += s.len as u64;
            }
            t.zero = 0;
        }
    }

    tracks.retain(|t| !t.samples.is_empty());
    if tracks.is_empty() {
        if let Some(p) = temp_lead { let _ = std::fs::remove_file(p); }
        return Err(bad("nothing left after cut"));
    }

    // 3. Write faststart MP4 (`ftyp` + `moov` + `mdat`) atomically
    let res = write_tracks(&mut f, out, &ftyp, &tracks);
    if let Some(p) = temp_lead {
        let _ = std::fs::remove_file(p);
    }
    res
}

/// Join a transcoded video MP4 and optional audio MP4 into one faststart MP4.
pub fn join(video_src: &Path, audio_src: Option<&Path>, out: &Path) -> io::Result<()> {
    let mut vf = File::open(video_src)?;
    let (ftyp, mut tracks) = index(&mut vf)?;
    tracks.retain(|t| t.video);
    for t in &mut tracks {
        // No edit list is written, so take the delay of reordered frames out of their times.
        // Otherwise the picture is late against the sound.
        let zero = std::mem::take(&mut t.zero) as i32;
        t.samples.iter_mut().for_each(|s| s.shift -= zero);
    }
    if let Some(ap) = audio_src {
        let mut af = File::open(ap)?;
        let (_, mut atracks) = index(&mut af)?;
        atracks.retain(|t| !t.video);
        for t in &mut atracks {
            // Pull audio bytes into `t.own` so write_tracks only reads `vf`
            let mut own = Vec::new();
            for s in &mut t.samples {
                let mut b = vec![0u8; s.size as usize];
                af.seek(SeekFrom::Start(s.at))?;
                af.read_exact(&mut b)?;
                s.at = own.len() as u64 | OWN;
                own.extend_from_slice(&b);
            }
            t.own = own;
        }
        tracks.extend(atracks);
    }
    write_tracks(&mut vf, out, &ftyp, &tracks)
}

fn write_tracks(src: &mut File, out: &Path, ftyp: &[u8], tracks: &[Track]) -> io::Result<()> {
    use crate::mp4::dinf;
    use std::io::{BufWriter, Write};

    let sample_size = |t: &Track, s: &Sample| -> u32 {
        s.size + if s.sets { t.sets.len() as u32 } else { 0 }
    };
    let data_len: u64 = tracks.iter().flat_map(|t| t.samples.iter().map(move |s| sample_size(t, s) as u64)).sum();
    let long = data_len > 0xf000_0000;

    let build_moov = |base_off: u64| -> Vec<u8> {
        let dur_ms = tracks
            .iter()
            .filter_map(|t| t.samples.last().map(|s| ((s.dts + s.len as u64) * 1000 / t.scale as u64) as u32))
            .max()
            .unwrap_or(1000);
        let mut off = base_off;
        let mut track_offs = Vec::with_capacity(tracks.len());
        for t in tracks {
            track_offs.push(off);
            off += t.samples.iter().map(|s| sample_size(t, s) as u64).sum::<u64>();
        }

        let mut m = Vec::new();
        bx(&mut m, b"moov", |m| {
            bx(m, b"mvhd", |m| {
                zeros(m, 12);
                u32b(m, 1000);
                u32b(m, dur_ms);
                u32b(m, 0x10000);
                u16b(m, 0x0100);
                zeros(m, 10);
                MATRIX.iter().for_each(|x| u32b(m, *x));
                zeros(m, 24);
                u32b(m, tracks.len() as u32 + 1);
            });
            for (idx, t) in tracks.iter().enumerate() {
                let id = idx as u32 + 1;
                let t_dur: u64 = t.samples.iter().map(|s| s.len as u64).sum();
                let t_ms = (t_dur * 1000 / t.scale as u64) as u32;
                let enabled = if t.video || t.part.is_none() { 3u32 } else { 2u32 };
                bx(m, b"trak", |m| {
                    bx(m, b"tkhd", |m| {
                        u32b(m, enabled);
                        zeros(m, 8);
                        u32b(m, id);
                        u32b(m, 0);
                        u32b(m, t_ms);
                        zeros(m, 8);
                        u16b(m, 0);
                        u16b(m, if t.video { 0 } else { 1 });
                        u16b(m, if t.video { 0 } else { 0x0100 });
                        u16b(m, 0);
                        t.tkhd_matrix.iter().for_each(|x| u32b(m, *x));
                        u32b(m, t.size.0);
                        u32b(m, t.size.1);
                    });
                    bx(m, b"mdia", |m| {
                        bx(m, b"mdhd", |m| {
                            zeros(m, 12);
                            u32b(m, t.scale);
                            u32b(m, t_dur as u32);
                            u16b(m, 0x55c4);
                            u16b(m, 0);
                        });
                        m.extend_from_slice(&t.hdlr);
                        bx(m, b"minf", |m| {
                            m.extend_from_slice(&t.head);
                            dinf(m);
                            bx(m, b"stbl", |m| {
                                m.extend_from_slice(&t.stsd);
                                bx(m, b"stts", |m| {
                                    u32b(m, 0);
                                    let mut runs: Vec<(u32, u32)> = vec![];
                                    for s in &t.samples {
                                        match runs.last_mut() {
                                            Some(r) if r.1 == s.len => r.0 += 1,
                                            _ => runs.push((1, s.len)),
                                        }
                                    }
                                    u32b(m, runs.len() as u32);
                                    for (n, l) in runs { u32b(m, n); u32b(m, l); }
                                });
                                if t.video && t.samples.iter().any(|s| s.shift != 0) {
                                    bx(m, b"ctts", |m| {
                                        u32b(m, 0x0100_0000); // version 1 signed
                                        let mut runs: Vec<(u32, i32)> = vec![];
                                        for s in &t.samples {
                                            match runs.last_mut() {
                                                Some(r) if r.1 == s.shift => r.0 += 1,
                                                _ => runs.push((1, s.shift)),
                                            }
                                        }
                                        u32b(m, runs.len() as u32);
                                        for (n, sh) in runs { u32b(m, n); u32b(m, sh as u32); }
                                    });
                                }
                                if t.video {
                                    bx(m, b"stss", |m| {
                                        u32b(m, 0);
                                        let keys: Vec<u32> = t.samples.iter().enumerate().filter(|(_, s)| s.key).map(|(i, _)| i as u32 + 1).collect();
                                        u32b(m, keys.len() as u32);
                                        keys.into_iter().for_each(|k| u32b(m, k));
                                    });
                                }
                                bx(m, b"stsc", |m| {
                                    u32b(m, 0); u32b(m, 1); u32b(m, 1); u32b(m, t.samples.len() as u32); u32b(m, 1);
                                });
                                bx(m, b"stsz", |m| {
                                    u32b(m, 0); u32b(m, 0); u32b(m, t.samples.len() as u32);
                                    for s in &t.samples { u32b(m, sample_size(t, s)); }
                                });
                                bx(m, if long { b"co64" } else { b"stco" }, |m| {
                                    u32b(m, 0); u32b(m, 1);
                                    if long { m.extend_from_slice(&track_offs[idx].to_be_bytes()); } else { u32b(m, track_offs[idx] as u32); }
                                });
                            });
                        });
                    });
                    if !t.video {
                        crate::mp4::udta_name(m, &t.name);
                    }
                });
            }
        });
        m
    };

    let moov0 = build_moov(0);
    let data_start = (ftyp.len() + moov0.len() + if long { 16 } else { 8 }) as u64;
    let moov = build_moov(data_start);

    if let Some(p) = out.parent() { let _ = std::fs::create_dir_all(p); }
    let tmp = out.with_extension(format!("cut-{}.part", std::process::id()));
    {
        let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        w.write_all(ftyp)?;
        w.write_all(&moov)?;
        if long {
            w.write_all(&1u32.to_be_bytes())?;
            w.write_all(b"mdat")?;
            w.write_all(&(data_len + 16).to_be_bytes())?;
        } else {
            w.write_all(&(data_len as u32 + 8).to_be_bytes())?;
            w.write_all(b"mdat")?;
        }
        let mut buf = Vec::new();
        for t in tracks {
            for s in &t.samples {
                if s.sets && !t.sets.is_empty() {
                    w.write_all(&t.sets)?;
                }
                if s.at & OWN != 0 {
                    let at = (s.at & !OWN) as usize;
                    w.write_all(&t.own[at..at + s.size as usize])?;
                } else {
                    buf.resize(s.size as usize, 0);
                    src.seek(SeekFrom::Start(s.at))?;
                    src.read_exact(&mut buf)?;
                    w.write_all(&buf)?;
                }
            }
        }
        w.flush()?;
        w.get_ref().sync_all()?;
    }
    std::fs::rename(&tmp, out)?;
    Ok(())
}

/// Quantize wrote this file: its picture track has that name.
pub fn is_ours(src: &Path) -> bool {
    let read = || index(&mut File::open(src)?);
    read().map_or(false, |(_, t)| t.iter().any(|t| t.video && t.hdlr.windows(9).any(|w| w == b"Quantize\0")))
}

pub fn hides(src: &Path, start: bool) -> bool {
    let read = || index(&mut File::open(src)?);
    let most = if start { 1 } else { usize::MAX };
    read().map_or(false, |(_, t)| t.iter().any(|t| t.video && t.samples.iter().take(most).any(|s| (s.len as f64 / t.scale as f64) < 0.0005)))
}

pub fn is_h264(src: &Path) -> bool {
    File::open(src).and_then(|mut f| index(&mut f)).map_or(false, |x| x.1.iter().any(|t| t.video && t.stsd.get(20..24) == Some(b"avc1")))
}

#[cfg(test)]
pub fn samples(src: &Path) -> (Vec<(Vec<u8>, bool, u64)>, Vec<Vec<u8>>, Vec<u8>) {
    let mut f = File::open(src).unwrap();
    let (_, tracks) = index(&mut f).unwrap();
    let mut get = |t: &Track| -> Vec<(Vec<u8>, bool, u64)> {
        let one = t.samples[0].len as u64;
        t.samples.iter().map(|s| {
            let mut v = vec![0; s.size as usize];
            f.seek(SeekFrom::Start(s.at)).unwrap();
            f.read_exact(&mut v).unwrap();
            (v, s.key, s.dts / one)
        }).collect()
    };
    let video = tracks.iter().find(|t| t.video).unwrap();
    let mix = tracks.iter().find(|t| !t.video && t.part.is_none());
    (get(video), mix.map_or(vec![], |t| get(t).into_iter().map(|x| x.0).collect()), video.stsd.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio::{Aac, AAC_BITRATE, FRAME, RATE};
    use crate::mp4::{self, AudioInfo};

    #[test]
    fn smart_cut_leading_gop_and_discord_share() {
        let dir = std::env::temp_dir().join(format!("quantize-cut-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src.mp4");
        let cut_out = dir.join("cut.mp4");

        // Encode 90 frames @ 30fps (3.0s) with keyframes at 0 and 60 (t=2.0s)
        let (w, h, fps) = (320u32, 180u32, 30u32);
        let cap = crate::capture::Capture::dummy(w, h);
        let mut enc = crate::encoder::Encoder::new(
            &cap,
            crate::encoder::VideoCodec::H264,
            crate::encoder::EncoderSpeed::Balanced,
            w,
            h,
            fps,
            crate::encoder::RateControl::Vbr(800_000),
            60,
        )
        .unwrap();
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        let mut vframes: Vec<mp4::Frame> = Vec::new();
        let mut sps = Vec::new();
        let mut pps = Vec::new();
        for i in 0u64..90 {
            let v = ((i * 7) & 0xff) as u8;
            for px in bgra.chunks_exact_mut(4) {
                px[0] = v; px[1] = 80; px[2] = 200; px[3] = 255;
            }
            let f = crate::capture::OcFrame {
                width: w,
                height: h,
                cpu_data: bgra.as_ptr(),
                cpu_stride: w * 4,
                ..Default::default()
            };
            enc.encode_frame(&cap, &f, i, i == 0 || i == 60, &mut |pkt, pts, _key| {
                let mut avcc = Vec::new();
                let key = mp4::annexb_to_avcc(pkt, &mut avcc, &mut sps, &mut pps);
                if !avcc.is_empty() {
                    vframes.push(mp4::Frame { data: crate::ring::Data::Ram(avcc.into()), key, index: pts.max(0) as u64 });
                }
            }).unwrap();
        }
        assert!(vframes.len() >= 80, "expected >=80 encoded frames, got {}", vframes.len());

        // Encode 3 seconds of 440Hz tone into 3 AAC tracks (Quantize + Game + Voice)
        let mut aac = Aac::new().unwrap();
        let mut aframes: Vec<std::sync::Arc<[u8]>> = Vec::new();
        let mut pcm = [0i16; FRAME as usize * 2];
        for n in 0..(3 * RATE / FRAME) {
            for s in 0..FRAME as usize {
                let t = (n as usize * FRAME as usize + s) as f32 / RATE as f32;
                let v = ((t * 440.0 * std::f32::consts::TAU).sin() * 8000.0) as i16;
                pcm[s * 2] = v;
                pcm[s * 2 + 1] = v;
            }
            aac.encode(&pcm, &mut |d| aframes.push(std::sync::Arc::from(d))).unwrap();
        }
        let audio = vec![
            AudioInfo { frames: aframes.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Quantize".into() },
            AudioInfo { frames: aframes.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Game".into() },
            AudioInfo { frames: aframes, lead_ms: 0, bitrate: AAC_BITRATE, name: "Voice".into() },
        ];
        let vinfo = mp4::VideoInfo { codec: crate::encoder::VideoCodec::H264, width: w, height: h, fps, sps: &sps, pps: &pps, pps2: None };
        mp4::write(&src, &vinfo, &vframes, &audio).unwrap();
        assert!(is_ours(&src));
        assert!(is_h264(&src));

        // 1. Smart-Cut [0.5 .. 2.5] -> partial leading GOP [0.5..2.0] + lossless copy [2.0..2.5] + audio remix
        let snd = Sound { gain: 1.25, parts: [1.0, 0.5, 0.0, 1.0, 1.0, 1.0], ..Sound::SAME };
        cut(&src, &cut_out, 0.5, 2.5, &snd).unwrap();
        assert!(cut_out.exists());
        let (cw, ch, _cfps, dur, at) = crate::media::probe(&cut_out).unwrap();
        assert_eq!((cw, ch), (w, h));
        assert!(at >= 1, "expected audio tracks after remix");
        assert!((dur - 2.0).abs() < 0.35, "expected ~2.0s trimmed clip, got {dur:.2}s");
        // Verify faststart: `moov` appears before `mdat`
        let bytes = std::fs::read(&cut_out).unwrap();
        let moov_pos = bytes.windows(4).position(|x| x == b"moov").unwrap();
        let mdat_pos = bytes.windows(4).position(|x| x == b"mdat").unwrap();
        assert!(moov_pos < mdat_pos, "cut output must be faststart (moov before mdat)");
        // Verify zero H.264 decode errors across the Smart-Cut splice boundary
        let status = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&cut_out)
            .args(["-f", "null", "-"])
            .status()
            .unwrap();
        assert!(status.success(), "ffmpeg reported decode errors on Smart-Cut splice");

        // 2. Copy for Discord under 10 MB
        let (share_out, _) = crate::share::small(&src, 0.0, 3.0, &Sound::SAME, 10, &|_| true).unwrap();
        assert!(share_out.exists());
        assert!(std::fs::metadata(&share_out).unwrap().len() < 10 * 1_000_000);
        let _ = std::fs::remove_file(&share_out);

        // 3. Custom 4-track MP4 indexing, external-player track titles (`udta -> name`), & Smart-Cut remix
        let custom_src = dir.join("custom4.mp4");
        let custom_cut = dir.join("custom4_cut.mp4");
        let audio4 = vec![
            AudioInfo { frames: audio[0].frames.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Full Mix".into() },
            AudioInfo { frames: audio[0].frames.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Games".into() },
            AudioInfo { frames: audio[0].frames.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "VOIP".into() },
            AudioInfo { frames: audio[0].frames.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Media".into() },
            AudioInfo { frames: audio[0].frames.clone(), lead_ms: 0, bitrate: AAC_BITRATE, name: "Easy Effects Source".into() },
        ];
        mp4::write(&custom_src, &vinfo, &vframes, &audio4).unwrap();
        let mut f4 = File::open(&custom_src).unwrap();
        let (_, tr4) = index(&mut f4).unwrap();
        let mut parts4: Vec<(usize, &str)> = tr4.iter().filter_map(|t| t.part.map(|p| (p, t.name.as_str()))).collect();
        parts4.sort_by_key(|(p, _)| *p);
        assert_eq!(parts4, vec![(0, "Games"), (1, "VOIP"), (2, "Media"), (3, "Easy Effects Source")]);

        // Verify ffprobe sees every track title (TAG:title from `udta -> name`) for external players (VLC, mpv, Haruna)
        let probe_titles = |path: &Path| -> Vec<String> {
            let out = std::process::Command::new("ffprobe")
                .args(["-v", "error", "-select_streams", "a", "-show_entries", "stream_tags=title", "-of", "csv=p=0"])
                .arg(path)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8_lossy(&out.stdout).lines().map(|s| s.trim().to_string()).collect()
        };
        let src_titles = probe_titles(&custom_src);
        assert_eq!(src_titles, vec!["Games", "VOIP", "Media", "Easy Effects Source", "Full Mix"]);
        if let Ok(mpv_out) = std::process::Command::new("mpv")
            .args(["--no-config", "--vo=null", "--ao=null", "--frames=0"])
            .arg(&custom_src)
            .output()
        {
            let txt = format!("{}{}", String::from_utf8_lossy(&mpv_out.stdout), String::from_utf8_lossy(&mpv_out.stderr));
            println!("mpv track listing:\n{txt}");
            for expected in ["'Games'", "'VOIP'", "'Media'", "'Easy Effects Source'", "'Full Mix'"] {
                assert!(txt.contains(expected), "mpv did not display track title {expected}:\n{txt}");
            }
        }

        let snd4 = Sound { gain: 1.0, parts: [1.0, 0.4, 0.0, 0.8, 1.0, 1.0], ..Sound::SAME };
        cut(&custom_src, &custom_cut, 0.5, 2.5, &snd4).unwrap();
        let (_w4, _h4, _fps4, dur4, at4) = crate::media::probe(&custom_cut).unwrap();
        assert!(at4 == 5 && (dur4 - 2.0).abs() < 0.35, "4-track custom remix failed: at={at4} dur={dur4:.2}s");
        let cut_titles = probe_titles(&custom_cut);
        assert_eq!(cut_titles, vec!["Games", "VOIP", "Media", "Easy Effects Source", "Full Mix"]);

        // Discord export: only the full mix, made from the moved sliders
        let shared = dir.join("custom4_shared.mp4");
        cut(&custom_src, &shared, 0.5, 2.5, &Sound { only_mix: true, ..snd4 }).unwrap();
        assert_eq!(crate::media::probe(&shared).unwrap().4, 1, "the sound is lost");
        let loud = crate::media::decode_audio_range(&shared, 0, 0.0, 0.0).unwrap().iter().fold(0.0f32, |m, x| m.max(x.abs()));
        assert!(loud > 0.05, "the shared clip is silent: {loud}");

        // Closing a clip while its sound still loads must not touch freed memory
        for i in 0..24 {
            let pl = crate::media::Player::open(&custom_src, 0.0).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(i % 8 * 3));
            drop(pl);
        }

        // Also test native-res streaming Player & single-pass strip on this clip
        let mut pl = crate::media::Player::open(&custom_src, 0.0).unwrap();
        assert_eq!((pl.w, pl.h), (w, h));
        println!("Streaming Player opened {}x{} @ {:.0}fps via {}", pl.w, pl.h, pl.fps, pl.hw_decoder);
        let strip_imgs = crate::media::strip(&custom_src, 180, 6);
        assert!(strip_imgs.iter().all(|x| x.is_some()), "single-pass strip failed");
        pl.step_frame(1);
        std::thread::sleep(std::time::Duration::from_millis(40));
        pl.tick();
        let st = pl.stats();
        assert_eq!((st.w, st.h), (w, h), "expected full native resolution frame");
        drop(pl);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn preexisting_formats_and_multitrack_preview_and_cut() {
        let dir = std::env::temp_dir().join(format!("quantize-formats-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let mkv = dir.join("obs_capture.mkv");
        let webm = dir.join("browser_clip.webm");
        let avi = dir.join("legacy_clip.avi");
        let obs_mp4 = dir.join("obs_multitrack.mp4");

        // 1. OBS-style MKV with 2 named audio tracks (AAC + Opus)
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=880:sample_rate=48000:duration=2",
                "-map", "0:v", "-map", "1:a", "-map", "2:a",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a:0", "aac", "-metadata:s:a:0", "title=Game Audio",
                "-c:a:1", "libopus", "-metadata:s:a:1", "title=Discord Voice",
            ])
            .arg(&mkv)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed to generate multi-track MKV");

        // 2. WebM (VP9 or VP8 + Opus)
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=520:sample_rate=48000:duration=2",
                "-c:v", "libvpx", "-b:v", "400k",
                "-c:a", "libopus",
            ])
            .arg(&webm)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed to generate WebM");

        // 3. AVI (MPEG4 + MP3)
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=330:sample_rate=48000:duration=2",
                "-c:v", "mpeg4", "-c:a", "libmp3lame",
            ])
            .arg(&avi)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed to generate AVI");

        // 4. Pre-existing OBS/ShadowPlay MP4 with 2 enabled audio tracks (neither disabled)
        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=2",
                "-f", "lavfi", "-i", "sine=frequency=660:sample_rate=48000:duration=2",
                "-map", "0:v", "-map", "1:a", "-map", "2:a",
                "-c:v", "libx264", "-preset", "ultrafast", "-pix_fmt", "yuv420p",
                "-c:a", "aac",
                "-metadata:s:a:0", "title=Desktop",
                "-metadata:s:a:1", "title=Mic",
            ])
            .arg(&obs_mp4)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed to generate OBS MP4");

        // Verify library scan discovers all 4 formats
        let scanned = crate::media::scan(&dir);
        assert_eq!(scanned.len(), 4, "expected all 4 formats scanned, got {}", scanned.len());

        // Verify Player detects all tracks on MKV & remembers gain across toggle_part_mute
        let mut pl = crate::media::Player::open(&mkv, 0.0).expect("Player::open MKV failed");
        assert_eq!(pl.track_count, 2);
        assert!(pl.parts_present[0] && pl.parts_present[1] && !pl.parts_present[2]);
        assert_eq!(pl.part_names[0], "Game Audio");
        assert_eq!(pl.part_names[1], "Discord Voice");
        pl.part_gains[1] = 0.65;
        pl.toggle_part_mute(1);
        assert!(pl.part_gains[1] <= 0.01);
        pl.toggle_part_mute(1);
        assert!((pl.part_gains[1] - 0.65).abs() < 0.01, "unmute must restore previous track volume");
        drop(pl);

        // Verify Player opens WebM, AVI, and OBS multi-track MP4
        let pl_webm = crate::media::Player::open(&webm, 0.0).expect("Player::open WebM failed");
        assert_eq!(pl_webm.track_count, 1);
        drop(pl_webm);
        let pl_avi = crate::media::Player::open(&avi, 0.0).expect("Player::open AVI failed");
        assert_eq!(pl_avi.track_count, 1);
        drop(pl_avi);
        let pl_obs = crate::media::Player::open(&obs_mp4, 0.0).expect("Player::open OBS MP4 failed");
        assert_eq!(pl_obs.track_count, 2);
        assert_eq!(pl_obs.part_names[0], "Desktop");
        assert_eq!(pl_obs.part_names[1], "Mic");
        drop(pl_obs);

        // Verify cutting & audio track remixing works on MKV, WebM, AVI, and OBS MP4
        let remix = Sound { gain: 1.0, parts: [1.0, 0.25, 1.0, 1.0, 1.0, 1.0], ..Sound::SAME };
        for (name, src) in [("mkv", &mkv), ("webm", &webm), ("avi", &avi), ("obs_mp4", &obs_mp4)] {
            let out = dir.join(format!("out_{name}.mp4"));
            cut(src, &out, 0.2, 1.6, &remix).unwrap_or_else(|e| panic!("cut failed for {name}: {e}"));
            let (w, h, _, dur, at) = crate::media::probe(&out).unwrap_or_else(|| panic!("probe failed for {name}"));
            assert_eq!((w, h), (320, 180), "{name}");
            assert!(dur > 0.9 && dur < 2.0, "{name} dur={dur}");
            assert!(at >= 1, "{name} lost audio tracks");
            let dec = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-xerror", "-i"])
                .arg(&out)
                .args(["-f", "null", "-"])
                .status()
                .unwrap();
            assert!(dec.success(), "ffmpeg decode check failed for cut {name}");
        }

        // Verify share::small_to compresses WebM into a dedicated Compressed folder with progress
        let comp_dir = dir.join("Compressed");
        let saw_progress = std::sync::atomic::AtomicU32::new(0);
        let (comp_out, _) = crate::share::small_to(&webm, Some(&comp_dir), 0.0, 10.0, &Sound::SAME, 10, &|f| {
            if f > 0.0 {
                saw_progress.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            true
        }).expect("small_to WebM failed");
        assert!(comp_out.starts_with(&comp_dir));
        assert!(comp_out.exists());
        assert!(saw_progress.load(std::sync::atomic::Ordering::Relaxed) >= 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_cut_thumbnails_non_grey_at_all_keyframes() {
        // Multi-GOP High-profile H.264 clip (5s @ 30fps, keyframes at 0s, 2s, 4s).
        // Smart-Cut [0.5 .. 4.8] re-encodes leading GOP [0.5..2.0] and copies keyframes at 2.0s & 4.0s.
        // Every copied keyframe MUST carry original SPS/PPS so Dolphin/ffmpegthumbnailer seeking
        // past the first copied keyframe never outputs solid grey (129, 129, 129) frames.
        let dir = std::env::temp_dir().join(format!("quantize-cut-thumb-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("src_high.mp4");
        let cut_out = dir.join("cut_high.mp4");

        let st = std::process::Command::new("ffmpeg")
            .args([
                "-y", "-v", "error",
                "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=30:duration=5",
                "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000:duration=5",
                "-c:v", "libx264", "-profile:v", "high", "-preset", "ultrafast",
                "-g", "60", "-keyint_min", "60", "-sc_threshold", "0", "-bf", "0",
                "-pix_fmt", "yuv420p",
                "-c:a", "aac", "-b:a", "192k",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(st.success(), "ffmpeg failed generating High-profile source");

        cut(&src, &cut_out, 0.5, 4.8, &Sound::SAME).unwrap();

        // 1. Verify EVERY keyframe in the output MP4 begins with inline SPS (NAL type 7)
        let mut f = File::open(&cut_out).unwrap();
        let (_, tracks) = index(&mut f).unwrap();
        let vt = tracks.iter().find(|t| t.video).unwrap();
        let mut key_count = 0usize;
        for s in vt.samples.iter().filter(|s| s.key) {
            let mut hdr = vec![0u8; (s.size as usize).min(128)];
            f.seek(SeekFrom::Start(s.at)).unwrap();
            f.read_exact(&mut hdr).unwrap();
            assert!(avcc_prefix_has_sps(&hdr), "keyframe #{key_count} at dts={} missing inline SPS", s.dts);
            key_count += 1;
        }
        assert!(key_count >= 3, "expected >=3 keyframes (lead + 2 copied), got {key_count}");

        // 2. Verify zero decode errors across the entire file
        let dec = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-xerror", "-i"])
            .arg(&cut_out)
            .args(["-f", "null", "-"])
            .status()
            .unwrap();
        assert!(dec.success(), "ffmpeg reported decode errors on Smart-Cut output");

        // 3. If `ffmpegthumbnailer` is installed, verify thumbnails at 0%, 10%, 20%, 50%, 80% are non-grey!
        if std::process::Command::new("ffmpegthumbnailer").arg("-v").output().is_ok() {
            for pct in ["0%", "10%", "20%", "50%", "80%"] {
                let thumb_p = dir.join(format!("thumb_{}.png", pct.trim_end_matches('%')));
                let r = std::process::Command::new("ffmpegthumbnailer")
                    .args(["-i"])
                    .arg(&cut_out)
                    .args(["-o"])
                    .arg(&thumb_p)
                    .args(["-s", "128", "-t", pct])
                    .status()
                    .unwrap();
                assert!(r.success(), "ffmpegthumbnailer failed at {pct}");
                let raw = std::process::Command::new("ffmpeg")
                    .args(["-v", "error", "-i"])
                    .arg(&thumb_p)
                    .args(["-f", "rawvideo", "-pix_fmt", "rgb24", "-"])
                    .output()
                    .unwrap();
                assert!(!raw.stdout.is_empty());
                let mn = *raw.stdout.iter().min().unwrap();
                let mx = *raw.stdout.iter().max().unwrap();
                assert!(mx - mn > 20, "thumbnail at {pct} is flat/grey (min={mn}, max={mx})");
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
