//! HDMI 機器（ESP32-P4）からの受信（v0.7。`AMoRe.yaml` の `device_link`）。
//!
//! 全機器を1つの UDP ポートで受け、AMoRe Link（`amore-link` クレート）で認証・並べ直し・再送要求を行う。
//! 順番どおりに並んだ MPEG-TS を、そのカメラのコンテナ（MediaMTX の `udp+mpegts://`）へ渡す。
//! キーの変更・カメラの削除（他の Server からの同期を含む）は1秒以内に反映し、古いキーの接続を切る。

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use amore_link::{Event as LinkEvent, Listener, ListenerConfig, SessionInfo, MAX_DATAGRAM};
use anyhow::{Context, Result};
use serde::Serialize;
use tokio::net::UdpSocket;
use tokio::time::MissedTickBehavior;

use crate::api::SharedState;
use crate::config::{Config, IngestKey};
use crate::events::{self, Event};
use crate::mediamtx;

/// 期限の処理・再送要求の間隔。
const TICK: Duration = Duration::from_millis(5);
/// 状態の公開・キーの確認の間隔。
const PUBLISH: Duration = Duration::from_secs(1);
/// 認証の失敗を記録する間隔（ログをあふれさせない）。
const REJECT_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// 接続中の機器の状態（状態API・管理Web・メトリクス）。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DeviceInfo {
    pub remote: String,
    pub connected_sec: u64,
    pub uptime_sec: u32,
    pub hdmi_locked: bool,
    pub audio: bool,
    pub width: u16,
    pub height: u16,
    pub fps: f64,
    pub video_kbps: u32,
    /// Server が受けている量（再送・重複を除く）
    pub receive_kbps: f64,
    pub temperature_c: Option<f64>,
    pub dropped_frames: u32,
    pub buffer_percent: u8,
    pub retransmitted: u32,
    pub overflowed: u32,
    pub rtt_ms: u16,
    pub missing: u64,
    pub recovered: u64,
    pub lost: u64,
}

impl DeviceInfo {
    fn new(s: &SessionInfo, receive_kbps: f64, now_ms: u64) -> Self {
        let d = &s.status;
        Self {
            remote: s.from.to_string(),
            connected_sec: now_ms.saturating_sub(s.connected_at) / 1000,
            uptime_sec: d.uptime_s,
            hdmi_locked: d.hdmi_locked,
            audio: d.audio,
            width: d.width,
            height: d.height,
            fps: f64::from(d.fps_x100) / 100.0,
            video_kbps: d.video_kbps,
            receive_kbps,
            temperature_c: (d.temp_x10 != i16::MIN).then(|| f64::from(d.temp_x10) / 10.0),
            dropped_frames: d.dropped_frames,
            buffer_percent: d.buffer_percent,
            retransmitted: d.retransmitted,
            overflowed: d.overflowed,
            rtt_ms: d.rtt_ms,
            missing: s.stats.missing,
            recovered: s.stats.recovered,
            lost: s.stats.lost,
        }
    }
}

#[derive(Default)]
pub struct DeviceLinkState {
    devices: Mutex<HashMap<String, DeviceInfo>>,
}

impl DeviceLinkState {
    pub fn get(&self, camera: &str) -> Option<DeviceInfo> {
        self.devices
            .lock()
            .expect("device lock")
            .get(camera)
            .cloned()
    }
}

/// 受信を始める。ポートを開けない場合は記録し、間隔をあけてやり直す（ほかの機能は続ける）。
pub fn start(state: SharedState) {
    tokio::spawn(async move {
        loop {
            if let Err(e) = run(&state).await {
                tracing::error!("HDMI 機器の受信を開始できません: {e:#}");
            }
            state
                .device_link
                .devices
                .lock()
                .expect("device lock")
                .clear();
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
    });
}

fn random(buf: &mut [u8]) {
    getrandom::fill(buf).expect("OS の乱数を取得できる");
}

/// 機器のキー（`source: device` のカメラだけ）。
fn key_of<'a>(cfg: &'a Config, id: &str) -> Option<&'a IngestKey> {
    cfg.camera(id)
        .filter(|c| c.is_device())
        .and_then(|c| c.ingest_key.as_ref())
}

type Targets = Arc<Mutex<HashMap<String, SocketAddr>>>;

