//! Server 側：1つのポートで複数の機器を受ける。

use alloc::collections::BTreeMap;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::net::SocketAddr;

use crate::receiver::{Receiver, ReceiverStats};
use crate::wire::{
    tag, verify, DeviceStatus, Nonce, Packet, RejectReason, LABEL_ACCEPT, LABEL_AUTH, LABEL_COOKIE,
    MAX_NACK_RANGES, VERSION,
};
use crate::Millis;

/// 機器から何も届かなければ切断とみなす時間。
const DEAD_AFTER: Millis = 3000;
/// CHALLENGE を作り直す間隔。1つ前のものまで受け付ける。
const COOKIE_PERIOD: Millis = 10_000;

#[derive(Debug, Clone, Copy)]
pub struct ListenerConfig {
    /// 欠けたデータの再送を待つ時間（ミリ秒）
    pub latency_ms: u16,
}

/// カメラIDからキーを引く。None なら断る。
pub type KeyLookup<'a> = &'a dyn Fn(&str) -> Option<Vec<u8>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Accepted {
    pub id: String,
    pub from: SocketAddr,
    /// 同じカメラIDの前の接続を置き換えた
    pub replaced: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Connected(Accepted),
    /// キーが違うなどで断った
    Rejected {
        id: String,
        from: SocketAddr,
    },
    /// 届かなくなった
    Disconnected {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInfo {
    pub id: String,
    pub from: SocketAddr,
    pub status: DeviceStatus,
    pub stats: ReceiverStats,
    pub connected_at: Millis,
}

struct Session {
    token: u64,
    from: SocketAddr,
    /// この認証で使った機器の乱数（ACCEPT の再送に使う）
    client: Nonce,
    receiver: Receiver,
    status: DeviceStatus,
    last_heard: Millis,
    connected_at: Millis,
}

pub struct Listener {
    cfg: ListenerConfig,
    /// CHALLENGE を作る秘密（起動ごと）。認証前の相手の状態を持たずに済む
    secret: [u8; 32],
    sessions: BTreeMap<String, Session>,
    out: Vec<(SocketAddr, Vec<u8>)>,
    events: Vec<Event>,
    /// 古い AUTH の使い回しを防ぐため、使った CHALLENGE を期限まで覚える
    used: Vec<(Nonce, Millis)>,
}

impl Listener {
    pub fn new(cfg: ListenerConfig, secret: [u8; 32]) -> Self {
        Self {
            cfg,
            secret,
            sessions: BTreeMap::new(),
            out: Vec::new(),
            events: Vec::new(),
            used: Vec::new(),
        }
    }

    fn cookie(&self, from: SocketAddr, client: &Nonce, id: &str, period: u64) -> Nonce {
        let addr = from.to_string();
        let t = tag(
            &self.secret,
            &[
                LABEL_COOKIE,
                addr.as_bytes(),
                client,
                id.as_bytes(),
                &period.to_be_bytes(),
            ],
        );
        let mut n = [0; 16];
        n.copy_from_slice(&t[..16]);
        n
    }

    fn send(&mut self, to: SocketAddr, packet: Packet<'_>) {
        let mut buf = Vec::new();
        packet.encode(&mut buf);
        self.out.push((to, buf));
    }

    fn accept_packet(
        &self,
        key: &[u8],
        client: Nonce,
        server: &Nonce,
        token: u64,
    ) -> Packet<'static> {
        let latency_ms = self.cfg.latency_ms;
        Packet::Accept {
            client,
            session: token,
            latency_ms,
            tag: tag(
                key,
                &[
                    LABEL_ACCEPT,
                    &client,
                    server,
                    &token.to_be_bytes(),
                    &latency_ms.to_be_bytes(),
                ],
            ),
        }
    }

    /// 届いたデータグラムを渡す。
    pub fn handle(
        &mut self,
        from: SocketAddr,
        datagram: &[u8],
        keys: KeyLookup<'_>,
        random: &mut dyn FnMut(&mut [u8]),
        now: Millis,
    ) {
        match Packet::decode(datagram) {
            Some(Packet::Hello {
                version,
                client,
                id,
            }) => {
                if version != VERSION {
                    self.send(
                        from,
                        Packet::Reject {
                            client,
                            reason: RejectReason::Version,
                        },
                    );
                    return;
                }
                let server = self.cookie(from, &client, id, now / COOKIE_PERIOD);
                self.send(from, Packet::Challenge { client, server });
            }
            Some(Packet::Auth {
                client,
                server,
                id,
                tag: t,
            }) => self.on_auth(from, client, server, id, &t, keys, random, now),
            Some(Packet::Data {
                session,
                seq,
                payload,
                ..
            }) => {
                if let Some(s) = self.session(session, from) {
                    s.last_heard = now;
                    s.receiver.on_data(seq, payload, now);
                }
            }
            Some(Packet::Ping {
                session,
                time_ms,
                next_seq,
                status,
            }) => {
                if let Some(s) = self.session(session, from) {
                    s.last_heard = now;
                    s.status = status;
                    s.receiver.on_next_seq(next_seq, now);
                    self.send(from, Packet::Pong { session, time_ms });
                }
            }
            _ => {}
        }
    }

    fn session(&mut self, token: u64, from: SocketAddr) -> Option<&mut Session> {
        self.sessions
            .values_mut()
            .find(|s| s.token == token && s.from == from)
    }

    #[allow(clippy::too_many_arguments)]
    fn on_auth(
        &mut self,
        from: SocketAddr,
        client: Nonce,
        server: Nonce,
        id: &str,
        t: &[u8; 32],
        keys: KeyLookup<'_>,
        random: &mut dyn FnMut(&mut [u8]),
        now: Millis,
    ) {
        let period = now / COOKIE_PERIOD;
        let fresh = [Some(period), period.checked_sub(1)]
            .into_iter()
            .flatten()
            .any(|p| self.cookie(from, &client, id, p) == server);
        if !fresh {
            // 期限切れか偽物。機器は時間切れの後に HELLO からやり直す。
            return;
        }
        let key = keys(id).filter(|k| verify(k, &[LABEL_AUTH, &client, &server, id.as_bytes()], t));
        let Some(key) = key else {
            self.send(
                from,
                Packet::Reject {
                    client,
                    reason: RejectReason::Unauthorized,
                },
            );
            self.events.push(Event::Rejected {
                id: id.to_string(),
                from,
            });
            return;
        };
        if let Some(s) = self.sessions.get(id) {
            if s.client == client && s.from == from {
                // ACCEPT が届かずに同じ AUTH がもう一度来た。
                let p = self.accept_packet(&key, client, &server, s.token);
                self.send(from, p);
                return;
            }
        }
        self.used.retain(|(_, until)| *until > now);
        if self.used.iter().any(|(n, _)| *n == server) {
            return;
        }
        self.used.push((server, now + 2 * COOKIE_PERIOD));

        let mut token = [0; 8];
        random(&mut token);
        let token = u64::from_be_bytes(token);
        let replaced = self
            .sessions
            .insert(
                id.to_string(),
                Session {
                    token,
                    from,
                    client,
                    receiver: Receiver::new(self.cfg.latency_ms),
                    status: DeviceStatus::default(),
                    last_heard: now,
                    connected_at: now,
                },
            )
            .is_some();
        let p = self.accept_packet(&key, client, &server, token);
        self.send(from, p);
        self.events.push(Event::Connected(Accepted {
            id: id.to_string(),
            from,
            replaced,
        }));
    }

    /// 期限の処理と再送要求。5〜10ms ごとに呼ぶ。
    pub fn tick(&mut self, now: Millis) {
        let mut nacks = Vec::new();
        let events = &mut self.events;
        self.sessions.retain(|id, s| {
            if now.saturating_sub(s.last_heard) >= DEAD_AFTER {
                events.push(Event::Disconnected { id: id.clone() });
                return false;
            }
            s.receiver.tick(now);
            let ranges = s.receiver.nacks(s.status.rtt_ms, now);
            if !ranges.is_empty() {
                debug_assert!(ranges.len() <= MAX_NACK_RANGES);
                nacks.push((s.from, s.token, ranges));
            }
            true
        });
        for (to, session, ranges) in nacks {
            self.send(to, Packet::Nack { session, ranges });
        }
    }

    /// 接続を切る（カメラの削除・キーの変更）。
    pub fn drop_session(&mut self, id: &str) -> bool {
        self.sessions.remove(id).is_some()
    }

    /// 送るデータグラム。
    pub fn take_outgoing(&mut self) -> Vec<(SocketAddr, Vec<u8>)> {
        core::mem::take(&mut self.out)
    }

    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    /// 順番どおりに並んだ TS を、カメラIDごとに取り出す。
    pub fn drain_media(&mut self, mut f: impl FnMut(&str, Vec<u8>)) {
        for (id, s) in self.sessions.iter_mut() {
            while let Some(p) = s.receiver.pop() {
                f(id, p);
            }
        }
    }

    pub fn sessions(&self) -> Vec<SessionInfo> {
        self.sessions
            .iter()
            .map(|(id, s)| SessionInfo {
                id: id.clone(),
                from: s.from,
                status: s.status,
                stats: s.receiver.stats(),
                connected_at: s.connected_at,
            })
            .collect()
    }
}
