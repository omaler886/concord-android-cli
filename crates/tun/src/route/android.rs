use std::io;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Weak;

use async_trait::async_trait;
use concord_common::Tasks;
use futures_util::StreamExt;
use rtnetlink::packet_core::{
    NLM_F_DUMP, NLM_F_DUMP_INTR, NLM_F_REQUEST, NetlinkMessage, NetlinkPayload,
};
use rtnetlink::packet_route::route::{RouteAttribute, RouteMessage, RouteProtocol};
use rtnetlink::packet_route::rule::{RuleAction as Action, RuleAttribute, RuleMessage};
use rtnetlink::packet_route::{AddressFamily, RouteNetlinkMessage as Message};
use rtnetlink::{Handle, MulticastGroup as Group, RouteMessageBuilder};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{Family, Op, Plan, RouteBackend, RouteSpec, RuleAction, RulePriority, RuleSpec, Step};
use crate::options::{Prefix, TunOptions};
use crate::runner::{BoxedBackend, SelfExclusion};

// Leave netd’s low bits untouched. Only local output is in scope, never forwarded packets.
pub(crate) const MARK: u32 = 0x0100_0000;
const TABLE: u32 = 20226;
const LOOKUP: u32 = 8990;
const BLOCK: u32 = LOOKUP + 1;

fn plan(index: u32, ipv6: bool) -> io::Result<Plan> {
    if index == 0 {
        return Err(io::Error::other("missing Android TUN index"));
    }
    let mut plan = Plan::default();
    for dest in ["0.0.0.0/0", "::/0"]
        .into_iter()
        .take(if ipv6 { 2 } else { 1 })
    {
        plan.steps.push(Step::Route(RouteSpec {
            dest: Prefix::parse(dest).ok_or_else(|| io::Error::other("bad default route"))?,
            gateway: None,
            if_index: index,
            table: Some(TABLE),
        }));
    }
    let mut policy = |family, priority, action| {
        let mut rule = RuleSpec::new(family, RulePriority::Fixed(priority), action);
        rule.iif = Some("lo".into());
        rule.fwmark = Some((0, MARK));
        plan.steps.push(Step::Rule(rule));
    };
    // Arm both guards first, remove them last. With IPv6 disabled only its guard remains.
    for family in [Family::V6, Family::V4] {
        policy(family, BLOCK, RuleAction::Unreachable);
    }
    policy(Family::V4, LOOKUP, RuleAction::Table(TABLE));
    if ipv6 {
        policy(Family::V6, LOOKUP, RuleAction::Table(TABLE));
    }
    plan.warnings.push(format!("Android standalone: table {TABLE}, local rules {LOOKUP}/{BLOCK}, socket mark {MARK:#x}, IPv6 capture={ipv6}"));
    Ok(plan)
}

fn address_family(family: Family) -> AddressFamily {
    match family {
        Family::V4 => AddressFamily::Inet,
        Family::V6 => AddressFamily::Inet6,
    }
}

fn selector(rule: &RuleSpec) -> io::Result<RuleMessage> {
    let (RulePriority::Fixed(priority), Some((mark, mask)), Some(name)) =
        (rule.priority, rule.fwmark, &rule.iif)
    else {
        return Err(io::Error::other("incomplete Android rule"));
    };
    let mut msg = RuleMessage::default();
    msg.header.family = address_family(rule.family);
    msg.header.action = match rule.action {
        RuleAction::Table(table) => {
            msg.attributes.push(RuleAttribute::Table(table));
            Action::ToTable
        }
        RuleAction::Unreachable => Action::Unreachable,
        _ => return Err(io::Error::other("unexpected Android rule action")),
    };
    msg.attributes.extend([
        RuleAttribute::Priority(priority),
        RuleAttribute::Iifname(name.clone()),
        RuleAttribute::FwMark(mark),
        RuleAttribute::FwMask(mask),
        RuleAttribute::Protocol(RouteProtocol::Other(202)),
    ]);
    Ok(msg)
}

fn default_route(spec: &RouteSpec) -> io::Result<RouteMessage> {
    let table = spec
        .table
        .ok_or_else(|| io::Error::other("missing Android routing table"))?;
    let index = spec.if_index;
    let mut msg = if spec.dest.is_ipv4() {
        RouteMessageBuilder::<Ipv4Addr>::new()
            .output_interface(index)
            .table_id(table)
            .build()
    } else {
        RouteMessageBuilder::<Ipv6Addr>::new()
            .output_interface(index)
            .table_id(table)
            .build()
    };
    // Extended table IDs are carried only in RTA_TABLE.
    msg.header.table = 0;
    Ok(msg)
}

fn table_in_use(msg: &RouteMessage) -> bool {
    msg.attributes.contains(&RouteAttribute::Table(TABLE))
}

