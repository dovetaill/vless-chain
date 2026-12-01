//! Authenticated, per-line SOCKS bridge between the ingress core and its existing egress route.
use crate::gateway::{Lane, TcpActivity, read_socks_address, relay_tcp};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream, UdpSocket},
    task::{JoinHandle, JoinSet},
};
use tokio_util::sync::CancellationToken;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
pub struct Spec {
    pub port: u16,
    #[serde(default)]
    pub probe_port: Option<u16>,
    pub backend: u16,
    pub password: String,
}

enum MeterPath {
    Verified,
    Probe(Option<(IpAddr, tokio::time::Instant)>),
}

pub async fn serve(
    spec: Spec,
    port: u16,
    probe: bool,
    user: String,
    lane: Arc<Lane>,
    cancel: CancellationToken,
) -> Result<JoinHandle<()>> {
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    let address = listener.local_addr()?;
    let mut listener = crate::gateway::Listener::new(listener, address, lane.book.clone(), format!("{} meter {address}", lane.id));
    Ok(tokio::spawn(async move {
        let mut children = JoinSet::new();
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                Some(_) = children.join_next(), if !children.is_empty() => {},
                (stream, _) = listener.accept() => {
                    if children.len() >= lane.transport_limit() || !lane.available() { continue }
                    let Some(slot) = lane.book.proxy_capacity.acquire_meter(&lane.id) else { continue };
                    let (spec, user, lane) = (spec.clone(), user.clone(), lane.clone());
                    let path = if probe || (lane.probe_backend.is_none() && lane.ip_limit().is_some()) {
                        MeterPath::Probe(lane.probe_lease())
                    } else { MeterPath::Verified };
                    children.spawn(async move {
                        let _slot = slot;
                        let stopped = lane.cancellation();
                        tokio::select! {
                            _ = stopped.cancelled() => {},
                            _ = connection(stream, &spec, &user, lane, path) => {},
                        }
                    });
                }
            }
        }
        children.abort_all();
        while children.join_next().await.is_some() {}
    }))
}

enum Session {
    Tcp(TcpStream),
    Udp {
        control: TcpStream,
        socket: UdpSocket,
        backend: UdpSocket,
    },
}

