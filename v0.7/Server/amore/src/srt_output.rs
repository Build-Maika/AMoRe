//! SRT を待ち受ける機器（GoStream Duet 8 ISO など）への送り出し（v0.7。`cameras.yaml` の `srt_output`）。
//!
//! OBS は Server へ取りに来る（Server が listener）が、スイッチャーは自分が listener になって映像を待つため、
//! Server から送り込む（Server が caller）。送るのはカメラのコンテナの MediaMTX（パスの `forward`）で、
//! AMoRe はその設定を制御APIで書き換える。コンテナを作り直さないため、OBS などの受信は途切れない。
//!
//! - 相手の再起動・LAN の切断からは、MediaMTX が5秒ごとにつなぎ直す。
//! - コンテナを作り直すと `forward` は消える。2秒ごとに望む状態と比べて直す。
//! - 冗長構成では全 Server が全カメラの映像を持つ。同じ機器へ二重に送らないよう、1台だけが送る（`choose_sender`）。
//! - 暗号化（passphrase）には対応しない。MediaMTX 1.21.1 から libsrt の listener へ暗号化して送ると
//!   相手が復号できず、パスフレーズが MediaMTX のログにも出るため。

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

use crate::api::{AppState, SharedState};
use crate::config::{Camera, Config, SrtOutput};
use crate::events::{self, Event};
use crate::mediamtx::{self, Forward};

const PERIOD: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputState {
    /// 相手へ送っている
    Sending,
    /// 接続しているところ
    Connecting,
    /// つながらない（自動でつなぎ直す）
    Error,
    /// カメラの映像がまだない
    NoVideo,
    /// 冗長構成で、別の Server が送る
    Standby,
    /// コンテナが動いていない・応答しない
    Unavailable,
}

/// 送り出しの実行時の状態。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OutputLive {
    pub state: OutputState,
    pub error: Option<String>,
    /// `standby` の場合、送る Server（決まっていなければ null）。
    pub sender: Option<String>,
    pub rtt_ms: Option<f64>,
    pub send_mbps: Option<f64>,
    pub packets_lost: Option<f64>,
    pub packets_retrans: Option<f64>,
}

impl OutputLive {
    fn new(state: OutputState) -> Self {
        Self {
            state,
            error: None,
            sender: None,
            rtt_ms: None,
            send_mbps: None,
            packets_lost: None,
            packets_retrans: None,
        }
    }

    fn from_forward(f: Option<&Forward>) -> Self {
        let Some(f) = f else {
            return Self::new(OutputState::Connecting);
        };
        let mut live = Self::new(match (f.state.as_str(), &f.stats) {
            ("forwarding", Some(_)) => OutputState::Sending,
            ("idle", _) => OutputState::NoVideo,
            ("error", _) => OutputState::Error,
            _ => OutputState::Connecting,
        });
        if live.state == OutputState::Error {
            live.error = Some(error_text(&f.last_error));
        }
        if let (OutputState::Sending, Some(s)) = (live.state, &f.stats) {
            live.rtt_ms = s.ms_rtt;
            live.send_mbps = s.mbps_send_rate;
            live.packets_lost = s.packets_send_loss;
            live.packets_retrans = s.packets_retrans;
        }
        live
    }
}

/// 状態API・管理Web向け。
#[derive(Debug, Clone, Serialize)]
pub struct OutputStatus {
    pub host: String,
    pub port: u16,
    /// 指定がなければ null（`srt.latency_ms` を使う）。
    pub latency_ms: Option<u16>,
    pub stream_id: Option<String>,
    #[serde(flatten)]
    pub live: OutputLive,
}

struct Entry {
    output: SrtOutput,
    live: OutputLive,
    /// 最後に知らせた結果（つながった・つながらない）。
    notified: Option<bool>,
}

#[derive(Default)]
pub struct SrtOutputState(Mutex<HashMap<String, Entry>>);

impl SrtOutputState {
    pub fn status(&self, cam: &Camera) -> Option<OutputStatus> {
        let output = cam.srt_output.as_ref()?;
        let map = self.0.lock().expect("srt_output lock");
        let live = map
            .get(&cam.id)
            .filter(|e| e.output == *output)
            .map_or_else(
                || OutputLive::new(OutputState::Connecting),
                |e| e.live.clone(),
            );
        Some(OutputStatus {
            host: output.host.clone(),
            port: output.port,
            latency_ms: output.latency_ms,
            stream_id: output.stream_id.clone(),
            live,
        })
    }

