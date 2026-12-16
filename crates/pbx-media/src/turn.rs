use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};

use tokio::net::UdpSocket;
use tokio::task::JoinHandle;

use crate::stun;

const BINDING_REQUEST: u16 = 0x0001;
const ALLOCATE_REQUEST: u16 = 0x0003;
const ALLOCATE_SUCCESS: u16 = 0x0103;
const REFRESH_REQUEST: u16 = 0x0004;
const REFRESH_SUCCESS: u16 = 0x0104;
const CREATE_PERMISSION_REQUEST: u16 = 0x0008;
const CREATE_PERMISSION_SUCCESS: u16 = 0x0108;
const SEND_INDICATION: u16 = 0x0016;
const DATA_INDICATION: u16 = 0x0017;

const ATTR_LIFETIME: u16 = 0x000D;
const ATTR_XOR_PEER_ADDRESS: u16 = 0x0012;
const ATTR_DATA: u16 = 0x0013;
const ATTR_XOR_RELAYED_ADDRESS: u16 = 0x0016;
const ATTR_REQUESTED_TRANSPORT: u16 = 0x0019;
const ATTR_XOR_MAPPED_ADDRESS: u16 = 0x0020;

const DEFAULT_LIFETIME: u32 = 600;
const UDP_TRANSPORT: u8 = 17;

struct Allocation {
    relay: Arc<UdpSocket>,
    permissions: Arc<Mutex<HashSet<IpAddr>>>,
    reader_task: JoinHandle<()>,
}

pub struct TurnServer {
    socket: Arc<UdpSocket>,
    allocations: Arc<Mutex<HashMap<SocketAddr, Allocation>>>,
    task: Option<JoinHandle<()>>,
}

impl TurnServer {
    pub async fn bind(bind_addr: SocketAddr) -> std::io::Result<Self> {
        let socket = Arc::new(UdpSocket::bind(bind_addr).await?);
        Ok(Self {
            socket,
            allocations: Arc::new(Mutex::new(HashMap::new())),
            task: None,
        })
    }

    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    pub fn start(&mut self) {
        if self.task.is_some() {
            return;
        }
        let socket = self.socket.clone();
        let allocations = self.allocations.clone();
        self.task = Some(tokio::spawn(async move {
            server_loop(socket, allocations).await;
        }));
    }
}

impl Drop for TurnServer {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        let mut allocations = lock(&self.allocations);
        for (_, allocation) in allocations.drain() {
            allocation.reader_task.abort();
        }
    }
}

