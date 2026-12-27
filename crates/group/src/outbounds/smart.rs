use std::io;
use std::sync::Arc;
use std::time::Duration;

use concord_common::{CoreError, FlowMeta, Network, OutboundKind, is_refused};
use concord_platform::is_local_exhaustion;

use super::{Chains, Outbounds, Passed, Resolved, Route, non_route};
use crate::group::{Group, Members, Pick, Touch};
use crate::node::Node;
use crate::smart::{FailKind, Owner, SmartFlow, Stamp, run};
use crate::strategy::destination_key;

/// A smart group on a chain, with the member of it the chain went through.
struct OnChain<'a> {
    chain: &'a [Arc<str>],
    position: usize,
    member: &'a Arc<str>,
    group: &'a Arc<Group>,
    owner: &'a Owner,
}

fn fail_kind(err: &io::Error) -> Option<FailKind> {
    match CoreError::find(err) {
        Some(CoreError::TargetRefused(_)) => return Some(FailKind::TargetRefused),
        Some(
            CoreError::UdpUnsupported(_)
            | CoreError::Loopback(_)
            | CoreError::DialerLoop(_)
            | CoreError::BarredNode(_)
            | CoreError::Rejected(_)
            | CoreError::FdPressure,
        ) => return None,
        _ => {}
    }
    if is_local_exhaustion(err) {
        return None;
    }
    if is_refused(err) {
        return Some(FailKind::Refused);
    }
    Some(match err.kind() {
        io::ErrorKind::TimedOut => FailKind::Timeout,
        _ => FailKind::Other,
    })
}

fn pinned(group: &Group, members: &Members) -> bool {
    group
        .shared()
        .selections
        .get(group.name())
        .is_some_and(|pin| members.find(&pin).is_some())
}

/// Indices are local to one group's provider snapshot. Exhaust inner
/// alternatives before changing the route through an enclosing Smart group.
pub struct SmartRetries {
    pub pinned: bool,
    levels: smallvec::SmallVec<[RetryLevel; 1]>,
}

struct RetryLevel {
    group: Arc<str>,
    members_id: u64,
    order: Vec<usize>,
}

impl SmartRetries {
    pub const TUNNEL_CALLS: usize = 10;
    pub fn tunnel_wait(iteration: usize, uniform: f64) -> Duration {
        let min = 10_000_000u64;
        let upper = min << iteration.min(Self::TUNNEL_CALLS - 1);
        Duration::from_nanos(
            ((uniform * (upper - min) as f64 + min as f64) as u64).clamp(min, 1_000_000_000),
        )
    }
    pub const MAX_ATTEMPTS: usize = 5;
    pub fn total(&self) -> usize {
        (1 + self
            .levels
            .iter()
            .map(|level| level.order.len())
            .sum::<usize>())
        .min(10)
    }
    pub fn udp_attempts(total: usize) -> usize {
        if total == 1 {
            Self::MAX_ATTEMPTS
        } else {
            total.min(10)
        }
    }
    pub fn tcp_batch(total: usize, iteration: usize, pinned: bool) -> std::ops::Range<usize> {
        if total == 0 {
            return 0..0;
        }
        if total == 1 && !pinned {
            return 0..1;
        }
        let (begin, width) = if pinned || iteration < 3 {
            (iteration, 1)
        } else {
            (3 + (iteration - 3) * 5, 5)
        };
        if begin >= total {
            return 0..0;
        }
        begin..(begin + width).min(total)
    }
}
impl Outbounds {
    // Do not advance round-robin when ranking a Smart group's UDP candidates.
    pub(crate) fn udp_for(&self, node: &Node, flow: &FlowMeta, host: Option<&str>) -> bool {
        if let Node::Leaf(leaf) = node {
            return leaf.info().udp;
        }
        let mut seen = std::collections::HashSet::new();
        let mut pending = vec![node.clone()];
        while let Some(next) = pending.pop() {
            let group = match next {
                Node::Leaf(leaf) if leaf.info().udp => return true,
                Node::Leaf(_) => continue,
                Node::Group(group) => group,
            };
            if !seen.insert(group.name().clone()) || group.disable_udp() {
                continue;
            }
            if group.is_smart() || group.is_load_balance() {
                let members = group.members();
                if group.is_smart()
                    && let Some(pin) = self.shared.selections.get(group.name())
                    && let Some(chosen) = members.find(&pin)
                {
                    pending.push(chosen.clone());
                    continue;
                }
                if !members.nodes().is_empty() {
                    pending.extend(members.nodes().iter().rev().cloned());
                    continue;
                }
            }
            if let Pick::Node(chosen) = group.pick(flow, host, Touch::No) {
                pending.push(chosen);
            }
        }
        false
    }

