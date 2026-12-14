use anyhow::{Error, Result, anyhow};
use rand::RngExt;
use std::{
    array,
    collections::{HashMap, HashSet},
    net::{SocketAddrV4, SocketAddrV6},
    time::{Duration, Instant},
};
use tracing::warn;

use crate::libvictoria::{
    torrent::control::{DHTBucketInfo, DHTNodeInfo},
    types::*,
};

#[derive(Debug)]
pub struct EndpointStatistics {
    last_received: Instant,
    num_failed_queries: usize,
}

impl Default for EndpointStatistics {
    fn default() -> Self {
        Self {
            last_received: Instant::now(),
            num_failed_queries: 0,
        }
    }
}

#[derive(Debug)]
pub struct Node<A> {
    pub id: NodeId,
    pub addrs: HashMap<A, EndpointStatistics>,
}

impl<A: std::hash::Hash + Eq + Copy> Node<A> {
    const MAX_FAILED_QUERIES: usize = 3;
    const STALE_INTERVAL: Duration = Duration::from_mins(15);

    pub fn new(id: NodeId, addr: A) -> Self {
        Self {
            id,
            addrs: HashMap::from([(addr, EndpointStatistics::default())]),
        }
    }

    pub fn suspiciousness(&self) -> Option<(Instant, usize)> {
        let Some(stats) = self.addrs.values().max_by_key(|s| s.last_received) else {
            return None;
        };
        if stats.last_received.elapsed() > Self::STALE_INTERVAL
            || stats.num_failed_queries > Self::MAX_FAILED_QUERIES
        {
            return Some((stats.last_received, stats.num_failed_queries));
        }
        None
    }

    pub fn add_addr(&mut self, addr: A) {
        self.addrs.entry(addr).or_default();
    }

    pub fn refresh_addr(&mut self, addr: A, id_changed: bool) -> bool {
        if id_changed {
            self.addrs.remove(&addr);
            return self.addrs.is_empty();
        } else {
            self.addrs
                .entry(addr)
                .and_modify(|e| e.last_received = Instant::now());
        }
        false
    }

    pub fn fail_addr(&mut self, addr: A) {
        self.addrs
            .entry(addr)
            .and_modify(|e| e.num_failed_queries += 1);
    }

    pub fn best_addr(&self) -> Option<A> {
        self.addrs
            .iter()
            .min_by(|a, b| {
                a.1.num_failed_queries
                    .cmp(&b.1.num_failed_queries)
                    .then(b.1.last_received.cmp(&a.1.last_received))
            })
            .map(|(addr, _)| *addr)
    }

    pub fn addr_but(&self, addrs: &HashSet<A>) -> Option<A> {
        self.addrs
            .keys()
            .find(|addr| !addrs.contains(*addr))
            .copied()
    }
}

#[derive(Debug)]
struct Eviction<A> {
    id: NodeId,
    pinged_addr: A,
    tried_addrs: HashSet<A>,
    candidate: Option<(NodeId, A)>,
}

