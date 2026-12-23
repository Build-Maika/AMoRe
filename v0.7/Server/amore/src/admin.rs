//! 管理Web用のAPIと、カメラコンテナの監視。
//!
//! - `GET    /api/v1/admin/overview`                Server・Docker・全カメラの状態
//! - `POST   /api/v1/admin/cameras`                 カメラ追加（cameras.yamlへ保存し、コンテナを自動作成）
//! - `PATCH  /api/v1/admin/cameras/{id}`            表示名の変更
//! - `DELETE /api/v1/admin/cameras/{id}`            カメラ削除（コンテナも削除）
//! - `POST   /api/v1/admin/cameras/{id}/restart`    コンテナの再起動（不調時は作り直す）
//! - `POST   /api/v1/admin/cameras/{id}/record`     録画の有効・無効（そのカメラのコンテナを作り直す）
//! - `POST   /api/v1/admin/cameras/{id}/redundancy` 冗長化の方式（single / dual。送信画面が次の接続から使う）
//! - `POST   /api/v1/admin/cameras/{id}/diagnose`   AIによる障害診断
//! - `POST   /api/v1/admin/cameras/{id}/profile`    映像の品質（そのカメラのコンテナを作り直す）
//! - `GET    /api/v1/admin/cameras/{id}/device`     HDMI 機器に入力する設定（キーを含む）
//! - `POST   /api/v1/admin/cameras/{id}/device/key` HDMI 機器のキーの再発行
//! - `GET    /api/v1/admin/cameras/{id}/logs`       コンテナのログ
//! - `POST   /api/v1/admin/reconcile`               カメラ一覧とコンテナを再度そろえる
//!
//! 入室パスワードは access.yaml の admin で設定する（auth.rs）。
//! 冗長構成では、カメラ一覧を変更した Server が他の Server へ配る（cluster.rs）。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::ai;
use crate::api::{camera_statuses, ApiError, AppState, CameraStatus, RuntimeStatus, SharedState};
use crate::cluster::{self, ClusterSummary};
use crate::config::{
    camera_id_error, camera_name_error, is_secret_reference, Camera, CameraSource, Config,
    IngestKey, Redundancy, SrtOutput,
};
use crate::docker::ReconcileReport;
use crate::events::{self, Event};
use crate::health;
use crate::monitoring;
use crate::runtime;

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// カメラのコンテナを作るときの設定。TURN の認証情報が参照（op:// 等）なら解決しておく。
pub async fn container_config(state: &AppState) -> Config {
    let mut cfg = (*state.store.get()).clone();
    for (i, ice) in cfg.ice_servers.iter_mut().enumerate() {
        if let Some(c) = ice.credential.clone().filter(|c| is_secret_reference(c)) {
            if let Some(v) = state
                .secrets
                .resolve_or_warn(&format!("ice_servers[{i}].credential"), &c)
                .await
            {
                ice.credential = Some(v);
            }
        }
    }
    cfg
}

/// コンテナ一覧を取り直して状態を更新する。
async fn refresh_runtime(state: &AppState, report: Option<&ReconcileReport>) {
    let list = runtime::list_managed(&state.store.get()).await;
    let mut rt = state.runtime.write().expect("runtime lock");
    match list {
        Ok(containers) => {
            rt.containers = containers;
            rt.docker_error = None;
        }
        Err(e) => rt.docker_error = Some(format!("{e:#}")),
    }
    if let Some(r) = report {
        rt.last_reconcile = Some(r.summary());
        rt.last_reconcile_at = Some(now_unix());
    }
}

/// カメラ一覧にコンテナをそろえる。呼び出し側で `state.ops` をロックしておくこと。
pub(crate) async fn apply(state: &AppState) -> ReconcileReport {
    let cfg = container_config(state).await;
    let report = match runtime::reconcile(&cfg).await {
        Ok(report) => report,
        Err(e) => {
            tracing::error!("コンテナを確認できません: {e:#}");
            ReconcileReport {
                errors: vec![format!("{e:#}")],
                ..Default::default()
            }
        }
    };
    refresh_runtime(state, Some(&report)).await;
    report
}