async fn handshake(client: &mut TcpStream, spec: &Spec, user: &str, lane: &Lane, path: MeterPath) -> Result<Session> {
    let mut greeting = [0; 2];
    client.read_exact(&mut greeting).await?;
    ensure!(greeting[0] == 5 && greeting[1] > 0, "SOCKS 版本无效");
    let mut methods = vec![0; greeting[1] as usize];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&2) {
        client.write_all(&[5, 255]).await?;
        anyhow::bail!("计量桥需要身份认证");
    }
    client.write_all(&[5, 2]).await?;
    client.read_exact(&mut greeting).await?;
    ensure!(greeting[0] == 1 && greeting[1] > 0, "SOCKS 认证无效");
    let mut username = vec![0; greeting[1] as usize];
    client.read_exact(&mut username).await?;
    let mut password = vec![0; client.read_u8().await? as usize];
    client.read_exact(&mut password).await?;
    let valid = username.ct_eq(user.as_bytes()) & password.ct_eq(spec.password.as_bytes());
    client
        .write_all(&[1, if bool::from(valid) { 0 } else { 1 }])
        .await?;
    ensure!(bool::from(valid), "计量桥身份无效");

    let mut request = [0; 4];
    client.read_exact(&mut request).await?;
    ensure!(
        request[0] == 5 && request[2] == 0 && matches!(request[1], 1 | 3),
        "SOCKS 请求无效"
    );
    let mut destination = read_socks_address(client, request[3]).await?;
    let admission = match path {
        MeterPath::Verified => lane.admit_verified_meter(),
        MeterPath::Probe(lease) => lane.admit_probe_meter(lease),
    };
    if let Err(e) = admission {
        client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(e.into());
    }
    let policy = lane.access_policy();
    if request[1] == 1 {
        match policy.destination(request[3], &destination, false, !lane.chained_egress).await {
            Ok((kind,bytes)) => { request[3]=kind; destination=bytes; },
            Err(e) => { client.write_all(&[5,2,0,1,0,0,0,0,0,0]).await?; return Err(e); }
        }
    } else if let Err(e) = (|| { ensure!(policy.policy.udp != "deny", "此代理禁止 UDP"); Ok(()) })() {
        client.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
        return Err(e);
    }

    let mut backend = TcpStream::connect(("127.0.0.1", spec.backend)).await?;
    backend.set_nodelay(true)?;
    backend.write_all(&[5, 1, 2]).await?;
    backend.read_exact(&mut greeting).await?;
    ensure!(greeting == [5, 2], "出站桥不支持认证");
    let mut auth = vec![1, username.len() as u8];
    auth.extend(&username);
    auth.push(password.len() as u8);
    auth.extend(&password);
    backend.write_all(&auth).await?;
    backend.read_exact(&mut greeting).await?;
    ensure!(greeting == [1, 0], "出站桥认证失败");
    backend.write_all(&request).await?;
    backend.write_all(&destination).await?;
    let mut reply = [0; 4];
    backend.read_exact(&mut reply).await?;
    ensure!(reply[0] == 5 && reply[2] == 0, "出站桥响应无效");
    let bound = read_socks_address(&mut backend, reply[3]).await?;
    if reply[1] != 0 || request[1] == 1 {
        client.write_all(&reply).await?;
        client.write_all(&bound).await?;
        ensure!(reply[1] == 0, "出站桥拒绝连接");
        return Ok(Session::Tcp(backend));
    }
    let ip = match reply[3] {
        1 => IpAddr::V4(Ipv4Addr::new(bound[0], bound[1], bound[2], bound[3])),
        4 => IpAddr::V6(Ipv6Addr::from(<[u8; 16]>::try_from(&bound[..16])?)),
        _ => anyhow::bail!("出站 UDP 桥必须绑定本机地址"),
    };
    ensure!(
        ip.is_loopback() || ip.is_unspecified(),
        "出站 UDP 桥必须绑定本机地址"
    );
    let port = u16::from_be_bytes(bound[bound.len() - 2..].try_into()?);
    ensure!(port > 0, "出站 UDP 桥端口无效");
    let destination = SocketAddr::new(
        if ip.is_unspecified() {
            Ipv4Addr::LOCALHOST.into()
        } else {
            ip
        },
        port,
    );
    let socket = UdpSocket::bind(("127.0.0.1", 0)).await?;
    let udp = UdpSocket::bind(("127.0.0.1", 0)).await?;
    udp.connect(destination).await?;
    client.write_all(&[5, 0, 0, 1, 127, 0, 0, 1]).await?;
    client
        .write_all(&socket.local_addr()?.port().to_be_bytes())
        .await?;
    Ok(Session::Udp {
        control: backend,
        socket,
        backend: udp,
    })
}

