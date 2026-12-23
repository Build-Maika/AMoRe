// AMoRe v0.7 - 送信画面
// getUserMedia() でカメラ・マイクを取得し、RTCPeerConnection（WHIP）で Server へ送信する。
// 冗長構成では、この画面を開いたアドレス（カメラ用の共通IP）へ送る。Server が切り替わると同じアドレスへ
// 自動で張り直す。dual のカメラは別の Server の実IPへも同時に送る（redundancy.js）。
// 遅延計測（monitoring.latency）が有効なら、送る映像の下端に時刻コードを描く（timecode.js）。
// 映像の統計（monitoring.quality）は定期的に Server へ送り、Grafana で監視できるようにする。

import { WhipClient, WhipError } from "./whip.js";
import { QualityController } from "./quality.js";
import { BackupSender } from "./redundancy.js";
import { auth } from "./login.js";
import { ServerClock, timecodeSupported, withTimecode } from "./timecode.js";

/** ICEが disconnected のまま回復しない場合に再接続するまでの待ち時間 */
const DISCONNECT_GRACE_MS = 10000;
/** パケット損失率がこの値（%）を超えたら警告表示する */
const LOSS_WARN_PERCENT = 2;
/** 1080p を超える品質で、推定帯域が伸びきるのを待つ時間（秒） */
const RAMP_UP_SEC = 20;

const $ = (id) => document.getElementById(id);
const ui = {
  connState: $("connState"),
  preview: $("preview"),
  placeholder: $("previewPlaceholder"),
  qualityBanner: $("qualityBanner"),
  message: $("message"),
  videoOnlyBtn: $("videoOnlyBtn"),
  cameraId: $("cameraId"),
  videoDevice: $("videoDevice"),
  audioDevice: $("audioDevice"),
  audioEnabled: $("audioEnabled"),
  audioProcessing: $("audioProcessing"),
  qualityMode: $("qualityMode"),
  previewBtn: $("previewBtn"),
  startBtn: $("startBtn"),
  stopBtn: $("stopBtn"),
  version: $("version"),
  st: {
    codec: $("stCodec"),
    resolution: $("stResolution"),
    fps: $("stFps"),
    bitrate: $("stBitrate"),
    loss: $("stLoss"),
    available: $("stAvailable"),
    rtt: $("stRtt"),
    route: $("stRoute"),
    quality: $("stQuality"),
    audio: $("stAudio"),
    target: $("stTarget"),
    backup: $("stBackup"),
    timecode: $("stTimecode"),
  },
  backupRow: document.querySelectorAll(".backup-row"),
};

const state = {
  config: null,
  clientId: null,
  /** カメラ・マイクから取得したストリーム（プレビュー・解像度の確認に使う） */
  stream: null,
  /** 送るストリーム（時刻コードを描いた映像＋音声。時刻コードを使わない場合は stream と同じトラック） */
  sendStream: null,
  /** 時刻コードの加工（withTimecode の戻り値） */
  timecode: null,
  /** Server の時計（遅延計測の時刻コードに使う） */
  clock: new ServerClock(),
  /** 映像の統計を最後に Server へ送った時刻 */
  statsPostedAt: 0,
  pc: null,
  whip: null,
  videoSender: null,
  quality: null,
  running: false,
  attempt: 0,
  reconnectTimer: null,
  disconnectTimer: null,
  statsTimer: null,
  prevStats: null,
  lowFpsCount: 0,
  /** 指定した解像度より小さい映像が続いた回数 */
  lowResCount: 0,
  /** H.264 で送れず VP8 になったため、標準の品質までに抑えている */
  vp8Limited: false,
  /** dual の予備の送信（BackupSender） */
  backup: null,
};

/** 自動では回復しない原因（権限不足・カメラ未接続など）。再接続しない。 */
class FatalError extends Error {}
/** 音声だけ取得できなかった場合。映像のみで送信するかを利用者が選ぶ。 */
class AudioError extends Error {}

// ---------- 保存（このブラウザだけの利便機能。使えなくても動作する） ----------

const store = {
  get(key) {
    try { return localStorage.getItem(`amore.${key}`); } catch { return null; }
  },
  set(key, value) {
    try { localStorage.setItem(`amore.${key}`, value); } catch { /* 無視 */ }
  },
};

function getClientId() {
  // 同じタブの再読み込みでは同じIDを使い、直前のセッションを置き換えられるようにする。
  try {
    let id = sessionStorage.getItem("amore.clientId");
    if (!id) {
      id = crypto.randomUUID();
      sessionStorage.setItem("amore.clientId", id);
    }
    return id;
  } catch {
    return crypto.randomUUID();
  }
}

// ---------- 画面表示 ----------

const STATE_LABEL = {
  idle: "待機中",
  preview: "プレビュー中",
  connecting: "接続中",
  live: "送信中",
  reconnecting: "再接続待ち",
  error: "エラー",
};

function setConnState(kind, label = STATE_LABEL[kind]) {
  ui.connState.className = `badge ${kind === "preview" ? "idle" : kind}`;
  ui.connState.textContent = label;
}

function showMessage(text, { info = false } = {}) {
  ui.message.textContent = text;
  ui.message.classList.toggle("info", info);
  ui.message.hidden = !text;
}