    pub(super) fn smart_udp_pick(
        &self,
        group: &Group,
        node: Node,
        flow: &FlowMeta,
        host: Option<&str>,
    ) -> Node {
        if self.udp_for(&node, flow, host) {
            return node;
        }
        let members = group.members();
        let mut capable = members
            .nodes()
            .iter()
            .filter(|n| self.udp_for(n, flow, host));
        capable
            .clone()
            .find(|n| n.health().alive_for(group.url()))
            .or_else(|| capable.next())
            .cloned()
            .unwrap_or(node)
    }

    pub fn smart_timeout(
        &self,
        chain: &[Arc<str>],
        meta: &FlowMeta,
        host: Option<&str>,
    ) -> Option<Duration> {
        let on = self.smart_on(chain).next()?;
        self.shared
            .learning
            .get()?
            .route_info(on.group.name(), on.member, meta, host, None)?
            .1
    }
    pub fn smart_unpin(&self, epoch: u64, chain: &[Arc<str>], meta: &FlowMeta, host: Option<&str>) {
        if let Some(l) = self.shared.learning.get() {
            for on in self.smart_on(chain) {
                l.route_info(on.group.name(), on.member, meta, host, Some(epoch));
            }
        }
    }

    pub fn set_smart_geo(
        &self,
        geo: Arc<dyn Fn(std::net::IpAddr) -> (String, String) + Send + Sync>,
    ) {
        if let Some(l) = self.shared.learning.get() {
            l.set_geo(geo);
        }
    }
    pub fn smart_asn(&self, name: &str, meta: &FlowMeta, host: Option<&str>) -> bool {
        let Some(l) = self.shared.learning.get() else {
            return false;
        };
        // Do not resolve unrelated groups a second time when ASN grouping is disabled.
        if !l.any_asn {
            return false;
        }
        if l.prefer_asn(name) {
            return true;
        }
        if self.group(name).is_none() {
            return false;
        }
        if let Resolved::Route(Route { chain, .. }) = self.resolve(name, meta, host, Touch::No) {
            return chain.iter().any(|n| l.prefer_asn(n));
        }
        false
    }
    /// False while the resolver behind the optional ASN lookups is not answering.
    pub fn smart_dns_ready(&self) -> bool {
        self.shared.learning.get().is_none_or(|l| l.dns_ready())
    }
    pub fn smart_dns_stalled(&self, epoch: u64) {
        if let Some(l) = self.shared.learning.get() {
            self.shared.network.publish_on(epoch, || l.dns_stalled());
        }
    }
    /// The part of `chain` from its outermost Smart group on, which flows of one client socket
    /// must share a member of. `None` when a manual choice decides instead.
    pub fn smart_scope<'a>(&self, chain: &'a [Arc<str>]) -> Option<&'a [Arc<str>]> {
        let mut root = None;
        for on in self.smart_on(chain) {
            if pinned(on.group, &on.group.members()) {
                return None;
            }
            root = Some(on.position);
        }
        chain.get(root?..)
    }
    /// A retained UDP exit must still belong to this provider snapshot and respect
    /// the user's selections, including selectors nested inside a Smart member.
    pub fn smart_exit_current(
        &self,
        chain: &[Arc<str>],
        leaf: &Arc<dyn concord_common::Outbound>,
        meta: &FlowMeta,
    ) -> bool {
        for (index, (child, parent)) in chain.iter().zip(chain.iter().skip(1)).enumerate() {
            let Some(group) = self.chain_group(parent) else {
                return false;
            };
            let members = group.members();
            let Some(member) = members.find(child) else {
                return false;
            };
            if index == 0 && !matches!(member, Node::Leaf(n) if Arc::ptr_eq(n.outbound(),leaf)) {
                return false;
            }
            if group.is_smart() {
                if pinned(group, &members) {
                    return false;
                }
            } else if group.is_selectable()
                && group.pick(meta, None, Touch::No).name() != child.as_ref()
            {
                return false;
            }
        }
        true
    }

    /// Whether a Smart group on `chain` has given up on the member it goes through there: its
    /// health check failed, or its connections did.
    pub fn smart_exit_down(&self, chain: &[Arc<str>]) -> bool {
        let now = Stamp::now();
        self.smart_on(chain).any(|on| {
            on.group
                .members()
                .find(on.member)
                .is_some_and(|node| !node.health().alive_for(on.group.url()))
                || on.owner.state().ejected(now, on.member)
        })
    }

    /// Whether every path through `node` leaves by a proxy, so that asking a site through it
    /// never shows the site to the local network.
    pub(crate) fn always_proxied(&self, node: &Node) -> bool {
        match node {
            Node::Leaf(leaf) => {
                !self.counts_direct(leaf.outbound().as_ref())
                    && !matches!(
                        leaf.info().kind,
                        OutboundKind::Reject
                            | OutboundKind::RejectDrop
                            | OutboundKind::Compatible
                            | OutboundKind::Pass
                            | OutboundKind::PassRule
                            | OutboundKind::Dns
                            | OutboundKind::Rematch
                    )
            }
            Node::Group(group) => {
                let members = group.members();
                !members.nodes().is_empty()
                    && members.nodes().iter().all(|node| self.always_proxied(node))
            }
        }
    }

    pub fn smart_learning(&self) -> bool {
        self.shared.learning.get().is_some()
    }
    pub fn smart_opened(&self, epoch: u64, record: &Arc<concord_common::ConnRecord>) {
        if let Some(l) = self.shared.learning.get() {
            l.opened(epoch, record);
        }
    }
    pub fn smart_closed(
        &self,
        epoch: u64,
        record: &Arc<concord_common::ConnRecord>,
        metrics: crate::SmartMeasured,
    ) {
        if let Some(l) = self.shared.learning.get() {
            l.closed(epoch, record, metrics);
        }
    }
    /// The client left `record` while the node keeps it open. Returns whether that counted as an
    /// unanswered connection.
    pub fn smart_abandoned(
        &self,
        epoch: u64,
        record: &Arc<concord_common::ConnRecord>,
        metrics: crate::SmartMeasured,
    ) -> bool {
        let learning = self.shared.learning.get();
        learning.is_some_and(|l| l.abandoned(epoch, record, metrics))
    }
    /// Smart groups on `chain`, innermost first.
    fn smart_on<'a>(&'a self, chain: &'a [Arc<str>]) -> impl Iterator<Item = OnChain<'a>> {
        chain
            .iter()
            .enumerate()
            .skip(1)
            .filter_map(|(position, name)| {
                let group = self.chain_group(name)?;
                Some(OnChain {
                    chain,
                    position,
                    member: chain.get(position.checked_sub(1)?)?,
                    group,
                    owner: group.smart()?,
                })
            })
    }

    /// The site key of a flow: TCP only, the registrable domain of its name, else its destination address.
    pub fn smart_site(meta: &FlowMeta, host: Option<&str>) -> Option<Arc<str>> {
        if meta.network != Network::Tcp {
            return None;
        }
        let key = destination_key(&meta.dst, host);
        (!key.is_empty()).then(|| Arc::from(key))
    }

    pub fn has_smart(&self, chain: &[Arc<str>]) -> bool {
        self.smart_on(chain).next().is_some()
    }

    /// Learn a failed dial. Call it only once another member reached the same destination in the
    /// same attempt: without that, the local network or the destination may be what failed.
    pub fn smart_attempt_failed(
        &self,
        epoch: u64,
        chain: &[Arc<str>],
        winner: &[Arc<str>],
        meta: &FlowMeta,
        elapsed: Duration,
    ) {
        if let Some(l) = self.shared.learning.get() {
            for on in self.smart_on(chain) {
                // Retrying within a nested group can leave an outer member unchanged.
                if !winner
                    .windows(2)
                    .any(|p| matches!(p, [member, group] if member == on.member && group == on.group.name()))
                {
                    l.failed(epoch, on.group.name(), on.member, meta, elapsed);
                }
            }
        }
    }
    pub fn network_epoch(&self) -> u64 {
        self.shared.network.current()
    }

    /// `epoch` is the network the dial began on; a failure that outlived it is dropped.
    pub fn smart_dial_failed(
        &self,
        epoch: u64,
        chain: &[Arc<str>],
        site: Option<&str>,
        err: &io::Error,
        elapsed: Duration,
        corroborated: bool,
    ) {
        let Some(kind) = fail_kind(err) else {
            return;
        };
        let now = Stamp::now();
        let booked = self.shared.network.publish_on(epoch, || {
            self.smart_on(chain)
                .map(|on| {
                    let state = on.owner.state();
                    let actions =
                        state.dial_failed(now, on.member, site, kind, elapsed, corroborated);
                    (on.group, actions)
                })
                .collect::<Vec<_>>()
        });
        for (group, actions) in booked.into_iter().flatten() {
            run(group, actions);
        }
    }

    pub fn smart_dial_succeeded(
        &self,
        chain: &[Arc<str>],
        flow: Option<&SmartFlow>,
        elapsed: Duration,
    ) {
        let now = Stamp::now();
        if let Some(flow) = flow {
            flow.dial_succeeded(now, elapsed);
            return;
        }
        for on in self.smart_on(chain) {
            on.owner
                .state()
                .dial_succeeded(now, on.member, None, elapsed);
        }
    }

    /// Allocate the flow IDs before dialing so a new binding cannot claim a pending attempt.
    pub fn smart_flow(&self, chain: &[Arc<str>], site: &Arc<str>) -> Option<SmartFlow> {
        let taps: Vec<_> = self
            .smart_on(chain)
            .map(|on| {
                let tap = on
                    .owner
                    .state()
                    .flow(on.member.clone(), site.clone(), false);
                (on.group.clone(), tap)
            })
            .collect();
        (!taps.is_empty()).then(|| SmartFlow::new(taps))
    }

    /// A round of tests that reached `url` hands each smart group on that URL the results for its own members.
    /// `epoch` is the network the round began on; nothing is handed over once it changed.
    pub(crate) fn feed_smart(&self, url: &crate::TestUrl, results: &[(&Node, bool)], epoch: u64) {
        let now = Stamp::now();
        for group in &self.groups {
            let Some(owner) = group.smart().filter(|_| group.url() == url) else {
                continue;
            };
            let members = group.members();
            let own: Vec<(Arc<str>, bool)> = results
                .iter()
                .filter(|(node, _)| {
                    members
                        .find(node.name())
                        .is_some_and(|member| member.same(node))
                })
                .map(|(node, answered)| (node.name().clone(), *answered))
                .collect();
            if !own.is_empty() {
                let probed = self
                    .shared
                    .network
                    .publish_on(epoch, || owner.state().probe_round(now, &own));
                if let Some(actions) = probed {
                    run(group, actions);
                }
            }
        }
    }

    pub fn network_changed(&self) {
        let resets: Vec<_> = self.shared.network.advance(|epoch| {
            if let Some(l) = self.shared.learning.get() {
                l.network_changed(epoch);
            }
            self.groups
                .iter()
                .filter_map(|group| Some((group, group.smart()?.state().reset_network())))
                .collect()
        });
        for (group, actions) in resets {
            run(group, actions);
        }
    }

    pub fn smart_retryable(err: &io::Error) -> bool {
        if matches!(
            CoreError::find(err),
            Some(CoreError::IpNotFound(_) | CoreError::Ipv6Disabled)
        ) {
            return false;
        }
        matches!(
            fail_kind(err),
            Some(FailKind::Timeout | FailKind::Refused | FailKind::Other | FailKind::TargetRefused)
        )
    }

    /// The time limit for one attempt through `chain` when a redial would follow it: the innermost smart
    /// group's member's connect RTO. `None` (the attempt gets all the time left) when the group is pinned, when
    /// no member left untried is both live and routable, or before a connect sample. An ejected member is a
    /// redial's last resort after a failure, not a reason to cut a live attempt short.
    pub fn smart_attempt_budget(
        &self,
        chain: &[Arc<str>],
        meta: &FlowMeta,
        host: Option<&str>,
        tried: &[Arc<str>],
    ) -> Option<Duration> {
        let on = self.smart_on(chain).next()?;
        let members = on.group.members();
        if pinned(on.group, &members) {
            return None;
        }
        let live = on.owner.state().live_untried(
            Stamp::now(),
            members.nodes().iter().map(Node::name),
            tried,
            |i| matches!(members.nodes().get(i), Some(Node::Leaf(n)) if non_route(n).is_none()),
        );
        if !self.has_route(&members, &live, meta, host) {
            return None;
        }
        on.owner.state().connect_budget(on.member)
    }

    pub fn smart_member(&self, chain: &[Arc<str>]) -> Option<Arc<str>> {
        self.smart_on(chain).next().map(|on| on.member.clone())
    }

    pub fn smart_retries(
        &self,
        chain: &[Arc<str>],
        meta: &FlowMeta,
        host: Option<&str>,
        tried: &[Arc<str>],
        stalled: bool,
    ) -> Option<SmartRetries> {
        let mut levels = smallvec::SmallVec::new();
        let mut cached = false;
        for on in self.smart_on(chain) {
            let members = on.group.members();
            if pinned(on.group, &members) {
                continue;
            }
            let candidates = on.owner.ranked(
                on.group,
                &members,
                meta,
                host,
                Some((on.member.as_ref(), stalled)),
            );
            cached |= !stalled
                && members.nodes().len() > 1
                && self
                    .shared
                    .learning
                    .get()
                    .and_then(|l| l.route_info(on.group.name(), on.member, meta, host, None))
                    .is_some_and(|v| v.0);
            let mut order = on
                .owner
                .state()
                .retry_order(Stamp::now(), &candidates, tried);
            order.retain(|&i| {
                members
                    .nodes()
                    .get(i)
                    .is_some_and(|n| n.name() != on.member)
            });
            levels.push(RetryLevel {
                group: on.group.name().clone(),
                members_id: members.id(),
                order,
            });
        }
        (!levels.is_empty()).then_some(SmartRetries {
            pinned: cached,
            levels,
        })
    }
    pub fn smart_retry(
        &self,
        chain: &[Arc<str>],
        meta: &FlowMeta,
        host: Option<&str>,
        tried: &[Arc<str>],
    ) -> Option<(Route, Arc<str>)> {
        self.smart_retry_from(chain, meta, host, tried, None)
    }
    pub fn smart_retry_from(
        &self,
        chain: &[Arc<str>],
        meta: &FlowMeta,
        host: Option<&str>,
        tried: &[Arc<str>],
        snapshot: Option<&SmartRetries>,
    ) -> Option<(Route, Arc<str>)> {
        for on in self.smart_on(chain) {
            let members = on.group.members();
            if pinned(on.group, &members) {
                continue;
            }
            let level =
                snapshot.and_then(|plan| plan.levels.iter().find(|l| l.group == *on.group.name()));
            if snapshot.is_some() && level.is_none() {
                continue;
            }
            let fresh;
            let order = if let Some(plan) = level.filter(|p| p.members_id == members.id()) {
                &plan.order
            } else {
                let candidates = on.owner.ranked(on.group, &members, meta, host, None);
                fresh = on
                    .owner
                    .state()
                    .retry_order(Stamp::now(), &candidates, tried);
                &fresh
            };
            let remaining = order.iter().copied().filter(|&i| {
                members
                    .nodes()
                    .get(i)
                    .is_some_and(|n| n.name() != on.member && !tried.contains(n.name()))
            });
            if let Some(route) =
                self.route_through(&on, &members, remaining, meta, host, Touch::Yes)
            {
                return Some(route);
            }
        }
        None
    }

    fn has_route(
        &self,
        members: &Members,
        order: &[usize],
        meta: &FlowMeta,
        host: Option<&str>,
    ) -> bool {
        order.iter().any(|&index| {
            members.nodes().get(index).is_some_and(|node| {
                matches!(
                    self.walk_with(node.clone(), meta, host, Touch::No, Chains::Skip, true),
                    Resolved::Route(_)
                )
            })
        })
    }

    /// The route through the first of `order` that walks to one, with the groups outside the smart group kept.
    fn route_through(
        &self,
        on: &OnChain<'_>,
        members: &Members,
        order: impl IntoIterator<Item = usize>,
        meta: &FlowMeta,
        host: Option<&str>,
        touch: Touch,
    ) -> Option<(Route, Arc<str>)> {
        let outer = on.chain.get(on.position..).unwrap_or_default();
        let mut passed = Passed::default();
        for group in outer.iter().rev().filter_map(|name| self.chain_group(name)) {
            if meta.network == Network::Udp && group.disable_udp() {
                return None;
            }
            passed.enter(group);
        }
        for index in order {
            let Some(node) = members.nodes().get(index) else {
                continue;
            };
            let Resolved::Route(walked) =
                self.walk_with(node.clone(), meta, host, touch, Chains::Build, true)
            else {
                continue;
            };
            if meta.network == Network::Udp && !walked.udp {
                continue;
            }
            let outer_providers = outer.iter().map(|_| Arc::from(""));
            let route = Route {
                chain: walked.chain.iter().chain(outer).cloned().collect(),
                provider_chain: (walked.provider_chain.iter().cloned())
                    .chain(outer_providers)
                    .collect(),
                exit_group: passed.exit_group.or(walked.exit_group),
                udp: passed.udp.unwrap_or(walked.udp),
                leaf: walked.leaf,
            };
            return Some((route, node.name().clone()));
        }
        None
    }
}