// SOCKS UDP address/framing bytes are transport overhead, never billable payload.
pub(crate) fn payload_size(packet: &[u8]) -> io::Result<usize> {
    if packet.len() < 4 || packet[..3] != [0, 0, 0] {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let offset = match packet[3] {
        1 => 10,
        4 => 22,
        3 if packet.get(4).is_some_and(|n| *n > 0) => 7 + packet[4] as usize,
        _ => return Err(io::ErrorKind::InvalidData.into()),
    };
    packet
        .len()
        .checked_sub(offset)
        .ok_or_else(|| io::ErrorKind::InvalidData.into())
}

const MAX_UDP_BATCH_PACKETS: usize = 32;
const MAX_UDP_BATCH_BYTES: usize = 65536;
const UDP_BATCH_HEADROOM: usize = 131_072;

async fn encode_uplink_datagram(
    raw: &[u8],
    policy: &crate::rules::CompiledPolicy,
    resolve_locally: bool,
) -> Result<(usize, Vec<u8>)> {
    let size = payload_size(raw)?;
    let address_end = raw.len() - size;
    let (kind, destination) = policy
        .destination(raw[3], &raw[4..address_end], true, resolve_locally)
        .await?;
    let mut packet = Vec::with_capacity(4 + destination.len() + size);
    packet.extend_from_slice(&[0, 0, 0, kind]);
    packet.extend_from_slice(&destination);
    packet.extend_from_slice(&raw[address_end..]);
    Ok((size, packet))
}

async fn connection(mut client: TcpStream, spec: &Spec, user: &str, lane: Arc<Lane>, path: MeterPath) -> Result<()> {
    client.set_nodelay(true)?;
    let _admission = lane.admit()?;
    let session =
        tokio::time::timeout(Duration::from_secs(15), handshake(&mut client, spec, user, &lane, path)).await??;
    match session {
        Session::Tcp(backend) => relay_tcp(client.into_split(), backend.into_split(), lane).await?,
        Session::Udp {
            mut control,
            socket,
            backend,
        } => {
            let _connection = lane.connection();
            let socket = Arc::new(socket);
            let backend = Arc::new(backend);
            let peer: Arc<Mutex<Option<SocketAddr>>> = Arc::new(Mutex::new(None));
            let activity = TcpActivity::new();
            let mut client_control = [0];
            let mut backend_control = [0];

            let uplink = {
                let socket = socket.clone();
                let backend = backend.clone();
                let peer = peer.clone();
                let lane = lane.clone();
                let activity = &activity;
                async move {
                    let mut input = vec![0u8; 65536];
                    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(MAX_UDP_BATCH_PACKETS);
                    loop {
                        let (n, source) = socket.recv_from(&mut input).await?;
                        if !source.ip().is_loopback() {
                            continue;
                        }
                        {
                            let mut locked = peer.lock().unwrap();
                            if locked.is_some_and(|p| p != source) {
                                continue;
                            }
                            *locked = Some(source);
                        }
                        let policy = lane.access_policy();
                        let Ok((mut total_size, first_packet)) =
                            encode_uplink_datagram(&input[..n], &policy, !lane.chained_egress).await
                        else {
                            continue;
                        };
                        if lane.has_headroom(UDP_BATCH_HEADROOM) {
                            batch.clear();
                            batch.push(first_packet);
                            while batch.len() < MAX_UDP_BATCH_PACKETS
                                && total_size < MAX_UDP_BATCH_BYTES
                            {
                                let Ok((m, next_source)) = socket.try_recv_from(&mut input) else {
                                    break;
                                };
                                if next_source != source {
                                    continue;
                                }
                                if let Ok((sz, pkt)) =
                                    encode_uplink_datagram(&input[..m], &policy, !lane.chained_egress).await
                                {
                                    total_size += sz;
                                    batch.push(pkt);
                                }
                            }
                            let transfer = lane
                                .transfer_active(total_size, true, true, Some(activity))
                                .await?;
                            activity.mark_progress();
                            for pkt in &batch {
                                backend.send(pkt).await?;
                            }
                            drop(transfer);
                        } else {
                            let transfer = lane
                                .transfer_active(total_size, true, true, Some(activity))
                                .await?;
                            activity.mark_progress();
                            backend.send(&first_packet).await?;
                            drop(transfer);
                        }
                    }
                    #[allow(unreachable_code)]
                    Ok::<(), io::Error>(())
                }
            };

            let downlink = {
                let socket = socket.clone();
                let backend = backend.clone();
                let peer = peer.clone();
                let lane = lane.clone();
                let activity = &activity;
                async move {
                    let mut output = vec![0u8; 65536];
                    let mut batch: Vec<Vec<u8>> = Vec::with_capacity(MAX_UDP_BATCH_PACKETS);
                    loop {
                        let n = backend.recv(&mut output).await?;
                        let Some(target_peer) = *peer.lock().unwrap() else {
                            continue;
                        };
                        let Ok(mut total_size) = payload_size(&output[..n]) else {
                            continue;
                        };
                        if lane.has_headroom(UDP_BATCH_HEADROOM) {
                            batch.clear();
                            batch.push(output[..n].to_vec());
                            while batch.len() < MAX_UDP_BATCH_PACKETS
                                && total_size < MAX_UDP_BATCH_BYTES
                            {
                                let Ok(m) = backend.try_recv(&mut output) else {
                                    break;
                                };
                                if let Ok(sz) = payload_size(&output[..m]) {
                                    total_size += sz;
                                    batch.push(output[..m].to_vec());
                                }
                            }
                            let transfer = lane
                                .transfer_active(total_size, false, true, Some(activity))
                                .await?;
                            activity.mark_progress();
                            for pkt in &batch {
                                socket.send_to(pkt, target_peer).await?;
                            }
                            drop(transfer);
                        } else {
                            let transfer = lane
                                .transfer_active(total_size, false, true, Some(activity))
                                .await?;
                            activity.mark_progress();
                            socket.send_to(&output[..n], target_peer).await?;
                            drop(transfer);
                        }
                    }
                    #[allow(unreachable_code)]
                    Ok::<(), io::Error>(())
                }
            };

            tokio::select! {
                biased;
                _ = client.read(&mut client_control) => {}
                _ = control.read(&mut backend_control) => {}
                result = async { tokio::try_join!(uplink, downlink) } => { result?; }
                result = activity.idle() => { result?; }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gateway;

    fn lane(dir: &std::path::Path) -> Arc<Lane> {
        let spec: gateway::Spec = serde_json::from_value(serde_json::json!({"id":"test","port":1,"backend":2,"kind":"vless","protocol":"vless","network":"tcp","limits":{},"tls":{}})).unwrap();
        Lane::new(&spec, gateway::Book::open(dir).unwrap())
    }

    #[test]
    fn udp_payload_excludes_addresses_and_rejects_fragments() {
        assert_eq!(
            payload_size(&[0, 0, 0, 1, 127, 0, 0, 1, 0, 53, 1, 2, 3]).unwrap(),
            3
        );
        assert_eq!(
            payload_size(&[0, 0, 0, 3, 1, b'a', 0, 53, 1, 2]).unwrap(),
            2
        );
        assert!(payload_size(&[0, 0, 1, 1, 127, 0, 0, 1, 0, 53, 1]).is_err());
        assert!(payload_size(&[0, 0, 0, 4, 1]).is_err());
    }

    #[tokio::test]
    async fn rejected_credentials_never_reach_backend_or_charge() {
        let dir = tempfile::tempdir().unwrap();
        let lane = lane(dir.path());
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server_lane = lane.clone();
        let server = tokio::spawn(async move {
            let (client, _) = listener.accept().await.unwrap();
            connection(
                client,
                &Spec {
                    port: addr.port(),
                    probe_port: None,
                    backend: 1,
                    password: "correct".into(),
                },
                "test",
                server_lane,
                MeterPath::Verified,
            )
            .await
        });
        let mut client = TcpStream::connect(addr).await.unwrap();
        client.write_all(&[5, 1, 2]).await.unwrap();
        let mut result = [0; 2];
        client.read_exact(&mut result).await.unwrap();
        assert_eq!(result, [5, 2]);
        client.write_all(b"\x01\x04test\x05wrong").await.unwrap();
        client.read_exact(&mut result).await.unwrap();
        assert_eq!(result, [1, 1]);
        assert!(server.await.unwrap().is_err());
        let traffic = lane.book.snapshot();
        assert_eq!(
            traffic["test"].total_upload + traffic["test"].total_download,
            0
        );
    }

    async fn login(stream: &mut TcpStream) {
        stream.write_all(&[5, 1, 2]).await.unwrap();
        let mut reply = [0; 2];
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [5, 2]);
        stream.write_all(b"\x01\x04test\x06secret").await.unwrap();
        stream.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply, [1, 0]);
    }

    #[tokio::test]
    async fn tcp_and_udp_count_payload_once_after_authentication() {
        for command in [1, 3] {
            let dir = tempfile::tempdir().unwrap();
            let lane = lane(dir.path());
            let backend = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let backend_port = backend.local_addr().unwrap().port();
            let backend_task = tokio::spawn(async move {
                let (mut control, _) = backend.accept().await.unwrap();
                let mut greeting = [0; 3];
                control.read_exact(&mut greeting).await.unwrap();
                assert_eq!(greeting, [5, 1, 2]);
                control.write_all(&[5, 2]).await.unwrap();
                let mut auth = [0; 13];
                control.read_exact(&mut auth).await.unwrap();
                assert_eq!(&auth, b"\x01\x04test\x06secret");
                control.write_all(&[1, 0]).await.unwrap();
                let mut request = [0; 10];
                control.read_exact(&mut request).await.unwrap();
                assert_eq!(request[1], command);
                if command == 1 {
                    control
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1])
                        .await
                        .unwrap();
                    let mut payload = [0; 4];
                    control.read_exact(&mut payload).await.unwrap();
                    assert_eq!(&payload, b"ping");
                    control.write_all(b"pong").await.unwrap();
                    control.shutdown().await.unwrap();
                } else {
                    let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
                    control
                        .write_all(&[5, 0, 0, 1, 127, 0, 0, 1])
                        .await
                        .unwrap();
                    control
                        .write_all(&socket.local_addr().unwrap().port().to_be_bytes())
                        .await
                        .unwrap();
                    let mut payload = [0; 64];
                    let (n, peer) = socket.recv_from(&mut payload).await.unwrap();
                    socket.send_to(&payload[..n], peer).await.unwrap();
                    assert!(control.read_u8().await.is_err());
                }
            });
            let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server_lane = lane.clone();
            let meter_task = tokio::spawn(async move {
                let (client, _) = listener.accept().await.unwrap();
                connection(
                    client,
                    &Spec {
                        port: addr.port(),
                        probe_port: None,
                        backend: backend_port,
                        password: "secret".into(),
                    },
                    "test",
                    server_lane,
                    MeterPath::Verified,
                )
                .await
            });
            let mut client = TcpStream::connect(addr).await.unwrap();
            login(&mut client).await;
            client
                .write_all(&[5, command, 0, 1, 1, 1, 1, 1, 0, 53])
                .await
                .unwrap();
            let mut reply = [0; 10];
            client.read_exact(&mut reply).await.unwrap();
            assert_eq!(
                (
                    lane.book.snapshot()["test"].total_upload,
                    lane.book.snapshot()["test"].total_download
                ),
                (0, 0)
            );
            if command == 1 {
                client.write_all(b"ping").await.unwrap();
                let mut output = [0; 4];
                client.read_exact(&mut output).await.unwrap();
                assert_eq!(&output, b"pong");
                client.shutdown().await.unwrap();
            } else {
                let socket = UdpSocket::bind(("127.0.0.1", 0)).await.unwrap();
                socket
                    .connect((
                        "127.0.0.1",
                        u16::from_be_bytes(reply[8..].try_into().unwrap()),
                    ))
                    .await
                    .unwrap();
                let packet = b"\x00\x00\x00\x01\x01\x01\x01\x01\x00\x35ping";
                socket.send(packet).await.unwrap();
                let mut output = [0; 64];
                let n = tokio::time::timeout(Duration::from_secs(2), socket.recv(&mut output))
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(&output[..n], packet);
            }
            drop(client);
            tokio::time::timeout(Duration::from_secs(2), meter_task)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            tokio::time::timeout(Duration::from_secs(2), backend_task)
                .await
                .unwrap()
                .unwrap();
            let traffic = lane.book.snapshot();
            assert_eq!(
                (traffic["test"].total_upload, traffic["test"].total_download),
                (4, 4)
            );
        }
    }
}