function clearMessage() {
  showMessage("");
  ui.videoOnlyBtn.hidden = true;
}

function setControls() {
  const running = state.running;
  ui.startBtn.disabled = running;
  ui.stopBtn.disabled = !running && !state.stream;
  ui.previewBtn.disabled = running || !!state.stream;
  // 送信中は送信先・音声の有無を変更しない（停止してから変更する）。
  ui.cameraId.disabled = running;
  ui.audioEnabled.disabled = running;
  ui.audioProcessing.disabled = running;
  ui.audioDevice.disabled = running || !ui.audioEnabled.checked;
}

function resetStats() {
  for (const el of Object.values(ui.st)) {
    el.textContent = "-";
    el.classList.remove("warn");
  }
  ui.qualityBanner.hidden = true;
  renderTarget();
}

/** 選んだカメラの冗長化の方式（冗長構成でなければ null）。 */
function redundancyOf(cameraId) {
  const cluster = state.config?.cluster;
  if (!cluster) return null;
  return cluster.redundancy?.[cameraId] ?? "single";
}

/** 選んだカメラに指定された品質（管理Webで選ぶ。なければ null）。 */
function cameraProfile() {
  const name = state.config?.cameras.find((c) => c.id === ui.cameraId.value)?.profile;
  return (name && state.config.video.profiles?.[name]) || null;
}

/**
 * SRT を待ち受ける機器（GoStream など）へ送るカメラか（管理Webで設定する）。
 * 機器の画面・録画に映るため時刻コードを描かず、途中で解像度が変わらないようにする。
 */
function hasSrtOutput() {
  return !!state.config?.cameras.find((c) => c.id === ui.cameraId.value)?.srt_output;
}

/** 帯域が足りているときの品質。VP8 の変換は Server の負荷が高いため、標準の品質までに抑える。 */
function standardProfile() {
  return (!state.vp8Limited && cameraProfile()) || state.config.video.standard;
}

/** 帯域による切替の設定（閾値は品質ごとに異なる）。 */
function qualityControl() {
  const qc = state.config.quality_control;
  if (hasSrtOutput()) return { ...qc, enabled: false };
  const p = state.vp8Limited ? null : cameraProfile();
  if (!p) return qc;
  return {
    ...qc,
    downgrade_below_kbps: p.downgrade_below_kbps,
    upgrade_above_kbps: p.upgrade_above_kbps,
    // 720p で送っている間、推定帯域は送信量の約2倍で頭打ちになる。その手前で復帰を試す。
    probe_above_kbps: state.config.video.fallback.target_bitrate_kbps * 1.5,
    ramp_up_sec: RAMP_UP_SEC,
  };
}

/** 送信開始時の推定帯域（kbps）。1080p までは指定しない。 */
function startKbps() {
  if (state.vp8Limited || ui.qualityMode.value === "fallback") return null;
  return cameraProfile()?.target_bitrate_kbps ?? null;
}

/** 「映像品質」の選択肢に、選んだカメラの解像度を表示する。 */
function renderQualityOptions() {
  const label = (value, text) => {
    const option = ui.qualityMode.querySelector(`option[value="${value}"]`);
    if (option) option.textContent = text;
  };
  const height = standardProfile().height;
  label("standard", `${height}p 固定（目標ビットレート）`);
  label("standard_max", `${height}p 固定（上限ビットレート）`);
  label("fallback", `${state.config.video.fallback.height}p 固定`);
}

/** 送信先の表示（冗長構成では共通IPと、受け持っている Server）。 */
function renderTarget() {
  const cluster = state.config?.cluster;
  if (!cluster) {
    ui.st.target.textContent = window.location.host;
    ui.backupRow.forEach((el) => { el.hidden = true; });
    return;
  }
  const mode = redundancyOf(ui.cameraId.value);
  ui.st.target.textContent =
    `${window.location.host}（応答: ${cluster.site}${window.location.hostname === cluster.camera_host ? "・共通IP" : ""}）` +
    `／${mode === "dual" ? "二重送信（dual）" : "共通IPのみ（single）"}`;
  const dual = mode === "dual";
  ui.backupRow.forEach((el) => { el.hidden = !dual; });
  if (dual && !state.backup?.running) ui.st.backup.textContent = "送信開始で接続します";
}

function fmtKbps(kbps) {
  if (kbps == null || !Number.isFinite(kbps)) return "-";
  return kbps >= 1000 ? `${(kbps / 1000).toFixed(2)} Mbps` : `${Math.round(kbps)} kbps`;
}

// ---------- 設定・デバイス ----------

async function loadConfig() {
  const res = await auth.fetch("/api/v1/config", { cache: "no-store" });
  if (!res.ok) throw new Error(`設定を取得できません（HTTP ${res.status}）`);
  return res.json();
}

function fillSelect(select, items, saved) {
  const current = select.value || saved;
  select.replaceChildren(
    ...items.map(({ value, label }) => {
      const opt = document.createElement("option");
      opt.value = value;
      opt.textContent = label;
      return opt;
    }),
  );
  if (items.some((i) => i.value === current)) select.value = current;
}

