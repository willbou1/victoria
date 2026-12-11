use std::{collections::HashMap, net::SocketAddr, rc::Rc};

use anyhow::{Context, Error, Result, anyhow, ensure};
use rand::{RngExt, rng};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream},
    net::UdpSocket,
    select,
    sync::mpsc,
};

type ConnectionId = u16;

enum PacketType {
    Data = 0,
    Fin = 1,
    State = 2,
    Reset = 3,
    Syn = 4,
}

impl TryFrom<u8> for PacketType {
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

enum HeaderExtension {
    SelectiveAcknowledge { bitmask: Vec<u8> },
}

struct Packet {
    of_type: PacketType,
    connection_id: ConnectionId,
    timestamp: u32,
    timestamp_difference: u32,
    window_size: u32,
    sequence_number: u16,
    acknowledge_number: u16,
    extensions: Vec<HeaderExtension>,
    data: Option<Vec<u8>>,
}

impl Packet {
    const VERSION: u8 = 1;
}

impl TryFrom<&[u8]> for Packet {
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
                        extensions.push(HeaderExtension::SelectiveAcknowledge {
                            bitmask: extension_bytes.to_vec(),
                        })
                    }
                    _ => (),
                }
                extension_type = linked_list_bytes[0];
                start += 2 + extension_len;
            }

            let of_type = PacketType::try_from(common_bytes[0] & 0x0F)?;
            Ok(Self {
                data: matches!(of_type, PacketType::Data).then_some(bytes[start..].to_vec()),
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

impl From<Packet> for Vec<u8> {
    fn from(header: Packet) -> Self {
        use HeaderExtension::*;
        let mut bytes = Vec::new();
        bytes.push(header.of_type as u8 | Header::VERSION << 4);
        bytes.push(
            header
                .extensions
                .get(0)
                .map(|x| match x {
                    SelectiveAcknowledge { .. } => 1,
                })
                .unwrap_or(0),
        );
        bytes.extend(header.connection_id.to_be_bytes());
        bytes.extend(header.timestamp.to_be_bytes());
        bytes.extend(header.timestamp_difference.to_be_bytes());
        bytes.extend(header.window_size.to_be_bytes());
        bytes.extend(header.sequence_number.to_be_bytes());
        bytes.extend(header.acknowledge_number.to_be_bytes());
        for (current, next) in header
            .extensions
            .iter()
            .enumerate()
            .map(|(i, x)| (x, header.extensions.get(i + 1)))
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
        bytes
    }
}

enum UtpState {
    SynSent,
    SynReceived,
    Connected,
}

struct UtpConnection {
    addr: SocketAddr,

    state: UtpState,
    sequence_number: u16,
    acknowledge_number: u16,
    id_recv: ConnectionId,
    id_send: ConnectionId,

    stream: DuplexStream,
    rx: mpsc::Receiver<Packet>,
    tx: mpsc::Sender<(SocketAddr, Packet)>,

    buffer: Vec<u8>,
}

impl UtpConnection {
    pub fn new(
        addr: SocketAddr,
        tx: mpsc::Sender<(SocketAddr, Packet)>,
        rx: mpsc::Receiver<Packet>,
        stream: DuplexStream,
    ) -> Self {
        let id_recv = rng().random();

        Self {
            tx,
            rx,
            addr,
            stream,
            state: UtpState::SynSent,
            sequence_number: 1,
            acknowledge_number: 1,
            id_recv,
            id_send: id_recv + 1,
            buffer: Vec::new(),
        }
    }

    pub async fn run(mut self) -> Result<()> {
        loop {
            select! {
                bytes = self.stream.read(&mut self.buffer) => {

                }

                incoming = self.rx.recv() => {

                }
            }
        }
    }
}

pub struct Utp {
    rx: mpsc::Receiver<(SocketAddr, Packet)>,
}

impl Utp {
    pub async fn bind(addr: &SocketAddr) -> Result<Self> {
        let mut socket = UdpSocket::bind(addr).await?;
        let mut connections = Vec::<UtpConnection>::new();
        let (tx, rx) = mpsc::channel(100);
        let mut buffer = vec![0; 1024 * 16 * 2];
        tokio::task::Builder::new()
            .name("uTP layer")
            .spawn(async move {
                loop {
                    select! {
                        result = socket.recv_from(&mut buffer) => if let Ok((count, addr)) = result  {
                            let packet = Packet::try_from(&buffer[..count])?;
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
        Ok(Self { rx })
    }

    pub async fn accept() -> Result<(DuplexStream, SocketAddr)> {}

    pub async fn connect(addr: &SocketAddr) -> Result<DuplexStream> {}
}
