use super::{web_host::is_web_id, *};
use crate::database::{test_support::TestDatabase, Database};
use hbb_common::message_proto::IdPk;
use register_pk_response::Result::*;
use tokio_tungstenite::{connect_async, tungstenite::client::IntoClientRequest, MaybeTlsStream};

type Page = tokio_tungstenite::WebSocketStream<MaybeTlsStream<TcpStream>>;
const ID: &str = "912345678";
const UUID: [u8; 16] = [7; 16];
const PK: [u8; 32] = [9; 32];

struct Fixture {
    rs: RendezvousServer,
    db: TestDatabase,
    ws: SocketAddr,
    tcp: SocketAddr,
    sent: Receiver,
    sign_pk: sign::PublicKey,
}

/// The real accept paths of the WebSocket and TCP ports, on free ports.
async fn start() -> Fixture {
    let db = TestDatabase::new().await;
    let (sign_pk, sk) = sign::gen_keypair();
    let (tx, sent) = mpsc::unbounded_channel();
    let rs = RendezvousServer {
        tcp_punch: Default::default(),
        pm: PeerMap::for_test(db.db.clone()),
        web_hosts: Default::default(),
        tx,
        relay_servers: Arc::new(vec!["relay.test".to_owned()]),
        relay_servers0: Default::default(),
        rendezvous_servers: Default::default(),
        inner: Arc::new(Inner {
            serial: 0,
            version: String::new(),
            software_url: String::new(),
            mask: None,
            local_ip: String::new(),
            sk: Some(sk),
            version_policy: Default::default(),
        }),
    };
    let ws = listen(rs.clone(), true).await;
    let tcp = listen(rs.clone(), false).await;
    Fixture {
        rs,
        db,
        ws,
        tcp,
        sent,
        sign_pk,
    }
}

async fn listen(rs: RendezvousServer, ws: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((stream, addr)) = listener.accept().await {
            rs.handle_listener(stream, addr, "", ws).await;
        }
    });
    addr
}

fn register(id: &str, uuid: &[u8], pk: &[u8]) -> RendezvousMessage {
    let mut msg = RendezvousMessage::new();
    msg.set_register_pk(RegisterPk {
        id: id.into(),
        uuid: uuid.to_vec().into(),
        pk: pk.to_vec().into(),
        ..Default::default()
    });
    msg
}

/// Connects like nginx does for a page: the address arrives in X-Real-IP, without a port.
async fn page(ws: SocketAddr, ip: &str) -> Page {
    let mut request = format!("ws://{ws}").into_client_request().unwrap();
    request.headers_mut().insert("X-Real-IP", ip.parse().unwrap());
    connect_async(request).await.unwrap().0
}

async fn send(page: &mut Page, msg: &RendezvousMessage) {
    let bytes = msg.write_to_bytes().unwrap();
    page.send(tungstenite::Message::Binary(bytes)).await.unwrap();
}

/// The next protocol message; `None` when the server closes the connection.
async fn recv(page: &mut Page) -> Option<rendezvous_message::Union> {
    loop {
        match timeout(2000, page.next()).await.expect("no answer") {
            Some(Ok(tungstenite::Message::Binary(bytes))) => {
                return RendezvousMessage::parse_from_bytes(&bytes).unwrap().union
            }
            Some(Ok(tungstenite::Message::Ping(_))) => continue,
            _ => return None,
        }
    }
}

async fn register_result(page: &mut Page, msg: RendezvousMessage) -> register_pk_response::Result {
    send(page, &msg).await;
    match recv(page).await {
        Some(rendezvous_message::Union::RegisterPkResponse(r)) => r.result.enum_value().unwrap(),
        other => panic!("unexpected {other:?}"),
    }
}

async fn host(f: &Fixture, id: &str) -> Page {
    let mut p = page(f.ws, "203.0.113.5").await;
    assert_eq!(register_result(&mut p, register(id, &UUID, &PK)).await, OK);
    p
}

async fn controller(tcp: SocketAddr, msg: &RendezvousMessage) -> FramedStream {
    let mut stream = FramedStream::from(TcpStream::connect(tcp).await.unwrap(), tcp);
    stream.send(msg).await.unwrap();
    stream
}

async fn answer(stream: &mut FramedStream) -> rendezvous_message::Union {
    let bytes = stream.next_timeout(2000).await.unwrap().unwrap();
    RendezvousMessage::parse_from_bytes(&bytes).unwrap().union.unwrap()
}

