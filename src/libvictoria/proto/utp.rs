use std::{collections::HashMap, net::SocketAddr, rc::Rc, time::{Duration, SystemTime, UNIX_EPOCH}};

use anyhow::{Context, Error, Result, anyhow, ensure};
use rand::{RngExt, rng};
use tracing::warn;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream},
    net::UdpSocket,
    select,
    sync::{mpsc, oneshot},
};
use tokio_util::sync::CancellationToken;

type ConnectionId = u16;

#[derive(Debug)]
enum UtpPacketType {
    Data = 0,
    Fin = 1,
    State = 2,
    Reset = 3,
    Syn = 4,
}

impl TryFrom<u8> for UtpPacketType {
    type Error = Error;

    fn try_from(value: u8) -> Result<Self> {
        match value {
            0 => Ok(Self::Data),
            1 => Ok(Self::Fin),
            2 => Ok(Self::State),
            3 => Ok(Self::Reset),
            4 => Ok(Self::Syn),
            _ => Err(anyhow!("unknown uTP packet type: {value}")),
        }
    }
}

#[derive(Debug)]
enum UtpHeaderExtension {
    SelectiveAcknowledge { bitmask: Vec<u8> },
}

#[derive(Debug)]
struct UtpPacket {
    of_type: UtpPacketType,
    connection_id: ConnectionId,
    timestamp: u32,
    timestamp_difference: u32,
    window_size: u32,
    sequence_number: u16,
    acknowledge_number: u16,
    extensions: Vec<UtpHeaderExtension>,
    data: Option<Vec<u8>>,
}

impl UtpPacket {
    const VERSION: u8 = 1;
}

impl TryFrom<&[u8]> for UtpPacket {
    type Error = Error;

    fn try_from(bytes: &[u8]) -> Result<Self> {
        || -> Result<_> {
            let common_bytes = bytes.get(..20).context("Header is smaller than 20 bytes")?;
            let version = common_bytes[0] >> 4;
            ensure!(
                version == Self::VERSION,
                "Unsupported uTP version {version}"
            );

            let mut extensions = Vec::new();
            let mut extension_type = common_bytes[1];
            let mut start = 20;
            while extension_type != 0 {
                let linked_list_bytes = bytes
                    .get(start..start + 2)
                    .context("Incomplete header extension linked list")?;
                let extension_len = linked_list_bytes[1] as usize;
                let extension_bytes = bytes
                    .get(start + 2..start + 2 + extension_len)
                    .with_context(|| format!("Not enough bytes for extension {extension_type}"))?;
                match extension_type {
                    1 => {
                        ensure!(
                            extension_bytes.len() % 4 == 0,
                            "The length of a celectiove acknowledge needs to be divisible by 4"
                        );
                        extensions.push(UtpHeaderExtension::SelectiveAcknowledge {
                            bitmask: extension_bytes.to_vec(),
                        })
                    }
                    _ => (),
                }
                extension_type = linked_list_bytes[0];
                start += 2 + extension_len;
            }

            let of_type = UtpPacketType::try_from(common_bytes[0] & 0x0F)?;
            Ok(Self {
                data: matches!(of_type, UtpPacketType::Data).then_some(bytes[start..].to_vec()),
                of_type,
                connection_id: u16::from_be_bytes(common_bytes[2..4].try_into()?),
                timestamp: u32::from_be_bytes(common_bytes[4..8].try_into()?),
                timestamp_difference: u32::from_be_bytes(common_bytes[8..12].try_into()?),
                window_size: u32::from_be_bytes(common_bytes[12..16].try_into()?),
                sequence_number: u16::from_be_bytes(common_bytes[16..18].try_into()?),
                acknowledge_number: u16::from_be_bytes(common_bytes[18..20].try_into()?),
                extensions,
            })
        }()
        .context("while parsing uTP header")
    }
}

