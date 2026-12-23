//! データグラムの形式（すべてビッグエンディアン）。

use alloc::vec::Vec;

use hmac::{Hmac, Mac};
use sha2::Sha256;

/// 1つのデータグラムで運ぶ TS の最大（188 バイト × 7）。
pub const MAX_PAYLOAD: usize = 188 * 7;
/// データグラムの最大。
pub const MAX_DATAGRAM: usize = DATA_HEADER + MAX_PAYLOAD;
/// カメラIDの最大の長さ（Server の設定と同じ）。
pub const MAX_ID: usize = 32;
/// 1つの再送要求に入れる範囲の数。
pub const MAX_NACK_RANGES: usize = 64;

pub(crate) const DATA_HEADER: usize = 20;
/// 偽の送信元を使った増幅に使われないよう、HELLO は返事（CHALLENGE）より大きくする。
const HELLO_LEN: usize = 72;

const MAGIC: [u8; 2] = [0xA7, 0x4C];
pub const VERSION: u8 = 1;

const T_HELLO: u8 = 1;
const T_CHALLENGE: u8 = 2;
const T_AUTH: u8 = 3;
const T_ACCEPT: u8 = 4;
const T_REJECT: u8 = 5;
const T_DATA: u8 = 6;
const T_NACK: u8 = 7;
const T_PING: u8 = 8;
const T_PONG: u8 = 9;

pub type Nonce = [u8; 16];
pub type Tag = [u8; 32];

/// 認証の結果、断った理由。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    /// カメラIDがないかキーが違う（どちらかは機器に知らせない）
    Unauthorized,
    /// この Server ではまだ受けられない
    Unavailable,
    /// 方式の版が合わない
    Version,
}

impl RejectReason {
    fn code(self) -> u8 {
        match self {
            RejectReason::Unauthorized => 1,
            RejectReason::Unavailable => 2,
            RejectReason::Version => 3,
        }
    }
    fn from_code(c: u8) -> Self {
        match c {
            2 => RejectReason::Unavailable,
            3 => RejectReason::Version,
            _ => RejectReason::Unauthorized,
        }
    }
}

/// 機器の状態（1秒ごとに PING で届く）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DeviceStatus {
    pub uptime_s: u32,
    /// HDMI の映像を受けている
    pub hdmi_locked: bool,
    pub audio: bool,
    pub width: u16,
    pub height: u16,
    /// fps × 100
    pub fps_x100: u16,
    /// 圧縮後の映像（kbps）
    pub video_kbps: u32,
    /// チップの温度（℃ × 10）。測れなければ `i16::MIN`
    pub temp_x10: i16,
    /// 圧縮が間に合わずに捨てたフレーム（累計）
    pub dropped_frames: u32,
    /// 送信バッファーの使用率（%）
    pub buffer_percent: u8,
    /// 再送したデータグラム（累計）
    pub retransmitted: u32,
    /// バッファーがあふれて捨てたデータグラム（累計）
    pub overflowed: u32,
    /// Server との往復時間（ミリ秒）
    pub rtt_ms: u16,
}

const STATUS_LEN: usize = 32;