fn punch(id: &str) -> RendezvousMessage {
    let mut msg = RendezvousMessage::new();
    msg.set_punch_hole_request(PunchHoleRequest {
        id: id.into(),
        version: "1.5.3-8".into(),
        ..Default::default()
    });
    msg
}

async fn online(f: &Fixture, ids: &[&str]) -> Vec<u8> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut client = FramedStream::from(TcpStream::connect(addr).await.unwrap(), addr);
    let mut server = FramedStream::from(listener.accept().await.unwrap().0, addr);
    let ids = ids.iter().map(|id| id.to_string()).collect();
    f.rs.clone().handle_online_request(&mut server, ids).await.unwrap();
    match answer(&mut client).await {
        rendezvous_message::Union::OnlineResponse(r) => r.states.to_vec(),
        other => panic!("unexpected {other:?}"),
    }
}

async fn wait_gone(f: &Fixture, id: &str) {
    for _ in 0..200 {
        if !f.rs.is_web_host(id).await {
            return;
        }
        hbb_common::sleep(0.01).await;
    }
    panic!("{id} is still registered");
}

async fn stored(db: &Database, id: &str) -> bool {
    db.get_peer(id).await.unwrap().is_some()
}

#[test]
fn web_ids_stay_out_of_the_apps_ranges() {
    assert!(is_web_id("900000000") && is_web_id("999999999"));
    for id in ["536870911", "1234567890", "9123456789", "91234567", "91234567a", ""] {
        assert!(!is_web_id(id), "{id}");
    }
    assert!(0x1FFFFFFF < 900_000_000);
}

