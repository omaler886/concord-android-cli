//! One client socket keeps one exit per Smart group. The group ranks members per destination, but
//! peers that see a socket behind two addresses break STUN, calls and games. mihomo routes each
//! source once in its NAT table, so Smart never splits a socket there.

use std::sync::atomic::AtomicU64;

use concord_common::ConnRecord;
use concord_group::Outbounds;
use dashmap::mapref::entry::Entry;

use super::*;

const UNPROVEN: Duration = ASSOCIATE_TIMEOUT;
const WATCHED: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(super) struct AffinityKey {
    src: SocketAddr,
    conn: u64,
    scope: Box<[Arc<str>]>,
}

pub(super) struct Affinity {
    outbounds: Weak<Outbounds>,
    epoch: u64,
    since: Instant,
    record: Option<Weak<ConnRecord>>,
    others: Option<Vec<Weak<ConnRecord>>>,
    traffic: (u64, u64),
    unanswered: Option<Instant>,
    leaf: Weak<dyn Outbound>,
    direct: bool,
    chain: Box<[Arc<str>]>,
    provider_chain: Box<[Arc<str>]>,
    exit_group: Option<Arc<str>>,
}

impl Affinity {
    fn of(outbounds: &Arc<Outbounds>, epoch: u64, decision: &Decision) -> Self {
        Affinity {
            outbounds: Arc::downgrade(outbounds),
            epoch,
            since: Instant::now(),
            record: None,
            others: Some(Vec::new()),
            traffic: (0, 0),
            unanswered: None,
            leaf: Arc::downgrade(&decision.leaf),
            direct: decision.direct,
            chain: decision.chain.clone(),
            provider_chain: decision.provider_chain.clone(),
            exit_group: decision.exit_group.clone(),
        }
    }

    fn open(&self) -> Option<Arc<ConnRecord>> {
        self.record
            .as_ref()?
            .upgrade()
            .filter(|record| !record.is_closed())
    }

    /// An exit that never answered lets go, so a client that keeps its socket can still move.
    pub(super) fn holds(&self) -> bool {
        let pending = self.since.elapsed() < UNPROVEN;
        if self.record.is_none() {
            return pending;
        }
        self.open()
            .is_some_and(|record| pending || record.download.load(Ordering::Relaxed) > 0)
    }

    fn joined(&mut self, record: Weak<ConnRecord>) {
        self.others = self.others.take().filter(|others| others.len() < WATCHED);
        if let Some(others) = &mut self.others {
            others.push(record);
        }
    }

    pub(super) fn observe(&mut self) {
        let (mut up, mut down) = (0, 0);
        let mut count = |record: &ConnRecord| {
            let load = |bytes: &AtomicU64| bytes.load(Ordering::Relaxed);
            up += load(&record.upload);
            down += load(&record.download);
        };
        if let Some(record) = self.open() {
            count(&record);
        }
        if let Some(others) = &mut self.others {
            others.retain(|other| {
                let open = other.upgrade().filter(|record| !record.is_closed());
                open.inspect(|record| count(record)).is_some()
            });
        }
        let (sent, heard) = std::mem::replace(&mut self.traffic, (up, down));
        if down != heard {
            self.unanswered = None;
        } else if up > sent && self.unanswered.is_none() {
            self.unanswered = Some(Instant::now());
        }
    }

    /// The exit answered before, but its group gave up on it and this client gets no reply
    /// either. Either alone can be a passing fault, and a socket must not change its exit for one.
    fn lost(&self, outbounds: &Outbounds, next: &Decision) -> bool {
        self.others.is_some()
            && self
                .unanswered
                .is_some_and(|since| since.elapsed() >= UNPROVEN)
            && outbounds.smart_exit_down(&self.chain)
            && !outbounds.smart_exit_down(&next.chain)
    }

    fn leaf_for(&self, outbounds: &Arc<Outbounds>, epoch: u64) -> Option<Arc<dyn Outbound>> {
        (std::ptr::eq(self.outbounds.as_ptr(), Arc::as_ptr(outbounds))
            && self.epoch == epoch
            && self.holds())
        .then(|| self.leaf.upgrade())
        .flatten()
    }

    fn apply(&self, leaf: Arc<dyn Outbound>, decision: &mut Decision) {
        decision.leaf = leaf;
        decision.direct = self.direct;
        decision.carried = Default::default();
        decision.chain = self.chain.clone();
        decision.provider_chain = self.provider_chain.clone();
        decision.exit_group = self.exit_group.clone();
    }
}

impl UdpNat {
    fn affinity_key(
        outbounds: &Outbounds,
        id: &FlowId,
        decision: &Decision,
    ) -> Option<AffinityKey> {
        if !decision.smart || decision.claim.is_some() {
            return None;
        }
        Some(AffinityKey {
            src: id.src,
            conn: id.conn,
            scope: outbounds.smart_scope(&decision.chain)?.into(),
        })
    }

    pub(super) fn keep_exit(
        &self,
        outbounds: &Arc<Outbounds>,
        id: &FlowId,
        decision: &mut Decision,
        meta: &concord_common::FlowMeta,
    ) {
        let Some(key) = Self::affinity_key(outbounds, id, decision) else {
            return;
        };
        let epoch = outbounds.network_epoch();
        match self.affinity.entry(key) {
            Entry::Occupied(mut entry) => {
                let held = entry.get();
                if let Some(leaf) = held.leaf_for(outbounds, epoch)
                    && outbounds.smart_exit_current(&held.chain, &leaf, meta)
                    && !held.lost(outbounds, decision)
                {
                    held.apply(leaf, decision);
                } else {
                    entry.insert(Affinity::of(outbounds, epoch, decision));
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(Affinity::of(outbounds, epoch, decision));
            }
        }
    }

    pub(super) fn exit_opened(
        &self,
        outbounds: &Arc<Outbounds>,
        id: &FlowId,
        decision: &Decision,
        session: &Session,
        epoch: u64,
    ) {
        if epoch != outbounds.network_epoch() {
            return;
        }
        let Some(key) = Self::affinity_key(outbounds, id, decision) else {
            return;
        };
        let mut own = Affinity::of(outbounds, epoch, decision);
        own.record = Some(Arc::downgrade(&session.registration.tracked().record));
        match self.affinity.entry(key) {
            Entry::Occupied(mut entry) => {
                let held = entry.get();
                if held.open().is_none() || held.leaf_for(outbounds, epoch).is_none() {
                    entry.insert(own);
                } else if held.chain == own.chain
                    && let Some(record) = own.record
                {
                    entry.get_mut().joined(record);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(own);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    impl Affinity {
        pub(in crate::udp) fn hold(
            &mut self,
            record: &Arc<ConnRecord>,
            others: &[&Arc<ConnRecord>],
        ) {
            self.record = Some(Arc::downgrade(record));
            for other in others {
                self.joined(Arc::downgrade(other));
            }
        }
    }
}
