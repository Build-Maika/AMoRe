//! H.264（Annex B）と AAC（ADTS）を MPEG-TS にする。
//!
//! 出力は 188 バイトの TS を最大7つ（1316 バイト）まとめた塊。1フレームの終わりで必ず区切るため、
//! 次のフレームを待つ遅延は生じない。B フレームは扱わない（PTS = DTS）。
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

const TS: usize = 188;
/// 出力の塊の最大。
pub const CHUNK: usize = TS * 7;

const PID_PMT: u16 = 0x1000;
const PID_VIDEO: u16 = 0x0100;
const PID_AUDIO: u16 = 0x0101;
/// PCR に対する PTS の余裕（90kHz。40ms）。
const PTS_OFFSET: u64 = 3600;
const PTS_MASK: u64 = (1 << 33) - 1;

const AUD: [u8; 6] = [0, 0, 0, 1, 9, 0xF0];

fn crc32(data: &[u8]) -> u32 {
    let mut crc = u32::MAX;
    for b in data {
        crc ^= u32::from(*b) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
    }
    crc
}

/// Annex B の NAL を（開始コードを含む範囲, 種別）で列挙する。
/// `slices_only_first` なら最初のスライスで打ち切る（大きなフレームを最後まで調べない）。
fn nals(au: &[u8], stop_at_slice: bool) -> Vec<(usize, usize, u8)> {
    let mut out: Vec<(usize, usize, u8)> = Vec::new();
    let mut i = 0;
    while i + 3 < au.len() {
        // 3バイト目が 2 以上なら、この位置から開始コードは始まらない。
        if au[i + 2] > 1 {
            i += 3;
            continue;
        }
        if au[i] == 0 && au[i + 1] == 0 && au[i + 2] == 1 {
            let start = if i > 0 && au[i - 1] == 0 { i - 1 } else { i };
            if let Some(last) = out.last_mut() {
                last.1 = start;
            }
            let kind = au[i + 3] & 0x1F;
            out.push((start, au.len(), kind));
            if stop_at_slice && matches!(kind, 1..=5) {
                break;
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    out
}

/// このフレームが IDR か。
pub fn is_idr(au: &[u8]) -> bool {
    nals(au, true).iter().any(|n| n.2 == 5)
}

/// 出力をまとめる。
struct Out<'a> {
    buf: [u8; CHUNK],
    len: usize,
    emit: &'a mut dyn FnMut(&[u8]),
}

impl Out<'_> {
    fn packet(&mut self) -> &mut [u8] {
        if self.len == CHUNK {
            self.flush();
        }
        let at = self.len;
        self.len += TS;
        &mut self.buf[at..at + TS]
    }
    fn flush(&mut self) {
        if self.len > 0 {
            (self.emit)(&self.buf[..self.len]);
            self.len = 0;
        }
    }
}

#[derive(Default)]
struct Cc(u8);
impl Cc {
    fn next(&mut self) -> u8 {
        let v = self.0;
        self.0 = (v + 1) & 0x0F;
        v
    }
}

pub struct Muxer {
    audio: bool,
    cc_pat: Cc,
    cc_pmt: Cc,
    cc_video: Cc,
    cc_audio: Cc,
    /// 直近の SPS・PPS（開始コードを含む）。IDR に付いていなければ補う
    params: Vec<u8>,
}

impl Muxer {
    /// `audio` が true なら、AAC の音声があることを PMT に書く。
    pub fn new(audio: bool) -> Self {
        Self {
            audio,
            cc_pat: Cc::default(),
            cc_pmt: Cc::default(),
            cc_video: Cc::default(),
            cc_audio: Cc::default(),
            params: Vec::new(),
        }
    }

    fn section(out: &mut Out<'_>, pid: u16, cc: u8, table: &[u8]) {
        let p = out.packet();
        p.fill(0xFF);
        p[0] = 0x47;
        p[1] = 0x40 | (pid >> 8) as u8;
        p[2] = pid as u8;
        p[3] = 0x10 | cc;
        p[4] = 0;
        p[5..5 + table.len()].copy_from_slice(table);
        let crc = crc32(table).to_be_bytes();
        p[5 + table.len()..9 + table.len()].copy_from_slice(&crc);
    }

    fn tables(&mut self, out: &mut Out<'_>) {
        let pmt = PID_PMT.to_be_bytes();
        let pat = [
            0x00,
            0xB0,
            13,
            0,
            1,
            0xC1,
            0,
            0,
            0,
            1,
            0xE0 | pmt[0],
            pmt[1],
        ];
        Self::section(out, 0, self.cc_pat.next(), &pat);

        let v = PID_VIDEO.to_be_bytes();
        let a = PID_AUDIO.to_be_bytes();
        let mut table = [0u8; 22];
        let len = if self.audio { 22 } else { 17 };
        table[..17].copy_from_slice(&[
            0x02,
            0xB0,
            (len - 3 + 4) as u8,
            0,
            1,
            0xC1,
            0,
            0,
            0xE0 | v[0],
            v[1],
            0xF0,
            0,
            0x1B,
            0xE0 | v[0],
            v[1],
            0xF0,
            0,
        ]);
        table[17..].copy_from_slice(&[0x0F, 0xE0 | a[0], a[1], 0xF0, 0]);
        Self::section(out, PID_PMT, self.cc_pmt.next(), &table[..len]);
    }

    /// PES を TS に分ける。`parts` はつながった1つのデータとして扱う（コピーを減らすため）。
    fn pes(
        out: &mut Out<'_>,
        pid: u16,
        cc: &mut Cc,
        parts: &[&[u8]],
        pcr: Option<u64>,
        random_access: bool,
    ) {
        let mut remaining: usize = parts.iter().map(|p| p.len()).sum();
        let mut part = 0;
        let mut offset = 0;
        let mut first = true;
        while remaining > 0 {
            let p = out.packet();
            p[0] = 0x47;
            p[1] = (if first { 0x40 } else { 0 }) | (pid >> 8) as u8;
            p[2] = pid as u8;
            // アダプテーションフィールド（長さの1バイトを含む長さ）
            let mut af = match (first, pcr) {
                (true, Some(_)) => 8,
                (true, None) if random_access => 2,
                _ => 0,
            };
            let meaningful = af;
            if remaining < TS - 4 - af {
                af = TS - 4 - remaining;
            }
            p[3] = (if af > 0 { 0x30 } else { 0x10 }) | cc.next();
            if af > 0 {
                p[4] = (af - 1) as u8;
                if af > 1 {
                    p[5] = 0;
                    p[6..4 + af].fill(0xFF);
                }
                if meaningful > 0 {
                    p[5] = if random_access { 0x40 } else { 0 };
                    if let Some(pcr) = pcr {
                        p[5] |= 0x10;
                        let base = pcr & PTS_MASK;
                        p[6] = (base >> 25) as u8;
                        p[7] = (base >> 17) as u8;
                        p[8] = (base >> 9) as u8;
                        p[9] = (base >> 1) as u8;
                        p[10] = ((base & 1) << 7) as u8 | 0x7E;
                        p[11] = 0;
                    }
                }
            }
            let mut at = 4 + af;
            remaining -= TS - at;
            while at < TS {
                let src = &parts[part][offset..];
                let n = src.len().min(TS - at);
                p[at..at + n].copy_from_slice(&src[..n]);
                at += n;
                offset += n;
                if offset == parts[part].len() {
                    part += 1;
                    offset = 0;
                }
            }
            first = false;
        }
    }

    fn pes_header(stream: u8, len: usize, pts: u64) -> [u8; 14] {
        let pts = (pts + PTS_OFFSET) & PTS_MASK;
        // 映像は長さを 0（不定）にできる。
        let len = if stream == 0xE0 { 0 } else { len as u16 + 8 }.to_be_bytes();
        [
            0,
            0,
            1,
            stream,
            len[0],
            len[1],
            0x84, // データの先頭がアクセスユニットの先頭
            0x80, // PTS だけ
            5,
            0x21 | ((pts >> 29) & 0x0E) as u8,
            (pts >> 22) as u8,
            0x01 | ((pts >> 14) & 0xFE) as u8,
            (pts >> 7) as u8,
            0x01 | ((pts << 1) & 0xFE) as u8,
        ]
    }

    /// 1フレーム（Annex B）を出力する。`pts` は 90kHz。戻り値は IDR だったか。
    pub fn video(&mut self, au: &[u8], pts: u64, emit: &mut dyn FnMut(&[u8])) -> bool {
        let list = nals(au, true);
        let idr = list.iter().any(|n| n.2 == 5);
        let has = |kind| list.iter().any(|n| n.2 == kind);
        let (has_aud, has_params) = (has(9), has(7) && has(8));
        if has_params {
            self.params.clear();
            for n in list.iter().filter(|n| matches!(n.2, 7 | 8)) {
                self.params.extend_from_slice(&au[n.0..n.1]);
            }
        }
        let mut out = Out {
            buf: [0; CHUNK],
            len: 0,
            emit,
        };
        if idr {
            self.tables(&mut out);
        }
        let header = Self::pes_header(0xE0, 0, pts);
        // AUD は必ずフレームの先頭に置く（既にあればその後ろに SPS・PPS を入れる）。
        let aud_end = if has_aud { list[0].1.min(au.len()) } else { 0 };
        let (aud, rest): (&[u8], &[u8]) = if has_aud && list[0].2 == 9 {
            au.split_at(aud_end)
        } else {
            (&AUD, au)
        };
        let params: &[u8] = if idr && !has_params {
            &self.params
        } else {
            &[]
        };
        let parts: [&[u8]; 4] = [&header, aud, params, rest];
        let mut used: [&[u8]; 4] = [&[]; 4];
        let mut n = 0;
        for p in parts.into_iter().filter(|p| !p.is_empty()) {
            used[n] = p;
            n += 1;
        }
        Self::pes(
            &mut out,
            PID_VIDEO,
            &mut self.cc_video,
            &used[..n],
            Some(pts),
            idr,
        );
        out.flush();
        idr
    }

    /// AAC（ADTS 付き。1つ以上のフレーム）を出力する。
    pub fn audio(&mut self, adts: &[u8], pts: u64, emit: &mut dyn FnMut(&[u8])) {
        if !self.audio || adts.is_empty() || adts.len() > 60_000 {
            return;
        }
        let mut out = Out {
            buf: [0; CHUNK],
            len: 0,
            emit,
        };
        let header = Self::pes_header(0xC0, adts.len(), pts);
        Self::pes(
            &mut out,
            PID_AUDIO,
            &mut self.cc_audio,
            &[&header, adts],
            None,
            true,
        );
        out.flush();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn mux(f: impl FnOnce(&mut Muxer, &mut dyn FnMut(&[u8]))) -> Vec<u8> {
        let mut m = Muxer::new(true);
        let mut out = Vec::new();
        f(&mut m, &mut |c| {
            assert!(!c.is_empty() && c.len() <= CHUNK && c.len() % TS == 0);
            out.extend_from_slice(c);
        });
        out
    }

    /// PID の中身（PES）を取り出す。
    fn demux(ts: &[u8], pid: u16) -> Vec<u8> {
        let mut out = Vec::new();
        let mut cc = None;
        for p in ts.chunks(TS) {
            assert_eq!(p[0], 0x47);
            if u16::from_be_bytes([p[1] & 0x1F, p[2]]) != pid {
                continue;
            }
            let c = p[3] & 15;
            assert!(cc.is_none_or(|x: u8| (x + 1) & 15 == c), "連続番号");
            cc = Some(c);
            let at = if p[3] & 0x20 != 0 {
                5 + usize::from(p[4])
            } else {
                4
            };
            out.extend_from_slice(&p[at..]);
        }
        out
    }

    fn slice(kind: u8, len: usize) -> Vec<u8> {
        let mut v = vec![0, 0, 0, 1, kind];
        v.extend((0..len).map(|i| (i % 250) as u8 + 2));
        v
    }

    #[test]
    fn keeps_payload_for_every_length() {
        // 詰め物の境目（残り 0・1・2 バイトなど）を全部通る。
        for len in 0..600 {
            let au = slice(1, len);
            let ts = mux(|m, e| {
                m.video(&au, 900, e);
            });
            let pes = demux(&ts, PID_VIDEO);
            assert_eq!(&pes[14..20], &AUD);
            assert_eq!(&pes[20..], &au[..], "長さ {len}");
            let ts = mux(|m, e| m.audio(&au, 900, e));
            assert_eq!(&demux(&ts, PID_AUDIO)[14..], &au[..], "音声 {len}");
        }
    }

    #[test]
    fn repeats_parameters_and_tables_on_idr() {
        let sps = slice(7, 10);
        let pps = slice(8, 4);
        let idr = slice(5, 3000);
        let first = [&sps[..], &pps, &idr].concat();
        let mut m = Muxer::new(false);
        let mut ts = Vec::new();
        assert!(m.video(&first, 0, &mut |c| ts.extend_from_slice(c)));
        assert!(!m.video(&slice(1, 50), 3000, &mut |_| {}));
        // 2つ目の IDR には SPS・PPS が付いていない。
        let mut ts = Vec::new();
        assert!(m.video(&idr, 6000, &mut |c| ts.extend_from_slice(c)));
        assert_eq!(&ts[..3], &[0x47, 0x40, 0], "PAT から始まる");
        let pes = demux(&ts, PID_VIDEO);
        assert_eq!(&pes[20..], &first[..]);
    }

    #[test]
    fn keeps_an_existing_aud_first() {
        let aud = [0, 0, 0, 1, 9, 0x10];
        let au = [&aud[..], &slice(1, 20)].concat();
        let ts = mux(|m, e| {
            m.video(&au, 0, e);
        });
        assert_eq!(&demux(&ts, PID_VIDEO)[14..], &au[..]);
    }

    #[test]
    fn detects_idr() {
        assert!(is_idr(&[&slice(7, 9)[..], &slice(5, 9)].concat()));
        assert!(!is_idr(&slice(1, 9)));
        assert!(!is_idr(&[]));
        assert!(!is_idr(&[0, 0, 1]));
    }

    #[test]
    fn crc_matches_known_pat() {
        // 標準の検査値
        assert_eq!(crc32(b"123456789"), 0x0376_E6E7);
    }
}