impl<A> Eviction<A> {
    fn new(id: NodeId, pinged_addr: A, candidate: Option<(NodeId, A)>) -> Self {
        Self {
            id,
            tried_addrs: HashSet::new(),
            pinged_addr,
            candidate,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct PingRequest<A> {
    pub id: NodeId,
    pub addr: A,
}

#[derive(Debug)]
pub struct Bucket<A> {
    pub nodes: HashMap<NodeId, Node<A>>,
    pub last_changed: Instant,
    eviction: Option<Eviction<A>>,
}

impl<A: std::hash::Hash + Eq + Copy> Bucket<A> {
    const MAX_NUM_NODES_PER_BUCKET: usize = 8;
    const STALE_INTERVAL: Duration = Duration::from_mins(15);

    pub fn is_full(&self) -> bool {
        self.nodes.len() >= Self::MAX_NUM_NODES_PER_BUCKET
    }

    pub fn is_maintainable(&self) -> bool {
        !self.is_full()
            || (self.last_changed.elapsed() > Self::STALE_INTERVAL && self.eviction.is_none())
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn add_addr(&mut self, id: NodeId, addr: A) -> (bool, Option<PingRequest<A>>) {
        let mut exists = false;
        if let Some(node) = self.nodes.get_mut(&id) {
            node.add_addr(addr);
            exists = true;
        }
        if exists {
            self.refresh_addr(&id, addr, false);
            return (false, None);
        }

        if !self.is_full() {
            self.last_changed = Instant::now();
            self.nodes.insert(id, Node::new(id, addr));
            return (true, None);
        } else if let Some(evicted_id) = self.most_suspicious()
            && self.eviction.is_none()
        {
            let pinged_addr = *self
                .nodes
                .get(&evicted_id)
                .and_then(|n| n.addrs.keys().next())
                .unwrap();
            self.eviction = Some(Eviction::new(evicted_id, pinged_addr, Some((id, addr))));
            return (
                false,
                Some(PingRequest {
                    id: evicted_id,
                    addr: pinged_addr,
                }),
            );
        }
        (false, None)
    }

    pub fn refresh_addr(&mut self, node_id: &NodeId, addr: A, id_changed: bool) {
        let remove = if let Some(node) = self.nodes.get_mut(node_id) {
            node.refresh_addr(addr, id_changed)
        } else {
            false
        };

        if remove {
            self.nodes.remove(node_id);
        }
    }

    pub fn fail_addr(&mut self, node_id: &NodeId, addr: A) {
        if let Some(node) = self.nodes.get_mut(node_id) {
            node.fail_addr(addr);
        }
    }

    pub fn ping_succeeded(&mut self, node_id: &NodeId, addr: A) -> bool {
        if let Some(eviction) = &self.eviction
            && eviction.id == *node_id
            && eviction.pinged_addr == addr
        {
            self.eviction = None;
            return true;
        }
        false
    }

    pub fn ping_failed(&mut self, node_id: &NodeId, addr: A) -> (bool, Option<PingRequest<A>>) {
        if let Some(eviction) = &mut self.eviction
            && eviction.id == *node_id
            && eviction.pinged_addr == addr
        {
            eviction.tried_addrs.insert(eviction.pinged_addr);
            if let Some(next_addr) = self
                .nodes
                .get(&eviction.id)
                .and_then(|n| n.addr_but(&eviction.tried_addrs))
            {
                eviction.pinged_addr = next_addr;
                return (
                    false,
                    Some(PingRequest {
                        id: eviction.id,
                        addr: eviction.pinged_addr,
                    }),
                );
            } else {
                warn!("Eviction replaced node");
                self.nodes.remove(&eviction.id);
                if let Some((id, addr)) = eviction.candidate {
                    self.add_addr(id, addr);
                }
                self.eviction = None;
                return (true, None);
            }
        }
        (false, None)
    }

    fn most_suspicious(&self) -> Option<NodeId> {
        self.nodes
            .iter()
            .filter_map(|(id, n)| {
                n.suspiciousness().map(|(last_received, failures)| {
                    ((last_received, std::cmp::Reverse(failures)), *id)
                })
            })
            .min_by_key(|(key, _)| *key)
            .map(|(_, id)| id)
    }
}

impl<A> Default for Bucket<A> {
    fn default() -> Self {
        Self {
            nodes: HashMap::new(),
            last_changed: Instant::now(),
            eviction: None,
        }
    }
}

type Notifier = Box<dyn Fn(&mut dyn FnMut(&mut [DHTBucketInfo; 160])) + Send + Sync + 'static>;
pub struct RoutingTable<A> {
    pub id: NodeId,
    pub buckets: [Bucket<A>; 160],
    notifier: Option<Notifier>,
}

impl<A: std::fmt::Debug> std::fmt::Debug for RoutingTable<A> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RoutingTable")
            .field("id", &self.id)
            .field("buckets", &self.buckets)
            .finish()
    }
}

impl<A: std::hash::Hash + Eq + Copy> RoutingTable<A> {
    pub fn new(id: NodeId) -> Self {
        Self {
            id,
            buckets: array::from_fn(|_| Bucket::default()),
            notifier: None,
        }
    }

    pub fn set_notifier<F>(&mut self, notifier: F)
    where
        F: Fn(&mut dyn FnMut(&mut [DHTBucketInfo; 160])) + Send + Sync + 'static,
    {
        notifier(&mut |buckets| {
            buckets.iter_mut().enumerate().for_each(|(b, bucket)| {
                *bucket = DHTBucketInfo {
                    evicting: false,
                    last_changed: self.buckets[b].last_changed,
                    nodes: self.buckets[b]
                        .nodes
                        .iter()
                        .map(|_| DHTNodeInfo {})
                        .collect(),
                }
            });
        });
        self.notifier = Some(Box::new(notifier));
    }

    fn get_bucket_mut(&mut self, node_id: &NodeId) -> Option<&mut Bucket<A>> {
        let prefix_length = node_id.kademlia(&self.id).prefix_length();
        if prefix_length == 160 {
            return None;
        }
        Some(&mut self.buckets[prefix_length as usize])
    }

    pub fn add_addr(&mut self, id: NodeId, addr: A) -> Option<PingRequest<A>> {
        let prefix_length = id.kademlia(&self.id).prefix_length() as usize;
        if prefix_length == 160 {
            return None;
        }
        let (was_added, ping_request) = self.buckets[prefix_length].add_addr(id, addr);
        if let Some(notifier) = &self.notifier {
            notifier(&mut |buckets| {
                let bucket = &mut buckets[prefix_length];
                if was_added {
                    bucket.nodes.push(DHTNodeInfo {});
                    bucket.last_changed = Instant::now();
                }
                if ping_request.is_some() {
                    bucket.evicting = true;
                }
            });
        }
        ping_request
    }

    pub fn get_maintainable(&self, num: usize) -> Vec<u8> {
        let maintainable: Vec<_> = self
            .buckets
            .iter()
            .enumerate()
            .filter(|(_, b)| b.is_maintainable())
            .map(|(b, _)| b as u8)
            .collect();
        let mut scored: Vec<_> = maintainable
            .into_iter()
            .map(|m| {
                (
                    m,
                    (8 - self.buckets[m as usize].len()) + rand::rng().random_range(0..18),
                )
            })
            .collect();
        scored.sort_unstable_by_key(|&(_, score)| score);
        scored.into_iter().map(|(m, _)| m).rev().take(num).collect()
    }

    pub fn get_closest_nodes(&self, id: &impl AsRef<[u8; 20]>, num: usize) -> HashMap<NodeId, A> {
        let mut nodes: Vec<_> = self.buckets.iter().flat_map(|b| b.nodes.values()).collect();
        nodes.sort_unstable_by_key(|n| n.id.kademlia(id));
        nodes
            .iter()
            .filter_map(|n| n.best_addr().map(|a| (n.id, a)))
            .take(num)
            .collect()
    }

    pub fn get_closest_addrs(&self, id: &impl AsRef<[u8; 20]>, num: usize) -> HashSet<A> {
        self.get_closest_nodes(id, num).into_values().collect()
    }

    pub fn refresh_addr(&mut self, node_id: &NodeId, addr: A, id_changed: bool) {
        self.get_bucket_mut(node_id)
            .map(|b| b.refresh_addr(node_id, addr, id_changed));
    }

    pub fn fail_addr(&mut self, node_id: &NodeId, addr: A) {
        self.get_bucket_mut(node_id)
            .map(|b| b.fail_addr(node_id, addr));
    }

    pub fn ping_succeeded(&mut self, node_id: &NodeId, addr: A) {
        if self
            .get_bucket_mut(node_id)
            .map(|b| b.ping_succeeded(node_id, addr))
            .unwrap_or(false)
        {
            if let Some(notifier) = &self.notifier {
                let prefix_length = node_id.kademlia(&self.id).prefix_length() as usize;
                notifier(&mut |buckets| {
                    let bucket = &mut buckets[prefix_length];
                    bucket.evicting = false;
                });
            }
        }
    }

    pub fn ping_failed(&mut self, node_id: &NodeId, addr: A) -> Option<PingRequest<A>> {
        if let Some((was_evicted, ping_request)) = self
            .get_bucket_mut(node_id)
            .map(|b| b.ping_failed(node_id, addr))
        {
            if let Some(notifier) = &self.notifier {
                let prefix_length = node_id.kademlia(&self.id).prefix_length() as usize;
                notifier(&mut |buckets| {
                    let bucket = &mut buckets[prefix_length];
                    if was_evicted {
                        bucket.last_changed = Instant::now();
                    }
                    if ping_request.is_none() {
                        bucket.evicting = false;
                    }
                });
            }
            return ping_request;
        }
        None
    }
}

fn take<'a>(bytes: &mut &'a [u8], n: usize) -> Result<&'a [u8]> {
    let (taken, remaining) = bytes
        .split_at_checked(n)
        .ok_or_else(|| anyhow!("unexpected end of routing table data"))?;

