//! Browser hosts: a page on bgdesk.com/tela that shares its screen as a BGDesk computer.
//!
//! A page cannot use UDP, so it registers with `RegisterPk` over WebSocket and stays connected.
//! The registration lives only while that connection does and never reaches the database. Hosts
//! are found by ID, not by address: behind the TLS proxy every address has port 0
//! (`X-Real-IP`), so two customers in the same office would collide.
//!
//! No protocol change was needed. A `RegisterPk` without `old_id` over WebSocket was always
//! refused before, and the page keeps the connection alive with `RegisterPeer`.

use super::*;
use hbb_common::{
    futures_util::stream::SplitStream,
    tokio::time::{interval_at, timeout_at, Instant as TokioInstant},
};
use register_pk_response::Result::{ID_EXISTS, OK, SERVER_ERROR};
use std::sync::atomic::AtomicU64;

type WsStream = SplitStream<tokio_tungstenite::WebSocketStream<TcpStream>>;
pub(super) type WebHosts = Arc<Mutex<HashMap<String, WebHost>>>;

/// Like the 30 s read timeout of every other connection here.
const HOST_TIMEOUT: Duration = Duration::from_secs(if cfg!(test) { 3 } else { 30 });
/// Browsers answer a ping by themselves, even when they slow down the timers of a hidden page.
const PING_INTERVAL: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 10 });
const SEND_TIMEOUT: u64 = 10_000;
static NEXT_CONN: AtomicU64 = AtomicU64::new(1);

pub(super) struct WebHost {
    conn: u64,
    uuid: Bytes,
    pk: Bytes,
    addr: SocketAddr,
    tx: mpsc::UnboundedSender<RendezvousMessage>,
}

/// What `RegisterPk` leaves to the connection that sent it.
pub(super) struct Registered {
    id: String,
    conn: u64,
    rx: mpsc::UnboundedReceiver<RendezvousMessage>,
}

/// Nine digits starting with 9. The app derives its nine-digit IDs from 29 bits (at most
/// 536870911) and draws the others from 1000000000 up, so it never generates one of these.
pub(super) fn is_web_id(id: &str) -> bool {
    id.len() == 9 && id.starts_with('9') && id.bytes().all(|c| c.is_ascii_digit())
}

impl RendezvousServer {
    /// The registration asked for by `bytes`, if that is what they are.
    pub(super) fn web_host_request(bytes: &[u8]) -> Option<RegisterPk> {
        match RendezvousMessage::parse_from_bytes(bytes).ok()?.union? {
            rendezvous_message::Union::RegisterPk(rk)
                if rk.old_id.is_empty() && is_web_id(&rk.id) =>
            {
                Some(rk)
            }
            _ => None,
        }
    }

    pub(super) async fn register_web_host(
        &self,
        rk: RegisterPk,
        addr: SocketAddr,
    ) -> Result<Registered, register_pk_response::Result> {
        // The uuid is the page's secret: whoever holds it may take the ID over.
        if rk.uuid.len() < 16 || rk.pk.len() != sign::PUBLICKEYBYTES {
            return Err(UUID_MISMATCH);
        }
        if !self.check_ip_blocker(&addr.ip().to_string(), &rk.id).await {
            return Err(TOO_FREQUENT);
        }
        // The same lock as UDP registration, so an app and a page cannot both take the ID.
        let _registration = self.pm.registration_lock.lock().await;
        let mut hosts = self.web_hosts.lock().await;
        match hosts.get(&rk.id) {
            // The page reconnected before this server noticed the old connection was gone.
            Some(host) if host.uuid == rk.uuid && host.pk == rk.pk => {}
            Some(_) => return Err(ID_EXISTS),
            None => match self.pm.is_registered(&rk.id).await {
                Ok(false) => {}
                Ok(true) => return Err(ID_EXISTS),
                Err(err) => {
                    log::error!("db.get_peer failed during web registration: {}", err);
                    return Err(SERVER_ERROR);
                }
            },
        }
        let (tx, rx) = mpsc::unbounded_channel();
        let conn = NEXT_CONN.fetch_add(1, Ordering::Relaxed);
        log::info!("web host {} registered from {}", rk.id, addr);
        // Replacing an entry drops its sender, which ends the old connection.
        hosts.insert(
            rk.id.clone(),
            WebHost {
                conn,
                uuid: rk.uuid,
                pk: rk.pk,
                addr,
                tx,
            },
        );
        Ok(Registered {
            id: rk.id,
            conn,
            rx,
        })
    }