    /// 状態を更新し、知らせることがあれば返す（つなぎ直しのたびには知らせない）。
    fn update(&self, id: &str, output: &SrtOutput, live: OutputLive) -> Option<Event> {
        let mut map = self.0.lock().expect("srt_output lock");
        let notified = map
            .get(id)
            .filter(|e| e.output == *output)
            .and_then(|e| e.notified);
        let result = match live.state {
            OutputState::Sending => Some(true),
            OutputState::Error => Some(false),
            _ => None,
        };
        let event = result.filter(|r| notified != Some(*r)).map(|ok| {
            let error = live.error.as_deref().unwrap_or_default();
            Event::srt_output(id, &output.address(), (!ok).then_some(error))
        });
        map.insert(
            id.to_string(),
            Entry {
                output: output.clone(),
                live,
                notified: result.or(notified),
            },
        );
        event
    }

    fn retain(&self, cfg: &Config) {
        self.0
            .lock()
            .expect("srt_output lock")
            .retain(|id, _| cfg.camera(id).is_some_and(|c| c.srt_output.is_some()));
    }
}

fn error_text(raw: &str) -> String {
    if raw.contains("timeout") {
        "応答がありません（機器の電源・IP・ポート・SRT LISTENER の設定を確認してください）".into()
    } else if raw == "EOF" {
        "相手が接続を切りました".into()
    } else {
        raw.to_string()
    }
}

/// 送り手の候補になる Server。
struct Site<'a> {
    name: &'a str,
    priority: u8,
    holds_vip: bool,
}

/// 送る Server を1台決める。共通IPを AMoRe が管理していればその受け持ち、
/// そうでなければ（ルーター等で用意）稼働中で優先度が最も高い Server。
fn choose_sender<'a>(managed: bool, sites: &[Site<'a>]) -> Option<&'a str> {
    if managed {
        return sites.iter().find(|s| s.holds_vip).map(|s| s.name);
    }
    sites
        .iter()
        .max_by(|a, b| a.priority.cmp(&b.priority).then(b.name.cmp(a.name)))
        .map(|s| s.name)
}

/// この Server が送るか、と送る Server の名前（冗長構成でなければ None）。
fn sender(state: &AppState, cfg: &Config) -> (bool, Option<String>) {
    if !cfg.cluster.enabled {
        return (true, None);
    }
    let vip = state.cluster.vip();
    let peers = state.cluster.peers();
    let me = cfg.cluster.site.as_str();
    // 切替の途中で両方が受け持って見えても、自分の状態を優先する。
    let mut sites = vec![Site {
        name: me,
        priority: cfg.self_peer().map_or(0, |p| p.priority),
        holds_vip: vip.obs,
    }];
    sites.extend(peers.iter().filter(|p| p.up).map(|p| Site {
        name: &p.name,
        priority: p.priority,
        holds_vip: p.holds_obs_vip(),
    }));
    let chosen = choose_sender(vip.managed, &sites).map(str::to_string);
    (chosen.as_deref() == Some(me), chosen)
}

pub fn start(state: SharedState) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(PERIOD);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tick.tick().await;
            let cfg = state.store.get();
            let (sending, chosen) = sender(&state, &cfg);
            // 応答しないコンテナが他のカメラを待たせないよう、並行して確かめる。
            let mut set = tokio::task::JoinSet::new();
            for cam in &cfg.cameras {
                let cam = cam.clone();
                let (state, cfg, chosen) = (state.clone(), cfg.clone(), chosen.clone());
                set.spawn(async move { sync(&state, &cfg, &cam, sending, chosen).await });
            }
            while set.join_next().await.is_some() {}
            state.srt_output.retain(&state.store.get());
        }
    });
}

async fn sync(
    state: &SharedState,
    cfg: &Config,
    cam: &Camera,
    sending: bool,
    chosen: Option<String>,
) {
    let live = apply(state, cfg, cam, sending, chosen)
        .await
        .unwrap_or_else(|e| {
            tracing::debug!(camera = %cam.id, "SRT の送り出しを確認できません: {e:#}");
            OutputLive::new(OutputState::Unavailable)
        });
    if let Some(output) = &cam.srt_output {
        if let Some(event) = state.srt_output.update(&cam.id, output, live) {
            events::notify(state, event);
        }
    }
}

