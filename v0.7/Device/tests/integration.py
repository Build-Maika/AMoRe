#!/usr/bin/env python3
"""結合テスト：amore-sim（機器の代わり）→ AMoRe → MediaMTX → ffprobe・SRT の listener（GoStream の代わり）。

    python3 integration.py --amore <amore> --sim <amore-sim> --mediamtx <mediamtx>

Docker は使わず、カメラのコンテナの代わりに MediaMTX をこの PC で動かす。AMoRe はカメラのコンテナへ
名前で送るため、先に hosts へ `127.0.0.1 amore-cam-cam1` を書いておく。
ffmpeg・ffprobe・openssl・wget（または curl）が要る。
"""

import argparse
import json
import os
import re
import ssl
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
BASE = "https://127.0.0.1:18443"
CAMERA = "cam1"
LOSS_PERCENT = 2

TLS = ssl.create_default_context()
TLS.check_hostname = False
TLS.verify_mode = ssl.CERT_NONE

failures = []


def check(ok, what, detail=""):
    print(("OK   " if ok else "NG   ") + what + (f"  {detail}" if detail else ""), flush=True)
    if not ok:
        failures.append(f"{what}  {detail}"[:400])


def request(method, path, body=None, content_type="application/json"):
    data = None if body is None else body.encode() if isinstance(body, str) else json.dumps(body).encode()
    req = urllib.request.Request(BASE + path, method=method, data=data, headers={"Content-Type": content_type})
    try:
        with urllib.request.urlopen(req, context=TLS, timeout=20) as res:
            return res.status, res.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, e.read().decode()


def device_status():
    return json.loads(request("GET", "/api/v1/status")[1])["cameras"][0]["device"]


def output_status():
    return json.loads(request("GET", "/api/v1/status")[1])["cameras"][0]["srt_output"] or {}


def set_output(port, **extra):
    output = port and {"host": "127.0.0.1", "port": port, **extra}
    return request("POST", f"/api/v1/admin/cameras/{CAMERA}/srt-output", {"output": output})


def wait_for(what, seconds, probe):
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        try:
            if probe():
                return
        except OSError:
            pass
        time.sleep(0.3)
    raise SystemExit(f"NG   {what} を {seconds} 秒待っても終わりません")


def prepare(work):
    """設定例から、この PC だけで動く設定を作る。"""
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2", "-subj", "/CN=localhost",
         "-keyout", "key.pem", "-out", "cert.pem"],
        cwd=work, check=True, capture_output=True, env=dict(os.environ, MSYS_NO_PATHCONV="1"))
    subprocess.run(
        ["ffmpeg", "-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc2=s=1920x1080:r=30",
         "-t", "10", "-pix_fmt", "yuv420p", "-c:v", "libx264", "-preset", "ultrafast", "-profile:v", "baseline",
         "-b:v", "6M", "-maxrate", "8M", "-bufsize", "8M", "-g", "30",
         "-x264-params", "aud=1:repeat-headers=1:scenecut=0", "-f", "h264", "test.h264"],
        cwd=work, check=True)

    text = (ROOT / "Server/config.example/AMoRe.yaml").read_text(encoding="utf-8")
    text = re.sub(r"(?m)^include:\n(?:[ \t]+.*\n|#.*\n)+", "include:\n  - cameras.yaml\n\n", text)
    values = {
        "listen": '"127.0.0.1:18443"',
        "public_host": '"127.0.0.1"',
        "cert": (work / "cert.pem").as_posix(),
        "key": (work / "key.pem").as_posix(),
        "camera_dir": (ROOT / "Camera/www").as_posix(),
        "obs_dir": (ROOT / "OBS/dock").as_posix(),
        "admin_dir": (ROOT / "Server/admin").as_posix(),
        "docker_subnet": '"127.0.0.0/8"',
        "shared_dir": (work / "shared").as_posix(),
    }
    for name, value in values.items():
        text, n = re.subn(rf"(?m)^(\s+{name}:).*$", lambda m: f"{m[1]} {value}", text, count=1)
        if n != 1:
            raise SystemExit(f"設定例に {name} がありません")
    text += "\naccess:\n  admin:\n    password_required: false\n"
    (work / "AMoRe.yaml").write_text(text, encoding="utf-8")
    (work / "cameras.yaml").write_text("cameras: []\n", encoding="utf-8")
    (work / "shared").mkdir()