impl From<UtpPacket> for Vec<u8> {
    fn from(packet: UtpPacket) -> Self {
        use UtpHeaderExtension::*;
        let mut bytes = Vec::new();
        bytes.push(packet.of_type as u8 | Header::VERSION << 4);
        bytes.push(
            packet
                .extensions
                .get(0)
                .map(|x| match x {
                    SelectiveAcknowledge { .. } => 1,
                })
                .unwrap_or(0),
        );
        bytes.extend(packet.connection_id.to_be_bytes());
        bytes.extend(packet.timestamp.to_be_bytes());
        bytes.extend(packet.timestamp_difference.to_be_bytes());
        bytes.extend(packet.window_size.to_be_bytes());
        bytes.extend(packet.sequence_number.to_be_bytes());
        bytes.extend(packet.acknowledge_number.to_be_bytes());
        for (current, next) in packet
            .extensions
            .iter()
            .enumerate()
            .map(|(i, x)| (x, packet.extensions.get(i + 1)))
        {
            bytes.push(
                next.map(|x| match x {
                    SelectiveAcknowledge { .. } => 1,
                })
                .unwrap_or(0),
            );
            match current {
                SelectiveAcknowledge { bitmask } => {
                    bytes.push(bitmask.len() as u8);
                    bytes.extend(bitmask);
                }
            }
        }
        if let Some(data) = packet.data {
            bytes.extend(data);
        }
        bytes
    }
}

enum UtpConnectionState {
    SynSent,
    SynReceived,
    Connected,
}

struct UtpConnection {
    addr: SocketAddr,

    state: UtpConnectionState,
    sequence_number: u16,
    acknowledge_number: u16,
    id_receive: ConnectionId,
    id_send: ConnectionId,

    rx: mpsc::Receiver<UtpPacket>,
    tx: mpsc::Sender<(SocketAddr, UtpPacket)>,
    stream: Option<DuplexStream>,
    connected: oneshot::Sender<DuplexStream>,

    last_received: Option<u32>,
    buffer: Vec<u8>,
}

impl UtpConnection {
    pub fn new(
        addr: SocketAddr,
        tx: mpsc::Sender<(SocketAddr, UtpPacket)>,
        rx: mpsc::Receiver<UtpPacket>,
        connected: oneshot::Sender<DuplexStream>,
    ) -> Self {
        let id_receive = rng().random();

        Self {
            tx,
            rx,
            addr,
            stream: None,
            connected,
            state: UtpConnectionState::SynReceived,
            sequence_number: 1,
            acknowledge_number: 1,
            id_receive,
            id_send: id_receive.saturating_add(1),

            last_received: None,
            buffer: Vec::new(),
        }
    }

