// AMoRe v0.7 - 管理Web
// カメラの追加・削除・名前変更・録画切替、カメラごとのコンテナ操作・不調の表示、映像確認（WHEP）、AIによる障害診断を行う。
// 冗長構成では Server ごとの状態・共通IPの受け持ち・中継を表示し、カメラごとに single / dual を切り替える。

import { WhepPlayer } from "/admin/whep.js";
import { auth } from "/login.js";

const POLL_MS = 3000;

const $ = (id) => document.getElementById(id);
const ui = {
  dockerBadge: $("dockerBadge"),
  senderLink: $("senderLink"),
  dockLink: $("dockLink"),
  monitorLink: $("monitorLink"),
  cameraCount: $("cameraCount"),
  reconcileInfo: $("reconcileInfo"),
  reconcileBtn: $("reconcileBtn"),
  addBtn: $("addBtn"),
  alerts: $("alerts"),
  cameras: $("cameras"),
  empty: $("empty"),
  events: $("events"),
  toast: $("toast"),
  template: $("cardTemplate"),
  cluster: $("cluster"),
  clusterInfo: $("clusterInfo"),
  clusterServers: $("clusterServers"),
};

const state = {
  overview: null,
  iceServers: [],
  cards: new Map(), // id -> { el, player }
  busy: false,
};

// ---------- 共通 ----------

async function api(method, path, body) {
  const opts = { method, headers: {} };
  if (body !== undefined) {
    opts.headers["Content-Type"] = "application/json";
    opts.body = JSON.stringify(body);
  }
  const res = await auth.fetch(path, opts);
  const text = await res.text();
  let data = null;
  try { data = text ? JSON.parse(text) : null; } catch { data = text; }
  if (!res.ok) {
    const msg = (data && data.error) || (typeof data === "string" && data) || `HTTP ${res.status}`;
    throw new Error(msg);
  }
  return data;
}

let toastTimer;
function toast(message, { error = false, ms = 5000 } = {}) {
  ui.toast.textContent = message;
  ui.toast.classList.toggle("err", error);
  ui.toast.hidden = false;
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { ui.toast.hidden = true; }, ms);
}

function setBusy(busy) {
  state.busy = busy;
  ui.reconcileBtn.disabled = busy;
  ui.addBtn.disabled = busy || !state.overview?.next_camera_id;
  for (const { el } of state.cards.values()) {
    el.querySelectorAll(".actions button").forEach((b) => { b.disabled = busy; });
  }
}

function reconcileMessage(result) {
  if (!result) return "";
  const r = result.reconcile ?? result;
  return r.errors?.length ? `コンテナ操作でエラー:\n${r.errors.join("\n")}` : `コンテナ: ${r.summary}`;
}

const CONTAINER_STATE = {
  running: ["稼働中", "ok"],
  restarting: ["再起動中", "warn"],
  created: ["作成済み", "warn"],
  paused: ["一時停止", "warn"],
  exited: ["停止", "err"],
  dead: ["異常終了", "err"],
};

const codecNames = (list) => list.map((c) => (c === "MPEG-4 Audio" ? "AAC" : c)).join(" / ");

function fmtTime(ms) {
  return new Date(ms).toLocaleTimeString("ja-JP");
}

/** AI の回答（Markdown）を安全に表示する（見出し・箇条書き・コード・太字だけ対応）。 */
function renderMarkdown(md, container) {
  const esc = (s) => s.replace(/[&<>"']/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" })[c]);
  const inline = (s) => esc(s)
    .replace(/`([^`]+)`/g, "<code>$1</code>")
    .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
  const out = [];
  let list = null;
  let code = null;
  const closeList = () => { if (list) { out.push(`</${list}>`); list = null; } };
  for (const line of md.split(/\r?\n/)) {
    if (code !== null) {
      if (line.startsWith("```")) { out.push(`<pre>${esc(code.join("\n"))}</pre>`); code = null; } else { code.push(line); }
      continue;
    }
    if (line.startsWith("```")) { closeList(); code = []; continue; }
    const h = line.match(/^(#{1,4})\s+(.*)$/);
    const ul = line.match(/^\s*[-*]\s+(.*)$/);
    const ol = line.match(/^\s*\d+[.)]\s+(.*)$/);
    if (h) { closeList(); out.push(`<h${Math.min(h[1].length + 2, 6)}>${inline(h[2])}</h${Math.min(h[1].length + 2, 6)}>`); }
    else if (ul || ol) {
      const tag = ul ? "ul" : "ol";
      if (list !== tag) { closeList(); out.push(`<${tag}>`); list = tag; }
      out.push(`<li>${inline((ul || ol)[1])}</li>`);
    } else if (line.trim() === "") { closeList(); }
    else { closeList(); out.push(`<p>${inline(line)}</p>`); }
  }
  if (code !== null) out.push(`<pre>${esc(code.join("\n"))}</pre>`);
  closeList();
  container.innerHTML = out.join("");
}