def scenario(args, work, start):
    # GitHub Actions には Docker がある。AMoRe が本物のコンテナを作ろうとして、イメージの取得を待たないよう、
    # つながらない接続先を指定する（カメラのコンテナの代わりは、下で起動する MediaMTX）。
    start("amore", [args.amore, "--config", "AMoRe.yaml", "serve"], DOCKER_HOST="tcp://127.0.0.1:1")
    wait_for("AMoRe の起動", 20, lambda: request("GET", "/healthz")[0] == 200)

    code, body = request("POST", "/api/v1/admin/cameras", {"id": CAMERA, "name": "HDMI", "source": "device"})
    check(code in (200, 201), "HDMI 機器のカメラを追加できる", f"{code}")
    commands = json.loads(request("GET", f"/api/v1/admin/cameras/{CAMERA}/device")[1])["commands"]
    key = re.search(r"set key (\S+)", commands)[1]
    for path in ("/api/v1/config", "/api/v1/status", "/api/v1/admin/overview", "/metrics"):
        code, body = request("GET", path)
        check(code == 200 and key not in body, f"{path} にキーが出ない", f"{code}")
    code, _ = request("POST", f"/api/v1/cameras/{CAMERA}/whip", "v=0\r\n", "application/sdp")
    check(code == 409, "HDMI 機器のカメラへのブラウザ送信を断る", f"{code}")

    start("mediamtx", [args.mediamtx, (work / f"shared/cameras/{CAMERA}/mediamtx.yml").as_posix()])
    time.sleep(1)

    def sim(name, sim_key, seconds):
        return start(name, [args.sim, "--server", "127.0.0.1:8900", "--id", CAMERA, "--fps", "30", "--file",
                            "test.h264", "--loss", str(LOSS_PERCENT), "--seconds", str(seconds)],
                     AMORE_KEY=sim_key)

    sim("sim-badkey", "wrongwrongwrongwrong", 4).wait()
    check(not (device_status() or {}).get("connected"), "違うキーを拒否する")

    sender = sim("sim", key, 120)
    time.sleep(8)
    probe = subprocess.run(
        ["ffprobe", "-v", "error", "-rtsp_transport", "tcp", "-count_frames", "-read_intervals", "%+10",
         "-show_entries", "stream=codec_name,width,height,nb_read_frames", "-of", "json",
         f"rtsp://127.0.0.1:8554/{CAMERA}"],
        capture_output=True, text=True, timeout=40)
    streams = json.loads(probe.stdout or "{}").get("streams") or [{}]
    video = streams[0]
    check((video.get("codec_name"), video.get("width"), video.get("height")) == ("h264", 1920, 1080),
          "OBS 向けの出力が H.264 1920x1080", json.dumps(video))
    check(int(video.get("nb_read_frames") or 0) >= 240, "10 秒で 240 フレーム以上届く")
    check(not probe.stderr.strip(), "映像が壊れていない", probe.stderr.strip()[:300])

    d = device_status()
    print("     " + json.dumps(d, ensure_ascii=False))
    check(d["recovered"] > 0 and d["lost"] == 0, f"損失 {LOSS_PERCENT}% を再送で全部戻す",
          f"recovered={d['recovered']} lost={d['lost']}")

    srt_output_scenario(work, start)

    request("POST", f"/api/v1/admin/cameras/{CAMERA}/device/key")
    time.sleep(3)
    check(not (device_status() or {}).get("connected"), "キーを再発行すると古いキーの機器を切る")
    check(sender.poll() is None, "切られた機器は止まらず、つなぎ直しを続ける")
    log = (work / "amore.log").read_text(encoding="utf-8", errors="replace")
    check(key not in log, "ログにキーが出ない")