fn conflict(msg: &Message) -> bool {
    match msg {
        Message::NewRule(rule) => rule.attributes.iter().any(|a| match a {
            RuleAttribute::Priority(LOOKUP | BLOCK) | RuleAttribute::Table(TABLE) => true,
            RuleAttribute::FwMark(value) => value & MARK != 0,
            RuleAttribute::FwMask(mask) => *mask == MARK,
            RuleAttribute::Priority(p) if (1..LOOKUP).contains(p) => !rule
                .attributes
                .iter()
                .any(|attr| matches!(attr, RuleAttribute::Iifname(s) if s != "lo")),
            _ => false,
        }),
        Message::NewRoute(route) => table_in_use(route),
        _ => true,
    }
}

fn net_error(e: rtnetlink::Error) -> io::Error {
    match e {
        rtnetlink::Error::NetlinkError(err) => io::Error::from_raw_os_error(err.raw_code().abs()),
        other => io::Error::other(other),
    }
}

async fn vacant(
    handle: &mut Handle,
    query: Message,
    conflicts: &mut (impl FnMut(&Message) -> bool + Send),
) -> io::Result<()> {
    let mut req = NetlinkMessage::from(query);
    req.header.flags = NLM_F_REQUEST | NLM_F_DUMP;
    let mut replies = std::pin::pin!(handle.request(req).map_err(net_error)?);
    while let Some(reply) = replies.next().await {
        if reply.header.flags & NLM_F_DUMP_INTR != 0 {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "routing state changed during inspection",
            ));
        }
        match reply.payload {
            NetlinkPayload::Done(done) if done.code == 0 => return Ok(()),
            NetlinkPayload::InnerMessage(msg) if !conflicts(&msg) => {}
            NetlinkPayload::InnerMessage(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!(
                        "Android policy conflict: check table {TABLE}, priorities {LOOKUP}/{BLOCK} and mark {MARK:#x}"
                    ),
                ));
            }
            NetlinkPayload::Error(err) => {
                return Err(net_error(rtnetlink::Error::NetlinkError(err)));
            }
            _ => return Err(io::Error::other("unexpected routing dump response")),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::UnexpectedEof,
        "incomplete Android routing dump",
    ))
}

struct Backend {
    _lock: std::os::unix::net::UnixDatagram,
    handle: Handle,
    driver: JoinHandle<()>,
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.driver.abort();
    }
}

impl Backend {
    fn open(tasks: &Tasks) -> io::Result<Self> {
        let lock = exclusive()?;
        let (mut driver, handle, _) = rtnetlink::new_connection()?;
        driver.set_forward_done(true);
        Ok(Self {
            handle,
            driver: tasks.spawn_to_end_join(driver),
            _lock: lock,
        })
    }

    async fn inspect(&mut self) -> io::Result<()> {
        self.scan(conflict).await
    }

    async fn scan(&mut self, mut check: impl FnMut(&Message) -> bool + Send) -> io::Result<()> {
        for family in [AddressFamily::Inet, AddressFamily::Inet6] {
            let mut rule = RuleMessage::default();
            rule.header.family = family;
            vacant(&mut self.handle, Message::GetRule(rule), &mut check).await?;
            let mut route = RouteMessage::default();
            route.header.address_family = family;
            vacant(&mut self.handle, Message::GetRoute(route), &mut check).await?;
        }
        Ok(())
    }
}

fn is_ours(msg: &RuleMessage, reference: &RuleMessage) -> bool {
    let mut header = msg.header.clone();
    if matches!(header.table, 252 | 255) && msg.attributes.contains(&RuleAttribute::Table(TABLE)) {
        header.table = 0;
    }
    header == reference.header
        && reference.attributes.iter().all(|field| {
            matches!(field, RuleAttribute::FwMark(0)) || msg.attributes.contains(field)
        })
        && msg.attributes.iter().all(|field| {
            reference.attributes.contains(field)
                || matches!(
                    field,
                    RuleAttribute::Table(0)
                        | RuleAttribute::SuppressPrefixLen(u32::MAX)
                        | RuleAttribute::SuppressIfGroup(u32::MAX)
                )
        })
}

fn own_rule(msg: &RuleMessage, possible: &Plan) -> Option<Step> {
    possible.steps.iter().find(|step| {
        matches!(step, Step::Rule(spec) if selector(spec).is_ok_and(|reference| is_ours(msg, &reference)))
    }).cloned()
}

