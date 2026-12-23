//! 機器側：認証・送信・再送・再接続。

use alloc::collections::{BTreeSet, VecDeque};
use alloc::string::String;
use alloc::vec::Vec;

use crate::wire::{
    encode_data, tag, verify, DeviceStatus, Nonce, Packet, RejectReason, LABEL_ACCEPT, LABEL_AUTH,
    MAX_PAYLOAD, VERSION,
};
use crate::Millis;

/// 認証の返事を待つ時間。
const HANDSHAKE_TIMEOUT: Millis = 1000;
/// Server から何も届かなければ切断とみなす時間。
const DEAD_AFTER: Millis = 3000;
const PING_INTERVAL: Millis = 1000;
/// 送るデータがないときも、最後のデータの欠けに早く気付いてもらうための PING。
const TAIL_PING_AFTER: Millis = 20;
/// 再接続の間隔（最後の値を繰り返す）。
const BACKOFF: [Millis; 4] = [500, 1000, 2000, 4000];

// キーがログに出ないよう Debug は付けない。
#[derive(Clone)]
pub struct SenderConfig {
    pub id: String,
    pub key: Vec<u8>,
    /// 保持するデータグラムの数（再送と、送信待ちに使う）
    pub capacity: usize,
    /// 送信の速さの上限（kbps）。IDR の塊を一度に送って途中の機器であふれさせないため
    pub pace_kbps: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SenderState {
    /// 再接続を待っている
    Waiting,
    /// 認証中
    Connecting,
    Streaming,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResult {
    Queued,
    /// 接続していないか、あふれた後で次の IDR を待っている（捨てた）
    Skipped,
    /// あふれた。未送信を捨てたので、エンコーダーに IDR を求める
    Overflow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SenderStats {
    pub sent: u32,
    pub retransmitted: u32,
    pub overflowed: u32,
    pub connects: u32,
    pub rtt_ms: u16,
}

enum Phase {
    Waiting {
        until: Millis,
    },
    Hello {
        client: Nonce,
        sent: Option<Millis>,
    },
    Auth {
        client: Nonce,
        server: Nonce,
        since: Millis,
        send: bool,
    },
    Streaming(Session),
}

struct Session {
    id: u64,
    last_heard: Millis,
    last_ping: Option<Millis>,
    last_data: Millis,
    tail_pinged: bool,
}

struct Slot {
    time_ms: u32,
    len: u16,
    data: [u8; MAX_PAYLOAD],
}

pub struct Sender {
    cfg: SenderConfig,
    phase: Phase,
    /// 送信済み（再送用）と未送信。先頭の連番は `first`
    slots: VecDeque<Slot>,
    first: u32,
    /// 次に送る新しい連番
    next: u32,
    resend: BTreeSet<u32>,
    /// 次の IDR まで受け付けない
    wait_idr: bool,
    idr_wanted: bool,
    /// 送ってよい量（バイト × 1000 / ミリ秒の端数を含む）
    credit: u64,
    credit_at: Millis,
    attempts: usize,
    last_reject: Option<RejectReason>,
    stats: SenderStats,
}

impl Sender {
    pub fn new(cfg: SenderConfig) -> Self {
        let capacity = cfg.capacity.max(16);
        Self {
            cfg: SenderConfig { capacity, ..cfg },
            phase: Phase::Waiting { until: 0 },
            slots: VecDeque::with_capacity(capacity),
            first: 0,
            next: 0,
            resend: BTreeSet::new(),
            wait_idr: true,
            idr_wanted: false,
            credit: 0,
            credit_at: 0,
            attempts: 0,
            last_reject: None,
            stats: SenderStats::default(),
        }
    }

    pub fn state(&self) -> SenderState {
        match self.phase {
            Phase::Waiting { .. } => SenderState::Waiting,
            Phase::Hello { .. } | Phase::Auth { .. } => SenderState::Connecting,
            Phase::Streaming(_) => SenderState::Streaming,
        }
    }

    pub fn stats(&self) -> SenderStats {
        self.stats
    }

    /// 直前の接続を断られた理由（接続できたら消える）。
    pub fn last_reject(&self) -> Option<RejectReason> {
        self.last_reject
    }

    /// エンコーダーに IDR を求めるべきか（1回だけ true を返す）。
    pub fn take_idr_request(&mut self) -> bool {
        core::mem::take(&mut self.idr_wanted)
    }

    fn unsent(&self) -> usize {
        self.slots.len() - self.next.wrapping_sub(self.first) as usize
    }

    /// 未送信がバッファーに占める割合（%）。
    pub fn buffer_percent(&self) -> u8 {
        (self.unsent() * 100 / self.cfg.capacity).min(100) as u8
    }

    /// 今、フレームを受け付けるか。受け付けないフレームは TS にもしない（連続番号を飛ばさないため）。
    pub fn accepts(&self, idr: bool) -> bool {
        matches!(self.phase, Phase::Streaming(_)) && (idr || !self.wait_idr)
    }

    /// TS を1つ（188 の倍数で最大 1316 バイト）積む。`idr` は IDR フレームの先頭のとき true。
    pub fn push(&mut self, payload: &[u8], idr: bool, now: Millis) -> PushResult {
        debug_assert!(!payload.is_empty() && payload.len() <= MAX_PAYLOAD);
        if !matches!(self.phase, Phase::Streaming(_)) {
            return PushResult::Skipped;
        }
        if self.wait_idr {
            if !idr {
                return PushResult::Skipped;
            }
            self.wait_idr = false;
        }
        if self.slots.len() == self.cfg.capacity {
            if self.unsent() == self.slots.len() {
                // 全部が未送信＝回線が追いついていない。途中を抜くと映像が壊れるので、
                // 未送信を捨てて次の IDR から送り直す。
                self.stats.overflowed = self
                    .stats
                    .overflowed
                    .wrapping_add(self.slots.len() as u32 + 1);
                self.slots.clear();
                self.first = self.next;
                self.resend.clear();
                self.wait_idr = true;
                self.idr_wanted = true;
                return PushResult::Overflow;
            }
            self.resend.remove(&self.first);
            // 領域を使い回す（送信のたびに確保しない）。
            let mut slot = self.slots.pop_front().expect("空でない");
            self.first = self.first.wrapping_add(1);
            slot.time_ms = now as u32;
            slot.len = payload.len() as u16;
            slot.data[..payload.len()].copy_from_slice(payload);
            self.slots.push_back(slot);
        } else {
            let mut slot = Slot {
                time_ms: now as u32,
                len: payload.len() as u16,
                data: [0; MAX_PAYLOAD],
            };
            slot.data[..payload.len()].copy_from_slice(payload);
            self.slots.push_back(slot);
        }
        PushResult::Queued
    }

    fn disconnect(&mut self, now: Millis) {
        let wait = BACKOFF[self.attempts.min(BACKOFF.len() - 1)];
        self.attempts += 1;
        self.phase = Phase::Waiting { until: now + wait };
        self.slots.clear();
        self.resend.clear();
    }

    /// Server から届いたデータグラムを渡す。
    pub fn handle(&mut self, datagram: &[u8], now: Millis) {
        let Some(packet) = Packet::decode(datagram) else {
            return;
        };
        match (&mut self.phase, packet) {
            (
                Phase::Hello { client, .. },
                Packet::Challenge {
                    client: echoed,
                    server,
                },
            ) if *client == echoed => {
                self.phase = Phase::Auth {
                    client: echoed,
                    server,
                    since: now,
                    send: true,
                };
            }
            (
                Phase::Auth { client, server, .. },
                Packet::Accept {
                    client: echoed,
                    session,
                    latency_ms,
                    tag,
                },
            ) if *client == echoed => {
                // Server もキーを知っていることを確かめる。
                let ok = verify(
                    &self.cfg.key,
                    &[
                        LABEL_ACCEPT,
                        client,
                        server,
                        &session.to_be_bytes(),
                        &latency_ms.to_be_bytes(),
                    ],
                    &tag,
                );
                if ok {
                    self.phase = Phase::Streaming(Session {
                        id: session,
                        last_heard: now,
                        last_ping: None,
                        last_data: now,
                        tail_pinged: true,
                    });
                    self.first = 0;
                    self.next = 0;
                    self.slots.clear();
                    self.resend.clear();
                    self.wait_idr = true;
                    self.idr_wanted = true;
                    self.credit = 0;
                    self.credit_at = now;
                    self.attempts = 0;
                    self.last_reject = None;
                    self.stats.connects = self.stats.connects.wrapping_add(1);
                }
            }
            (
                Phase::Hello { client, .. } | Phase::Auth { client, .. },
                Packet::Reject {
                    client: echoed,
                    reason,
                },
            ) if *client == echoed => {
                self.last_reject = Some(reason);
                // 設定の誤りを繰り返し送らないよう、最長の間隔で待つ。
                self.attempts = BACKOFF.len();
                self.disconnect(now);
            }
            (Phase::Streaming(s), Packet::Nack { session, ranges }) if s.id == session => {
                s.last_heard = now;
                let sent = self.next.wrapping_sub(self.first);
                for r in ranges {
                    for i in 0..u32::from(r.count) {
                        let seq = r.first.wrapping_add(i);
                        // まだ持っていて、送信済みのものだけ。
                        if seq.wrapping_sub(self.first) < sent {
                            self.resend.insert(seq);
                        }
                    }
                }
            }
            (Phase::Streaming(s), Packet::Pong { session, time_ms }) if s.id == session => {
                s.last_heard = now;
                let rtt = (now as u32).wrapping_sub(time_ms).min(10_000) as u16;
                self.stats.rtt_ms = if self.stats.rtt_ms == 0 {
                    rtt.max(1)
                } else {
                    ((u32::from(self.stats.rtt_ms) * 7 + u32::from(rtt)) / 8).max(1) as u16
                };
            }
            _ => {}
        }
    }

    /// 次に送るデータグラムを `out` に作る。送るものがなければ false。true の間は繰り返し呼ぶ。
    /// `random` は推測できない乱数、`status` は機器の状態（送信側の項目はここで埋める）。
    pub fn poll(
        &mut self,
        now: Millis,
        status: &DeviceStatus,
        random: &mut dyn FnMut(&mut [u8]),
        out: &mut Vec<u8>,
    ) -> bool {
        match &mut self.phase {
            Phase::Waiting { until } => {
                if now < *until {
                    return false;
                }
                let mut client = [0; 16];
                random(&mut client);
                self.phase = Phase::Hello { client, sent: None };
                self.poll(now, status, random, out)
            }
            Phase::Hello { client, sent } => match *sent {
                None => {
                    *sent = Some(now);
                    Packet::Hello {
                        version: VERSION,
                        client: *client,
                        id: &self.cfg.id,
                    }
                    .encode(out);
                    true
                }
                Some(t) => {
                    if now.saturating_sub(t) >= HANDSHAKE_TIMEOUT {
                        self.disconnect(now);
                    }
                    false
                }
            },
            Phase::Auth {
                client,
                server,
                since,
                send,
            } => {
                if core::mem::take(send) {
                    let t = tag(
                        &self.cfg.key,
                        &[LABEL_AUTH, client, server, self.cfg.id.as_bytes()],
                    );
                    Packet::Auth {
                        client: *client,
                        server: *server,
                        id: &self.cfg.id,
                        tag: t,
                    }
                    .encode(out);
                    return true;
                }
                if now.saturating_sub(*since) >= HANDSHAKE_TIMEOUT {
                    self.disconnect(now);
                }
                false
            }
            Phase::Streaming(_) => self.poll_streaming(now, status, out),
        }
    }

    fn poll_streaming(&mut self, now: Millis, status: &DeviceStatus, out: &mut Vec<u8>) -> bool {
        let percent = self.buffer_percent();
        let unsent = self.unsent();
        let Phase::Streaming(s) = &mut self.phase else {
            return false;
        };
        if now.saturating_sub(s.last_heard) >= DEAD_AFTER {
            self.disconnect(now);
            return false;
        }
        let idle =
            unsent == 0 && !s.tail_pinged && now.saturating_sub(s.last_data) >= TAIL_PING_AFTER;
        if idle
            || s.last_ping
                .is_none_or(|t| now.saturating_sub(t) >= PING_INTERVAL)
        {
            s.last_ping = Some(now);
            s.tail_pinged = true;
            Packet::Ping {
                session: s.id,
                time_ms: now as u32,
                next_seq: self.next,
                status: DeviceStatus {
                    buffer_percent: percent,
                    retransmitted: self.stats.retransmitted,
                    overflowed: self.stats.overflowed,
                    rtt_ms: self.stats.rtt_ms,
                    ..*status
                },
            }
            .encode(out);
            return true;
        }

        // 送ってよい量をためる（最大 5ms 分か、データグラム4つ分）。kbps ÷ 8 = バイト／ミリ秒。
        let rate = u64::from(self.cfg.pace_kbps.max(1000)) / 8;
        let elapsed = now.saturating_sub(self.credit_at);
        self.credit_at = now;
        let burst = (rate * 5).max(4 * MAX_PAYLOAD as u64);
        self.credit = (self.credit + rate * elapsed.min(1000)).min(burst);
        if self.credit < MAX_PAYLOAD as u64 {
            return false;
        }

        let (seq, retransmit) = match self.resend.pop_first() {
            Some(seq) => (seq, true),
            None if unsent > 0 => (self.next, false),
            None => return false,
        };
        let slot = &self.slots[seq.wrapping_sub(self.first) as usize];
        encode_data(
            out,
            s.id,
            seq,
            retransmit,
            slot.time_ms,
            &slot.data[..usize::from(slot.len)],
        );
        self.credit -= u64::from(slot.len);
        if retransmit {
            self.stats.retransmitted = self.stats.retransmitted.wrapping_add(1);
        } else {
            self.next = self.next.wrapping_add(1);
            self.stats.sent = self.stats.sent.wrapping_add(1);
            s.last_data = now;
            s.tail_pinged = false;
        }
        true
    }
}