/// この Server でカメラ一覧を変更した後に呼ぶ。Kubernetes では `cameras.yaml` を ConfigMap に残し、
/// 冗長構成では他の Server へ配る。
fn cameras_changed(state: &SharedState) {
    let cfg = state.store.get();
    let file = state.store.cameras_file().to_path_buf();
    tokio::spawn(async move { runtime::save_cameras(&cfg, &file).await });
    cluster::broadcast_cameras(state.clone());
}

/// 起動時にイメージを用意してコンテナをそろえ、その後は状態の更新・不調の検知・ログ転送を定期的に行う。
pub async fn supervise(state: SharedState) {
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut prepared = false;
    let mut round: u32 = 0;
    loop {
        tick.tick().await;
        // 準備が終わるまでは30秒ごとに再試行する（Docker未接続・イメージ取得失敗に備える）。
        if !prepared {
            if round.is_multiple_of(6) {
                prepared = prepare(&state).await;
            }
        } else {
            refresh_runtime(&state, None).await;
            health::check(&state).await;
            if runtime::follows_container_logs(&state.store.get()) {
                monitoring::loki::sync_container_logs(&state);
            }
        }
        round = round.wrapping_add(1);
    }
}

async fn prepare(state: &AppState) -> bool {
    match runtime::ping(&state.store.get()).await {
        Ok(version) => {
            let mut rt = state.runtime.write().expect("runtime lock");
            rt.docker_version = Some(version);
            rt.docker_error = None;
        }
        Err(e) => {
            tracing::error!("Docker / Kubernetes API に接続できません: {e:#}");
            state.runtime.write().expect("runtime lock").docker_error = Some(format!("{e:#}"));
            return false;
        }
    }

    let cfg = state.store.get();
    let pulled = runtime::ensure_image(&cfg).await;
    {
        let mut rt = state.runtime.write().expect("runtime lock");
        rt.image_ready = pulled.is_ok();
        rt.image_error = pulled.as_ref().err().map(|e| format!("{e:#}"));
    }
    if let Err(e) = pulled {
        tracing::error!("イメージを取得できません: {e:#}");
        return false;
    }

    let _ops = state.ops.lock().await;
    let report = apply(state).await;
    // 一部のカメラの作成に失敗しても監視は始める（不調として表示し、自動復旧を試みる）。
    if !report.errors.is_empty() {
        tracing::warn!("一部のコンテナを準備できませんでした: {}", report.summary());
    }
    true
}

#[derive(Serialize)]
pub struct Overview {
    version: &'static str,
    public_host: String,
    sender_url: String,
    dock_url: String,
    monitor_url: String,
    image: String,
    max_cameras: usize,
    /// 次に追加する場合のカメラID（上限・空きポートなしなら null）。
    next_camera_id: Option<String>,
    recording_dir: String,
    ai_diagnosis: bool,
    /// 選べる品質（`video.profiles` の名前）。
    profiles: Vec<String>,
    /// HDMI 機器を追加できるか。
    device_link: bool,
    /// 設定ファイルの構成（セクション → ファイル名）。
    config_files: Vec<(String, String)>,
    runtime: RuntimeStatus,
    cameras: Vec<CameraStatus>,
    /// 冗長構成（無効なら null）。
    cluster: Option<ClusterSummary>,
    recent_events: Vec<events::Event>,
}

/// `GET /api/v1/admin/overview`
pub async fn overview(State(state): State<SharedState>) -> Json<Overview> {
    let cfg = state.store.get();
    let cameras = camera_statuses(&state, &cfg).await;
    let runtime = state.runtime.read().expect("runtime lock").clone();
    let room = cfg.cameras.len() < cfg.limits.max_cameras && cfg.next_free_ports().is_some();
    // 冗長構成では、カメラPCは共通IP、OBS ドックは OBS 用の共通IPで開く。
    let camera_host = cfg.camera_host();
    let config_files = state
        .store
        .sources()
        .sections
        .iter()
        .filter(|(name, _)| name != "include")
        .map(|(name, path)| {
            let file = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            (name.clone(), file)
        })
        .collect();
    Json(Overview {
        version: env!("CARGO_PKG_VERSION"),
        public_host: cfg.server.public_host.clone(),
        sender_url: format!("https://{camera_host}/"),
        dock_url: format!("https://{}/obs/", cfg.obs_host()),
        monitor_url: format!("https://{camera_host}/admin/monitor.html"),
        image: cfg.media.image.clone(),
        max_cameras: cfg.limits.max_cameras,
        next_camera_id: room.then(|| cfg.next_camera_id()),
        recording_dir: cfg.recording.host_dir.to_string_lossy().into_owned(),
        ai_diagnosis: cfg.ai.enabled && cfg.ai.diagnosis.enabled,
        profiles: cfg.video.profiles.keys().cloned().collect(),
        device_link: cfg.device_link.enabled,
        config_files,
        runtime,
        cameras,
        cluster: cluster::summary(&state, &cfg),
        recent_events: events::recent(&state, None, 20),
    })
}