// ---------- 確認ダイアログ ----------

function confirmAction(title, text, okLabel = "実行") {
  const dialog = $("confirmDialog");
  $("confirmTitle").textContent = title;
  $("confirmText").textContent = text;
  $("confirmOk").textContent = okLabel;
  return new Promise((resolve) => {
    dialog.addEventListener("close", () => resolve(dialog.returnValue === "ok"), { once: true });
    dialog.returnValue = "";
    dialog.showModal();
  });
}

$("confirmOk").addEventListener("click", (ev) => {
  ev.preventDefault();
  $("confirmDialog").close("ok");
});

document.querySelectorAll("dialog [data-close]").forEach((btn) => {
  btn.addEventListener("click", () => btn.closest("dialog").close("cancel"));
});

// ---------- カード ----------

function createCard(id) {
  const el = ui.template.content.firstElementChild.cloneNode(true);
  el.dataset.id = id;
  const video = el.querySelector(".video");
  const msg = el.querySelector(".preview-msg");
  const previewBtn = el.querySelector(".preview-btn");
  const muteBtn = el.querySelector(".mute-btn");
  let infoTimer = null;

  const player = new WhepPlayer(id, video, {
    iceServers: state.iceServers,
    headers: (h) => auth.headers(h),
    onState: (s, text) => {
      msg.textContent = text ?? "";
      msg.classList.toggle("err", s === "failed");
      const active = s === "connecting" || s === "playing";
      previewBtn.textContent = active ? "停止" : "映像確認";
      el.querySelector(".placeholder").hidden = s === "playing";
      muteBtn.hidden = s !== "playing";
      clearInterval(infoTimer);
      const info = el.querySelector(".video-info");
      info.hidden = true;
      if (s === "playing") {
        infoTimer = setInterval(() => {
          if (video.videoWidth) {
            info.textContent = `${video.videoWidth}×${video.videoHeight}`;
            info.hidden = false;
          }
        }, 1000);
      } else {
        video.muted = true;
        muteBtn.textContent = "音声をオン";
      }
    },
  });

  previewBtn.addEventListener("click", () => {
    if (player.active) player.stop();
    else player.start().catch(() => {});
  });
  muteBtn.addEventListener("click", () => {
    video.muted = !video.muted;
    muteBtn.textContent = video.muted ? "音声をオン" : "音声をオフ";
  });
  el.querySelector(".copy-btn").addEventListener("click", async (ev) => {
    const input = el.querySelector(".srt");
    const btn = ev.currentTarget;
    try {
      await navigator.clipboard.writeText(input.value);
      btn.textContent = "コピー済";
    } catch {
      input.focus();
      input.select();
      btn.textContent = "Ctrl+C";
    }
    setTimeout(() => { btn.textContent = "コピー"; }, 1500);
  });
  el.querySelector(".rename-btn").addEventListener("click", () => openRename(id));
  el.querySelector(".restart-btn").addEventListener("click", () => restartCamera(id));
  el.querySelector(".logs-btn").addEventListener("click", () => openLogs(id));
  el.querySelector(".delete-btn").addEventListener("click", () => deleteCamera(id));
  el.querySelector(".record-btn").addEventListener("click", () => toggleRecording(id));
  el.querySelector(".redundancy-btn").addEventListener("click", () => toggleRedundancy(id));
  el.querySelector(".profile-btn").addEventListener("click", () => openProfile(id));
  el.querySelector(".output-btn").addEventListener("click", () => openOutput(id));
  el.querySelector(".device-btn").addEventListener("click", () => openDevice(id));
  el.querySelector(".diagnose-btn").addEventListener("click", () => openDiagnosis(id));

  ui.cameras.append(el);
  const entry = { el, player };
  state.cards.set(id, entry);
  return entry;
}

