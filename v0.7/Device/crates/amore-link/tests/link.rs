//! 擬似回線（損失・並べ替え・遅延）を通した送受信。

use std::collections::BinaryHeap;
use std::net::SocketAddr;

use amore_link::*;

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 10_000 < percent * 100
    }
    fn fill(&mut self, b: &mut [u8]) {
        b.iter_mut().for_each(|x| *x = self.next() as u8);
    }
}

#[derive(PartialEq, Eq)]
struct InFlight(u64, u64, bool, Vec<u8>);
impl Ord for InFlight {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (o.0, o.1).cmp(&(self.0, self.1))
    }
}
impl PartialOrd for InFlight {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}

struct World {
    tx: Sender,
    rx: Listener,
    net: BinaryHeap<InFlight>,
    rng: Rng,
    now: Millis,
    n: u64,
    loss: u64,
    delay: u64,
    jitter: u64,
    up: bool,
    key: Option<Vec<u8>>,
    events: Vec<Event>,
    got: Vec<Vec<u8>>,
    from: SocketAddr,
}

impl World {
    fn new(loss: u64) -> Self {
        Self {
            tx: Sender::new(SenderConfig {
                id: "cam1".into(),
                key: b"secret".to_vec(),
                capacity: 400,
                pace_kbps: 20_000,
            }),
            rx: Listener::new(ListenerConfig { latency_ms: 120 }, [7; 32]),
            net: BinaryHeap::new(),
            rng: Rng(0x1234_5678_9abc_def1),
            now: 1,
            n: 0,
            loss,
            delay: 5,
            jitter: 8,
            up: true,
            key: Some(b"secret".to_vec()),
            events: vec![],
            got: vec![],
            from: "10.40.1.2:40000".parse().unwrap(),
        }
    }

    fn put(&mut self, to_server: bool, d: Vec<u8>) {
        if !self.up || self.rng.chance(self.loss) {
            return;
        }
        let at = self.now + self.delay + self.rng.next() % (self.jitter + 1);
        self.n += 1;
        self.net.push(InFlight(at, self.n, to_server, d));
    }

    fn step(&mut self) {
        self.now += 1;
        while self.net.peek().is_some_and(|p| p.0 <= self.now) {
            let InFlight(_, _, to_server, d) = self.net.pop().unwrap();
            if to_server {
                let key = self.key.clone();
                let rng = &mut self.rng;
                self.rx.handle(
                    self.from,
                    &d,
                    &|id| (id == "cam1").then(|| key.clone()).flatten(),
                    &mut |b| rng.fill(b),
                    self.now,
                );
            } else {
                self.tx.handle(&d, self.now);
            }
        }
        if self.now.is_multiple_of(5) {
            self.rx.tick(self.now);
        }
        let got = &mut self.got;
        self.rx.drain_media(|_, p| got.push(p));
        for (_, d) in self.rx.take_outgoing() {
            self.put(false, d);
        }
        self.events.extend(self.rx.take_events());
        let status = DeviceStatus {
            hdmi_locked: true,
            ..Default::default()
        };
        let mut out = Vec::new();
        loop {
            let rng = &mut self.rng;
            if !self
                .tx
                .poll(self.now, &status, &mut |b| rng.fill(b), &mut out)
            {
                break;
            }
            self.put(true, out.clone());
        }
    }

    fn run(&mut self, ms: u64) {
        for _ in 0..ms {
            self.step();
        }
    }
}

fn payload(i: u32) -> Vec<u8> {
    let mut p = vec![0x47; MAX_PAYLOAD];
    p[4..8].copy_from_slice(&i.to_be_bytes());
    p
}
fn index(p: &[u8]) -> u32 {
    u32::from_be_bytes(p[4..8].try_into().unwrap())
}

