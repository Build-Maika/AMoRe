//! H.264（Annex B）のファイルを、HDMI 機器と同じ処理で Server へ送る。
//!
//! ffmpeg -f lavfi -i testsrc2=s=1920x1080:r=30 -t 10 -c:v libx264 -profile:v baseline \
//!   -g 30 -b:v 6M -x264-params aud=1:repeat-headers=1 -pix_fmt yuv420p test.h264
//! AMORE_KEY=<キー> amore-sim --server 10.40.0.20:8900 --id cam1 --fps 30 --file test.h264

use std::error::Error;
use std::net::UdpSocket;
use std::time::{Duration, Instant};

use amore_device::{capacity_for, Device, SenderConfig};

struct Args {
    server: String,
    id: String,
    key: String,
    fps: u32,
    file: String,
    seconds: u64,
    loss: f64,
}

fn args() -> Result<Args, Box<dyn Error>> {
    let mut a = Args {
        server: "127.0.0.1:8900".into(),
        id: "cam1".into(),
        // 引数に書くと他の利用者に見えるため、環境変数で受け取る。
        key: std::env::var("AMORE_KEY").unwrap_or_default(),
        fps: 30,
        file: String::new(),
        seconds: 0,
        loss: 0.0,
    };
    let mut it = std::env::args().skip(1);
    while let Some(name) = it.next() {
        let v = it.next().ok_or(format!("{name} の値がありません"))?;
        match name.as_str() {
            "--server" => a.server = v,
            "--id" => a.id = v,
            "--fps" => a.fps = v.parse()?,
            "--file" => a.file = v,
            "--seconds" => a.seconds = v.parse()?,
            "--loss" => a.loss = v.parse()?,
            _ => return Err(format!("不明な引数: {name}").into()),
        }
    }
    if a.file.is_empty() || a.key.is_empty() || a.fps == 0 {
        return Err("使い方: AMORE_KEY=<キー> amore-sim --server IP:8900 --id cam1 --fps 30 --file x.h264 [--seconds 秒] [--loss 損失%]".into());
    }
    Ok(a)
}

/// AUD（NAL 種別 9）でフレームに分ける。
fn split_frames(data: &[u8]) -> Vec<&[u8]> {
    let starts: Vec<usize> = data
        .windows(5)
        .enumerate()
        .filter(|(_, w)| w[..4] == [0, 0, 0, 1] && w[4] & 0x1F == 9)
        .map(|(i, _)| i)
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(i, &s)| &data[s..starts.get(i + 1).copied().unwrap_or(data.len())])
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    let a = args()?;
    let data = std::fs::read(&a.file)?;
    let frames = split_frames(&data);
    if frames.is_empty() {
        return Err("AUD のある H.264 が見つかりません（x264 なら aud=1 を付けてください）".into());
    }
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect(&a.server)?;
    socket.set_nonblocking(true)?;

    let mut dev = Device::new(
        SenderConfig {
            id: a.id.clone(),
            key: a.key.clone().into_bytes(),
            capacity: capacity_for(12_000, 500),
            pace_kbps: 24_000,
        },
        false,
    );
    dev.status.hdmi_locked = true;
    dev.status.width = 1920;
    dev.status.height = 1080;
    dev.status.fps_x100 = (a.fps * 100) as u16;
    dev.status.video_kbps =
        (data.len() as u64 * 8 * u64::from(a.fps) / frames.len() as u64 / 1000) as u32;

    let mut random = |b: &mut [u8]| getrandom::fill(b).expect("乱数を取得できません");
    let start = Instant::now();
    let mut frame: u64 = 0;
    let mut state = None;
    let mut reject = None;
    let mut report = Duration::from_secs(5);
    let mut out = Vec::new();
    let mut buf = [0; 2048];
    loop {
        let t = start.elapsed();
        let now = t.as_millis() as u64;
        if a.seconds > 0 && t.as_secs() >= a.seconds {
            break;
        }
        if t.as_micros() as u64 * u64::from(a.fps) >= frame * 1_000_000 {
            let au = frames[(frame % frames.len() as u64) as usize];
            dev.video(au, frame * 90_000 / u64::from(a.fps), now);
            frame += 1;
        }
        // 接続先がまだないときの ICMP エラーなどは無視して続ける。
        while let Ok(n) = socket.recv(&mut buf) {
            dev.receive(&buf[..n], now);
        }
        while dev.poll(now, &mut random, &mut out) {
            let mut r = [0; 4];
            random(&mut r);
            if f64::from(u32::from_be_bytes(r)) / f64::from(u32::MAX) * 100.0 >= a.loss {
                let _ = socket.send(&out);
            }
        }
        if state != Some(dev.state()) {
            state = Some(dev.state());
            println!("[{:.1}s] {:?}", t.as_secs_f32(), dev.state());
        }
        if reject != dev.last_reject() {
            reject = dev.last_reject();
            if let Some(r) = reject {
                println!("[{:.1}s] 断られました: {r:?}", t.as_secs_f32());
            }
        }
        if t >= report {
            report += Duration::from_secs(5);
            println!("[{:.1}s] {:?}", t.as_secs_f32(), dev.stats());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    println!("終了: {:?}", dev.stats());
    Ok(())
}