function setDd(el, text, cls = "") {
  el.textContent = text;
  el.className = el.className.split(" ").filter((c) => !["ok", "warn", "err"].includes(c)).join(" ");
  if (cls) el.classList.add(cls);
}

/** HDMI 機器の状態（1行）。 */
function deviceText(d) {
  if (!d) return ["つながっていません（機器の電源・LAN・設定を確認してください）", "warn"];
  const parts = [
    d.hdmi_locked ? `HDMI ${d.width}×${d.height} ${d.fps.toFixed(0)}fps` : "HDMI の信号がありません",
    `${(d.receive_kbps / 1000).toFixed(1)}Mbps`,
    `往復 ${d.rtt_ms}ms`,
    `欠け ${d.missing}（復元 ${d.recovered}・損失 ${d.lost}）`,
  ];
  if (d.temperature_c != null) parts.push(`${d.temperature_c.toFixed(0)}℃`);
  return [parts.join("　"), d.hdmi_locked ? "ok" : "err"];
}

function outputText(o) {
  const dest = `${o.host}:${o.port}`;
  switch (o.state) {
    case "sending": {
      const parts = [`送信中 ${dest}`];
      if (o.send_mbps != null) parts.push(`${o.send_mbps.toFixed(1)}Mbps`);
      if (o.rtt_ms != null) parts.push(`往復 ${o.rtt_ms.toFixed(0)}ms`);
      if (o.packets_retrans != null) parts.push(`再送 ${o.packets_retrans}`);
      return [parts.join("　"), "ok"];
    }
    case "error": return [`${dest} へ送れません: ${o.error}　自動でつなぎ直します`, "err"];
    case "no_video": return [`映像なし（${dest} へはカメラの受信後に送ります）`, ""];
    case "standby": return [o.sender ? `Server ${o.sender} が ${dest} へ送ります` : `送る Server が決まっていません（共通IPを確認してください）`, o.sender ? "" : "warn"];
    case "unavailable": return [`カメラのコンテナが応答しません（${dest}）`, "warn"];
    default: return [`${dest} へ接続中`, "warn"];
  }
}

