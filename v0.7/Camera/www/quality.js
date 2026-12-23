// AMoRe v0.7 - 帯域不足時の品質調整
// WebRTC の推定利用可能帯域（availableOutgoingBitrate）から標準の品質 ⇔ 720p を切り替える。
// 標準の品質は 1080p。管理Webでカメラに品質（1440p30・2160p30 など）を選んだ場合はその品質と閾値を使う。
// 閾値・待機時間は AMoRe.yaml の quality_control（要件定義書 v2 の暫定値）に従う。
//
// ブラウザの推定帯域は、送っている量の約2倍までしか上がらない。1080p を超える品質では、720p で送っている間に
// 復帰の閾値へ届かないため、次のようにする（qc.probe_above_kbps がある場合だけ）。
// - 推定帯域が probe_above_kbps 以上（＝頭打ち）で続けば、試しに標準の品質へ戻す。
// - 開始・復帰の直後（ramp_up_sec）は推定が伸びている途中なので、下げる判定をしない。
// - 戻しても足りなければ 720p へ下げ、次に試すまでの間隔を2倍ずつ（最大5分）延ばす。

/** 復帰を試す間隔の上限（秒） */
const MAX_HOLD_SEC = 300;

/** 品質レベル: standard = そのカメラの標準の品質, fallback = 720p（帯域不足時） */
export class QualityController {
  /**
   * @param {object} qc AMoRe.yaml の quality_control
   * @param {(level: string) => Promise<void>} apply 品質を送信設定へ反映する関数
   * @param {() => number} [now] 現在時刻（ミリ秒）
   */
  constructor(qc, apply, now = () => performance.now()) {
    this.qc = qc;
    this.apply = apply;
    this.now = now;
    this.mode = "auto";
    this.level = "standard";
    this.unsupported = false;
    this.lastError = null;
    this.reset();
  }

  reset() {
    this.belowSince = null;
    this.aboveSince = null;
    this.lastUpgradeAt = null;
    this.holdUntil = 0;
    this.standardSince = this.now();
    this.relapses = 0;
  }

  /** 手動操作。auto 以外は自動切替を止めて固定する。 */
  async setMode(mode) {
    this.mode = mode;
    this.belowSince = null;
    this.aboveSince = null;
    if (mode !== "auto") await this.switchTo(mode);
  }

  /**
   * 統計の取得ごとに呼ぶ。
   * @param {number|null} videoAvailableKbps 映像に使える推定帯域。取得できない場合は null。
   */
  async update(videoAvailableKbps) {
    if (this.mode !== "auto" || !this.qc.enabled) return;
    if (videoAvailableKbps == null || !Number.isFinite(videoAvailableKbps)) {
      this.unsupported = true;
      return;
    }
    this.unsupported = false;
    const t = this.now();
    const qc = this.qc;
    const rampUpMs = (qc.probe_above_kbps ? qc.ramp_up_sec : 0) * 1000;
    const upgradeAbove = Math.min(qc.upgrade_above_kbps, qc.probe_above_kbps ?? Infinity);

    if (this.level === "standard") {
      if (t - this.standardSince < rampUpMs) {
        this.belowSince = null;
      } else if (videoAvailableKbps < qc.downgrade_below_kbps) {
        this.belowSince ??= t;
        if (t - this.belowSince >= qc.downgrade_after_sec * 1000) {
          // 復帰直後に再び低下した場合は、しばらく復帰を保留して切替の繰り返しを防ぐ。
          if (this.lastUpgradeAt != null && t - this.lastUpgradeAt <= qc.relapse_window_sec * 1000 + rampUpMs) {
            const factor = qc.probe_above_kbps ? 2 ** this.relapses : 1;
            const hold = Math.min(qc.hold_after_relapse_sec * factor, Math.max(MAX_HOLD_SEC, qc.hold_after_relapse_sec));
            this.holdUntil = t + hold * 1000;
            this.relapses += 1;
          } else {
            this.relapses = 0;
          }
          await this.switchTo("fallback");
        }
      } else {
        this.belowSince = null;
      }
    } else if (videoAvailableKbps >= upgradeAbove && t >= this.holdUntil) {
      this.aboveSince ??= t;
      if (t - this.aboveSince >= qc.upgrade_after_sec * 1000) {
        this.lastUpgradeAt = t;
        await this.switchTo("standard");
      }
    } else {
      this.aboveSince = null;
    }
  }

  async switchTo(level) {
    this.belowSince = null;
    this.aboveSince = null;
    try {
      await this.apply(level);
      this.level = level === "standard_max" ? "standard" : level;
      if (this.level === "standard") this.standardSince = this.now();
      this.lastError = null;
    } catch (e) {
      this.lastError = `解像度・ビットレートの変更に失敗しました（${e.message}）`;
    }
  }

  /** 復帰保留の残り秒数 */
  holdRemainingSec() {
    return Math.max(0, Math.ceil((this.holdUntil - this.now()) / 1000));
  }
}