    pub(super) async fn is_web_host(&self, id: &str) -> bool {
        is_web_id(id) && self.web_hosts.lock().await.contains_key(id)
    }

    pub(super) async fn web_host_pk(&self, id: &str) -> Option<Bytes> {
        if !is_web_id(id) {
            return None;
        }
        self.web_hosts.lock().await.get(id).map(|h| h.pk.clone())
    }

    pub(super) async fn web_host_addr(&self, id: &str) -> Option<SocketAddr> {
        if !is_web_id(id) {
            return None;
        }
        self.web_hosts.lock().await.get(id).map(|h| h.addr)
    }

    /// False when `id` is not a connected page.
    pub(super) async fn send_to_web_host(&self, id: &str, msg: RendezvousMessage) -> bool {
        is_web_id(id)
            && self
                .web_hosts
                .lock()
                .await
                .get(id)
                .map_or(false, |host| host.tx.send(msg).is_ok())
    }

    /// Serves the page until it leaves, goes silent or reconnects elsewhere.
    pub(super) async fn serve_web_host(
        &mut self,
        host: Registered,
        mut sink: WsSink,
        stream: &mut WsStream,
        addr: SocketAddr,
    ) {
        let Registered { id, conn, mut rx } = host;
        let mut ok = RendezvousMessage::new();
        ok.set_register_pk_response(RegisterPkResponse {
            result: OK.into(),
            keep_alive: PING_INTERVAL.as_secs() as _,
            ..Default::default()
        });
        let mut alive = Self::send_ws(&mut sink, binary(&ok)).await;
        let mut ping = interval_at(TokioInstant::now() + PING_INTERVAL, PING_INTERVAL);
        let mut deadline = TokioInstant::now() + HOST_TIMEOUT;
        while alive {
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(msg) => alive = Self::send_ws(&mut sink, binary(&msg)).await,
                    None => break,
                },
                _ = ping.tick() => {
                    alive = Self::send_ws(&mut sink, tungstenite::Message::Ping(vec![])).await;
                }
                res = timeout_at(deadline, stream.next()) => match res {
                    Ok(Some(Ok(msg))) => {
                        deadline = TokioInstant::now() + HOST_TIMEOUT;
                        if let tungstenite::Message::Binary(bytes) = msg {
                            if let Some(reply) = self.handle_web_host(&id, &bytes, addr).await {
                                alive = Self::send_ws(&mut sink, binary(&reply)).await;
                            }
                        }
                    }
                    _ => break,
                },
            }
        }
        let mut hosts = self.web_hosts.lock().await;
        if hosts.get(&id).map_or(false, |host| host.conn == conn) {
            hosts.remove(&id);
            log::info!("web host {} left", id);
        }
    }

    async fn handle_web_host(
        &mut self,
        id: &str,
        bytes: &[u8],
        addr: SocketAddr,
    ) -> Option<RendezvousMessage> {
        match RendezvousMessage::parse_from_bytes(bytes).ok()?.union? {
            rendezvous_message::Union::RegisterPeer(_) => {
                let mut msg = RendezvousMessage::new();
                msg.set_register_peer_response(Default::default());
                Some(msg)
            }
            rendezvous_message::Union::RelayResponse(mut rr) => {
                let controller = AddrMangle::decode(&rr.socket_addr);
                rr.socket_addr = Default::default();
                // A page speaks only for its own ID. The minimum version does not apply to it:
                // the customer has nothing to update.
                if rr.has_id() {
                    rr.set_pk(self.get_pk(&rr.version, id.to_owned()).await);
                }
                self.choose_relay_for(&mut rr, addr, controller);
                let mut msg = RendezvousMessage::new();
                msg.set_relay_response(rr);
                allow_err!(self.send_to_tcp_sync(msg, controller).await);
                None
            }
            _ => None,
        }
    }

    async fn send_ws(sink: &mut WsSink, msg: tungstenite::Message) -> bool {
        matches!(timeout(SEND_TIMEOUT, sink.send(msg)).await, Ok(Ok(())))
    }
}

fn binary(msg: &RendezvousMessage) -> tungstenite::Message {
    tungstenite::Message::Binary(msg.write_to_bytes().unwrap_or_default())
}