async fn server_loop(
    socket: Arc<UdpSocket>,
    allocations: Arc<Mutex<HashMap<SocketAddr, Allocation>>>,
) {
    let mut buffer = vec![0u8; 2048];
    loop {
        let Ok((len, client)) = socket.recv_from(&mut buffer).await else {
            break;
        };
        let packet = &buffer[..len];
        if !stun::is_stun_packet(packet) {
            continue;
        }
        let Some((message_type, transaction_id, attrs)) = stun::parse_message(packet) else {
            continue;
        };
        match message_type {
            BINDING_REQUEST => {
                if let Some(response) = stun::binding_response(packet, client) {
                    let _ = socket.send_to(&response, client).await;
                }
            }
            ALLOCATE_REQUEST => {
                let requested_transport = attrs
                    .iter()
                    .find(|(attr_type, _)| *attr_type == ATTR_REQUESTED_TRANSPORT)
                    .and_then(|(_, value)| value.first().copied());
                if requested_transport.is_some_and(|value| value != UDP_TRANSPORT) {
                    continue;
                }
                let Ok(local_addr) = socket.local_addr() else {
                    continue;
                };
                let Ok(relay_socket) = UdpSocket::bind(SocketAddr::new(local_addr.ip(), 0)).await
                else {
                    continue;
                };
                let Ok(relay_addr) = relay_socket.local_addr() else {
                    continue;
                };
                let relay = Arc::new(relay_socket);
                let permissions = Arc::new(Mutex::new(HashSet::new()));
                let reader_task =
                    spawn_relay_reader(relay.clone(), socket.clone(), client, permissions.clone());
                lock(&allocations).insert(
                    client,
                    Allocation {
                        relay,
                        permissions,
                        reader_task,
                    },
                );
                let response = stun::build_message(
                    ALLOCATE_SUCCESS,
                    transaction_id,
                    &[
                        (
                            ATTR_XOR_RELAYED_ADDRESS,
                            stun::xor_address_value(relay_addr, &transaction_id),
                        ),
                        (
                            ATTR_XOR_MAPPED_ADDRESS,
                            stun::xor_address_value(client, &transaction_id),
                        ),
                        (ATTR_LIFETIME, DEFAULT_LIFETIME.to_be_bytes().to_vec()),
                    ],
                );
                let _ = socket.send_to(&response, client).await;
            }
            REFRESH_REQUEST => {
                let lifetime = attrs
                    .iter()
                    .find(|(attr_type, _)| *attr_type == ATTR_LIFETIME)
                    .and_then(|(_, value)| {
                        value
                            .get(..4)
                            .and_then(|bytes| bytes.try_into().ok())
                            .map(u32::from_be_bytes)
                    })
                    .unwrap_or(DEFAULT_LIFETIME);
                let response = stun::build_message(
                    REFRESH_SUCCESS,
                    transaction_id,
                    &[(ATTR_LIFETIME, lifetime.to_be_bytes().to_vec())],
                );
                let _ = socket.send_to(&response, client).await;
            }
            CREATE_PERMISSION_REQUEST => {
                let Some(peer) = attr_address(&attrs, &transaction_id, ATTR_XOR_PEER_ADDRESS)
                else {
                    continue;
                };
                let permissions = {
                    let map = lock(&allocations);
                    map.get(&client)
                        .map(|allocation| allocation.permissions.clone())
                };
                if let Some(permissions) = permissions {
                    lock(&permissions).insert(peer.ip());
                    let response =
                        stun::build_message(CREATE_PERMISSION_SUCCESS, transaction_id, &[]);
                    let _ = socket.send_to(&response, client).await;
                }
            }
            SEND_INDICATION => {
                let Some(peer) = attr_address(&attrs, &transaction_id, ATTR_XOR_PEER_ADDRESS)
                else {
                    continue;
                };
                let Some(data) = attrs
                    .iter()
                    .find(|(attr_type, _)| *attr_type == ATTR_DATA)
                    .map(|(_, value)| value.clone())
                else {
                    continue;
                };
                let relay = {
                    let map = lock(&allocations);
                    map.get(&client).and_then(|allocation| {
                        let allowed = lock(&allocation.permissions).contains(&peer.ip());
                        allowed.then(|| allocation.relay.clone())
                    })
                };
                if let Some(relay) = relay {
                    let _ = relay.send_to(&data, peer).await;
                }
            }
            _ => {}
        }
    }
}

fn attr_address(
    attrs: &[(u16, Vec<u8>)],
    transaction_id: &[u8; 12],
    attr_type: u16,
) -> Option<SocketAddr> {
    attrs
        .iter()
        .find(|(candidate, _)| *candidate == attr_type)
        .and_then(|(_, value)| stun::decode_xor_address(value, transaction_id))
}

fn random_transaction_id() -> [u8; 12] {
    let mut transaction_id = [0u8; 12];
    transaction_id[..8].copy_from_slice(&fastrand::u64(..).to_be_bytes());
    transaction_id[8..].copy_from_slice(&fastrand::u32(..).to_be_bytes());
    transaction_id
}

