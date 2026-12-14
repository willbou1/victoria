mod routing_table;

use anyhow::Result;
use bencodedit::{BencodeError, BencodeErrorKind};
use rand::{RngExt, rng};
use sha1::Digest;
use std::{
    collections::{HashMap, HashSet},
    net::{SocketAddr, SocketAddrV4, SocketAddrV6},
    time::Duration,
};
use tokio::{
    fs,
    io::{AsyncReadExt, AsyncWriteExt},
    select,
    sync::{mpsc, watch},
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument, debug, info_span, warn};

use super::{
    dht::routing_table::*,
    proto::dht::*,
    torrent::{
        Event,
        control::{Config, DHTInfo},
    },
    types::*,
};

#[derive(Debug)]
struct InfoHashEntry {
    visited_ids: HashSet<(NodeId, bool)>,
    peers: HashSet<SocketAddr>,
    tx: Option<mpsc::Sender<Event>>,
}

impl Default for InfoHashEntry {
    fn default() -> Self {
        Self {
            visited_ids: HashSet::new(),
            peers: HashSet::new(),
            tx: None,
        }
    }
}

impl InfoHashEntry {
    pub fn new(tx: mpsc::Sender<Event>) -> Self {
        Self {
            visited_ids: HashSet::new(),
            peers: HashSet::new(),
            tx: Some(tx),
        }
    }
}