pub async fn recover_android_routes() -> io::Result<usize> {
    let tasks = Tasks::current(Default::default(), Default::default());
    let mut backend = Backend::open(&tasks)?;
    let possible = plan(1, true)?;
    let mut stale = Vec::new();
    backend
        .scan(|msg| {
            if let Message::NewRule(rule) = msg
                && let Some(step) = own_rule(rule, &possible)
            {
                stale.push(step);
                return false;
            }
            conflict(msg)
        })
        .await?;
    stale.sort_by_key(
        |step| matches!(step, Step::Rule(rule) if rule.action == RuleAction::Unreachable),
    );
    for step in &stale {
        backend.apply(Op::Delete, step).await?;
    }
    backend.inspect().await?;
    Ok(stale.len())
}

static DIRTY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn android_routes_dirty() -> bool {
    DIRTY.load(std::sync::atomic::Ordering::Acquire)
}

fn exclusive() -> io::Result<std::os::unix::net::UnixDatagram> {
    #[cfg(target_os = "android")]
    use std::os::android::net::SocketAddrExt;
    #[cfg(linux_host)]
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixDatagram};
    let address = SocketAddr::from_abstract_name(b"concord.android.routes.20226")?;
    UnixDatagram::bind_addr(&address)
}

pub(crate) async fn prepare(
    options: &TunOptions,
    index: u32,
    tasks: &Tasks,
) -> io::Result<(BoxedBackend, Plan)> {
    if !options.strict_route || options.inet4_address.is_empty() {
        return Err(io::Error::other(
            "Android standalone needs strict-route and a TUN IPv4 address",
        ));
    }
    let probe = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, None)?;
    concord_platform::set_routing_mark(&probe, MARK)?;
    let plan = plan(index, !options.inet6_address.is_empty())?;
    let mut backend = Backend::open(tasks)?;
    backend.inspect().await?;
    Ok((Box::new(backend), plan))
}

#[async_trait]
impl RouteBackend for Backend {
    async fn apply(&mut self, op: Op, step: &Step) -> io::Result<()> {
        let result = match (op, step) {
            (Op::Add, Step::Route(route)) => {
                self.handle
                    .route()
                    .add(default_route(route)?)
                    .execute()
                    .await
            }
            (Op::Delete, Step::Route(route)) => {
                self.handle
                    .route()
                    .del(default_route(route)?)
                    .execute()
                    .await
            }
            (Op::Add, Step::Rule(rule)) => {
                let mut req = self.handle.rule().add();
                *req.message_mut() = selector(rule)?;
                req.execute().await
            }
            (Op::Delete, Step::Rule(rule)) => {
                self.handle.rule().del(selector(rule)?).execute().await
            }
            _ => return Err(io::Error::other("unexpected Android route operation")),
        };
        let result = match result.map_err(net_error) {
            Err(err)
                if op == Op::Delete
                    && matches!(err.raw_os_error(), Some(libc::ENOENT | libc::ESRCH)) =>
            {
                Ok(())
            }
            other => other,
        };
        if op == Op::Delete && result.is_err() {
            DIRTY.store(true, std::sync::atomic::Ordering::Release);
        }
        result
    }
}

fn uplink(msg: &Message, own_index: u32) -> bool {
    match msg {
        Message::NewAddress(a) | Message::DelAddress(a) => a.header.index != own_index,
        Message::NewRoute(r) | Message::DelRoute(r) => {
            r.header.destination_prefix_length == 0
                && !table_in_use(r)
                && !r.attributes.contains(&RouteAttribute::Oif(own_index))
        }
        _ => false,
    }
}