#[test]
fn recovers_from_loss_and_reordering() {
    for loss in [0, 2, 5] {
        let mut w = World::new(loss);
        while w.tx.state() != SenderState::Streaming {
            w.step();
            assert!(w.now < 60_000, "接続できない");
        }
        // 約 8Mbps（1.3ms ごとに1つ）を60秒
        let start = w.now;
        let mut i = 0;
        while w.now - start < 60_000 {
            while u64::from(i) * 13 / 10 <= w.now - start {
                assert_eq!(w.tx.push(&payload(i), i == 0, w.now), PushResult::Queued);
                i += 1;
            }
            w.step();
        }
        w.run(500);
        let got: Vec<u32> = w.got.iter().map(|p| index(p)).collect();
        assert_eq!(
            got,
            (0..i).collect::<Vec<_>>(),
            "損失 {loss}% で欠け・順序違い"
        );
        let s = &w.rx.sessions()[0];
        assert_eq!(s.stats.lost, 0);
        assert!(s.status.hdmi_locked);
        if loss > 0 {
            assert!(s.stats.recovered > 100);
            assert!(w.tx.stats().rtt_ms >= 10);
        }
    }
}

#[test]
fn wrong_key_is_rejected_and_never_streams() {
    let mut w = World::new(0);
    w.key = Some(b"other".to_vec());
    w.run(20_000);
    assert_ne!(w.tx.state(), SenderState::Streaming);
    assert_eq!(w.tx.last_reject(), Some(RejectReason::Unauthorized));
    let n = w.events.len();
    assert!((1..=6).contains(&n), "繰り返しすぎない: {n}");
    assert!(w.rx.sessions().is_empty());
    // 登録・キーを直せば自動で接続する。
    w.key = Some(b"secret".to_vec());
    w.run(6_000);
    assert_eq!(w.tx.state(), SenderState::Streaming);
    assert_eq!(w.tx.last_reject(), None);
}

#[test]
fn reconnects_after_cable_and_server_restart() {
    let mut w = World::new(0);
    w.run(1_000);
    assert_eq!(w.tx.state(), SenderState::Streaming);
    w.up = false;
    w.run(4_000);
    assert_ne!(w.tx.state(), SenderState::Streaming);
    assert!(w
        .events
        .contains(&Event::Disconnected { id: "cam1".into() }));
    w.up = true;
    w.run(6_000);
    assert_eq!(w.tx.state(), SenderState::Streaming);
    // Server の再起動（前の接続を知らない）
    w.rx = Listener::new(ListenerConfig { latency_ms: 120 }, [8; 32]);
    w.run(8_000);
    assert_eq!(w.tx.state(), SenderState::Streaming);
    assert_eq!(w.rx.sessions().len(), 1);
    assert!(w.tx.take_idr_request());
    // IDR の先頭から受け付ける
    assert_eq!(w.tx.push(&payload(0), false, w.now), PushResult::Skipped);
    assert_eq!(w.tx.push(&payload(1), true, w.now), PushResult::Queued);
}

#[test]
fn overflow_drops_until_the_next_idr() {
    let mut w = World::new(0);
    w.run(1_000);
    w.tx.take_idr_request();
    let mut i = 0;
    loop {
        // 時刻を進めずに積み続ける（回線が追いつかない）
        let r = w.tx.push(&payload(i), i == 0, w.now);
        i += 1;
        if r == PushResult::Overflow {
            break;
        }
        assert!(i < 1_000);
    }
    assert!(w.tx.take_idr_request());
    assert_eq!(w.tx.push(&payload(9000), false, w.now), PushResult::Skipped);
    assert_eq!(w.tx.push(&payload(9001), true, w.now), PushResult::Queued);
    w.run(200);
    assert_eq!(w.got.last().map(|p| index(p)), Some(9001));
    assert_eq!(w.rx.sessions()[0].stats.lost, 0, "捨てた分は連番を使わない");
}

#[test]
fn ignores_data_from_other_addresses_and_replays() {
    let mut w = World::new(0);
    // 通信を記録しながら接続する
    let mut log = Vec::new();
    while w.tx.state() != SenderState::Streaming {
        w.step();
        log.extend(w.net.iter().filter(|p| p.2).map(|p| p.3.clone()));
    }
    w.run(100);
    assert_eq!(w.rx.sessions().len(), 1);
    let before = w.rx.sessions()[0].clone();
    // 別のアドレスからの使い回しでは接続できない
    let other: SocketAddr = "10.40.9.9:1".parse().unwrap();
    for d in &log {
        w.rx.handle(
            other,
            d,
            &|_| Some(b"secret".to_vec()),
            &mut |b| b.fill(1),
            w.now,
        );
    }
    assert_eq!(w.rx.sessions()[0].from, before.from);
    assert_eq!(w.rx.sessions()[0].connected_at, before.connected_at);
}
