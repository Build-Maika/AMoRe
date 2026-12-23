//! amore-device の C ABI。対応する C のヘッダーは `firmware/components/amore_device/include/amore_device.h`。
//!
//! 1つの `AmoreDevice` を複数のタスクから同時に使わないこと（ファームウェア側でロックする）。
#![no_std]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::ToString;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};
use core::ffi::{c_char, c_void, CStr};

use amore_device::{
    capacity_for, Device, RejectReason, SenderConfig, SenderState, MAX_DATAGRAM, MAX_ID,
};

extern "C" {
    /// `size` バイトを `align` にそろえて確保する（PSRAM）。失敗なら NULL。
    fn amore_port_alloc(size: usize, align: usize) -> *mut c_void;
    fn amore_port_free(ptr: *mut c_void);
    /// ハードウェアの乱数。
    fn amore_port_random(buf: *mut u8, len: usize);
    /// 記録を残して再起動する。戻らない。
    fn amore_port_panic(msg: *const c_char, line: u32) -> !;
}

struct PortAlloc;

// SAFETY: 確保・解放は ESP-IDF の heap_caps（スレッドセーフ）に任せ、要求した整列を渡している。
unsafe impl GlobalAlloc for PortAlloc {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        amore_port_alloc(l.size(), l.align()).cast()
    }
    unsafe fn dealloc(&self, p: *mut u8, _: Layout) {
        amore_port_free(p.cast())
    }
}

#[global_allocator]
static ALLOC: PortAlloc = PortAlloc;

#[panic_handler]
fn panic(info: &core::panic::PanicInfo<'_>) -> ! {
    let line = info.location().map_or(0, |l| l.line());
    // SAFETY: 文字列は 'static で NUL 終端。
    unsafe { amore_port_panic(c"amore-device panic".as_ptr(), line) }
}

pub struct AmoreDevice {
    dev: Device,
    out: Vec<u8>,
}

#[repr(C)]
pub struct AmoreConfig {
    pub id: *const c_char,
    pub key: *const c_char,
    pub max_kbps: u32,
    pub hold_ms: u32,
    pub pace_kbps: u32,
    pub audio: bool,
}

/// ファームウェアが知っている状態。
#[repr(C)]
pub struct AmoreStatus {
    pub uptime_s: u32,
    pub video_kbps: u32,
    pub dropped_frames: u32,
    pub width: u16,
    pub height: u16,
    pub fps_x100: u16,
    pub temp_x10: i16,
    pub hdmi_locked: bool,
}

#[repr(C)]
pub struct AmoreStats {
    pub sent: u32,
    pub retransmitted: u32,
    pub overflowed: u32,
    pub connects: u32,
    pub rtt_ms: u16,
    /// 0: 再接続待ち 1: 認証中 2: 送信中
    pub state: u8,
    /// 0: なし 1: ID かキーが違う 2: Server が受けられない 3: 版が違う
    pub reject: u8,
}

/// # Safety
/// `cfg` と中の文字列は有効で NUL 終端であること。戻り値は解放しない（起動中ずっと使う）。
/// ID・キーが不正なら NULL。
#[no_mangle]
pub unsafe extern "C" fn amore_device_new(cfg: *const AmoreConfig) -> *mut AmoreDevice {
    let cfg = &*cfg;
    let (Ok(id), key) = (CStr::from_ptr(cfg.id).to_str(), CStr::from_ptr(cfg.key)) else {
        return core::ptr::null_mut();
    };
    if id.is_empty() || id.len() > MAX_ID || key.is_empty() {
        return core::ptr::null_mut();
    }
    let dev = Device::new(
        SenderConfig {
            id: id.to_string(),
            key: key.to_bytes().to_vec(),
            capacity: capacity_for(cfg.max_kbps, cfg.hold_ms),
            pace_kbps: cfg.pace_kbps,
        },
        cfg.audio,
    );
    Box::into_raw(Box::new(AmoreDevice {
        dev,
        out: Vec::with_capacity(MAX_DATAGRAM),
    }))
}

/// # Safety
/// `d` は `amore_device_new` の戻り値。`status` は有効であること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_set_status(d: *mut AmoreDevice, status: *const AmoreStatus) {
    let s = &*status;
    let t = &mut (*d).dev.status;
    t.uptime_s = s.uptime_s;
    t.video_kbps = s.video_kbps;
    t.dropped_frames = s.dropped_frames;
    t.width = s.width;
    t.height = s.height;
    t.fps_x100 = s.fps_x100;
    t.temp_x10 = s.temp_x10;
    t.hdmi_locked = s.hdmi_locked;
}

/// 1フレーム（H.264 Annex B）を積む。
/// # Safety
/// `data` は `len` バイト読めること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_video(
    d: *mut AmoreDevice,
    data: *const u8,
    len: usize,
    pts_90k: u64,
    now_ms: u64,
) -> bool {
    (*d).dev
        .video(core::slice::from_raw_parts(data, len), pts_90k, now_ms)
}

/// AAC（ADTS 付き）を積む。
/// # Safety
/// `data` は `len` バイト読めること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_audio(
    d: *mut AmoreDevice,
    data: *const u8,
    len: usize,
    pts_90k: u64,
    now_ms: u64,
) {
    (*d).dev
        .audio(core::slice::from_raw_parts(data, len), pts_90k, now_ms)
}

/// エンコーダーに IDR を求めるべきか（1回だけ true）。
/// # Safety
/// `d` は `amore_device_new` の戻り値。
#[no_mangle]
pub unsafe extern "C" fn amore_device_take_idr_request(d: *mut AmoreDevice) -> bool {
    (*d).dev.take_idr_request()
}

/// 届いたデータグラムを渡す。
/// # Safety
/// `data` は `len` バイト読めること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_receive(
    d: *mut AmoreDevice,
    data: *const u8,
    len: usize,
    now_ms: u64,
) {
    (*d).dev
        .receive(core::slice::from_raw_parts(data, len), now_ms)
}

/// 次に送るデータグラム。長さを返し、`*data` に場所を入れる（次の呼び出しまで有効）。なければ 0。
/// # Safety
/// `data` は書き込めること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_poll(
    d: *mut AmoreDevice,
    now_ms: u64,
    data: *mut *const u8,
) -> usize {
    let AmoreDevice { dev, out } = &mut *d;
    let mut random = |b: &mut [u8]| unsafe { amore_port_random(b.as_mut_ptr(), b.len()) };
    if !dev.poll(now_ms, &mut random, out) {
        return 0;
    }
    *data = out.as_ptr();
    out.len()
}

/// # Safety
/// `d` は `amore_device_new` の戻り値。`stats` は書き込めること。
#[no_mangle]
pub unsafe extern "C" fn amore_device_stats(d: *const AmoreDevice, stats: *mut AmoreStats) {
    let dev = &(*d).dev;
    let s = dev.stats();
    stats.write(AmoreStats {
        sent: s.sent,
        retransmitted: s.retransmitted,
        overflowed: s.overflowed,
        connects: s.connects,
        rtt_ms: s.rtt_ms,
        state: match dev.state() {
            SenderState::Waiting => 0,
            SenderState::Connecting => 1,
            SenderState::Streaming => 2,
        },
        reject: match dev.last_reject() {
            None => 0,
            Some(RejectReason::Unauthorized) => 1,
            Some(RejectReason::Unavailable) => 2,
            Some(RejectReason::Version) => 3,
        },
    });
}