fn report_json(report: &ReconcileReport) -> serde_json::Value {
    json!({ "summary": report.summary(), "errors": report.errors })
}

fn bad_request(e: anyhow::Error) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, format!("{e:#}"))
}

#[derive(Deserialize)]
pub struct AddCamera {
    /// 省略時は未使用の `camN` を割り当てる。
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    source: CameraSource,
    /// 映像の品質（`video.profiles` の名前。省略時は標準）。
    #[serde(default)]
    profile: Option<String>,
}

/// `POST /api/v1/admin/cameras`
pub async fn add_camera(
    State(state): State<SharedState>,
    Json(req): Json<AddCamera>,
) -> Result<(StatusCode, Json<serde_json::Value>), ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = state.store.get();

    if cfg.cameras.len() >= cfg.limits.max_cameras {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!(
                "カメラは最大 {} 台までです（limits.max_cameras）",
                cfg.limits.max_cameras
            ),
        ));
    }
    let id = req
        .id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.next_camera_id());
    if let Some(e) = camera_id_error(&id) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, e));
    }
    if cfg.camera(&id).is_some() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            format!("カメラID {id:?} は既に登録されています"),
        ));
    }
    let name = req.name.trim().to_string();
    if let Some(e) = camera_name_error(&name) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, e));
    }
    let (webrtc_udp_port, srt_port) = cfg.next_free_ports().ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            "割り当てられる空きポートがありません（media.webrtc_udp_ports / media.srt_ports）",
        )
    })?;

    let camera = Camera {
        id: id.clone(),
        name,
        webrtc_udp_port,
        srt_port,
        record: None,
        redundancy: None,
        source: req.source,
        ingest_key: match req.source {
            CameraSource::Browser => None,
            CameraSource::Device => Some(new_key()?),
        },
        profile: req.profile.filter(|p| !p.is_empty()),
        srt_output: None,
    };
    let mut cameras = cfg.cameras.clone();
    cameras.push(camera.clone());
    let next = state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, "カメラを追加しました");
    health::reset(&state, &id);
    events::notify(&state, Event::camera_added(&id, &camera.name));
    cameras_changed(&state);

    let report = apply(&state).await;
    Ok((
        StatusCode::CREATED,
        Json(json!({
            "camera": camera.public(),
            "srt_url": next.srt_url(&camera),
            "container": next.container_name(&id),
            "reconcile": report_json(&report),
        })),
    ))
}

#[derive(Deserialize)]
pub struct RenameCamera {
    name: String,
}

/// `PATCH /api/v1/admin/cameras/{id}`（表示名の変更。コンテナは作り直さない）
pub async fn rename_camera(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<RenameCamera>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = state.store.get();
    let name = req.name.trim().to_string();
    if let Some(e) = camera_name_error(&name) {
        return Err(ApiError::new(StatusCode::BAD_REQUEST, e));
    }
    let mut cameras = cfg.cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| not_found(&id))?;
    camera.name = name;
    let camera = camera.clone();
    state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, name = %camera.name, "表示名を変更しました");
    cameras_changed(&state);
    Ok(Json(json!({ "camera": camera.public() })))
}

#[derive(Deserialize)]
pub struct SetRedundancy {
    mode: Redundancy,
}