    pub async fn run(mut self) -> Result<()> {
        if let Ok(init_packet) = self.rx.try_recv() {
            if matches!(init_packet.of_type, UtpPacketType::Syn) {
                // incoming
                self.id_receive = init_packet.connection_id.saturating_add(1);
                self.id_send = init_packet.connection_id;
                self.sequence_number = rng().random();
                self.acknowledge_number = init_packet.sequence_number;
                self.state = UtpConnectionState::SynReceived;

                self.send(UtpPacketType::State, None, vec![]).await?;
            } else {
                // terminate
            }
        } else {
            // outgoing
            self.send(UtpPacketType::Syn, None, vec![]).await?;
            self.state = UtpConnectionState::SynSent;
        }

        let mut tick_interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            select! {
                _ = tick_interval.tick() => {
                    self.tick().await?;
                },

                bytes = self.stream.read(&mut self.buffer) => {
                    self.handle_data(bytes?);
                },

                incoming = self.rx.recv() => match incoming {
                    Some(incoming) => {
                        if let Err(_) = self.receive(incoming).await {
                            break;
                        }
                    }
                    None => break,
                },
            }
        }
        Ok(())
    }

    async fn send(
        &mut self,
        of_type: UtpPacketType,
        data: Option<Vec<u8>>,
        extensions: Vec<UtpHeaderExtension>,
    ) -> Result<()> {
        let timestamp = SystemTime::now().duration_since(UNIX_EPOCH)?.subsec_micros();
        let timestamp_difference = self.last_received.map(|lr| timestamp - lr).unwrap_or(0);

        self.tx.send((self.addr, UtpPacket {
            connection_id: if matches!(of_type, UtpPacketType::Syn) {self.id_receive} else {self.id_send},
            acknowledge_number: self.acknowledge_number,
            sequence_number: self.sequence_number,
            of_type,
            data,
            timestamp,
            timestamp_difference,
            extensions,
            window_size: 0,
        })).await?;
        self.sequence_number += 1;
        Ok(())
    }

    async fn receive(&mut self, packet: UtpPacket) -> Result<()> {
        warn!("Got packet {packet:?}");
        use UtpConnectionState::*;
        self.last_received = Some(packet.timestamp);
        ensure!(
            packet.acknowledge_number == self.sequence_number,
            "Unexpected acknowledge number number, expected {} got {}",
            self.sequence_number, packet.sequence_number,
        );
        ensure!(
            packet.connection_id == self.id_receive,
            "Unexpected connection id, expected {} got {}",
            self.id_receive, packet.connection_id,
        );
        match self.state {
            SynSent => {
                if matches!(packet.of_type, UtpPacketType::State) {
                    self.state = Connected;
                } else {
                    return Err(anyhow!("Received {packet:?} while waiting for state"));
                }
            }
            SynReceived | Connected => {
                match packet.of_type {
                    UtpPacketType::Reset => {
                        warn!("Got reset"); 
                    }
                    UtpPacketType::Fin => {
                        warn!("Got fin"); 
                    }
                    UtpPacketType::Data => {
                        warn!("Got data"); 
                    }
                    _ => {
                        return Err(anyhow!("Received {packet:?} while connected"));
                    }
                } 
            }
        }
        Ok(())
    }

    async fn tick(&mut self) -> Result<()> {
        Ok(())
    }

    fn handle_data(&mut self, count: usize) {
        warn!("Got data to send {count}");
    }
}

enum ConnectionCompletion {
    Outgoing(oneshot::Sender<Result<DuplexStream>>),
    Incoming(mpsc::Sender<(DuplexStream, SocketAddr)>),
}

#[derive(Hash, Eq)]
struct ConnectionKey {
    addr: SocketAddr,
    id_receive: ConnectionId,
}

pub struct Utp {
    accept_rx: mpsc::Receiver<(DuplexStream, SocketAddr)>,
    connect_tx: mpsc::Sender<(SocketAddr, oneshot::Sender<Result<DuplexStream>>)>,
}

impl Utp {
    pub async fn bind(addr: &SocketAddr) -> Result<Self> {
        let mut socket = UdpSocket::bind(addr).await?;
        let (tx, rx) = mpsc::channel(100);
        let (accept_tx, accept_rx) = mpsc::channel(100);
        let (connect_tx, connect_rx) = mpsc::channel(100);
        let mut connection = HashMap::<ConnectionKey, ConnectionHandle>::new();
        let mut buffer = vec![0; 1024 * 16 * 2];
        tokio::task::Builder::new()
            .name("uTP layer")
            .spawn(async move {
                loop {
                    select! {
                        result = connect_rx.recv() => match result {
                            Some((addr, oneshot)) => {
                                let (stream_tx, stream_rx) = duplex(100);
                                let (connection_tx, connection_rx) = mpsc::channel(100);
                                let 
                            }
                            None => break,
                        },

                        result = socket.recv_from(&mut buffer) => if let Ok((count, addr)) = result  {
                            let packet = UtpPacket::try_from(&buffer[..count])?;
                        },

                        result = rx.recv() => match result {
                            Some((addr, incoming)) => {
                                socket.send_to(incoming, addr).await?;
                            }
                            None => break,
                        },
                    }
                }
                Ok(())
            })?;
        Ok(Self { connect_tx, accept_rx })
    }

    pub async fn accept(&mut self) -> (DuplexStream, SocketAddr) {
        self.accept_rx.recv().await.expect("accept channel should be open")
    }

    pub async fn connect(&self, addr: SocketAddr) -> Result<DuplexStream> {
        let (tx, rx) = oneshot::channel();
        self.connect_tx.send((addr, tx)).await?;
        rx.await?
    }
}