function renderCard(cam, entry, ov) {
  const { el } = entry;
  el.querySelector(".name").textContent = cam.name;
  el.querySelector(".cid").textContent = `${cam.id}　/　${cam.container?.name ?? "コンテナ未作成"}`;

  const badge = el.querySelector(".state");
  let [label, cls] = cam.container ? (CONTAINER_STATE[cam.container.state] ?? [cam.container.state, "warn"]) : ["未作成", "err"];
  if (cam.health.problem && cls === "ok") [label, cls] = ["不調", "err"];
  badge.textContent = label;
  badge.className = `badge state ${cls}`;
  el.querySelector(".rec").hidden = !cam.recording;
  el.classList.toggle("has-problem", !!cam.health.problem);

  // 不調の理由・自動復旧の状況・直近ログ
  const problem = el.querySelector(".problem");
  problem.hidden = !cam.health.problem;
  if (cam.health.problem) {
    el.querySelector(".problem-text").textContent = cam.health.problem;
    el.querySelector(".problem-recovery").textContent = cam.health.recovery ?? "自動で確認・復旧しています";
    const logs = el.querySelector(".problem-logs");
    logs.hidden = cam.health.logs.length === 0;
    logs.querySelector("pre").textContent = cam.health.logs.join("\n");
  }

  const recv = el.querySelector(".recv");
  if (cam.receiving && cam.output_ready) {
    const enc = cam.reencoding ? "H.264へ変換中" : "再エンコードなし";
    setDd(recv, `受信中　${codecNames(cam.input_codecs)} → ${codecNames(cam.output_codecs)}（${enc}）`, "ok");
  } else if (cam.receiving) {
    setDd(recv, `受信中・変換準備中（${codecNames(cam.input_codecs)}）`, "warn");
  } else if (cam.media_error) {
    setDd(recv, cam.media_error, "err");
  } else if (cam.relay_from && cam.output_ready) {
    setDd(recv, `Server ${cam.relay_from} から中継中（${codecNames(cam.output_codecs)}）`, "ok");
  } else if (cam.relay_from) {
    setDd(recv, `Server ${cam.relay_from} からの中継を準備中`, "warn");
  } else {
    setDd(recv, "未送信");
  }
  const isDevice = cam.source === "device";
  el.querySelectorAll(".device-row").forEach((n) => { n.hidden = !isDevice; });
  if (isDevice) setDd(el.querySelector(".device"), ...deviceText(cam.device));
  el.querySelector(".device-btn").hidden = !isDevice;
  el.querySelector(".sender-link").hidden = isDevice;
  const profileBtn = el.querySelector(".profile-btn");
  profileBtn.hidden = isDevice || !ov.profiles.length;
  profileBtn.textContent = `品質: ${cam.profile ?? "標準"}`;
  const clustered = !!ov.cluster;
  el.querySelectorAll(".redundancy-row").forEach((n) => { n.hidden = !clustered; });
  if (clustered) {
    const sites = cam.direct_sites.length ? `直接受信: ${cam.direct_sites.join("・")}` : "どの Server も直接受信していません";
    const mode = cam.redundancy === "dual" ? "二重送信（dual）" : "共通IPのみ（single）";
    setDd(el.querySelector(".redundancy"), `${mode}　${sites}`, cam.redundancy === "dual" && cam.direct_sites.length < 2 && cam.direct_sites.length > 0 ? "warn" : "");
  }
  const redundancyBtn = el.querySelector(".redundancy-btn");
  redundancyBtn.hidden = !clustered || isDevice;
  redundancyBtn.textContent = cam.redundancy === "dual" ? "single にする" : "dual にする";
  setDd(el.querySelector(".obs"), `${cam.srt_readers} 接続${cam.preview_viewers ? `（映像確認・モニター ${cam.preview_viewers}）` : ""}`, cam.srt_readers ? "ok" : "");
  el.querySelectorAll(".output-row").forEach((n) => { n.hidden = !cam.srt_output; });
  if (cam.srt_output) setDd(el.querySelector(".output"), ...outputText(cam.srt_output));
  const v = cam.ai_vision;
  setDd(
    el.querySelector(".ai"),
    v ? `${v.anomaly ? `⚠ ${v.anomalies.join(" / ")}` : v.summary}（品質 ${v.quality}/5・${fmtTime(v.at_ms)}）` : "-",
    v?.anomaly ? "err" : "",
  );
  setDd(el.querySelector(".ports"), `WebRTC ${cam.webrtc_udp_port}/udp　SRT ${cam.srt_port}/udp`);
  setDd(el.querySelector(".cstatus"), cam.container ? cam.container.status : "未作成（「再起動」または「再適用」で作成）", cam.container ? "" : "err");

  const srt = el.querySelector(".srt");
  if (document.activeElement !== srt) srt.value = cam.srt_url;
  el.querySelector(".sender-link").href = `/?camera=${encodeURIComponent(cam.id)}`;
  el.querySelector(".record-btn").textContent = cam.recording ? "録画を止める" : "録画する";
  el.querySelector(".diagnose-btn").hidden = !ov.ai_diagnosis;
}

function renderAlerts(ov) {
  const alerts = [];
  const rt = ov.runtime;
  if (rt.docker_error) {
    alerts.push(["err", `Docker / Kubernetes API に接続できません。カメラのコンテナを操作できません。\n${rt.docker_error}`]);
  } else if (!rt.image_ready) {
    alerts.push(rt.image_error
      ? ["err", `コンテナのイメージ ${ov.image} を取得できません。\n${rt.image_error}`]
      : ["warn", `コンテナのイメージ ${ov.image} を準備しています（初回は数分かかります）。`]);
  }
  const troubled = ov.cameras.filter((c) => c.health.problem);
  if (troubled.length) {
    alerts.push(["err", `不調のカメラがあります: ${troubled.map((c) => `${c.name}（${c.id}）`).join("、")}\n各カードに理由と直近のログを表示しています。`]);
  }
  ui.alerts.replaceChildren(...alerts.map(([cls, text]) => {
    const div = document.createElement("div");
    div.className = `alert ${cls}`;
    div.textContent = text;
    return div;
  }));
}