async fn apply(
    state: &AppState,
    cfg: &Config,
    cam: &Camera,
    sending: bool,
    chosen: Option<String>,
) -> anyhow::Result<OutputLive> {
    let desired = cam
        .srt_output
        .as_ref()
        .filter(|_| sending)
        .map(|o| o.url(cfg.srt.latency_ms));
    let api = mediamtx::api_base(cfg, &cam.id);
    let actual = mediamtx::forward_dests(&state.http, &api, &cam.id).await?;
    if actual.as_slice() != desired.as_slice() {
        mediamtx::set_forward(&state.http, &api, &cam.id, desired.as_deref()).await?;
        tracing::info!(camera = %cam.id, dest = desired.as_deref().unwrap_or("なし"), "SRT の送り先を設定しました");
    }
    let Some(dest) = desired else {
        return Ok(OutputLive {
            sender: chosen,
            ..OutputLive::new(OutputState::Standby)
        });
    };
    let forwards = mediamtx::list_forwards(&state.http, &api, &cam.id).await?;
    Ok(OutputLive::from_forward(
        forwards.iter().find(|f| f.conf.dest == dest),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site(name: &str, priority: u8, holds_vip: bool) -> Site<'_> {
        Site {
            name,
            priority,
            holds_vip,
        }
    }

    #[test]
    fn only_one_server_sends() {
        let sites = [site("hq", 150, false), site("remote", 100, true)];
        assert_eq!(choose_sender(true, &sites), Some("remote"));
        assert_eq!(choose_sender(false, &sites), Some("hq"));
        // どの Server から見ても（並び順が違っても）同じ答えになる。
        let a = [site("a", 100, false), site("b", 100, false)];
        let b = [site("b", 100, false), site("a", 100, false)];
        assert_eq!(choose_sender(false, &a), choose_sender(false, &b));
        // 共通IPの受け持ちが決まるまでは送らない。
        assert_eq!(choose_sender(true, &a), None);
    }

    #[test]
    fn reads_mediamtx_forwards() {
        let list: Vec<Forward> = serde_json::from_str(
            r#"[{"state":"forwarding","lastError":"","typeSpecific":{"remoteAddr":"10.40.0.70:9001","msRTT":1.5,"packetsRetrans":3},"conf":{"dest":"srt://a:1"}},
                {"state":"error","lastError":"connection timeout. server didn't respond","typeSpecific":null,"conf":{"dest":"srt://b:1"}},
                {"state":"idle","lastError":"","typeSpecific":null,"conf":{"dest":"srt://c:1"}},
                {"state":"forwarding","lastError":"","typeSpecific":null,"conf":{"dest":"srt://d:1"}}]"#,
        )
        .unwrap();
        let live: Vec<_> = list
            .iter()
            .map(|f| OutputLive::from_forward(Some(f)))
            .collect();
        assert_eq!(live[0].state, OutputState::Sending);
        assert_eq!(
            (live[0].rtt_ms, live[0].packets_retrans),
            (Some(1.5), Some(3.0))
        );
        assert_eq!(live[1].state, OutputState::Error);
        assert!(live[1].error.as_deref().unwrap().contains("SRT LISTENER"));
        assert_eq!(live[2].state, OutputState::NoVideo);
        assert_eq!(live[3].state, OutputState::Connecting);
    }

    #[test]
    fn notifies_only_on_change() {
        let s = SrtOutputState::default();
        let out = SrtOutput {
            host: "10.40.0.70".into(),
            port: 9001,
            latency_ms: None,
            stream_id: None,
        };
        let up = |st| s.update("cam1", &out, OutputLive::new(st)).is_some();
        assert!(!up(OutputState::Connecting));
        assert!(up(OutputState::Error));
        assert!(!up(OutputState::Connecting));
        assert!(!up(OutputState::Error));
        assert!(up(OutputState::Sending));
        assert!(!up(OutputState::Unavailable));
        assert!(!up(OutputState::Sending));
        assert!(up(OutputState::Error));
    }
}
