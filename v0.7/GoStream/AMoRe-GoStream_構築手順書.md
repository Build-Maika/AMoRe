# ■ [AMoRe v0.7 GoStream（SRT 送り出し）セットアップ]
([2026/12/24])

# 概要
- **目的**: [カメラの映像を、AMoRe Server から GoStream Duet 8 ISO などの SRT を受けるスイッチャーへ送り込む]
- **理由・背景**: [OBS は Server へ映像を取りに来る（Server＝Listener）。GoStream は自分が Listener になって映像を待つため、向きが逆になる。v0.7 で Server が Caller になる「SRT 送り出し」を追加した]
- **前提条件**:
  - AMoRe Server（v0.7。冗長構成では**全 Server が v0.7**）
  - GoStream Duet 8 ISO（ファームウェア V1.0.4 以降を推奨。以前の版はメニューの名前が違う）
  - Server から GoStream へ UDP で届くこと。Server 側で開けるポートはない

> **GoStream の実機では未確認。** SRT の Listener として動く ffmpeg を相手に、送信・切断からの復帰・送り先の変更を確認した。公式ページには、受けられる圧縮方式（プロファイル）・解像度・ビットレート・同時に使える本数の記載がないため、**本番の前に下の「確認項目」を必ず行う**。

## 構成

```mermaid
flowchart LR
    PC[カメラPC] -->|WebRTC| SRV
    DEV[HDMI 機器] -->|AMoRe Link| SRV
    SRV[AMoRe Server<br/>SRT Caller] -->|SRT 9001/udp| IN5[GoStream IN 5]
    SRV -->|SRT 9002/udp| IN6[GoStream IN 6]
    IN5 & IN6 --> PGM[GoStream PGM・録画・配信]
```

| 項目 | 値 |
| --- | --- |
| 伝送方式 | SRT（Server＝Caller、GoStream＝Listener） |
| コンテナ / コーデック | MPEG-TS / 映像 H.264・音声 AAC-LC 48kHz（再エンコードなし。HDMI 機器は映像だけ） |
| ポート | カメラごとに別の番号（例：`9001`〜`9004`） |
| 遅延 | 既定 120ms（`AMoRe.yaml` の `srt.latency_ms`）。カメラごとに変えられる |
| 暗号化 | なし。**LAN・VPN の中だけで使う** |

- 従来の OBS 用の SRT（`8890/udp`〜）も同時に使える。
- 送り出しを設定したブラウザのカメラは、次の2点が変わる。
  - **遅延計測の時刻コードを描かない**（GoStream の画面・録画に映るため）。そのカメラの遅延は OBS ドックで測れない
  - **自動では 720p へ下げない**（途中で解像度が変わると、スイッチャーの映像が途切れるおそれがあるため）。帯域が足りないときは fps と画質が下がる