/** 冗長構成：Server ごとの稼働・共通IPの受け持ち。 */
function renderCluster(ov) {
  const c = ov.cluster;
  ui.cluster.hidden = !c;
  if (!c) return;
  ui.clusterInfo.textContent =
    `この画面の Server: ${c.site}　カメラ用の共通IP: ${c.camera_host}　OBS 用の共通IP: ${c.obs_host}` +
    (c.keepalived ? "" : "（keepalived は使わない設定）");
  const vip = (v) => (v == null ? "-" : v ? "受け持ち中" : "");
  ui.clusterServers.replaceChildren(...c.servers.map((s) => {
    const tr = document.createElement("tr");
    const status = s.up ? "稼働中" : `停止・接続不可${s.error ? `（${s.error}）` : ""}`;
    const cells = [
      `${s.name}${s.self ? "（この Server）" : ""}`,
      s.url,
      String(s.priority),
      status,
      vip(s.camera_vip),
      vip(s.obs_vip),
      s.version ? `v${s.version}` : "-",
    ];
    for (const text of cells) {
      const td = document.createElement("td");
      td.textContent = text;
      tr.append(td);
    }
    tr.className = s.up ? "" : "down";
    return tr;
  }));
  const down = c.servers.filter((s) => !s.up);
  if (down.length) {
    ui.clusterInfo.textContent += `\n停止中の Server: ${down.map((s) => s.name).join("、")}（共通IPは稼働中の Server が受け持ちます）`;
  }
}

function renderEvents(ov) {
  const events = ov.recent_events ?? [];
  if (events.length === 0) return;
  ui.events.replaceChildren(...events.map((e) => {
    const li = document.createElement("li");
    li.className = `event ${e.level}`;
    li.textContent = `${fmtTime(e.time_ms)}　${e.text}`;
    return li;
  }));
}

function render(ov) {
  state.overview = ov;
  const rt = ov.runtime;

  if (rt.docker_error) {
    ui.dockerBadge.textContent = "Docker / k8s 接続不可";
    ui.dockerBadge.className = "badge err";
  } else if (rt.docker_version) {
    ui.dockerBadge.textContent = rt.docker_version.startsWith("k8s") ? rt.docker_version : `Docker ${rt.docker_version}`;
    ui.dockerBadge.className = "badge ok";
  }
  ui.senderLink.href = ov.sender_url;
  ui.dockLink.href = ov.dock_url;
  ui.monitorLink.href = ov.monitor_url;
  ui.cameraCount.textContent = `カメラ ${ov.cameras.length} / ${ov.max_cameras} 台`;
  if (rt.last_reconcile_at) {
    const time = new Date(rt.last_reconcile_at * 1000).toLocaleTimeString("ja-JP");
    ui.reconcileInfo.textContent = `最終確認 ${time}：${rt.last_reconcile}　録画の保存先 ${ov.recording_dir}`;
  }
  ui.addBtn.disabled = state.busy || !ov.next_camera_id;
  ui.addBtn.title = ov.next_camera_id ? "" : "カメラ数の上限に達しています";
  renderAlerts(ov);
  renderCluster(ov);
  renderEvents(ov);

  const ids = new Set(ov.cameras.map((c) => c.id));
  for (const [id, entry] of state.cards) {
    if (!ids.has(id)) {
      entry.player.stop();
      entry.el.remove();
      state.cards.delete(id);
    }
  }
  for (const cam of ov.cameras) {
    const entry = state.cards.get(cam.id) ?? createCard(cam.id);
    renderCard(cam, entry, ov);
  }
  ui.empty.hidden = ov.cameras.length > 0;
  setBusy(state.busy);
}

async function refresh() {
  try {
    render(await api("GET", "/api/v1/admin/overview"));
  } catch (e) {
    ui.dockerBadge.textContent = "Server 接続不可";
    ui.dockerBadge.className = "badge err";
    ui.alerts.replaceChildren(Object.assign(document.createElement("div"), {
      className: "alert err",
      textContent: `AMoRe Server に接続できません（${e.message}）。`,
    }));
  }
}

// ---------- 操作 ----------

async function runBusy(fn) {
  setBusy(true);
  try {
    await fn();
  } finally {
    setBusy(false);
    await refresh();
  }
}

const findCamera = (id) => state.overview?.cameras.find((c) => c.id === id);

/** 品質の選択肢（標準＋AMoRe.yaml の video.profiles）。 */
function fillProfiles(select, current) {
  const names = state.overview?.profiles ?? [];
  select.replaceChildren(new Option("標準（1080p30）", ""), ...names.map((n) => new Option(n, n)));
  select.value = current ?? "";
}

$("addSource").addEventListener("change", () => {
  $("addProfileRow").hidden = $("addSource").value === "device";
});

