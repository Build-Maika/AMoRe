// 送信画面の品質調整・SDP の加工のテスト（Node.js。実行: node --test Camera/quality.test.mjs）
import test from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";

// www/ には package.json がないため、ES モジュールとして読み込む。
const load = async (name) => {
  const source = await readFile(new URL(`./www/${name}`, import.meta.url));
  return import(`data:text/javascript;base64,${source.toString("base64")}`);
};
const { QualityController } = await load("quality.js");
const { withStartBitrate } = await load("whip.js");

const BASE = {
  enabled: true,
  downgrade_below_kbps: 4500,
  downgrade_after_sec: 5,
  upgrade_above_kbps: 8000,
  upgrade_after_sec: 15,
  relapse_window_sec: 15,
  hold_after_relapse_sec: 30,
};
const UHD = { ...BASE, downgrade_below_kbps: 15000, upgrade_above_kbps: 30000, probe_above_kbps: 4500, ramp_up_sec: 20 };

/** 1秒ごとに推定帯域を渡し、[時刻, 品質] の切替の記録を返す。 */
async function run(qc, seconds, estimate) {
  let t = 0;
  const log = [];
  const q = new QualityController(qc, async (level) => log.push([t / 1000, level]), () => t);
  for (; t < seconds * 1000; t += 1000) await q.update(estimate(q.level, t / 1000));
  return log;
}

test("標準（1080p）は v0.6 と同じ閾値・時間で切り替える", async () => {
  const log = await run(BASE, 60, (_, t) => (t < 10 ? 3000 : 9000));
  assert.deepEqual(log, [[5, "fallback"], [25, "standard"]]);
});

test("4K：推定が伸びる途中では下げない", async () => {
  assert.deepEqual(await run(UHD, 120, (_, t) => 5400 * 1.08 ** Math.min(t, 18)), []);
});

test("4K：720p で推定が頭打ちでも復帰する", async () => {
  // 30〜40秒だけ帯域が足りない。720p の間の推定は 5.5Mbps まで。
  const log = await run(UHD, 180, (level, t) => (level === "fallback" ? 5500 : t >= 30 && t < 40 ? 2000 : 25000));
  assert.deepEqual(log.map((l) => l[1]), ["fallback", "standard"]);
});

test("4K：帯域が足りなければ、試す間隔を延ばす", async () => {
  const log = await run(UHD, 1200, (level) => (level === "fallback" ? 5500 : 8000));
  const tries = log.filter((l) => l[1] === "standard").map((l) => l[0]);
  const gaps = tries.slice(1).map((t, i) => t - tries[i]);
  assert.ok(gaps.length >= 3 && gaps.every((g, i) => i === 0 || g > gaps[i - 1]), String(gaps));
});

test("開始時の推定帯域は映像の圧縮方式だけに付ける", () => {
  const sdp = [
    "v=0", "m=audio 9 RTP 111", "a=fmtp:111 minptime=10",
    "m=video 9 RTP 96 97 102", "a=rtpmap:96 VP8/90000", "a=rtpmap:97 rtx/90000", "a=fmtp:97 apt=96",
    "a=rtpmap:102 H264/90000", "a=fmtp:102 packetization-mode=1", "",
  ].join("\r\n");
  const out = withStartBitrate(sdp, 20000).split("\r\n");
  assert.ok(out.includes("a=fmtp:111 minptime=10") && out.includes("a=fmtp:97 apt=96"));
  assert.ok(out.includes("a=fmtp:96 x-google-start-bitrate=20000"));
  assert.ok(out.includes("a=fmtp:102 packetization-mode=1;x-google-start-bitrate=20000"));
});