def srt_output_scenario(work, start):
    """SRT を待ち受ける機器（GoStream など）の代わりに、ffmpeg の listener で受ける。"""
    def receiver(name, port):
        return start(name, ["ffmpeg", "-nostdin", "-hide_banner", "-y", "-i", f"srt://127.0.0.1:{port}?mode=listener",
                            "-c", "copy", "-f", "mpegts", f"{name}.ts"])

    def sending(port):
        d = output_status()
        return d.get("state") == "sending" and d.get("port") == port

    # OBS の代わり。送り先を変えても途切れないことを確かめる。
    obs = start("obs", ["ffmpeg", "-nostdin", "-hide_banner", "-y", "-i",
                        f"srt://127.0.0.1:8890?streamid=read:{CAMERA}", "-c", "copy", "-f", "mpegts", "obs.ts"])
    first = receiver("gostream1", 9001)
    time.sleep(2)
    code, body = set_output(8890)
    check(code == 400, "AMoRe 自身のポートへは送れない", f"{code} {body[:120]}")
    code, _ = set_output(9001, latency_ms=200, stream_id="#!::r=in5,m=publish")
    check(code == 200, "SRT の送り先を設定できる", f"{code}")
    wait_for("SRT の送り出し", 15, lambda: sending(9001))
    time.sleep(10)
    d = output_status()
    print("     " + json.dumps(d, ensure_ascii=False))
    metrics = request("GET", "/metrics")[1]
    check(f'amore_srt_output_connected{{camera="{CAMERA}",name="HDMI",dest="127.0.0.1:9001"}} 1' in metrics,
          "送り出しの状態を /metrics に出す")
    # Docker がないと状態API は接続数を読まないため、元になる MediaMTX の値を確かめる。
    with urllib.request.urlopen(f"http://127.0.0.1:9997/v3/paths/get/{CAMERA}", timeout=5) as res:
        readers = [r["type"] for r in json.load(res)["readers"]]
    check(readers == ["srtConn"], "送り出しを OBS の接続数に数えない", f"{readers}")
    camera = json.loads(request("GET", "/api/v1/config")[1])["cameras"][0]
    check(camera["srt_output"] is True, "送信画面に送り出しの有無だけを渡す", f"{camera['srt_output']}")

    first.kill()
    wait_for("切断の検知", 15, lambda: output_status().get("state") == "error")
    print("     " + output_status()["error"])
    receiver("gostream2", 9001)
    wait_for("機器の再起動後の再接続", 20, lambda: sending(9001))
    check(True, "機器を再起動すると自動でつなぎ直す")

    receiver("gostream3", 9002)
    time.sleep(1)
    set_output(9002)
    wait_for("送り先の変更", 15, lambda: sending(9002))
    time.sleep(3)
    check(set_output(None)[0] == 200 and not output_status(), "送り出しをやめられる")
    time.sleep(4)
    size = (work / "gostream3.ts").stat().st_size
    time.sleep(2)
    check(size > 0 and (work / "gostream3.ts").stat().st_size == size, "やめた後は送らない", f"{size}")
    alive = obs.poll() is None
    obs.kill()
    obs.wait()
    packets = subprocess.run(["ffprobe", "-v", "error", "-show_entries", "packet=pts_time", "-of", "csv=p=0", "obs.ts"],
                             cwd=work, capture_output=True, text=True, timeout=40).stdout
    times = [float(t.strip(",")) for t in packets.split()]
    gap, at = max((b - a, a - times[0]) for a, b in zip(times, times[1:]))
    check(alive and times[-1] - times[0] > 25 and gap < 0.1, "その間も OBS の受信は途切れない",
          f"{times[-1] - times[0]:.1f} 秒・最大の間隔 {gap * 1000:.0f} ms（{at:.1f} 秒目）")

    probe = subprocess.run(
        ["ffprobe", "-v", "error", "-count_frames", "-show_entries", "stream=codec_name,width,height,nb_read_frames",
         "-of", "json", "gostream1.ts"], cwd=work, capture_output=True, text=True, timeout=40)
    video = (json.loads(probe.stdout or "{}").get("streams") or [{}])[0]
    check((video.get("codec_name"), video.get("width"), video.get("height")) == ("h264", 1920, 1080)
          and int(video.get("nb_read_frames") or 0) >= 240,
          "送り先に H.264 1920x1080 が 10 秒で 240 フレーム以上届く", json.dumps(video))
    kinds = [e["kind"] for e in json.loads(request("GET", "/api/v1/admin/overview")[1])["recent_events"]]
    check(kinds.count("srt_output") >= 3, "接続・切断を出来事に残す", f"{kinds.count('srt_output')}")


def annotate(work):
    """失敗の理由を GitHub の実行結果の画面に出す（ログを開かなくても読める）。"""
    logs = [f"--- {p.name}\n" + p.read_text(encoding="utf-8", errors="replace")[-900:]
            for p in (work / "amore.log", work / "mediamtx.log") if p.exists()]
    for title, text in (("結合テスト", "\n".join(failures)), ("ログの末尾", "\n".join(logs))):
        text = text.replace("%", "%25").replace("\r", "").replace("\n", "%0A")
        print(f"::error title={title}::{text}", flush=True)


def main():
    parser = argparse.ArgumentParser()
    for name in ("amore", "sim", "mediamtx"):
        parser.add_argument(f"--{name}", required=True, type=lambda p: str(Path(p).resolve()))
    args = parser.parse_args()

    with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
        work = Path(tmp).resolve()
        prepare(work)
        running = []

        def start(name, command, **env):
            with open(work / f"{name}.log", "wb") as log:
                p = subprocess.Popen(command, cwd=work, env=dict(os.environ, **env), stdout=log, stderr=log)
            running.append(p)
            return p

        try:
            scenario(args, work, start)
        except BaseException as e:
            failures.append(f"途中で止まりました（{type(e).__name__}: {e}）")
            raise
        finally:
            for p in reversed(running):
                p.terminate()
            for p in running:
                p.wait(timeout=20)
            if failures:
                if os.environ.get("GITHUB_ACTIONS"):
                    annotate(work)
                for log in sorted(work.glob("*.log")):
                    print(f"\n----- {log.name}\n" + log.read_text(encoding="utf-8", errors="replace")[-6000:])
    if failures:
        sys.exit("失敗: " + "、".join(failures))
    print("すべて成功")


main()