# 参考資料
- [OSEE：SRT Listener の設定](https://osee-tech.com/pages/setting-the-srt-gostream-as-listener-gostream-duet-8-iso)
- [OSEE：ファームウェアの履歴](https://osee-tech.com/pages/iso-firmware-historical-version)

# 構築手順

### [GoStream の設定]
  1. ファームウェアを確認する（V1.0.4 以降は、入力の種類が `RTMP PULL`・`SRT LISTENER`・`SRT CALLER` に分かれている）
  1. GoStream に固定IPを設定する（例：`10.40.0.70/16`、GW `10.40.0.1`、VLAN40）。使われていないアドレスを選ぶ
  1. 使う入力（例：IN 5）を `SRT LISTENER` にし、ポートを入力する

      | 入力 | カメラ | ポート |
      | --- | --- | --- |
      | IN 5 | cam1 | `9001` |
      | IN 6 | cam2 | `9002` |
      | IN 7 | cam3 | `9003` |
      | IN 8 | cam4 | `9004` |

      - URL で入力する画面では `srt://10.40.0.70:9001?mode=listener`（IP は GoStream 自身）
      - パスフレーズは設定しない

### [AMoRe の設定]
  1. Server から GoStream へ届くことを確認する
      ```bash
      ping -c 3 10.40.0.70
      ```
  1. 管理Web（`https://10.40.0.20/admin/`）で、カメラの品質が `標準`（1080p30）であることを確認する
  1. カードの `SRT 送り出し` を押し、GoStream の IP とポートを入力して `設定` を押す。遅延・ストリームID は空欄でよい
  1. カメラPC の送信画面を**再読み込み（F5）して送信し直す**（時刻コードと 720p への自動切替を止めるため）。HDMI 機器では不要
  1. カードの `SRT 送り出し` が `送信中 10.40.0.70:9001` になり、GoStream に映像が出ることを確認する
  1. 使うカメラの分だけ繰り返す

  コンテナは作り直さないため、設定・変更・解除しても OBS の受信は途切れない。反映には数秒かかる。

### [GoStream の PGM を OBS で使う場合（任意）]
  GoStream の USB 出力を編集PC につなぎ、OBS の「映像キャプチャデバイス」で受ける。この場合、OBS で AMoRe の SRT を受ける必要はない。

# 冗長構成での動作

- 全 Server が全カメラの映像を持つため、同じ GoStream へ二重に送らないよう **1台だけが送る**。
  - 共通IPを AMoRe（keepalived）が管理する場合：**OBS 用の共通IPを持つ Server**
  - 管理しない場合（`cluster.keepalived.enabled: false`）：稼働中で `priority` が最も高い Server
- 送る Server が止まると、次の Server が自動で送り始める。GoStream から見ると送信元の IP が変わり、映像は数秒途切れる。
- AMoRe 本体だけが止まり、カメラのコンテナが動き続けている場合は、元の Server が送り続けることがある。この間、次の Server は GoStream に断られて「送れません」と表示されることがあるが、元の Server が止まれば自動でつながる。

# 確認項目（GoStream の実機で行う）

| 項目 | 期待値 |
| --- | --- |
| ブラウザのカメラ | GoStream に映像・音声が出て、切り替え・ISO 録画ができる |
| HDMI 機器のカメラ（H.264 Baseline） | 同上（映像だけ） |
| 使う台数を同時に送る | すべての入力に映像が出続ける（30分以上） |
| GoStream の再起動・LAN の抜き差し | 操作なしで映像が戻る（つなぎ直しは5秒ごと） |
| Server の再起動（冗長構成では共通IPの切り替え） | 操作なしで映像が戻る |
| 撮影から表示までの遅延 | ストップウォッチを写して測る。カメラ間の差も確認する |

- 映像が出ない・乱れる場合は、遅延を `200` に上げる。それでも出ない場合、GoStream が Baseline や fps の揺れる映像を受けられない可能性がある。Server で 1080p30 固定に変換する機能は v0.7 にはない。

# 切り戻し手順
  - カードの `SRT 送り出し` → `送り出しをやめる`。カメラPC の送信画面を再読み込みして送信し直すと、時刻コードと自動切替も元に戻る
  - AMoRe を v0.6 へ戻す前に、すべてのカメラで送り出しをやめる（v0.6 は `srt_output` を含むカメラ一覧を読めない）

# トラブルシューティング

| カードの表示・症状 | 確認・対処 |
| --- | --- |
| `応答がありません` | GoStream の電源・IP・ポート、入力が `SRT LISTENER` か。Server から `ping` が通るか。VLAN が違う場合はルーティング・フィルター |
| `相手が接続を切りました` | GoStream の再起動・入力の切り替え。5秒ごとに自動でつなぎ直す。繰り返す場合は、別の機器・Server が同じポートへ送っていないか |
| `映像なし` | カメラが送信していない。カードの `受信` を確認する |
| `Server … が … へ送ります` | 冗長構成で、別の Server が担当している（正常）。結果はその Server の管理Web で見る |
| `送る Server が決まっていません` | OBS 用の共通IPをどの Server も持っていない。keepalived の状態を確認する |
| `送信中` なのに GoStream に映像が出ない | GoStream の入力の割り当て。カメラの品質が `標準` か。上の「確認項目」 |
| 映像の下端に白黒の帯が出る | カメラPC の送信画面を再読み込みして送信し直す |
| `設定` でエラー「重複しています」 | 同じ IP・ポートを別のカメラで使っている。カメラごとにポートを変える |