/// 再送要求の範囲（先頭の連番と個数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NackRange {
    pub first: u32,
    pub count: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet<'a> {
    Hello {
        version: u8,
        client: Nonce,
        id: &'a str,
    },
    Challenge {
        client: Nonce,
        server: Nonce,
    },
    Auth {
        client: Nonce,
        server: Nonce,
        id: &'a str,
        tag: Tag,
    },
    Accept {
        client: Nonce,
        session: u64,
        latency_ms: u16,
        tag: Tag,
    },
    Reject {
        client: Nonce,
        reason: RejectReason,
    },
    Data {
        session: u64,
        seq: u32,
        retransmit: bool,
        time_ms: u32,
        payload: &'a [u8],
    },
    Nack {
        session: u64,
        ranges: Vec<NackRange>,
    },
    Ping {
        session: u64,
        time_ms: u32,
        /// 次に送る新しい連番（最後のデータが失われたことに気付くため）
        next_seq: u32,
        status: DeviceStatus,
    },
    Pong {
        session: u64,
        time_ms: u32,
    },
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.0.len() < n {
            return None;
        }
        let (a, b) = self.0.split_at(n);
        self.0 = b;
        Some(a)
    }
    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.take(N)?.try_into().ok()
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.array::<1>()?[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.array().map(u16::from_be_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.array().map(u32::from_be_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.array().map(u64::from_be_bytes)
    }
    fn id(&mut self) -> Option<&'a str> {
        let n = usize::from(self.u8()?);
        if n == 0 || n > MAX_ID {
            return None;
        }
        core::str::from_utf8(self.take(n)?).ok()
    }
}

fn header(out: &mut Vec<u8>, kind: u8, flags: u8) {
    out.clear();
    out.extend_from_slice(&MAGIC);
    out.push(kind);
    out.push(flags);
}

fn put_id(out: &mut Vec<u8>, id: &str) {
    let id = &id.as_bytes()[..id.len().min(MAX_ID)];
    out.push(id.len() as u8);
    out.extend_from_slice(id);
}

