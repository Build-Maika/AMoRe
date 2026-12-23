//! 1台分の受信：並べ直しと再送要求。
//!
//! 欠けがなければ届いた順にすぐ渡す（遅延を増やさない）。欠けたら再送を求めて待ち、
//! `latency_ms` を過ぎても届かなければ諦めて先へ進む。

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

use crate::wire::{NackRange, MAX_NACK_RANGES};
use crate::Millis;

/// これより先の連番は異常とみなして捨てる（8Mbps で約5秒分）。
const WINDOW: u64 = 4096;
/// 再送要求の間隔の下限。
const MIN_NACK_INTERVAL: Millis = 15;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReceiverStats {
    /// 受け取った新しいデータグラム（重複を除く）
    pub packets: u64,
    pub bytes: u64,
    /// 最初の送信では届かなかったもの（欠けとして検知した数）
    pub missing: u64,
    /// 再送で埋まったもの
    pub recovered: u64,
    /// 間に合わずに諦めたもの
    pub lost: u64,
    pub duplicates: u64,
}

struct Missing {
    since: Millis,
    /// 最後に再送を求めた時刻
    asked: Option<Millis>,
}

pub struct Receiver {
    latency: Millis,
    /// 次に渡す連番（32ビットの連番を64ビットに広げたもの）
    next: u64,
    /// 届いた最大の連番 + 1
    end: u64,
    waiting: BTreeMap<u64, Vec<u8>>,
    missing: BTreeMap<u64, Missing>,
    ready: VecDeque<Vec<u8>>,
    stats: ReceiverStats,
}

impl Receiver {
    pub fn new(latency_ms: u16) -> Self {
        Self {
            latency: Millis::from(latency_ms),
            next: 0,
            end: 0,
            waiting: BTreeMap::new(),
            missing: BTreeMap::new(),
            ready: VecDeque::new(),
            stats: ReceiverStats::default(),
        }
    }

    pub fn stats(&self) -> ReceiverStats {
        self.stats
    }

    /// 32ビットの連番を、いま受けている位置に最も近い64ビットの値に広げる。
    fn extend(&self, seq: u32) -> Option<u64> {
        let diff = i64::from(seq.wrapping_sub(self.next as u32) as i32);
        self.next.checked_add_signed(diff)
    }

    /// `end` から `upto` の手前までを欠けとして記録する。
    fn note_gap(&mut self, upto: u64, now: Millis) {
        for s in self.end..upto {
            self.missing.insert(
                s,
                Missing {
                    since: now,
                    asked: None,
                },
            );
            self.stats.missing += 1;
        }
        self.end = self.end.max(upto);
    }

    pub fn on_data(&mut self, seq: u32, payload: &[u8], now: Millis) {
        let Some(seq) = self.extend(seq) else { return };
        if seq >= self.next + WINDOW {
            return;
        }
        let known = seq < self.end;
        if seq < self.next || (known && !self.missing.contains_key(&seq)) {
            self.stats.duplicates += 1;
            return;
        }
        if known {
            self.missing.remove(&seq);
            self.stats.recovered += 1;
        } else {
            self.note_gap(seq, now);
            self.end = seq + 1;
        }
        self.stats.packets += 1;
        self.stats.bytes += payload.len() as u64;
        if seq == self.next {
            self.ready.push_back(payload.to_vec());
            self.next += 1;
            self.drain();
        } else {
            self.waiting.insert(seq, payload.to_vec());
        }
    }

    /// 機器が次に使う連番。最後のデータグラムが失われたことに気付くために使う。
    pub fn on_next_seq(&mut self, next_seq: u32, now: Millis) {
        if let Some(n) = self.extend(next_seq) {
            if n > self.end && n < self.next + WINDOW {
                self.note_gap(n, now);
            }
        }
    }

    fn drain(&mut self) {
        while let Some(p) = self.waiting.remove(&self.next) {
            self.ready.push_back(p);
            self.next += 1;
        }
    }