async function refreshDevices() {
  const devices = await navigator.mediaDevices.enumerateDevices();
  const cams = devices.filter((d) => d.kind === "videoinput");
  const mics = devices.filter((d) => d.kind === "audioinput");
  // 利用許可の前はラベルが空になるため番号で表示する。
  fillSelect(
    ui.videoDevice,
    cams.map((d, i) => ({ value: d.deviceId, label: d.label || `カメラ ${i + 1}` })),
    store.get("videoDevice"),
  );
  fillSelect(
    ui.audioDevice,
    mics.map((d, i) => ({ value: d.deviceId, label: d.label || `マイク ${i + 1}` })),
    store.get("audioDevice"),
  );
  if (cams.length === 0) {
    showMessage("カメラが見つかりません。USBカメラの接続とOSのカメラ利用許可を確認してください。");
  }
}

function videoConstraints() {
  const v = standardProfile();
  const deviceId = ui.videoDevice.value;
  return {
    deviceId: deviceId ? { exact: deviceId } : undefined,
    width: { ideal: v.width },
    height: { ideal: v.height },
    frameRate: { ideal: v.fps, max: v.fps },
  };
}

function audioConstraints() {
  const deviceId = ui.audioDevice.value;
  const processing = ui.audioProcessing.checked;
  return {
    deviceId: deviceId ? { exact: deviceId } : undefined,
    channelCount: { ideal: state.config.audio.max_channels },
    sampleRate: { ideal: state.config.audio.sample_rate },
    echoCancellation: processing,
    noiseSuppression: processing,
    autoGainControl: processing,
  };
}

function describeMediaError(err, device) {
  switch (err?.name) {
    case "NotAllowedError":
    case "SecurityError":
      return `${device}の利用が許可されていません。アドレスバーのサイト情報（鍵アイコン）から${device}を「許可」にし、OSの${device}利用許可も確認してください。`;
    case "NotFoundError":
      return `${device}が見つかりません。接続を確認してください。`;
    case "NotReadableError":
    case "AbortError":
      return `${device}を開けません。他のアプリ（会議アプリ等）が使用中でないか確認してください。`;
    case "OverconstrainedError":
      return `選択した${device}が要求条件を満たしません。別の${device}を選択してください。`;
    case "TypeError":
      return "この画面は HTTPS で開く必要があります。";
    default:
      return `${device}を取得できません（${err?.name ?? ""} ${err?.message ?? err}）`;
  }
}

function stopTracks(stream) {
  stream?.getTracks().forEach((t) => t.stop());
}

/** カメラ・マイクと時刻コードの加工を止める。 */
function releaseMedia() {
  state.timecode?.stop();
  state.timecode = null;
  stopTracks(state.stream);
  state.stream = null;
  state.sendStream = null;
}

/** 送るストリームを作る。遅延計測が有効で、このブラウザが対応していれば映像に時刻コードを描く。 */
function buildSendStream(stream) {
  const [videoTrack] = stream.getVideoTracks();
  let sendVideo = videoTrack;
  if (state.config.latency_timecode && !hasSrtOutput() && timecodeSupported()) {
    state.timecode = withTimecode(videoTrack, state.clock);
    sendVideo = state.timecode.track;
  }
  return new MediaStream([sendVideo, ...stream.getAudioTracks()]);
}

/** 遅延計測（時刻コード）の状態を表示する。 */
function renderTimecode() {
  const el = ui.st.timecode;
  if (!state.sendStream) return;
  let text;
  let warn = false;
  if (!state.config.latency_timecode) {
    text = "使わない（monitoring.latency が無効）";
  } else if (hasSrtOutput()) {
    text = "使わない（SRT 送り出しの映像に映るため）";
  } else if (!state.timecode) {
    text = "このブラウザでは計測できません（Chrome / Edge を使ってください）";
    warn = true;
  } else if (!state.clock.synced) {
    text = "時刻コードを付けて送信（Server の時計を確認中）";
    warn = true;
  } else {
    text = `時刻コードを付けて送信（映像の下端。時計の補正 ±${Math.ceil(state.clock.uncertaintyMs())} ms）`;
  }
  el.textContent = text;
  el.classList.toggle("warn", warn);
}

/** カメラ・マイクを取得してプレビューする。 */
async function acquireMedia() {
  const wantAudio = ui.audioEnabled.checked;
  releaseMedia();

  let stream;
  try {
    stream = await navigator.mediaDevices.getUserMedia({
      video: videoConstraints(),
      audio: wantAudio ? audioConstraints() : false,
    });
  } catch (err) {
    if (!wantAudio) throw new FatalError(describeMediaError(err, "カメラ"));
    // 映像だけで取得できるかを確かめ、原因がカメラかマイクかを切り分ける。
    let videoOnly;
    try {
      videoOnly = await navigator.mediaDevices.getUserMedia({ video: videoConstraints() });
    } catch (videoErr) {
      throw new FatalError(describeMediaError(videoErr, "カメラ"));
    }
    stopTracks(videoOnly);
    throw new AudioError(describeMediaError(err, "マイク"));
  }

  state.stream = stream;
  ui.preview.srcObject = stream;
  ui.placeholder.hidden = true;

  const [videoTrack] = stream.getVideoTracks();
  videoTrack.contentHint = "motion";
  state.sendStream = buildSendStream(stream);
  videoTrack.addEventListener("ended", () => {
    fatal("カメラが切断されました。接続を確認してから送信を再開してください。");
  });
  const [audioTrack] = stream.getAudioTracks();
  audioTrack?.addEventListener("ended", () => {
    fatal("マイクが切断されました。接続を確認してから送信を再開してください。");
  });

  renderTimecode();

  // 利用許可の後はデバイス名を取得できる。
  await refreshDevices();
  store.set("videoDevice", ui.videoDevice.value);
  if (wantAudio) store.set("audioDevice", ui.audioDevice.value);

  const s = videoTrack.getSettings();
  ui.st.resolution.textContent = `${s.width}×${s.height}（カメラ出力）`;
  ui.st.audio.textContent = audioTrack
    ? `${audioTrack.label || "マイク"}（${audioTrack.getSettings().channelCount ?? "?"}ch）`
    : "送信しない";
  const wanted = standardProfile().height;
  if (s.height < wanted) {
    showMessage(
      `カメラの出力が ${s.width}×${s.height} です。${wanted}p に対応したカメラ・設定を確認してください。`,
      { info: true },
    );
  }
}