/// DATA を組み立てる（送信のたびに確保しないよう、借用だけで済ませる）。
pub(crate) fn encode_data(
    out: &mut Vec<u8>,
    session: u64,
    seq: u32,
    retransmit: bool,
    time_ms: u32,
    payload: &[u8],
) {
    header(out, T_DATA, u8::from(retransmit));
    out.extend_from_slice(&session.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(&time_ms.to_be_bytes());
    out.extend_from_slice(payload);
}

impl<'a> Packet<'a> {
    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            Packet::Hello {
                version,
                client,
                id,
            } => {
                header(out, T_HELLO, *version);
                out.extend_from_slice(client);
                put_id(out, id);
                out.resize(HELLO_LEN, 0);
            }
            Packet::Challenge { client, server } => {
                header(out, T_CHALLENGE, 0);
                out.extend_from_slice(client);
                out.extend_from_slice(server);
            }
            Packet::Auth {
                client,
                server,
                id,
                tag,
            } => {
                header(out, T_AUTH, 0);
                out.extend_from_slice(client);
                out.extend_from_slice(server);
                out.extend_from_slice(tag);
                put_id(out, id);
            }
            Packet::Accept {
                client,
                session,
                latency_ms,
                tag,
            } => {
                header(out, T_ACCEPT, 0);
                out.extend_from_slice(client);
                out.extend_from_slice(&session.to_be_bytes());
                out.extend_from_slice(&latency_ms.to_be_bytes());
                out.extend_from_slice(tag);
            }
            Packet::Reject { client, reason } => {
                header(out, T_REJECT, reason.code());
                out.extend_from_slice(client);
            }
            Packet::Data {
                session,
                seq,
                retransmit,
                time_ms,
                payload,
            } => encode_data(out, *session, *seq, *retransmit, *time_ms, payload),
            Packet::Nack { session, ranges } => {
                let ranges = &ranges[..ranges.len().min(MAX_NACK_RANGES)];
                header(out, T_NACK, ranges.len() as u8);
                out.extend_from_slice(&session.to_be_bytes());
                for r in ranges {
                    out.extend_from_slice(&r.first.to_be_bytes());
                    out.extend_from_slice(&r.count.to_be_bytes());
                }
            }
            Packet::Ping {
                session,
                time_ms,
                next_seq,
                status: s,
            } => {
                let flags = u8::from(s.hdmi_locked) | (u8::from(s.audio) << 1);
                header(out, T_PING, flags);
                out.extend_from_slice(&session.to_be_bytes());
                out.extend_from_slice(&time_ms.to_be_bytes());
                out.extend_from_slice(&next_seq.to_be_bytes());
                let start = out.len();
                out.extend_from_slice(&s.uptime_s.to_be_bytes());
                out.extend_from_slice(&s.width.to_be_bytes());
                out.extend_from_slice(&s.height.to_be_bytes());
                out.extend_from_slice(&s.fps_x100.to_be_bytes());
                out.extend_from_slice(&s.temp_x10.to_be_bytes());
                out.extend_from_slice(&s.video_kbps.to_be_bytes());
                out.extend_from_slice(&s.dropped_frames.to_be_bytes());
                out.extend_from_slice(&s.retransmitted.to_be_bytes());
                out.extend_from_slice(&s.overflowed.to_be_bytes());
                out.extend_from_slice(&s.rtt_ms.to_be_bytes());
                out.push(s.buffer_percent);
                out.push(0);
                debug_assert_eq!(out.len() - start, STATUS_LEN);
            }
            Packet::Pong { session, time_ms } => {
                header(out, T_PONG, 0);
                out.extend_from_slice(&session.to_be_bytes());
                out.extend_from_slice(&time_ms.to_be_bytes());
            }
        }
    }

    /// 解釈できないものは None（捨てる）。
    pub fn decode(data: &'a [u8]) -> Option<Packet<'a>> {
        let mut r = Reader(data);
        if r.array::<2>()? != MAGIC {
            return None;
        }
        let kind = r.u8()?;
        let flags = r.u8()?;
        Some(match kind {
            T_HELLO => {
                if data.len() < HELLO_LEN {
                    return None;
                }
                Packet::Hello {
                    version: flags,
                    client: r.array()?,
                    id: r.id()?,
                }
            }
            T_CHALLENGE => Packet::Challenge {
                client: r.array()?,
                server: r.array()?,
            },
            T_AUTH => {
                let client = r.array()?;
                let server = r.array()?;
                let tag = r.array()?;
                Packet::Auth {
                    client,
                    server,
                    id: r.id()?,
                    tag,
                }
            }
            T_ACCEPT => Packet::Accept {
                client: r.array()?,
                session: r.u64()?,
                latency_ms: r.u16()?,
                tag: r.array()?,
            },
            T_REJECT => Packet::Reject {
                client: r.array()?,
                reason: RejectReason::from_code(flags),
            },
            T_DATA => {
                let session = r.u64()?;
                let seq = r.u32()?;
                let time_ms = r.u32()?;
                if r.0.is_empty() || r.0.len() > MAX_PAYLOAD || r.0.len() % 188 != 0 {
                    return None;
                }
                Packet::Data {
                    session,
                    seq,
                    retransmit: flags & 1 != 0,
                    time_ms,
                    payload: r.0,
                }
            }
            T_NACK => {
                let session = r.u64()?;
                let n = usize::from(flags);
                if n == 0 || n > MAX_NACK_RANGES {
                    return None;
                }
                let mut ranges = Vec::with_capacity(n);
                for _ in 0..n {
                    ranges.push(NackRange {
                        first: r.u32()?,
                        count: r.u16()?,
                    });
                }
                Packet::Nack { session, ranges }
            }
            T_PING => Packet::Ping {
                session: r.u64()?,
                time_ms: r.u32()?,
                next_seq: r.u32()?,
                status: DeviceStatus {
                    hdmi_locked: flags & 1 != 0,
                    audio: flags & 2 != 0,
                    uptime_s: r.u32()?,
                    width: r.u16()?,
                    height: r.u16()?,
                    fps_x100: r.u16()?,
                    temp_x10: r.u16()? as i16,
                    video_kbps: r.u32()?,
                    dropped_frames: r.u32()?,
                    retransmitted: r.u32()?,
                    overflowed: r.u32()?,
                    rtt_ms: r.u16()?,
                    buffer_percent: r.u8()?,
                },
            },
            T_PONG => Packet::Pong {
                session: r.u64()?,
                time_ms: r.u32()?,
            },
            _ => return None,
        })
    }
}