pub(crate) fn watch(
    tasks: &Tasks,
    stop: CancellationToken,
    owner: Weak<dyn SelfExclusion>,
    index: u32,
) -> io::Result<()> {
    let (driver, handle, mut events) = rtnetlink::new_multicast_connection(&[
        Group::Ipv4Ifaddr,
        Group::Ipv6Ifaddr,
        Group::Ipv4Route,
        Group::Ipv6Route,
    ])?;
    tasks.spawn(async move {
        let _handle = handle;
        let mut driver = std::pin::pin!(driver);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = &mut driver => break,
                msg = events.next() => {
                    let Some((msg, peer)) = msg else { break };
                    if peer.port_number() == 0 && let NetlinkPayload::InnerMessage(event) = msg.payload
                        && uplink(&event, index) && let Some(owner) = owner.upgrade() {
                        owner.uplink_changed();
                    }
                }
            }
        }
        tracing::error!("Android network notifications stopped; restart the core");
    });
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::route::{RouteSession, fake::Recorder};
    use concord_common::sync::lock;

    #[tokio::test]
    async fn only_acknowledged_steps_are_undone_in_reverse_order() {
        for ipv6 in [false, true] {
            let policy = plan(41, ipv6).unwrap();
            let expected: Vec<_> = policy.steps.iter().map(Step::describe).collect();
            for n in 0..=expected.len() {
                let recorder = Recorder {
                    fail_add_at: Some(n),
                    ..Default::default()
                };
                let log = recorder.log.clone();
                let mut session = RouteSession::new(recorder, policy.clone());
                let result = session.install(None).await;
                assert_eq!(result.is_ok(), n == expected.len());
                assert!(session.teardown(None).await.is_empty());
                let removed: Vec<_> = lock(&log)
                    .iter()
                    .filter(|(op, _)| *op == Op::Delete)
                    .map(|(_, key)| key.clone())
                    .collect();
                assert_eq!(
                    removed,
                    expected.iter().take(n).rev().cloned().collect::<Vec<_>>()
                );
            }
        }
    }

    #[test]
    fn local_unmarked_traffic_has_no_fallback_and_no_forwarded_packet_matches() {
        assert!(plan(0, true).is_err());
        for v6 in [false, true] {
            let mut guards = Vec::new();
            let mut lookups = Vec::new();
            for step in plan(17, v6).unwrap().steps {
                match step {
                    Step::Route(r) => {
                        let msg = default_route(&r).unwrap();
                        assert_eq!(msg.header.destination_prefix_length, 0);
                        assert!(msg.attributes.contains(&RouteAttribute::Oif(17)));
                        assert!(conflict(&Message::NewRoute(msg.clone())));
                        assert!(!uplink(&Message::NewRoute(msg), 17));
                    }
                    Step::Rule(r) => {
                        let msg = selector(&r).unwrap();
                        assert!(
                            msg.attributes
                                .contains(&RuleAttribute::Iifname("lo".into()))
                        );
                        assert!(msg.attributes.contains(&RuleAttribute::FwMark(0)));
                        assert!(msg.attributes.contains(&RuleAttribute::FwMask(MARK)));
                        assert!(conflict(&Message::NewRule(msg.clone())));
                        if msg.header.action == Action::Unreachable {
                            assert!(msg.attributes.contains(&RuleAttribute::Priority(BLOCK)));
                            guards.push(r.family);
                        } else {
                            assert!(guards.contains(&r.family));
                            assert!(msg.attributes.contains(&RuleAttribute::Priority(LOOKUP)));
                            assert!(msg.attributes.contains(&RuleAttribute::Table(TABLE)));
                            lookups.push(r.family);
                        }
                    }
                    _ => panic!("unexpected operation"),
                }
            }
            assert_eq!(guards, [Family::V6, Family::V4]);
            assert_eq!(lookups.contains(&Family::V6), v6);
            assert!(lookups.contains(&Family::V4));
        }
    }

    #[test]
    fn ordinary_uplink_changes_and_conflicting_policies_are_distinguished() {
        let mut route = RouteMessage::default();
        route.attributes.push(RouteAttribute::Oif(8));
        assert!(uplink(&Message::DelRoute(route.clone()), 11));
        assert!(!conflict(&Message::NewRoute(route.clone())));
        route.header.destination_prefix_length = 24;
        assert!(!uplink(&Message::NewRoute(route), 11));
        let mut rule = RuleMessage::default();
        rule.attributes.push(RuleAttribute::Priority(10000));
        assert!(!conflict(&Message::NewRule(rule.clone())));
        rule.attributes.push(RuleAttribute::FwMark(MARK));
        assert!(conflict(&Message::NewRule(rule)));
    }

    #[test]
    fn recovery_requires_the_entire_signature() {
        let p = plan(11, true).unwrap();
        for step in &p.steps {
            let Step::Rule(rule) = step else { continue };
            let mut msg = selector(rule).unwrap();
            assert_eq!(own_rule(&msg, &p).as_ref(), Some(step));
            msg.attributes
                .retain(|attr| !matches!(attr, RuleAttribute::FwMark(0)));
            msg.attributes
                .push(RuleAttribute::SuppressPrefixLen(u32::MAX));
            assert_eq!(own_rule(&msg, &p).as_ref(), Some(step));
            let mut different = msg.clone();
            different.attributes.push(RuleAttribute::FwMark(3));
            assert!(own_rule(&different, &p).is_none());
            msg.attributes
                .retain(|attr| !matches!(attr, RuleAttribute::Protocol(_)));
            assert!(own_rule(&msg, &p).is_none());
            assert!(conflict(&Message::NewRule(msg)));
        }
    }

    #[tokio::test]
    async fn kernel_snapshot_is_read_only_and_complete() {
        let tasks = Tasks::current(Default::default(), Default::default());
        let mut backend = Backend::open(&tasks).unwrap();
        backend.inspect().await.unwrap();
        assert!(prepare(&TunOptions::default(), 1, &tasks).await.is_err());
        assert!(exclusive().is_err());
        assert!(!android_routes_dirty());
        assert!(recover_android_routes().await.is_err());
        let _subscribe = watch;
    }
}