// ---------- WebRTC ----------

function applyCodecPreferences(transceiver) {
  if (typeof RTCRtpSender.getCapabilities !== "function" || !transceiver.setCodecPreferences) return;
  const caps = RTCRtpSender.getCapabilities("video");
  if (!caps) return;
  const byMime = (mime) => caps.codecs.filter((c) => c.mimeType.toLowerCase() === mime);
  const preferred = [];
  for (const codec of state.config.video.codec_preference) {
    const list = byMime(`video/${codec.toLowerCase()}`);
    if (codec === "H264") {
      // packetization-mode=1 を優先する（Server・OBSでの扱いが一般的な形式）。
      list.sort((a, b) => {
        const pa = /packetization-mode=1/.test(a.sdpFmtpLine ?? "") ? 0 : 1;
        const pb = /packetization-mode=1/.test(b.sdpFmtpLine ?? "") ? 0 : 1;
        return pa - pb;
      });
    }
    preferred.push(...list);
  }
  // 再送・冗長化用のコーデックは残す。
  const extras = caps.codecs.filter((c) => /video\/(rtx|red|ulpfec|flexfec)/i.test(c.mimeType));
  if (preferred.length > 0) transceiver.setCodecPreferences([...preferred, ...extras]);
}

/** 品質レベルを送信設定（解像度の縮小率・上限ビットレート）へ反映する。dual の予備の送信もそろえる。 */
async function applyQuality(level) {
  const sender = state.videoSender;
  if (!sender) return;
  await applyEncoding(sender, level);
  await state.backup?.applyQuality();
}

/** SRT 送り出しのカメラは、帯域・CPU が足りないとき、解像度ではなく fps を下げる。 */
function keepResolution(params) {
  if (hasSrtOutput()) params.degradationPreference = "maintain-resolution";
}

async function applyEncoding(sender, level) {
  const video = state.config.video;
  const profile = level === "fallback" ? video.fallback : standardProfile();
  const kbps = level === "standard_max" ? profile.max_bitrate_kbps : profile.target_bitrate_kbps;
  const sourceHeight = state.stream?.getVideoTracks()[0]?.getSettings().height ?? profile.height;

  const params = sender.getParameters();
  keepResolution(params);
  if (!params.encodings || params.encodings.length === 0) params.encodings = [{}];
  const enc = params.encodings[0];
  enc.scaleResolutionDownBy = Math.max(1, sourceHeight / profile.height);
  enc.maxBitrate = kbps * 1000;
  enc.maxFramerate = profile.fps;
  await sender.setParameters(params);
}

function createPeerConnection() {
  const { pc, videoSender } = buildPeer();
  state.videoSender = videoSender;
  pc.addEventListener("connectionstatechange", () => onConnectionState(pc));
  return pc;
}

/** 映像・音声のトラックを付けた送信用の接続を作る（主の送信・予備の送信で共通）。 */
function buildPeer() {
  const iceServers = (state.config.ice_servers ?? []).map((s) => ({
    urls: s.urls,
    username: s.username,
    credential: s.credential,
  }));
  const pc = new RTCPeerConnection({ iceServers, bundlePolicy: "max-bundle" });
  const stream = state.sendStream;
  const [videoTrack] = stream.getVideoTracks();
  const [audioTrack] = stream.getAudioTracks();
  const v = standardProfile();

  const videoTx = pc.addTransceiver(videoTrack, {
    direction: "sendonly",
    streams: [stream],
    // WebRTC には目標ビットレートの指定がないため、上限を目標値に合わせる。
    sendEncodings: [{ maxBitrate: v.target_bitrate_kbps * 1000, maxFramerate: v.fps }],
  });
  applyCodecPreferences(videoTx);
  if (hasSrtOutput()) {
    // 自動の間は applyEncoding が呼ばれないため、最初から指定する。
    const params = videoTx.sender.getParameters();
    keepResolution(params);
    videoTx.sender.setParameters(params).catch(() => {});
  }

  if (audioTrack) {
    pc.addTransceiver(audioTrack, { direction: "sendonly", streams: [stream] });
  }
  return { pc, videoSender: videoTx.sender };
}