/// `POST /api/v1/admin/cameras/{id}/redundancy`（コンテナは作り直さない。送信画面が次の接続から使う）
pub async fn set_redundancy(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<SetRedundancy>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = state.store.get();
    if !cfg.cluster.enabled {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "冗長構成（cluster.enabled）が無効のため、dual は使えません",
        ));
    }
    let mut cameras = cfg.cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| not_found(&id))?;
    if camera.is_device() {
        return Err(ApiError::new(
            StatusCode::CONFLICT,
            "HDMI 機器は dual にできません（共通IPへ1本だけ送ります）",
        ));
    }
    // 全体の既定と同じなら個別指定を消し、yaml を簡潔に保つ。
    camera.redundancy = (req.mode != cfg.cluster.default_redundancy).then_some(req.mode);
    state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, mode = req.mode.as_str(), "冗長化の方式を変更しました");
    cameras_changed(&state);
    Ok(Json(json!({ "camera": id, "redundancy": req.mode })))
}

fn new_key() -> Result<IngestKey, ApiError> {
    IngestKey::generate()
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))
}

#[derive(Deserialize)]
pub struct SetProfile {
    /// `video.profiles` の名前。null なら標準へ戻す。
    profile: Option<String>,
}

/// `POST /api/v1/admin/cameras/{id}/profile`（そのカメラのコンテナを作り直すため、数秒途切れる）
pub async fn set_profile(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<SetProfile>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let mut cameras = state.store.get().cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| not_found(&id))?;
    camera.profile = req.profile.filter(|p| !p.is_empty());
    let profile = camera.profile.clone();
    state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, profile = ?profile, "映像の品質を変更しました");
    cameras_changed(&state);
    let report = apply(&state).await;
    Ok(Json(
        json!({ "camera": id, "profile": profile, "reconcile": report_json(&report) }),
    ))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetSrtOutput {
    /// null なら送り出しをやめる。
    output: Option<SrtOutput>,
}

/// `POST /api/v1/admin/cameras/{id}/srt-output`（コンテナは作り直さない。数秒以内に srt_output.rs が反映する）
pub async fn set_srt_output(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<SetSrtOutput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let mut cameras = state.store.get().cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| not_found(&id))?;
    camera.srt_output = req.output.map(|o| SrtOutput {
        host: o.host.trim().to_string(),
        stream_id: o.stream_id.filter(|s| !s.is_empty()),
        ..o
    });
    let output = camera.srt_output.clone();
    state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, dest = output.as_ref().map(SrtOutput::address), "SRT の送り先を変更しました");
    cameras_changed(&state);
    Ok(Json(json!({ "camera": id, "srt_output": output })))
}

/// HDMI 機器の USB シリアルに貼り付ける設定。
fn device_commands(cfg: &Config, cam: &Camera) -> Option<String> {
    let key = cam.ingest_key.as_ref()?;
    Some(format!(
        "set server {}\nset port {}\nset id {}\nset key {}\nsave\n",
        cfg.camera_host(),
        cfg.device_link.port,
        cam.id,
        key.expose()
    ))
}

fn device_setup_json(cfg: &Config, id: &str) -> Result<Json<serde_json::Value>, ApiError> {
    let cam = cfg.camera(id).ok_or_else(|| not_found(id))?;
    let commands = device_commands(cfg, cam).ok_or_else(|| {
        ApiError::new(
            StatusCode::CONFLICT,
            format!("カメラ {id} は HDMI 機器用ではありません"),
        )
    })?;
    Ok(Json(json!({ "camera": id, "commands": commands })))
}

/// `GET /api/v1/admin/cameras/{id}/device`
pub async fn device_setup(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    device_setup_json(&state.store.get(), &id)
}

/// `POST /api/v1/admin/cameras/{id}/device/key`（それまでの機器は、新しいキーを入れるまで接続できない）
pub async fn renew_device_key(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let mut cameras = state.store.get().cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id && c.is_device())
        .ok_or_else(|| not_found(&id))?;
    camera.ingest_key = Some(new_key()?);
    let cfg = state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, "HDMI 機器のキーを再発行しました");
    cameras_changed(&state);
    device_setup_json(&cfg, &id)
}

#[derive(Deserialize)]
pub struct SetRecording {
    enabled: bool,
}