pub enum DHTEvent {
    FoundNode(HashSet<SocketAddr>),
    InfoHashRequest(Hash, mpsc::Sender<Event>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Secret([u8; 20]);
impl Secret {
    fn random() -> Self {
        Self(rng().random())
    }

    fn token(&self, addr: &SocketAddr) -> Self {
        match addr {
            SocketAddr::V4(v4) => {
                let mut buff = [0; 26];
                buff[..20].copy_from_slice(&self.0);
                buff[20..].copy_from_slice(&v4.to_compact());
                Self(sha1::Sha1::digest(buff).into())
            }
            SocketAddr::V6(v6) => {
                let mut buff = [0; 38];
                buff[..20].copy_from_slice(&self.0);
                buff[20..].copy_from_slice(&v6.to_compact());
                Self(sha1::Sha1::digest(buff).into())
            }
        }
    }

    fn into_vec(self) -> Vec<u8> {
        Vec::from(self.0)
    }
}

pub struct DHTManager {
    id: NodeId,
    dht: DHT,
    routing_table_4: RoutingTable<SocketAddrV4>,
    routing_table_6: RoutingTable<SocketAddrV6>,
    rx: mpsc::Receiver<DHTEvent>,
    pub tx: mpsc::Sender<DHTEvent>,
    pub info_rx: watch::Receiver<DHTInfo>,
    config_rx: watch::Receiver<Config>,
    cancel: CancellationToken,
    info_tx: watch::Sender<DHTInfo>,

    info_hashes: HashMap<Hash, InfoHashEntry>,
    discovered_ids: HashMap<NodeId, HashSet<NodeId>>,
    current_secret: Secret,
    previous_secret: Option<Secret>,
}

impl DHTManager {
    const MAINTENANCE_INTERVAL: Duration = Duration::from_secs(1);
    const SECRET_INTERVAL: Duration = Duration::from_mins(5);
    const AUTOSAVE_INTERVAL: Duration = Duration::from_mins(1);

    pub async fn new(
        cancel: CancellationToken,
        config_rx: watch::Receiver<Config>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel(100);
        let node_id = config_rx.borrow().node_id;
        let dht_port = config_rx.borrow().dht_port;
        let (mut routing_table_4, mut routing_table_6) = Self::load(node_id, &config_rx).await?;
        let (info_tx, info_rx) = watch::channel(DHTInfo::default());
        routing_table_4.set_notifier({
            let tx = info_tx.clone();
            move |f| tx.send_modify(|i| f(&mut i.buckets_4))
        });
        routing_table_6.set_notifier({
            let tx = info_tx.clone();
            move |f| tx.send_modify(|i| f(&mut i.buckets_6))
        });
        Ok(Self {
            dht: DHT::bind(node_id, dht_port).await?,
            routing_table_4,
            routing_table_6,
            id: node_id,
            tx,
            rx,
            cancel,
            info_tx,
            info_rx,
            config_rx,

            info_hashes: HashMap::new(),
            discovered_ids: HashMap::new(),
            current_secret: Secret::random(),
            previous_secret: None,
        })
    }

    pub async fn run(mut self) -> Result<()> {
        let span = info_span!("DHT");
        let _enter = span.enter();
        async {
            let bootstrap_nodes = self.config_rx.borrow().bootstrap_nodes.clone();
            let addrs: HashSet<_> = futures::future::join_all(
                bootstrap_nodes
                    .into_iter()
                    .map(|e| async move {
                        e.resolve_all().await
                    }),
            )
            .await
            .into_iter()
            .filter_map(|a| a.ok())
            .flatten()
            .collect();
            let _ = self.tx.send(DHTEvent::FoundNode(addrs)).await;

            let mut secret_interval = tokio::time::interval(Self::SECRET_INTERVAL);
            let mut maintenance_interval = tokio::time::interval(Self::MAINTENANCE_INTERVAL);
            let mut tick_interval = tokio::time::interval(Duration::from_secs(1));
            let mut autosave_interval = tokio::time::interval(Self::AUTOSAVE_INTERVAL);
            maintenance_interval.tick().await;
            loop {
                select! {
                    _ = maintenance_interval.tick() => {
                        self.maintain().await?;
                    },
                    _ = autosave_interval.tick() => {
                        self.save().await?;
                    },
                    _ = secret_interval.tick() => {
                        self.previous_secret = Some(self.current_secret);
                        self.current_secret = Secret::random();
                    },
                    _ = tick_interval.tick() => {
                        self.tick().await;
                    },
                    _ = self.cancel.cancelled() => {
                        self.save().await?;
                        break;
                    },
                    message = self.dht.receive() => match message {
                        Ok((addr, message, query_record)) => self.handle_message(addr, message, query_record).await?,
                        Err(e) => {
                            if let Some(e) = e.downcast_ref::<BencodeError>()
                                && matches!(e.kind, BencodeErrorKind::InvalidValue { .. })
                            {
                                continue;
                            }
                            warn!("Failed to receive/decode DHT message: {e:#}");
                        }
                    },
                    event = self.rx.recv() => match event {
                        Some(event) => self.handle_event(event).await?,
                        None => break,
                    }
                };
            }
            Ok(())
        }.instrument(span.clone()).await
    }

    async fn tick(&mut self) {
        for (_, record) in self.dht.get_timeouts() {
            if let Some(to_id) = record.to_id {
                match record.addr {
                    SocketAddr::V4(v4) => {
                        self.routing_table_4.fail_addr(&to_id, v4);
                        if matches!(record.query, Query::Ping) {
                            warn!("Ping failed for {} {}", to_id, record.addr);
                            if let Some(pr) = self.routing_table_4.ping_failed(&to_id, v4) {
                                let _ = self
                                    .dht
                                    .query(Some(pr.id), SocketAddr::V4(pr.addr), Query::Ping)
                                    .await;
                            }
                        }
                    }
                    SocketAddr::V6(v6) => {
                        self.routing_table_6.fail_addr(&to_id, v6);
                        if matches!(record.query, Query::Ping) {
                            warn!("Ping failed for {} {}", to_id, record.addr);
                            if let Some(pr) = self.routing_table_6.ping_failed(&to_id, v6) {
                                let _ = self
                                    .dht
                                    .query(Some(pr.id), SocketAddr::V6(pr.addr), Query::Ping)
                                    .await;
                            }
                        }
                    }
                }
            }
        }
    }

    async fn save(&self) -> Result<()> {
        let path = self.config_rx.borrow().data_path.join("dht");
        fs::create_dir_all(&path.parent().unwrap()).await?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .await?;
        let mut bytes = Vec::from(&self.routing_table_4);
        file.write_u16_le(bytes.len() as u16).await?;
        file.write_all(&bytes).await?;
        bytes = Vec::from(&self.routing_table_6);
        file.write_u16_le(bytes.len() as u16).await?;
        file.write_all(&bytes).await?;
        Ok(())
    }

    async fn load(
        id: NodeId,
        config_rx: &watch::Receiver<Config>,
    ) -> Result<(RoutingTable<SocketAddrV4>, RoutingTable<SocketAddrV6>)> {
        let path = config_rx.borrow().data_path.join("dht");
        if !fs::try_exists(&path).await? {
            return Ok((RoutingTable::new(id), RoutingTable::new(id)));
        }

        let mut file = fs::File::open(&path).await?;
        let read_table = async |file: &mut fs::File| -> Result<Vec<u8>> {
            let len = file.read_u16_le().await? as usize;
            let mut bytes = vec![0; len];
            file.read_exact(&mut bytes).await?;
            Ok(bytes)
        };

        let bytes = read_table(&mut file).await?;
        let mut routing_table_4 = RoutingTable::<SocketAddrV4>::try_from(&bytes[..])?;
        if routing_table_4.id != id {
            routing_table_4 = RoutingTable::new(id);
        }

        let bytes = read_table(&mut file).await?;
        let mut routing_table_6 = RoutingTable::<SocketAddrV6>::try_from(&bytes[..])?;
        if routing_table_6.id != id {
            routing_table_6 = RoutingTable::new(id);
        }

        Ok((routing_table_4, routing_table_6))
    }

    async fn maintain(&mut self) -> Result<()> {
        for inactive in self.routing_table_4.get_maintainable(10) {
            let target = self.id.random_with_prefix_length(inactive);
            debug!("Performing maintenance for {target} of {}", self.id);
            self.discovered_ids.remove(&target);
            for (id, addr) in self.routing_table_4.get_closest_nodes(&target, 8) {
                let _ = self
                    .dht
                    .query(
                        Some(id),
                        SocketAddr::V4(addr),
                        Query::FindNode {
                            target,
                            want_nodes: WantNodes::new(true, true),
                        },
                    )
                    .await;
            }
        }
        for inactive in self.routing_table_6.get_maintainable(10) {
            let target = self.id.random_with_prefix_length(inactive);
            debug!("Performing maintenance for {target} of {}", self.id);
            self.discovered_ids.remove(&target);
            for (id, addr) in self.routing_table_6.get_closest_nodes(&target, 8) {
                let _ = self
                    .dht
                    .query(
                        Some(id),
                        SocketAddr::V6(addr),
                        Query::FindNode {
                            target,
                            want_nodes: WantNodes::new(true, true),
                        },
                    )
                    .await;
            }
        }
        Ok(())
    }

    fn closest_nodes(
        &self,
        target: &impl AsRef<[u8; 20]>,
        want_nodes: WantNodes,
        v6: bool,
    ) -> Vec<NodeInfo> {
        let mut nodes = Vec::new();
        if want_nodes.nodes4 || (!want_nodes.nodes4 && !want_nodes.nodes6 && !v6) {
            nodes.extend(
                self.routing_table_4
                    .get_closest_nodes(target, 8)
                    .into_iter()
                    .map(|(id, addr)| (id, SocketAddr::V4(addr))),
            );
        }
        if want_nodes.nodes6 || (!want_nodes.nodes4 && !want_nodes.nodes6 && v6) {
            nodes.extend(
                self.routing_table_6
                    .get_closest_nodes(target, 8)
                    .into_iter()
                    .map(|(id, addr)| (id, SocketAddr::V6(addr))),
            );
        }
        nodes
            .into_iter()
            .map(|(id, addr)| NodeInfo::new(id, addr))
            .collect()
    }

    async fn handle_message(
        &mut self,
        mut addr: SocketAddr,
        message: Message,
        query_record: Option<QueryRecord>,
    ) -> Result<()> {
        match message.type_of {
            MessageType::Query { id, query } => {
                self.add_addr(id, addr).await;
                match query {
                    Query::Ping => {
                        let _ = self
                            .dht
                            .respond(&addr, message.transaction_id, Response::PING)
                            .await;
                    }
                    Query::FindNode { target, want_nodes } => {
                        let nodes = self.closest_nodes(&target, want_nodes, addr.is_ipv6());
                        let _ = self
                            .dht
                            .respond(&addr, message.transaction_id, Response::find_nodes(nodes))
                            .await;
                    }
                    Query::GetPeers {
                        info_hash,
                        want_nodes,
                    } => {
                        let token = self.current_secret.token(&addr);
                        if let Some(knowledge) = self.info_hashes.get(&info_hash) {
                            let _ = self
                                .dht
                                .respond(
                                    &addr,
                                    message.transaction_id,
                                    Response::get_peers_values(
                                        token.into_vec(),
                                        knowledge.peers.clone(),
                                    ),
                                )
                                .await;
                        } else {
                            let nodes = self.closest_nodes(&info_hash, want_nodes, addr.is_ipv6());
                            let _ = self
                                .dht
                                .respond(
                                    &addr,
                                    message.transaction_id,
                                    Response::get_peers_nodes(token.into_vec(), nodes),
                                )
                                .await;
                        }
                    }
                    Query::AnnouncePeer {
                        implied_port,
                        info_hash,
                        port,
                        token,
                    } => {
                        if token
                            .try_into()
                            .map(|token| {
                                let token = Secret(token);
                                token != self.current_secret.token(&addr)
                                    && self
                                        .previous_secret
                                        .map(|p| p.token(&addr) != token)
                                        .unwrap_or(true)
                            })
                            .unwrap_or(true)
                        {
                            let _ = self
                                .dht
                                .error(
                                    &addr,
                                    message.transaction_id,
                                    ErrorCode::Generic,
                                    String::from("Invalid token"),
                                )
                                .await;
                            return Ok(());
                        }
                        let entry = self.info_hashes.entry(info_hash).or_default();
                        if !implied_port {
                            addr.set_port(port);
                        }
                        entry.peers.insert(addr);
                    }
                    _ => {
                        warn!("Got query {id} {addr}: {query:?}");
                    }
                }
            }
            MessageType::Response { response, id } => {
                let Some(query_record) = query_record else {
                    return Ok(());
                };

                let id_changed = query_record.to_id.is_some_and(|to_id| to_id != id);
                let expected_id = query_record.to_id.unwrap_or(id);

                match addr {
                    SocketAddr::V4(v4) => {
                        self.routing_table_4
                            .refresh_addr(&expected_id, v4, id_changed)
                    }
                    SocketAddr::V6(v6) => {
                        self.routing_table_6
                            .refresh_addr(&expected_id, v6, id_changed)
                    }
                }
                match query_record.query {
                    Query::Ping => {
                        warn!("Received ping from {} {}", id, addr);
                        if id_changed {
                            match addr {
                                SocketAddr::V4(v4) => {
                                    self.routing_table_4.fail_addr(&expected_id, v4);
                                    if let Some(pr) =
                                        self.routing_table_4.ping_failed(&expected_id, v4)
                                    {
                                        let _ = self
                                            .dht
                                            .query(
                                                Some(pr.id),
                                                SocketAddr::V4(pr.addr),
                                                Query::Ping,
                                            )
                                            .await;
                                    }
                                }
                                SocketAddr::V6(v6) => {
                                    self.routing_table_6.fail_addr(&expected_id, v6);
                                    if let Some(pr) =
                                        self.routing_table_6.ping_failed(&expected_id, v6)
                                    {
                                        let _ = self
                                            .dht
                                            .query(
                                                Some(pr.id),
                                                SocketAddr::V6(pr.addr),
                                                Query::Ping,
                                            )
                                            .await;
                                    }
                                }
                            }
                        } else {
                            match addr {
                                SocketAddr::V4(v4) => self.routing_table_4.ping_succeeded(&id, v4),
                                SocketAddr::V6(v6) => self.routing_table_6.ping_succeeded(&id, v6),
                            }
                        }
                    }
                    Query::FindNode { target, .. } => {
                        if let Some(nodes) = response.nodes {
                            self.find_nodes(id, addr, target, nodes, response.token)
                                .await?;
                        }
                    }
                    Query::GetPeers { info_hash, .. } => {
                        if let Some(nodes) = response.nodes {
                            self.get_peers(info_hash, id, addr, nodes).await?;
                        }
                        if let Some(addrs) = response.values {
                            debug!("BINGO! {addrs:?}");
                            if let Some(entry) = self.info_hashes.get_mut(&info_hash) {
                                entry.peers.extend(addrs.clone());
                                if let Some(tx) = &entry.tx {
                                    let _ = tx.send(Event::DHT(addrs)).await;
                                }
                            }
                        }
                    }
                    _ => (),
                }
            }
            _ => (),
        }
        Ok(())
    }

    async fn add_addr(&mut self, id: NodeId, addr: SocketAddr) {
        match addr {
            SocketAddr::V4(v4) => {
                if let Some(pr) = self.routing_table_4.add_addr(id, v4) {
                    warn!("Created V4 eviction for {} {}", pr.id, pr.addr);
                    let _ = self
                        .dht
                        .query(Some(pr.id), SocketAddr::V4(pr.addr), Query::Ping)
                        .await;
                }
            }
            SocketAddr::V6(v6) => {
                if let Some(pr) = self.routing_table_6.add_addr(id, v6) {
                    warn!("Created V6 eviction for {} {}", pr.id, pr.addr);
                    let _ = self
                        .dht
                        .query(Some(pr.id), SocketAddr::V6(pr.addr), Query::Ping)
                        .await;
                }
            }
        };
    }

    async fn find_nodes(
        &mut self,
        id: NodeId,
        addr: SocketAddr,
        target: NodeId,
        nodes: Vec<NodeInfo>,
        token: Option<Vec<u8>>,
    ) -> Result<()> {
        let kademlia = id.kademlia(&target);
        let prefix_length = kademlia.prefix_length();
        if prefix_length == 160 && target == self.id {
            return Ok(());
        }

        let mut closest = true;
        self.add_addr(id, addr.clone()).await;
        for info in nodes {
            if !self
                .discovered_ids
                .entry(target)
                .or_default()
                .contains(&info.id)
            {
                self.discovered_ids.entry(target).and_modify(|t| {
                    t.insert(info.id);
                });
                let other_kademlia = info.id.kademlia(&target);
                let other_prefix_length = other_kademlia.prefix_length();
                if other_prefix_length == 160 && target == self.id {
                    continue;
                }
                if other_kademlia < kademlia {
                    for addr in info.addrs {
                        let _ = self
                            .dht
                            .query(
                                Some(info.id),
                                addr,
                                Query::FindNode {
                                    target,
                                    want_nodes: WantNodes::new(true, true),
                                },
                            )
                            .await;
                    }
                    closest = false;
                }
            }
        }

        if let Some(token) = token
            && closest
        {
            let bit_torrent_port = self.config_rx.borrow().bit_torrent_port;
            self.dht
                .query(
                    Some(id),
                    addr,
                    Query::AnnouncePeer {
                        implied_port: false,
                        info_hash: Hash(target.into()),
                        port: bit_torrent_port,
                        token,
                    },
                )
                .await?;
        }
        Ok(())
    }

    async fn get_peers(
        &mut self,
        info_hash: Hash,
        id: NodeId,
        addr: SocketAddr,
        nodes: Vec<NodeInfo>,
    ) -> Result<()> {
        let v6 = addr.is_ipv6();
        self.add_addr(id, addr).await;

        let kademlia = id.kademlia(&info_hash);
        let prefix_length = kademlia.prefix_length();
        if prefix_length == 160 {
            return Ok(());
        }

        self.info_hashes
            .get_mut(&info_hash)
            .map(|l| l.visited_ids.insert((id, v6)));
        for info in nodes {
            if !self
                .info_hashes
                .get(&info_hash)
                .map(|l| l.visited_ids.contains(&(info.id, v6)))
                .unwrap_or(true)
            {
                self.info_hashes
                    .get_mut(&info_hash)
                    .map(|l| l.visited_ids.insert((info.id, v6)));
                let other_kademlia = info.id.kademlia(&info_hash);
                let other_prefix_length = other_kademlia.prefix_length();
                if other_prefix_length == 160 {
                    continue;
                }
                if other_kademlia < kademlia {
                    for addr in info.addrs {
                        let _ = self
                            .dht
                            .query(
                                Some(info.id),
                                addr,
                                Query::GetPeers {
                                    info_hash,
                                    want_nodes: WantNodes::new(true, true),
                                },
                            )
                            .await;
                    }
                }
            }
        }
        Ok(())
    }

    async fn handle_event(&mut self, event: DHTEvent) -> Result<()> {
        use DHTEvent::*;
        match event {
            FoundNode(addrs) => {
                debug!("Received DHT node {addrs:?}");
                for addr in addrs {
                    let _ = self
                        .dht
                        .query(
                            None,
                            addr,
                            Query::FindNode {
                                target: self.id,
                                want_nodes: WantNodes::new(true, true),
                            },
                        )
                        .await;
                }
            }
            InfoHashRequest(info_hash, tx) => {
                debug!("Received info hash request {info_hash}");
                self.info_hashes.insert(info_hash, InfoHashEntry::new(tx));
                for (id, addr) in self.routing_table_4.get_closest_nodes(&info_hash, 8) {
                    let _ = self
                        .dht
                        .query(
                            Some(id),
                            SocketAddr::V4(addr),
                            Query::GetPeers {
                                info_hash,
                                want_nodes: WantNodes::new(true, false),
                            },
                        )
                        .await;
                }
                for (id, addr) in self.routing_table_6.get_closest_nodes(&info_hash, 8) {
                    let _ = self
                        .dht
                        .query(
                            Some(id),
                            SocketAddr::V6(addr),
                            Query::GetPeers {
                                info_hash,
                                want_nodes: WantNodes::new(false, true),
                            },
                        )
                        .await;
                }
            }
        }
        Ok(())
    }
}