    *bytes = remaining;
    Ok(taken)
}

macro_rules! impl_routing_table_into_bytes {
    ($addr_type:ty) => {
        impl From<&RoutingTable<$addr_type>> for Vec<u8> {
            fn from(table: &RoutingTable<$addr_type>) -> Self {
                let mut bytes = Vec::new();
                bytes.extend(table.id.as_ref());
                for bucket in &table.buckets {
                    bytes.extend(
                        bucket
                            .last_changed
                            .as_secs_since_epoch()
                            .unwrap()
                            .to_le_bytes(),
                    );
                    bytes.push(bucket.nodes.len() as u8);
                    for (id, node) in &bucket.nodes {
                        bytes.extend(id.as_ref());
                        bytes.push(node.addrs.len() as u8);
                        for (addr, stats) in &node.addrs {
                            bytes.extend(addr.to_compact());
                            bytes.push(stats.num_failed_queries as u8);
                            bytes.extend(
                                stats
                                    .last_received
                                    .as_secs_since_epoch()
                                    .unwrap()
                                    .to_le_bytes(),
                            );
                        }
                    }
                }
                bytes
            }
        }

        impl TryFrom<&[u8]> for RoutingTable<$addr_type> {
            type Error = Error;

            fn try_from(bytes: &[u8]) -> Result<Self> {
                let mut bytes = bytes;
                let id = NodeId::try_from(take(&mut bytes, 20)?)?;
                let mut buckets = Vec::new();
                while !bytes.is_empty() {
                    let secs_since_epoch = u64::from_le_bytes(take(&mut bytes, 8)?.try_into()?);
                    let num_nodes = take(&mut bytes, 1)?[0] as usize;
                    let mut nodes = HashMap::new();
                    for _ in 0..num_nodes {
                        let id = NodeId::try_from(take(&mut bytes, 20)?)?;
                        let num_addrs = take(&mut bytes, 1)?[0] as usize;
                        let mut addrs = HashMap::new();
                        for _ in 0..num_addrs {
                            let addr = <$addr_type>::from_compact(
                                take(&mut bytes, <$addr_type>::COMPACT_LEN)?.try_into()?,
                            );
                            let num_failed_queries = take(&mut bytes, 1)?[0];
                            let secs_since_epoch =
                                u64::from_le_bytes(take(&mut bytes, 8)?.try_into()?);
                            addrs.insert(
                                addr,
                                EndpointStatistics {
                                    num_failed_queries: num_failed_queries.into(),
                                    last_received: Instant::from_secs_since_epoch(
                                        secs_since_epoch,
                                    )?,
                                },
                            );
                        }
                        nodes.insert(id, Node { id, addrs });
                    }
                    buckets.push(Bucket {
                        nodes,
                        last_changed: Instant::from_secs_since_epoch(secs_since_epoch)?,
                        eviction: None,
                    });
                }
                Ok(Self {
                    id,
                    buckets: buckets
                        .try_into()
                        .map_err(|_| anyhow!("Invalid number of buckets"))?,
                    notifier: None,
                })
            }
        }
    };
}
impl_routing_table_into_bytes!(SocketAddrV4);
impl_routing_table_into_bytes!(SocketAddrV6);