/** dual のカメラなら予備の送信を始める（主の送信の再接続とは独立して動く）。 */
function startBackupIfDual(cameraId) {
  if (redundancyOf(cameraId) !== "dual" || state.backup?.running) return;
  state.backup ??= new BackupSender({
    createPeer: buildPeer,
    loadConfig,
    startKbps,
    applyQuality: (sender) => applyEncoding(sender, state.quality?.level ?? "standard"),
    headers: (h) => auth.headers(h),
    clientId: state.clientId,
    backoff: state.config.reconnect.backoff_sec,
    onStatus: ({ kind, text }) => {
      ui.st.backup.textContent = text;
      ui.st.backup.classList.toggle("warn", kind === "reconnecting" || kind === "none");
    },
  });
  state.backup.start(cameraId, state.config.cluster?.backup ?? null);
}

function onConnectionState(pc) {
  if (pc !== state.pc) return;
  clearTimeout(state.disconnectTimer);
  switch (pc.connectionState) {
    case "connected":
      state.attempt = 0;
      setConnState("live");
      clearMessage();
      break;
    case "disconnected":
      // パケット損失による一時的な切断はICEが自然に回復することが多い。すぐに作り直すと
      // Server側の変換処理も再起動してOBSの映像が長く途切れるため、しばらく待ってから再接続する。
      setConnState("reconnecting", "通信が不安定");
      state.disconnectTimer = setTimeout(() => {
        if (pc === state.pc && pc.connectionState === "disconnected") {
          handleFailure(new WhipError("通信が途切れたまま回復しません"));
        }
      }, DISCONNECT_GRACE_MS);
      break;
    case "failed":
      handleFailure(new WhipError("接続が切断されました"));
      break;
    default:
      break;
  }
}

async function connect() {
  state.reconnectTimer = null;
  if (!state.running) return;
  setConnState("connecting");
  const cameraId = ui.cameraId.value;
  try {
    if (state.attempt > 0) {
      // Server が切り替わった後は、どの Server が応答しているかを取り直して表示する。
      // 管理Webで品質を変えるとコンテナが作り直されて再接続になるため、品質もここで取り直す（SRT 送り出しの有無も）。
      try {
        const before = JSON.stringify([cameraProfile(), hasSrtOutput()]);
        const { cluster, cameras, video } = await loadConfig();
        Object.assign(state.config, { cluster, cameras, video });
        renderTarget();
        renderQualityOptions();
        if (JSON.stringify([cameraProfile(), hasSrtOutput()]) !== before) {
          state.vp8Limited = false;
          releaseMedia();
        }
      } catch { /* 送信の再接続で確かめる */ }
      if (!state.running) return;
    }
    if (!state.stream) {
      await acquireMedia();
      await state.backup?.replaceTracks(state.sendStream);
    }
    startBackupIfDual(cameraId);
    state.pc = createPeerConnection();
    state.whip = new WhipClient(`/api/v1/cameras/${encodeURIComponent(cameraId)}/whip`, state.clientId, {
      headers: (h) => auth.headers(h),
    });
    await state.whip.publish(state.pc, { iceTimeoutMs: 2000, startKbps: startKbps() });
    state.quality = new QualityController(qualityControl(), applyQuality);
    await state.quality.setMode(ui.qualityMode.value);
    startStats();
  } catch (err) {
    handleFailure(err);
  }
}

function handleFailure(err) {
  // 停止済み、または再接続を予約済み（接続失敗と状態変化の通知が重なった場合）は何もしない。
  if (!state.running || state.reconnectTimer) return;
  if (err instanceof AudioError) {
    teardownPeer();
    state.running = false;
    state.backup?.stop();
    setConnState("error");
    showMessage(`${err.message}\n映像のみで送信する場合は下のボタンを押してください。`);
    ui.videoOnlyBtn.hidden = false;
    setControls();
    return;
  }
  if (err instanceof FatalError || (err instanceof WhipError && !err.retryable)) {
    fatal(err.message);
    return;
  }
  teardownPeer();
  const backoff = state.config.reconnect.backoff_sec;
  const delay = backoff[Math.min(state.attempt, backoff.length - 1)];
  state.attempt += 1;
  setConnState("reconnecting", `再接続待ち（${delay}秒）`);
  showMessage(`${err.message}\n${delay}秒後に再接続します（${state.attempt}回目）。`, { info: true });
  state.reconnectTimer = setTimeout(connect, delay * 1000);
}

function teardownPeer() {
  stopStats();
  clearTimeout(state.disconnectTimer);
  state.whip?.stop();
  state.whip = null;
  if (state.pc) {
    const pc = state.pc;
    state.pc = null;
    pc.close();
  }
  state.videoSender = null;
  state.quality = null;
  state.prevStats = null;
  state.lowFpsCount = 0;
  state.lowResCount = 0;
}

/** 自動では回復できない原因で停止し、理由を表示する。 */
function fatal(message) {
  state.running = false;
  clearTimeout(state.reconnectTimer);
  state.backup?.stop();
  teardownPeer();
  releaseMedia();
  ui.preview.srcObject = null;
  ui.placeholder.hidden = false;
  setConnState("error");
  showMessage(message);
  setControls();
}

// ---------- 統計 ----------