#[tokio::test]
async fn a_controller_reaches_the_page_through_the_relay() {
    let mut f = start().await;
    let mut page = host(&f, ID).await;
    let mut tech = controller(f.tcp, &punch(ID)).await;
    let ph = match recv(&mut page).await {
        Some(rendezvous_message::Union::PunchHole(ph)) => ph,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(ph.relay_server, "relay.test");
    assert_eq!(ph.nat_type.enum_value(), Ok(NatType::SYMMETRIC));

    let mut rr = RelayResponse {
        socket_addr: ph.socket_addr,
        uuid: "relay-uuid".into(),
        relay_server: ph.relay_server,
        version: "1.5.3-8".into(),
        ..Default::default()
    };
    // Whatever ID it claims, a page gets only its own identity signed.
    rr.set_id("123456789".into());
    let mut msg = RendezvousMessage::new();
    msg.set_relay_response(rr);
    send(&mut page, &msg).await;
    let rr = match answer(&mut tech).await {
        rendezvous_message::Union::RelayResponse(rr) => rr,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!((rr.uuid.as_str(), rr.relay_server.as_str()), ("relay-uuid", "relay.test"));
    let signed = sign::verify(rr.pk(), &f.sign_pk).unwrap();
    let id_pk = IdPk::parse_from_bytes(&signed).unwrap();
    assert_eq!((id_pk.id.as_str(), id_pk.pk.as_ref()), (ID, &PK[..]));

    // The connection survives the answer and takes the next request.
    let _again = controller(f.tcp, &punch(ID)).await;
    assert!(matches!(
        recv(&mut page).await,
        Some(rendezvous_message::Union::PunchHole(_))
    ));
    // Nothing went out over UDP.
    assert!(f.sent.try_recv().is_err());
}

#[tokio::test]
async fn request_relay_reaches_the_page() {
    let f = start().await;
    let mut page = host(&f, ID).await;
    let mut msg = RendezvousMessage::new();
    msg.set_request_relay(RequestRelay {
        id: ID.into(),
        uuid: "relay-uuid".into(),
        ..Default::default()
    });
    let mut tech = controller(f.tcp, &msg).await;
    let rf = match recv(&mut page).await {
        Some(rendezvous_message::Union::RequestRelay(rf)) => rf,
        other => panic!("unexpected {other:?}"),
    };
    assert_eq!(rf.uuid, "relay-uuid");
    let mut msg = RendezvousMessage::new();
    msg.set_relay_response(RelayResponse {
        socket_addr: rf.socket_addr,
        ..Default::default()
    });
    send(&mut page, &msg).await;
    assert!(matches!(
        answer(&mut tech).await,
        rendezvous_message::Union::RelayResponse(_)
    ));
}

#[tokio::test]
async fn pages_behind_one_address_do_not_collide() {
    let f = start().await;
    let mut a = host(&f, ID).await;
    let mut b = host(&f, "987654321").await;
    let _tech = controller(f.tcp, &punch("987654321")).await;
    assert!(matches!(
        recv(&mut b).await,
        Some(rendezvous_message::Union::PunchHole(_))
    ));
    assert!(timeout(200, a.next()).await.is_err());
}

#[tokio::test]
async fn occupied_ids_are_refused_and_the_page_may_try_another() {
    let f = start().await;
    f.db.db.insert_peer(ID, b"machine", b"key", "{}").await.unwrap();
    let mut p = page(f.ws, "203.0.113.6").await;
    assert_eq!(register_result(&mut p, register(ID, &UUID, &PK)).await, ID_EXISTS);
    assert_eq!(register_result(&mut p, register("987654321", &UUID, &PK)).await, OK);

    let mut other = page(f.ws, "203.0.113.7").await;
    assert_eq!(
        register_result(&mut other, register("987654321", &[8; 16], &PK)).await,
        ID_EXISTS
    );
    // A malformed identity, and the same request with an ordinary ID, are refused too.
    assert_eq!(register_result(&mut other, register("955555555", b"x", &PK)).await, UUID_MISMATCH);
    assert_eq!(
        register_result(&mut other, register("123456789", &UUID, &PK)).await,
        INVALID_ID_FORMAT
    );
    assert_eq!(f.db.db.get_peer(ID).await.unwrap().unwrap().pk, b"key");
}

#[tokio::test]
async fn an_app_cannot_take_the_id_of_a_connected_page() {
    let f = start().await;
    let _page = host(&f, ID).await;
    let mut socket = FramedSocket::new("127.0.0.1:0").await.unwrap();
    let mut client = FramedSocket::new("127.0.0.1:0").await.unwrap();
    let bytes = BytesMut::from(&register(ID, b"machine", b"key").write_to_bytes().unwrap()[..]);
    f.rs.clone()
        .handle_udp(&bytes, client.local_addr().unwrap(), &mut socket, "")
        .await
        .unwrap();
    let (bytes, _) = timeout(2000, client.next()).await.unwrap().unwrap().unwrap();
    let msg = RendezvousMessage::parse_from_bytes(&bytes).unwrap();
    assert_eq!(msg.register_pk_response().result.enum_value(), Ok(UUID_MISMATCH));
    assert!(!stored(&f.db.db, ID).await);
}

#[tokio::test]
async fn a_page_is_online_only_while_connected_and_never_stored() {
    let f = start().await;
    let mut page = host(&f, ID).await;
    let mut beat = RendezvousMessage::new();
    beat.set_register_peer(RegisterPeer {
        id: ID.into(),
        ..Default::default()
    });
    send(&mut page, &beat).await;
    assert!(matches!(
        recv(&mut page).await,
        Some(rendezvous_message::Union::RegisterPeerResponse(_))
    ));
    assert_eq!(online(&f, &["123456789", ID]).await, vec![0b0100_0000]);

    page.close(None).await.unwrap();
    wait_gone(&f, ID).await;
    assert_eq!(online(&f, &["123456789", ID]).await, vec![0]);
    assert!(!stored(&f.db.db, ID).await);
    let mut tech = controller(f.tcp, &punch(ID)).await;
    match answer(&mut tech).await {
        rendezvous_message::Union::PunchHoleResponse(r) => assert_eq!(
            r.failure.enum_value(),
            Ok(punch_hole_response::Failure::ID_NOT_EXIST)
        ),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn a_reconnecting_page_replaces_its_old_connection() {
    let f = start().await;
    let mut old = host(&f, ID).await;
    let mut new = host(&f, ID).await;
    assert!(recv(&mut old).await.is_none());
    // The old connection ending must not unregister the new one.
    assert!(f.rs.is_web_host(ID).await);
    let _tech = controller(f.tcp, &punch(ID)).await;
    assert!(matches!(
        recv(&mut new).await,
        Some(rendezvous_message::Union::PunchHole(_))
    ));
}

/// In tests the page has 3 s to answer and is pinged every second.
#[tokio::test]
async fn a_silent_page_is_dropped_and_one_that_answers_pings_is_kept() {
    let f = start().await;
    let mut kept = host(&f, ID).await;
    // Never read from: it answers no ping.
    let _silent = host(&f, "987654321").await;
    let reading = tokio::spawn(async move { while let Some(Ok(_)) = kept.next().await {} });
    hbb_common::sleep(4.5).await;
    assert!(f.rs.is_web_host(ID).await);
    assert!(!f.rs.is_web_host("987654321").await);
    reading.abort();
}