fn spawn_relay_reader(
    relay: Arc<UdpSocket>,
    server_socket: Arc<UdpSocket>,
    client: SocketAddr,
    permissions: Arc<Mutex<HashSet<IpAddr>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = vec![0u8; 2048];
        loop {
            let Ok((len, source)) = relay.recv_from(&mut buffer).await else {
                break;
            };
            let allowed = lock(&permissions).contains(&source.ip());
            if !allowed {
                continue;
            }
            let transaction_id = random_transaction_id();
            let indication = stun::build_message(
                DATA_INDICATION,
                transaction_id,
                &[
                    (
                        ATTR_XOR_PEER_ADDRESS,
                        stun::xor_address_value(source, &transaction_id),
                    ),
                    (ATTR_DATA, buffer[..len].to_vec()),
                ],
            );
            if server_socket.send_to(&indication, client).await.is_err() {
                break;
            }
        }
    })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    match mutex.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    async fn recv_packet(socket: &UdpSocket) -> (Vec<u8>, SocketAddr) {
        let mut buffer = vec![0u8; 2048];
        let (len, from) =
            tokio::time::timeout(Duration::from_secs(2), socket.recv_from(&mut buffer))
                .await
                .expect("recv timeout")
                .expect("recv");
        (buffer[..len].to_vec(), from)
    }

    #[tokio::test]
    async fn turn_allocate_permission_send_and_data_relay() {
        let mut server = TurnServer::bind("127.0.0.1:0".parse().unwrap())
            .await
            .expect("bind turn");
        let server_addr = server.local_addr().expect("server addr");
        server.start();
        let client = UdpSocket::bind("127.0.0.1:0").await.expect("client");
        let client_addr = client.local_addr().expect("client addr");
        let peer = UdpSocket::bind("127.0.0.1:0").await.expect("peer");
        let peer_addr = peer.local_addr().expect("peer addr");

        let transaction_id = [1u8; 12];
        client
            .send_to(&stun::binding_request(transaction_id), server_addr)
            .await
            .expect("send binding");
        let (response, from) = recv_packet(&client).await;
        assert_eq!(from, server_addr);
        assert_eq!(stun::mapped_address(&response), Some(client_addr));

        let transaction_id = [2u8; 12];
        let allocate = stun::build_message(
            ALLOCATE_REQUEST,
            transaction_id,
            &[(ATTR_REQUESTED_TRANSPORT, vec![UDP_TRANSPORT, 0, 0, 0])],
        );
        client
            .send_to(&allocate, server_addr)
            .await
            .expect("send allocate");
        let (response, _) = recv_packet(&client).await;
        let (message_type, response_txn, attrs) =
            stun::parse_message(&response).expect("allocate response");
        assert_eq!(message_type, ALLOCATE_SUCCESS);
        assert_eq!(response_txn, transaction_id);
        let relay_addr = attrs
            .iter()
            .find(|(attr_type, _)| *attr_type == ATTR_XOR_RELAYED_ADDRESS)
            .and_then(|(_, value)| stun::decode_xor_address(value, &response_txn))
            .expect("relayed address");
        assert_eq!(relay_addr.ip(), server_addr.ip());

        let transaction_id = [3u8; 12];
        let permission = stun::build_message(
            CREATE_PERMISSION_REQUEST,
            transaction_id,
            &[(
                ATTR_XOR_PEER_ADDRESS,
                stun::xor_address_value(peer_addr, &transaction_id),
            )],
        );
        client
            .send_to(&permission, server_addr)
            .await
            .expect("send permission");
        let (response, _) = recv_packet(&client).await;
        let (message_type, _, _) = stun::parse_message(&response).expect("permission response");
        assert_eq!(message_type, CREATE_PERMISSION_SUCCESS);

        let transaction_id = [4u8; 12];
        let send = stun::build_message(
            SEND_INDICATION,
            transaction_id,
            &[
                (
                    ATTR_XOR_PEER_ADDRESS,
                    stun::xor_address_value(peer_addr, &transaction_id),
                ),
                (ATTR_DATA, b"hello from client".to_vec()),
            ],
        );
        client
            .send_to(&send, server_addr)
            .await
            .expect("send indication");
        let (data, from) = recv_packet(&peer).await;
        assert_eq!(from, relay_addr);
        assert_eq!(data, b"hello from client");

        peer.send_to(b"hello from peer", relay_addr)
            .await
            .expect("peer send");
        let (response, from) = recv_packet(&client).await;
        assert_eq!(from, server_addr);
        let (message_type, data_txn, attrs) =
            stun::parse_message(&response).expect("data indication");
        assert_eq!(message_type, DATA_INDICATION);
        let forwarded_from = attrs
            .iter()
            .find(|(attr_type, _)| *attr_type == ATTR_XOR_PEER_ADDRESS)
            .and_then(|(_, value)| stun::decode_xor_address(value, &data_txn))
            .expect("peer address");
        assert_eq!(forwarded_from, peer_addr);
        let payload = attrs
            .iter()
            .find(|(attr_type, _)| *attr_type == ATTR_DATA)
            .map(|(_, value)| value.as_slice())
            .expect("data attr");
        assert_eq!(payload, b"hello from peer");
    }
}