function startStats() {
  stopStats();
  state.statsTimer = setInterval(updateStats, state.config.quality_control.stats_interval_ms);
}

function stopStats() {
  clearInterval(state.statsTimer);
  state.statsTimer = null;
}

async function updateStats() {
  const pc = state.pc;
  if (!pc) return;
  const report = await pc.getStats().catch(() => null);
  if (!report || pc !== state.pc) return;

  let video;
  let audio;
  let remoteVideo;
  let transport;
  const pairs = new Map();
  const locals = new Map();
  const codecs = new Map();
  report.forEach((s) => {
    if (s.type === "outbound-rtp" && s.kind === "video") video = s;
    else if (s.type === "outbound-rtp" && s.kind === "audio") audio = s;
    else if (s.type === "remote-inbound-rtp" && s.kind === "video") remoteVideo = s;
    else if (s.type === "transport") transport = s;
    else if (s.type === "candidate-pair") pairs.set(s.id, s);
    else if (s.type === "local-candidate") locals.set(s.id, s);
    else if (s.type === "codec") codecs.set(s.id, s);
  });
  const pair =
    (transport?.selectedCandidatePairId && pairs.get(transport.selectedCandidatePairId)) ||
    [...pairs.values()].find((p) => p.nominated && p.state === "succeeded");

  const prev = state.prevStats;
  const rate = (cur, old) =>
    cur && old && cur.timestamp > old.timestamp
      ? ((cur.bytesSent - old.bytesSent) * 8) / (cur.timestamp - old.timestamp) // kbps（ms単位のため）
      : null;
  const videoKbps = rate(video, prev?.video);
  const audioKbps = rate(audio, prev?.audio);
  state.prevStats = { video, audio };

  const cfgVideo = state.config.video;
  const st = ui.st;
  if (video) {
    const codec = codecs.get(video.codecId)?.mimeType?.replace(/^video\//i, "") ?? "-";
    st.codec.textContent = codec + (/vp8/i.test(codec) ? "（ServerでH.264へ変換）" : "");
    st.resolution.textContent = video.frameWidth ? `${video.frameWidth}×${video.frameHeight}` : "-";
    const fps = video.framesPerSecond;
    st.fps.textContent = fps != null ? `${Math.round(fps)} fps` : "-";
    // 30fps を維持できない状態が続いたら表示する。
    const targetFps = state.quality?.level === "fallback" ? cfgVideo.fallback.fps : standardProfile().fps;
    state.lowFpsCount = fps != null && fps < targetFps * 0.9 ? state.lowFpsCount + 1 : 0;
    const lowFps = state.lowFpsCount >= 5;
    st.fps.classList.toggle("warn", lowFps);
    if (lowFps) {
      const reason = { cpu: "CPU負荷", bandwidth: "帯域不足", other: "その他" }[video.qualityLimitationReason];
      st.fps.textContent += `（${targetFps}fps 未達${reason ? `: ${reason}` : ""}）`;
    }
  }
  if (video) await checkProfile(video, codecs.get(video.codecId)?.mimeType ?? "");
  st.bitrate.textContent = fmtKbps(videoKbps);
  renderLoss(remoteVideo, video);

  const availableKbps = pair?.availableOutgoingBitrate != null ? pair.availableOutgoingBitrate / 1000 : null;
  st.available.textContent = availableKbps != null ? fmtKbps(availableKbps) : "取得できません";
  st.rtt.textContent = pair?.currentRoundTripTime != null ? `${Math.round(pair.currentRoundTripTime * 1000)} ms` : "-";
  const local = pair ? locals.get(pair.localCandidateId) : null;
  st.route.textContent = local ? (local.candidateType === "relay" ? "TURN経由" : "直接接続") : "-";
  if (audio) st.audio.textContent = `送信中 ${fmtKbps(audioKbps)}`;

  // 品質調整（映像に使える帯域 = 推定帯域 − 音声の送信量）
  const quality = state.quality;
  if (!quality) return;
  // dual では2本のうち帯域の小さい方で判断する（同じ品質で送るため）。
  const backupKbps = await state.backup?.availableKbps();
  const outgoing = backupKbps != null && availableKbps != null ? Math.min(availableKbps, backupKbps) : availableKbps;
  const videoAvailable = outgoing != null ? outgoing - (audioKbps ?? 0) : null;
  await quality.update(videoAvailable);
  renderQuality(quality, videoAvailable);
  renderTimecode();

  postQualityStats({
    codec: video ? (codecs.get(video.codecId)?.mimeType?.replace(/^video\//i, "") ?? "") : "",
    width: video?.frameWidth ?? null,
    height: video?.frameHeight ?? null,
    fps: num(video?.framesPerSecond),
    video_kbps: num(videoKbps),
    audio_kbps: num(audioKbps),
    available_kbps: num(availableKbps),
    rtt_ms: pair?.currentRoundTripTime != null ? num(pair.currentRoundTripTime * 1000) : null,
    loss_percent: remoteVideo?.fractionLost != null ? num(remoteVideo.fractionLost * 100) : null,
    packets_lost: num(remoteVideo?.packetsLost),
    nack_count: num(video?.nackCount),
    retransmitted_packets: num(video?.retransmittedPacketsSent),
    jitter_ms: remoteVideo?.jitter != null ? num(remoteVideo.jitter * 1000) : null,
    quality_level: quality.level,
    quality_limitation: video?.qualityLimitationReason ?? "",
    timecode: !!state.timecode,
  });
}

/** 1080p を超える品質で送れているかを確かめる（品質を指定したカメラだけ）。 */
async function checkProfile(video, mimeType) {
  if (!cameraProfile() || !state.quality) return;
  if (/vp8/i.test(mimeType) && !state.vp8Limited) {
    state.vp8Limited = true;
    state.quality.qc = qualityControl();
    renderQualityOptions();
    await applyQuality(state.quality.level);
  }
  const short = state.quality.level !== "fallback" && video.frameHeight && video.frameHeight < standardProfile().height;
  state.lowResCount = short ? state.lowResCount + 1 : 0;
}

/** 有限の数値ならそのまま、それ以外は null（JSON で送れる形にする）。 */
function num(v) {
  return typeof v === "number" && Number.isFinite(v) ? v : null;
}

/**
 * 映像の統計を Server へ送る（monitoring.quality。Grafana の映像品質のグラフに使う）。
 * 送れなくても送信は続ける。
 */
function postQualityStats(stats) {
  const interval = state.config.quality_stats_interval_sec;
  if (!interval || !state.whip) return;
  const now = performance.now();
  if (now - state.statsPostedAt < interval * 1000) return;
  state.statsPostedAt = now;
  const cameraId = ui.cameraId.value;
  auth
    .fetch(`/api/v1/cameras/${encodeURIComponent(cameraId)}/stats`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(stats),
    })
    .catch(() => {});
}

/**
 * 映像のパケット損失を表示する。Server（受信側）からの受信報告（RTCP）に基づく。
 * 損失が続く場合は経路（Wi-Fi・ルーター折り返し）やServerの受信バッファを確認する。
 */
function renderLoss(remoteVideo, video) {
  const el = ui.st.loss;
  if (!remoteVideo || remoteVideo.fractionLost == null) {
    el.textContent = "-";
    el.classList.remove("warn");
    return;
  }
  const percent = remoteVideo.fractionLost * 100;
  const parts = [`累計 ${remoteVideo.packetsLost ?? 0}`];
  if (video?.nackCount != null) parts.push(`再送要求 ${video.nackCount}`);
  if (video?.retransmittedPacketsSent != null) parts.push(`再送 ${video.retransmittedPacketsSent}`);
  el.textContent = `${percent.toFixed(1)}%（${parts.join("／")}）`;
  el.classList.toggle("warn", percent > LOSS_WARN_PERCENT);
}

function renderQuality(quality, videoAvailable) {
  const cfg = state.config;
  const fallback = quality.level === "fallback";
  const profile = fallback ? cfg.video.fallback : standardProfile();
  let text = `${profile.height}p${profile.fps}`;
  if (quality.mode !== "auto") text += "（手動固定）";
  else if (hasSrtOutput()) text += "（SRT 送り出しのため自動切替なし）";
  else if (!cfg.quality_control.enabled) text += "（自動切替無効）";
  else if (quality.unsupported) text += "（推定帯域を取得できないため自動切替不可。手動で変更してください）";
  else if (quality.holdRemainingSec() > 0) text += `（復帰保留 残り${quality.holdRemainingSec()}秒）`;
  ui.st.quality.textContent = text;
  ui.st.quality.classList.toggle("warn", fallback || quality.unsupported);

  const notes = [];
  if (fallback && quality.mode === "auto") {
    notes.push(`帯域不足のため ${cfg.video.fallback.height}p に品質を下げて送信しています。`);
  }
  if (fallback && videoAvailable != null && videoAvailable < cfg.video.fallback.target_bitrate_kbps) {
    notes.push(`${cfg.video.fallback.height}p でも帯域が不足しています（推定 ${fmtKbps(videoAvailable)}）。`);
  }
  if (state.vp8Limited) {
    notes.push(
      `このブラウザは H.264 で送れないため、${profile.height}p で送信しています。` +
        `${cameraProfile()?.height}p で送るには、H.264 の圧縮に対応した Chrome / Edge・PC を使ってください。`,
    );
  }
  if (state.lowResCount >= 10) {
    notes.push(
      `指定の ${profile.height}p より小さい ${ui.st.resolution.textContent} で送信しています。` +
        "カメラの出力・PC の性能・帯域を確認してください。",
    );
  }
  if (quality.lastError) notes.push(quality.lastError);
  ui.qualityBanner.textContent = notes.join("\n");
  ui.qualityBanner.hidden = notes.length === 0;
}

// ---------- 操作 ----------

async function startPreview() {
  clearMessage();
  try {
    await acquireMedia();
    setConnState("preview");
  } catch (err) {
    if (err instanceof AudioError) {
      setConnState("error");
      showMessage(`${err.message}\n映像のみで送信する場合は下のボタンを押してください。`);
      ui.videoOnlyBtn.hidden = false;
    } else {
      fatal(err.message);
    }
  }
  setControls();
}

async function startSending() {
  if (!ui.cameraId.value) {
    showMessage("カメラIDを選択してください。");
    return;
  }
  clearMessage();
  state.vp8Limited = false;
  resetStats();
  store.set("cameraId", ui.cameraId.value);
  state.running = true;
  state.attempt = 0;
  setControls();
  await connect();
  setControls();
}

function stopAll() {
  state.running = false;
  clearTimeout(state.reconnectTimer);
  state.reconnectTimer = null;
  state.backup?.stop();
  teardownPeer();
  releaseMedia();
  ui.preview.srcObject = null;
  ui.placeholder.hidden = false;
  setConnState("idle");
  clearMessage();
  resetStats();
  setControls();
}

async function onDeviceChange() {
  store.set("videoDevice", ui.videoDevice.value);
  store.set("audioDevice", ui.audioDevice.value);
  if (!state.stream) return;
  // 送信中・プレビュー中はデバイスを取り直し、送信中のトラックを差し替える。
  try {
    await acquireMedia();
    if (state.pc) {
      for (const tx of state.pc.getTransceivers()) {
        const track = state.sendStream.getTracks().find((t) => t.kind === tx.receiver.track.kind);
        if (track) await tx.sender.replaceTrack(track);
      }
      if (state.quality) await applyQuality(state.quality.level);
    }
    await state.backup?.replaceTracks(state.sendStream);
  } catch (err) {
    if (err instanceof AudioError) fatal(`${err.message}\n音声を無効にするか、別のマイクを選択してください。`);
    else fatal(err.message);
  }
}

async function init() {
  state.clientId = getClientId();
  if (!window.isSecureContext || !navigator.mediaDevices?.getUserMedia) {
    setConnState("error");
    showMessage("この画面は HTTPS で開いてください（カメラ・マイクは安全な接続でのみ利用できます）。");
    ui.startBtn.disabled = true;
    ui.previewBtn.disabled = true;
    return;
  }

  try {
    await auth.ensure("camera");
    state.config = await loadConfig();
  } catch (err) {
    setConnState("error");
    showMessage(`${err.message}\nServer の稼働状態を確認してください。`);
    ui.startBtn.disabled = true;
    ui.previewBtn.disabled = true;
    return;
  }
  ui.version.textContent = `v${state.config.version}`;
  // 遅延計測の時刻コードは Server の時計で描く。
  if (state.config.latency_timecode) state.clock.start();
  if (state.config.cluster && window.location.hostname !== state.config.cluster.camera_host) {
    showMessage(
      `冗長構成では https://${state.config.cluster.camera_host}/ （カメラ用の共通IP）で開いてください。今のアドレスでは、この Server が止まると送信が止まります。`,
      { info: true },
    );
  }

  // HDMI 機器のカメラは、この画面からは送らない。
  const cameras = state.config.cameras.filter((c) => c.source !== "device");
  if (cameras.length === 0) {
    showMessage("ブラウザから送るカメラが登録されていません。管理Web（/admin/）でカメラを追加してから再読み込みしてください。");
  }
  // 管理Webの「送信画面」リンク（?camera=<ID>）で開いた場合はそのカメラIDを選ぶ。
  const requested = new URLSearchParams(window.location.search).get("camera");
  fillSelect(
    ui.cameraId,
    cameras.map((c) => ({
      value: c.id,
      label: `${c.name}（${c.id}${c.profile ? `・${c.profile}` : ""}）`,
    })),
    requested ?? store.get("cameraId"),
  );
  renderTarget();
  renderQualityOptions();
  const savedAudio = store.get("audioEnabled");
  ui.audioEnabled.checked = savedAudio == null ? state.config.audio.enabled : savedAudio === "1";
  const savedProcessing = store.get("audioProcessing");
  if (savedProcessing != null) ui.audioProcessing.checked = savedProcessing === "1";

  await refreshDevices().catch(() => {});
  navigator.mediaDevices.addEventListener("devicechange", () => refreshDevices().catch(() => {}));

  ui.previewBtn.addEventListener("click", startPreview);
  ui.startBtn.addEventListener("click", startSending);
  ui.stopBtn.addEventListener("click", stopAll);
  ui.videoOnlyBtn.addEventListener("click", () => {
    ui.audioEnabled.checked = false;
    store.set("audioEnabled", "0");
    startSending();
  });
  ui.videoDevice.addEventListener("change", onDeviceChange);
  ui.audioDevice.addEventListener("change", onDeviceChange);
  ui.audioEnabled.addEventListener("change", async () => {
    store.set("audioEnabled", ui.audioEnabled.checked ? "1" : "0");
    setControls();
    if (state.stream) await startPreview();
  });
  ui.audioProcessing.addEventListener("change", async () => {
    store.set("audioProcessing", ui.audioProcessing.checked ? "1" : "0");
    if (state.stream) await startPreview();
  });
  ui.qualityMode.addEventListener("change", async () => {
    if (state.quality) {
      await state.quality.setMode(ui.qualityMode.value);
      if (state.quality.lastError) showMessage(state.quality.lastError);
    }
  });
  ui.cameraId.addEventListener("change", async () => {
    state.vp8Limited = false;
    renderTarget();
    renderQualityOptions();
    // プレビュー中なら、そのカメラの品質で取り直す。
    if (state.stream) await startPreview();
  });
  window.addEventListener("pagehide", () => {
    state.whip?.stop();
    state.backup?.stop();
  });

  setConnState("idle");
  setControls();
}

init();
