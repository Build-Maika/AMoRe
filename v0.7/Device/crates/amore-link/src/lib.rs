//! AMoRe Link：HDMI 機器（マイコン）から AMoRe Server へ MPEG-TS を送る UDP の方式。
//!
//! このクレートは入出力・時計・乱数を持たない。受け取ったデータグラムと時刻を渡すと、
//! 送るべきデータグラムが出てくる。そのため、同じコードを ESP32-P4・Server・PC のテストで使う。
//! 仕様は `Device/AMoRe-Link_仕様書.md`。
//!
//! - [`Sender`]：機器側。認証・送信・再送・再接続
//! - [`Listener`]：Server 側。認証・並べ直し・再送要求。複数の機器を1つのポートで受ける
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

mod receiver;
mod sender;
mod server;
pub mod wire;

pub use receiver::{Receiver, ReceiverStats};
pub use sender::{PushResult, Sender, SenderConfig, SenderState, SenderStats};
pub use server::{Accepted, Event, KeyLookup, Listener, ListenerConfig, SessionInfo};
pub use wire::{DeviceStatus, RejectReason, MAX_DATAGRAM, MAX_ID, MAX_PAYLOAD};

/// 単調に進む時刻（ミリ秒）。起点は問わない。
pub type Millis = u64;