/// `POST /api/v1/admin/cameras/{id}/record`（そのカメラのコンテナを作り直すため、送信・受信が数秒途切れる）
pub async fn set_recording(
    State(state): State<SharedState>,
    Path(id): Path<String>,
    Json(req): Json<SetRecording>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = state.store.get();
    let mut cameras = cfg.cameras.clone();
    let camera = cameras
        .iter_mut()
        .find(|c| c.id == id)
        .ok_or_else(|| not_found(&id))?;
    // 全体の既定と同じなら個別指定を消し、yaml を簡潔に保つ。
    camera.record = (req.enabled != cfg.recording.enabled).then_some(req.enabled);
    state.store.update_cameras(cameras).map_err(bad_request)?;
    tracing::info!(camera = %id, enabled = req.enabled, "録画の設定を変更しました");
    events::notify(&state, Event::recording(&id, req.enabled));
    cameras_changed(&state);
    let report = apply(&state).await;
    Ok(Json(
        json!({ "camera": id, "recording": req.enabled, "reconcile": report_json(&report) }),
    ))
}

/// `DELETE /api/v1/admin/cameras/{id}`
pub async fn delete_camera(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = state.store.get();
    if cfg.camera(&id).is_none() {
        return Err(not_found(&id));
    }
    let cameras: Vec<Camera> = cfg.cameras.iter().filter(|c| c.id != id).cloned().collect();
    state.store.update_cameras(cameras).map_err(bad_request)?;
    state.owners.lock().expect("owners lock").remove(&id);
    health::reset(&state, &id);
    state.ai.forget(&id);
    tracing::info!(camera = %id, "カメラを削除しました");
    events::notify(&state, Event::camera_deleted(&id));
    cameras_changed(&state);

    // 登録から外れたコンテナは reconcile が削除する。
    let report = apply(&state).await;
    Ok(Json(
        json!({ "deleted": id, "reconcile": report_json(&report) }),
    ))
}

/// `POST /api/v1/admin/cameras/{id}/restart`
/// 不調・停止中・未作成のコンテナは作り直し、正常なコンテナは再起動する。自動復旧の記録も消す。
pub async fn restart_camera(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let _ops = state.ops.lock().await;
    let cfg = container_config(&state).await;
    let Some(cam) = cfg.camera(&id) else {
        return Err(not_found(&id));
    };
    let name = cfg.container_name(&id);
    let healthy = state.container(&name).is_some_and(|c| c.state == "running")
        && state.health_view(&id).problem.is_none();
    let result = if healthy {
        runtime::restart(&cfg, &name).await
    } else {
        runtime::recreate(&cfg, cam).await
    };
    health::reset(&state, &id);
    refresh_runtime(&state, None).await;
    result.map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    Ok(Json(json!({ "restarted": name, "recreated": !healthy })))
}

/// `POST /api/v1/admin/cameras/{id}/diagnose`（AIによる障害診断。数十秒かかることがある）
pub async fn diagnose_camera(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Json<ai::Diagnosis>, ApiError> {
    if state.store.get().camera(&id).is_none() {
        return Err(not_found(&id));
    }
    ai::diagnose(&state, &id)
        .await
        .map(Json)
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))
}

/// `GET /api/v1/admin/cameras/{id}/logs`
pub async fn camera_logs(
    State(state): State<SharedState>,
    Path(id): Path<String>,
) -> Result<Response, ApiError> {
    let cfg = state.store.get();
    if cfg.camera(&id).is_none() {
        return Err(not_found(&id));
    }
    let text = runtime::logs(&cfg, &cfg.container_name(&id), 300)
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

/// `POST /api/v1/admin/reconcile`
pub async fn reconcile(State(state): State<SharedState>) -> Json<serde_json::Value> {
    let _ops = state.ops.lock().await;
    let ids: Vec<String> = state
        .store
        .get()
        .cameras
        .iter()
        .map(|c| c.id.clone())
        .collect();
    for id in &ids {
        health::reset(&state, id);
    }
    let report = apply(&state).await;
    Json(report_json(&report))
}

fn not_found(id: &str) -> ApiError {
    ApiError::new(
        StatusCode::NOT_FOUND,
        format!("カメラID {id:?} は登録されていません"),
    )
}