    /// 期限を過ぎた欠けを諦める。定期的に呼ぶ。
    pub fn tick(&mut self, now: Millis) {
        while self.next < self.end {
            match self.missing.get(&self.next) {
                Some(m) if now.saturating_sub(m.since) >= self.latency => {
                    self.missing.remove(&self.next);
                    self.stats.lost += 1;
                    self.next += 1;
                    self.drain();
                }
                _ => break,
            }
        }
    }

    /// 順番どおりに並んだ TS。
    pub fn pop(&mut self) -> Option<Vec<u8>> {
        self.ready.pop_front()
    }

    /// 今、再送を求めるべき範囲。なければ空。
    pub fn nacks(&mut self, rtt_ms: u16, now: Millis) -> Vec<NackRange> {
        let interval = (Millis::from(rtt_ms) * 3 / 2).max(MIN_NACK_INTERVAL);
        let mut out: Vec<NackRange> = Vec::new();
        for (&seq, m) in self.missing.iter_mut() {
            let full = out.len() == MAX_NACK_RANGES;
            if m.asked.is_some_and(|t| now.saturating_sub(t) < interval) {
                continue;
            }
            let seq32 = seq as u32;
            match out.last_mut() {
                Some(r)
                    if r.count < u16::MAX && r.first.wrapping_add(u32::from(r.count)) == seq32 =>
                {
                    r.count += 1
                }
                _ if full => break,
                _ => out.push(NackRange {
                    first: seq32,
                    count: 1,
                }),
            }
            m.asked = Some(now);
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn all(r: &mut Receiver) -> Vec<u8> {
        core::iter::from_fn(|| r.pop()).map(|p| p[0]).collect()
    }

    #[test]
    fn passes_in_order_immediately() {
        let mut r = Receiver::new(100);
        r.on_data(0, &[0], 0);
        r.on_data(1, &[1], 0);
        assert_eq!(all(&mut r), [0, 1]);
        assert!(r.nacks(5, 0).is_empty());
    }

    #[test]
    fn reorders_and_recovers() {
        let mut r = Receiver::new(100);
        r.on_data(0, &[0], 0);
        r.on_data(3, &[3], 10);
        assert_eq!(all(&mut r), [0]);
        assert_eq!(r.nacks(5, 10), vec![NackRange { first: 1, count: 2 }]);
        assert!(r.nacks(5, 12).is_empty(), "すぐには繰り返さない");
        assert_eq!(r.nacks(5, 30).len(), 1, "届かなければもう一度求める");
        r.on_data(2, &[2], 40);
        r.on_data(1, &[1], 41);
        assert_eq!(all(&mut r), [1, 2, 3]);
        r.on_data(1, &[1], 42);
        let s = r.stats();
        assert_eq!((s.missing, s.recovered, s.lost, s.duplicates), (2, 2, 0, 1));
    }

    #[test]
    fn gives_up_after_latency() {
        let mut r = Receiver::new(100);
        r.on_data(1, &[1], 0);
        r.on_data(3, &[3], 50);
        r.tick(99);
        assert!(all(&mut r).is_empty());
        r.tick(100);
        assert_eq!(all(&mut r), [1]);
        r.tick(150);
        assert_eq!(all(&mut r), [3]);
        assert_eq!(r.stats().lost, 2);
        assert!(r.nacks(5, 200).is_empty());
    }

    #[test]
    fn notices_a_lost_tail() {
        let mut r = Receiver::new(100);
        r.on_data(0, &[0], 0);
        r.on_next_seq(2, 10);
        assert_eq!(r.nacks(5, 10), vec![NackRange { first: 1, count: 1 }]);
    }

    #[test]
    fn survives_wraparound_and_jumps() {
        let mut r = Receiver::new(100);
        r.next = u64::from(u32::MAX);
        r.end = r.next;
        r.on_data(u32::MAX, &[1], 0);
        r.on_data(0, &[2], 0);
        assert_eq!(all(&mut r), [1, 2]);
        r.on_data(1_000_000, &[9], 0);
        assert!(all(&mut r).is_empty());
        assert!(r.missing.is_empty(), "大きく飛んだ連番で欠けを作らない");
    }
}