/// カメラのコンテナのアドレスを調べ続ける（作り直すと変わるため）。受信の処理を待たせないよう別に動かす。
async fn resolve_targets(state: SharedState, targets: Targets) {
    loop {
        let cfg = state.store.get();
        let mut next = HashMap::new();
        for cam in cfg.cameras.iter().filter(|c| c.is_device()) {
            let host = mediamtx::camera_host(&cfg, &cam.id);
            let found = tokio::net::lookup_host((host.as_str(), mediamtx::DEVICE_TS_PORT)).await;
            if let Some(addr) = found.ok().and_then(|mut a| a.find(SocketAddr::is_ipv4)) {
                next.insert(cam.id.clone(), addr);
            }
        }
        *targets.lock().expect("targets lock") = next;
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

/// 受信を抜けたら一緒に止める。
struct AbortOnDrop(tokio::task::JoinHandle<()>);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn run(state: &SharedState) -> Result<()> {
    let cfg = state.store.get();
    let port = cfg.device_link.port;
    let socket = UdpSocket::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("UDP {port} で待ち受けられません"))?;
    let buffer = cfg.media.udp_read_buffer_bytes;
    if buffer > 0 {
        // IDR フレームの塊を取りこぼさないように広げる（できなくても続ける）。
        let _ = socket2::SockRef::from(&socket).set_recv_buffer_size(buffer as usize);
    }
    let output = UdpSocket::bind(("0.0.0.0", 0)).await?;
    tracing::info!("HDMI 機器を UDP {port} で待ち受けます");

    let mut secret = [0; 32];
    random(&mut secret);
    let mut link = Listener::new(
        ListenerConfig {
            latency_ms: cfg.device_link.latency_ms,
        },
        secret,
    );
    let targets = Targets::default();
    let _resolver = AbortOnDrop(tokio::spawn(resolve_targets(
        state.clone(),
        targets.clone(),
    )));

    let start = Instant::now();
    // 接続したときのキー。設定のキーと違えば切る。
    let mut keys: HashMap<String, IngestKey> = HashMap::new();
    let mut received: HashMap<String, u64> = HashMap::new();
    let mut last_reject: Option<Instant> = None;
    let mut published = Instant::now();
    let mut buf = [0; MAX_DATAGRAM + 1];
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        let packet = tokio::select! {
            r = socket.recv_from(&mut buf) => match r {
                Ok(p) => Some(p),
                // 相手がいなくなったときの通知など。受信は続けられる。
                Err(e) => {
                    tracing::debug!("HDMI 機器の受信: {e}");
                    None
                }
            },
            _ = tick.tick() => None,
        };
        let now = start.elapsed().as_millis() as u64;
        match packet {
            Some((n, from)) => {
                let cfg = state.store.get();
                link.handle(
                    from,
                    &buf[..n],
                    &|id| key_of(&cfg, id).map(|k| k.expose().as_bytes().to_vec()),
                    &mut random,
                    now,
                );
            }
            None => link.tick(now),
        }

        let mut media = Vec::new();
        link.drain_media(|id, ts| media.push((id.to_string(), ts)));
        for (id, ts) in media {
            let to = targets.lock().expect("targets lock").get(&id).copied();
            if let Some(to) = to {
                if let Err(e) = output.send_to(&ts, to).await {
                    tracing::debug!(camera = %id, "コンテナへ渡せません: {e}");
                }
            }
        }
        for (to, data) in link.take_outgoing() {
            let _ = socket.send_to(&data, to).await;
        }
        for event in link.take_events() {
            match event {
                LinkEvent::Connected(a) => {
                    tracing::info!(camera = %a.id, from = %a.from, replaced = a.replaced, "HDMI 機器が接続しました");
                    if let Some(k) = key_of(&state.store.get(), &a.id) {
                        keys.insert(a.id.clone(), k.clone());
                    }
                    received.remove(&a.id);
                    events::notify(state, Event::device(&a.id, true, &a.from.to_string()));
                }
                LinkEvent::Disconnected { id } => {
                    tracing::warn!(camera = %id, "HDMI 機器から届かなくなりました");
                    events::notify(state, Event::device(&id, false, ""));
                }
                LinkEvent::Rejected { id, from } => {
                    if last_reject.is_none_or(|t| t.elapsed() >= REJECT_LOG_INTERVAL) {
                        last_reject = Some(Instant::now());
                        tracing::warn!(camera = %id, from = %from, "HDMI 機器を断りました（カメラIDかキーが違います）");
                    }
                }
            }
        }

        if published.elapsed() >= PUBLISH {
            let seconds = published.elapsed().as_secs_f64();
            published = Instant::now();
            let cfg = state.store.get();
            keys.retain(|id, used| {
                let same = key_of(&cfg, id) == Some(&*used);
                if !same && link.drop_session(id) {
                    tracing::info!(camera = %id, "キーの変更・カメラの削除により HDMI 機器を切断しました");
                }
                same
            });
            let mut next = HashMap::new();
            for s in link.sessions() {
                let before = received.insert(s.id.clone(), s.stats.bytes).unwrap_or(0);
                let kbps = s.stats.bytes.saturating_sub(before) as f64 * 8.0 / 1000.0 / seconds;
                next.insert(s.id.clone(), DeviceInfo::new(&s, kbps, now));
            }
            received.retain(|id, _| next.contains_key(id));
            *state.device_link.devices.lock().expect("device lock") = next;
        }
    }
}