fn mac(key: &[u8], parts: &[&[u8]]) -> Hmac<Sha256> {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("HMAC は任意長の鍵を受け付ける");
    for p in parts {
        // 長さを入れ、連結の仕方で同じ入力にならないようにする。
        m.update(&(p.len() as u32).to_be_bytes());
        m.update(p);
    }
    m
}

pub(crate) fn tag(key: &[u8], parts: &[&[u8]]) -> Tag {
    mac(key, parts).finalize().into_bytes().into()
}

/// 定数時間で比較する。
pub(crate) fn verify(key: &[u8], parts: &[&[u8]], tag: &Tag) -> bool {
    mac(key, parts).verify_slice(tag).is_ok()
}

pub(crate) const LABEL_AUTH: &[u8] = b"amore-link-1 auth";
pub(crate) const LABEL_ACCEPT: &[u8] = b"amore-link-1 accept";
pub(crate) const LABEL_COOKIE: &[u8] = b"amore-link-1 cookie";

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn round_trip(p: Packet<'_>) {
        let mut buf = Vec::new();
        p.encode(&mut buf);
        assert!(buf.len() <= MAX_DATAGRAM);
        assert_eq!(Packet::decode(&buf), Some(p.clone()), "{p:?}");
        // 途中で切れたものは、落ちずに捨てる（DATA は中身の長さで判定する）。
        for n in 0..buf.len() {
            let cut = Packet::decode(&buf[..n]);
            assert!(cut.is_none() || matches!(p, Packet::Data { .. }) || n + 1 == buf.len());
        }
    }

    #[test]
    fn round_trips_every_packet() {
        let (c, s, t) = ([1; 16], [2; 16], [3; 32]);
        round_trip(Packet::Hello {
            version: VERSION,
            client: c,
            id: "cam1",
        });
        round_trip(Packet::Challenge {
            client: c,
            server: s,
        });
        round_trip(Packet::Auth {
            client: c,
            server: s,
            id: "cam1",
            tag: t,
        });
        round_trip(Packet::Accept {
            client: c,
            session: 9,
            latency_ms: 120,
            tag: t,
        });
        round_trip(Packet::Reject {
            client: c,
            reason: RejectReason::Unavailable,
        });
        round_trip(Packet::Data {
            session: 1,
            seq: 2,
            retransmit: true,
            time_ms: 3,
            payload: &[0x47; 376],
        });
        round_trip(Packet::Nack {
            session: 1,
            ranges: vec![NackRange { first: 5, count: 2 }],
        });
        round_trip(Packet::Ping {
            session: 1,
            time_ms: 2,
            next_seq: 3,
            status: DeviceStatus {
                hdmi_locked: true,
                temp_x10: -55,
                width: 1920,
                rtt_ms: 4,
                buffer_percent: 7,
                ..Default::default()
            },
        });
        round_trip(Packet::Pong {
            session: 1,
            time_ms: 2,
        });
    }

    #[test]
    fn rejects_garbage() {
        assert_eq!(Packet::decode(b""), None);
        assert_eq!(Packet::decode(b"GET / HTTP/1.1"), None);
        assert_eq!(Packet::decode(&[0xA7, 0x4C, 200, 0]), None);
        // TS の長さでない DATA
        let mut buf = Vec::new();
        encode_data(&mut buf, 1, 1, false, 0, &[0; 100]);
        assert_eq!(Packet::decode(&buf), None);
    }

    #[test]
    fn challenge_is_smaller_than_hello() {
        let mut hello = Vec::new();
        Packet::Hello {
            version: 1,
            client: [0; 16],
            id: "c",
        }
        .encode(&mut hello);
        let mut challenge = Vec::new();
        Packet::Challenge {
            client: [0; 16],
            server: [0; 16],
        }
        .encode(&mut challenge);
        assert!(challenge.len() < hello.len());
    }
}
