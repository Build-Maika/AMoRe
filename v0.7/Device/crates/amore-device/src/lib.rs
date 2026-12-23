//! HDMI 機器の本体：圧縮済みのフレームを受け取り、TS にして AMoRe Link で送る。
//!
//! 入出力を持たない。ESP32-P4 では amore-device-ffi の C ABI から、PC では amore-sim から使う。
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

use alloc::vec::Vec;

pub use amore_link::{
    DeviceStatus, Millis, RejectReason, SenderConfig, SenderState, SenderStats, MAX_DATAGRAM,
    MAX_ID,
};
use amore_link::{PushResult, Sender};
use amore_ts::{is_idr, Muxer};

/// 保持する時間から、バッファーのデータグラムの数を決める（再送と回線の揺れの吸収）。
pub fn capacity_for(max_kbps: u32, hold_ms: u32) -> usize {
    let bytes = u64::from(max_kbps) / 8 * u64::from(hold_ms);
    (bytes / amore_link::MAX_PAYLOAD as u64).max(64) as usize
}

pub struct Device {
    sender: Sender,
    mux: Muxer,
    pub status: DeviceStatus,
}

impl Device {
    pub fn new(cfg: SenderConfig, audio: bool) -> Self {
        Self {
            sender: Sender::new(cfg),
            mux: Muxer::new(audio),
            status: DeviceStatus {
                audio,
                temp_x10: i16::MIN,
                ..Default::default()
            },
        }
    }

    pub fn state(&self) -> SenderState {
        self.sender.state()
    }
    pub fn stats(&self) -> SenderStats {
        self.sender.stats()
    }
    pub fn last_reject(&self) -> Option<RejectReason> {
        self.sender.last_reject()
    }
    /// エンコーダーに IDR を求めるべきか（1回だけ true）。
    pub fn take_idr_request(&mut self) -> bool {
        self.sender.take_idr_request()
    }

    /// 1フレーム（H.264 Annex B）を積む。送る対象になったら true。
    pub fn video(&mut self, au: &[u8], pts_90k: u64, now: Millis) -> bool {
        let idr = is_idr(au);
        if !self.sender.accepts(idr) {
            return false;
        }
        let sender = &mut self.sender;
        let mut first = idr;
        let mut ok = true;
        self.mux.video(au, pts_90k, &mut |chunk| {
            // あふれた後は Skipped になり、残りは捨てられる。
            ok &= sender.push(chunk, first, now) == PushResult::Queued;
            first = false;
        });
        ok
    }

    /// AAC（ADTS 付き）を積む。
    pub fn audio(&mut self, adts: &[u8], pts_90k: u64, now: Millis) {
        if !self.sender.accepts(false) {
            return;
        }
        let sender = &mut self.sender;
        self.mux.audio(adts, pts_90k, &mut |chunk| {
            sender.push(chunk, false, now);
        });
    }

    pub fn receive(&mut self, datagram: &[u8], now: Millis) {
        self.sender.handle(datagram, now);
    }

    /// 次に送るデータグラムを `out` に作る。true の間は繰り返し呼ぶ。
    pub fn poll(
        &mut self,
        now: Millis,
        random: &mut dyn FnMut(&mut [u8]),
        out: &mut Vec<u8>,
    ) -> bool {
        self.sender.poll(now, &self.status, random, out)
    }
}