ui.addBtn.addEventListener("click", () => {
  const ov = state.overview;
  $("addId").value = "";
  $("addId").placeholder = ov?.next_camera_id ?? "";
  $("addName").value = "";
  $("addSource").value = "browser";
  $("addSource").disabled = !ov?.device_link;
  fillProfiles($("addProfile"), null);
  $("addProfileRow").hidden = false;
  $("addError").hidden = true;
  $("addDialog").showModal();
  $("addName").focus();
});

$("addForm").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  const id = $("addId").value.trim();
  const name = $("addName").value.trim();
  const source = $("addSource").value;
  const profile = source === "browser" && $("addProfile").value ? $("addProfile").value : undefined;
  const submit = $("addSubmit");
  submit.disabled = true;
  submit.textContent = "コンテナ作成中…";
  try {
    await runBusy(async () => {
      const result = await api("POST", "/api/v1/admin/cameras", { id: id || undefined, name, source, profile });
      $("addDialog").close();
      if (source === "device") openDevice(result.camera.id);
      const errs = result.reconcile?.errors ?? [];
      toast(`カメラ ${result.camera.name}（${result.camera.id}）を追加しました。\nOBS: ${result.srt_url}\n${reconcileMessage(result)}`, { error: errs.length > 0, ms: 9000 });
    });
  } catch (e) {
    $("addError").textContent = e.message;
    $("addError").hidden = false;
  } finally {
    submit.disabled = false;
    submit.textContent = "追加";
  }
});

let renameId = null;
function openRename(id) {
  const cam = findCamera(id);
  renameId = id;
  $("renameTarget").textContent = `カメラID: ${id}`;
  $("renameName").value = cam?.name ?? "";
  $("renameError").hidden = true;
  $("renameDialog").showModal();
  $("renameName").select();
}

$("renameForm").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  try {
    await runBusy(async () => {
      await api("PATCH", `/api/v1/admin/cameras/${encodeURIComponent(renameId)}`, { name: $("renameName").value.trim() });
      $("renameDialog").close();
      toast("表示名を変更しました。");
    });
  } catch (e) {
    $("renameError").textContent = e.message;
    $("renameError").hidden = false;
  }
});

let profileId = null;
function openProfile(id) {
  profileId = id;
  const cam = findCamera(id);
  $("profileTarget").textContent = `${cam?.name ?? id}（${id}）`;
  fillProfiles($("profileSelect"), cam?.profile);
  $("profileError").hidden = true;
  $("profileDialog").showModal();
}

$("profileForm").addEventListener("submit", async (ev) => {
  ev.preventDefault();
  state.cards.get(profileId)?.player.stop();
  try {
    await runBusy(async () => {
      const result = await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(profileId)}/profile`, { profile: $("profileSelect").value || null });
      $("profileDialog").close();
      toast(`カメラ ${profileId} の品質を ${result.profile ?? "標準"} にしました。\n${reconcileMessage(result)}`, { error: (result.reconcile?.errors ?? []).length > 0 });
    });
  } catch (e) {
    $("profileError").textContent = e.message;
    $("profileError").hidden = false;
  }
});

let outputId = null;
function openOutput(id) {
  outputId = id;
  const cam = findCamera(id);
  const o = cam?.srt_output;
  $("outputTarget").textContent = `${cam?.name ?? id}（${id}）`;
  $("outputHost").value = o?.host ?? "";
  $("outputPort").value = o?.port ?? "";
  $("outputLatency").value = o?.latency_ms ?? "";
  $("outputStreamId").value = o?.stream_id ?? "";
  $("outputClear").hidden = !o;
  $("outputProfileNote").hidden = !cam?.profile;
  $("outputSenderNote").hidden = cam?.source === "device";
  $("outputError").hidden = true;
  $("outputDialog").showModal();
}

async function saveOutput(output) {
  $("outputError").hidden = true;
  try {
    await runBusy(async () => {
      await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(outputId)}/srt-output`, { output });
      $("outputDialog").close();
      toast(output
        ? `カメラ ${outputId} の映像を ${output.host}:${output.port} へ送ります。数秒でつながります。`
        : `カメラ ${outputId} の SRT 送り出しをやめました。`);
    });
  } catch (e) {
    $("outputError").textContent = e.message;
    $("outputError").hidden = false;
  }
}

$("outputForm").addEventListener("submit", (ev) => {
  ev.preventDefault();
  const latency = $("outputLatency").value;
  saveOutput({
    host: $("outputHost").value.trim(),
    port: Number($("outputPort").value),
    latency_ms: latency ? Number(latency) : null,
    stream_id: $("outputStreamId").value.trim() || null,
  });
});

$("outputClear").addEventListener("click", () => saveOutput(null));

let deviceId = null;
async function loadDevice(method, path) {
  const error = $("deviceError");
  error.hidden = true;
  try {
    const d = await api(method, `/api/v1/admin/cameras/${encodeURIComponent(deviceId)}/${path}`);
    $("deviceCommands").textContent = d.commands;
    return true;
  } catch (e) {
    error.textContent = e.message;
    error.hidden = false;
    return false;
  }
}

function openDevice(id) {
  deviceId = id;
  $("deviceTarget").textContent = `カメラID: ${id}`;
  $("deviceCommands").textContent = "";
  $("deviceDialog").showModal();
  loadDevice("GET", "device");
}

// 画面を閉じたらキーを残さない。
$("deviceDialog").addEventListener("close", () => { $("deviceCommands").textContent = ""; });

$("deviceCopy").addEventListener("click", async () => {
  try {
    await navigator.clipboard.writeText($("deviceCommands").textContent);
    toast("コピーしました。");
  } catch {
    getSelection().selectAllChildren($("deviceCommands"));
  }
});

$("deviceRenew").addEventListener("click", async () => {
  const ok = await confirmAction(
    "キーを再発行",
    `カメラ ${deviceId} の HDMI 機器のキーを新しくします。\n今つながっている機器はすぐに切断され、新しいキーを入れるまで送信できません。`,
    "再発行",
  );
  if (ok && (await loadDevice("POST", "device/key"))) toast("キーを再発行しました。機器に入れ直してください。");
});

async function toggleRecording(id) {
  const cam = findCamera(id);
  const enable = !cam?.recording;
  const ok = await confirmAction(
    enable ? "録画を開始" : "録画を停止",
    `${cam?.name ?? id}（${id}）の録画を${enable ? "有効" : "無効"}にします。\n` +
      `設定を反映するため、このカメラのコンテナを作り直します。送信中の映像とOBSの受信は数秒途切れ、自動で再接続します。\n` +
      `保存先: ${state.overview?.recording_dir ?? ""}`,
    enable ? "録画する" : "録画を止める",
  );
  if (!ok) return;
  state.cards.get(id)?.player.stop();
  try {
    await runBusy(async () => {
      const result = await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(id)}/record`, { enabled: enable });
      toast(`カメラ ${id} の録画を${enable ? "有効" : "無効"}にしました。\n${reconcileMessage(result)}`, { error: (result.reconcile?.errors ?? []).length > 0 });
    });
  } catch (e) {
    toast(`録画の設定を変更できませんでした: ${e.message}`, { error: true });
  }
}

async function toggleRedundancy(id) {
  const cam = findCamera(id);
  const mode = cam?.redundancy === "dual" ? "single" : "dual";
  const ok = await confirmAction(
    mode === "dual" ? "二重送信（dual）にする" : "共通IPのみ（single）にする",
    mode === "dual"
      ? `${cam?.name ?? id}（${id}）を、共通IPに加えて別の Server の実IPへも同時に送るようにします。\n` +
        "Server の切替時も途切れなくなりますが、カメラPCの上り帯域と負荷が2倍になります。\n" +
        "送信画面で送信をやり直す（停止→送信開始）と反映されます。全 Server に配られます。"
      : `${cam?.name ?? id}（${id}）を共通IPだけへ送るようにします。Server の切替時は数秒途切れます。\n` +
        "送信画面で送信をやり直す（停止→送信開始）と反映されます。全 Server に配られます。",
    mode === "dual" ? "dual にする" : "single にする",
  );
  if (!ok) return;
  try {
    await runBusy(async () => {
      await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(id)}/redundancy`, { mode });
      toast(`カメラ ${id} を ${mode} にしました。送信画面で送信をやり直すと反映されます。`);
    });
  } catch (e) {
    toast(`冗長化の方式を変更できませんでした: ${e.message}`, { error: true });
  }
}

async function deleteCamera(id) {
  const cam = findCamera(id);
  const ok = await confirmAction(
    "カメラを削除",
    `${cam?.name ?? id}（${id}）を削除します。\n` +
      `コンテナ ${cam?.container?.name ?? ""} も削除され、送信中の映像とOBSの受信は停止します。\n` +
      "AMoRe.yaml からも削除されます（直前の内容は AMoRe.yaml.bak に残ります）。録画済みのファイルは削除しません。",
    "削除",
  );
  if (!ok) return;
  state.cards.get(id)?.player.stop();
  try {
    await runBusy(async () => {
      const result = await api("DELETE", `/api/v1/admin/cameras/${encodeURIComponent(id)}`);
      toast(`カメラ ${id} を削除しました。\n${reconcileMessage(result)}`, { error: (result.reconcile?.errors ?? []).length > 0 });
    });
  } catch (e) {
    toast(`削除できませんでした: ${e.message}`, { error: true });
  }
}

async function restartCamera(id) {
  const cam = findCamera(id);
  const troubled = !!cam?.health.problem || cam?.container?.state !== "running";
  const ok = await confirmAction(
    troubled ? "コンテナを作り直す" : "コンテナを再起動",
    `${cam?.name ?? id}（${id}）のコンテナを${troubled ? "作り直します（自動復旧の記録も消します）" : "再起動します"}。\n送信中の映像とOBSの受信は一時的に切断され、自動で再接続します。`,
    troubled ? "作り直す" : "再起動",
  );
  if (!ok) return;
  state.cards.get(id)?.player.stop();
  try {
    await runBusy(async () => {
      const result = await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(id)}/restart`);
      toast(`カメラ ${id} のコンテナを${result.recreated ? "作り直しました" : "再起動しました"}。`);
    });
  } catch (e) {
    toast(`再起動できませんでした: ${e.message}`, { error: true });
  }
}

let logsId = null;
async function loadLogs() {
  const body = $("logsBody");
  body.textContent = "読み込み中…";
  try {
    const res = await auth.fetch(`/api/v1/admin/cameras/${encodeURIComponent(logsId)}/logs`);
    const text = await res.text();
    if (!res.ok) {
      let msg = text;
      try { msg = JSON.parse(text).error; } catch { /* そのまま */ }
      throw new Error(msg);
    }
    body.textContent = text || "（ログはありません）";
    body.scrollTop = body.scrollHeight;
  } catch (e) {
    body.textContent = `ログを取得できません: ${e.message}`;
  }
}

function openLogs(id) {
  logsId = id;
  $("logsTitle").textContent = `ログ：${id}（直近300行）`;
  $("logsDialog").showModal();
  loadLogs();
}

$("logsReload").addEventListener("click", loadLogs);

let aiId = null;
async function runDiagnosis() {
  const body = $("aiBody");
  const run = $("aiRun");
  run.disabled = true;
  $("aiMeta").textContent = "AIに状態とログを送って診断しています（数十秒かかることがあります）…";
  body.replaceChildren();
  try {
    const d = await api("POST", `/api/v1/admin/cameras/${encodeURIComponent(aiId)}/diagnose`);
    $("aiMeta").textContent = `${new Date(d.at_ms).toLocaleString("ja-JP")}　モデル: ${d.model}　※AIの回答です。内容を確認してから操作してください。`;
    renderMarkdown(d.text, body);
  } catch (e) {
    $("aiMeta").textContent = "";
    body.textContent = `診断できませんでした: ${e.message}`;
  } finally {
    run.disabled = false;
  }
}

function openDiagnosis(id) {
  aiId = id;
  $("aiTitle").textContent = `AIによる診断：${findCamera(id)?.name ?? id}（${id}）`;
  $("aiDialog").showModal();
  runDiagnosis();
}

$("aiRun").addEventListener("click", runDiagnosis);

ui.reconcileBtn.addEventListener("click", async () => {
  try {
    await runBusy(async () => {
      const result = await api("POST", "/api/v1/admin/reconcile");
      toast(reconcileMessage(result), { error: (result.errors ?? []).length > 0 });
    });
  } catch (e) {
    toast(`再適用できませんでした: ${e.message}`, { error: true });
  }
});

window.addEventListener("pagehide", () => {
  for (const { player } of state.cards.values()) player.stop({ silent: true });
});

// ---------- 起動 ----------

async function init() {
  await auth.ensure("admin");
  try {
    const cfg = await api("GET", "/api/v1/config");
    state.iceServers = (cfg.ice_servers ?? []).map((s) => ({ urls: s.urls, username: s.username, credential: s.credential }));
  } catch {
    // ICEサーバー設定が取れなくてもLAN内の映像確認はできる。
  }
  await refresh();
  setInterval(() => { if (!state.busy) refresh(); }, POLL_MS);
}

init();
