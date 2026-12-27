//! The tunnel's side of smart groups: dial reports, the flow tap and the redial.

use std::io;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use concord_common::{Address, BoxStream, Network, OutboundKind};
use concord_group::{FlowEnd, Outbounds, Resolved, SmartFlow, SmartRetries};
use concord_net::{Direction, Meter, RelayEnd, RelayOutcome};
use concord_platform::is_local_exhaustion;
use tokio::time::{Instant, timeout_at};

use crate::dns_upstream::Upstream;
use crate::flow::FlowState;
use crate::route::Decision;
use crate::runtime::{Inner, Runtime};
use crate::table::Tracked;
use crate::tcp::{DIAL_TIMEOUT, Dialed, FailedDial, dial_once};

const TLS_RECORD: u8 = 0x16;
const TLS_PATIENCE: u64 = 4000;
const HTTP_PATIENCE: u64 = 8000;
pub(crate) const DNS_PATIENCE: u64 = 2000;
const LATER_WIDTH: usize = 2;
const FAIR_DIAL: Duration = Duration::from_secs(1);

pub(crate) struct SmartMeter<'a> {
    pub tracked: &'a Arc<Tracked>,
    pub flow: &'a SmartFlow,
}

impl Meter for SmartMeter<'_> {
    fn on_first_error(&self) {
        self.tracked.client_left();
        self.tracked.client_failed();
    }

    fn on_first_closed(&self) {
        self.tracked.client_closed();
    }

    fn on_first_eof(&self) {
        self.tracked.client_left();
    }

    fn on_upload(&self, bytes: u64) {
        self.tracked.uploaded(bytes);
        self.flow.on_upload();
    }

    fn on_download(&self, bytes: u64) {
        self.tracked.downloaded(bytes);
        self.flow.on_download();
    }

    fn on_reported_download(&self, bytes: u64) {
        self.tracked.downloaded(bytes);
        self.flow.on_reported_download();
    }
}

pub(crate) fn flow_end(outcome: &RelayOutcome, started: SystemTime) -> FlowEnd {
    let remote_failed = match &outcome.end {
        RelayEnd::SecondFailed(err) => !is_local_exhaustion(err),
        _ => false,
    };
    FlowEnd {
        download: outcome.download,
        remote_first: outcome
            .first_finished
            .map(|direction| direction == Direction::Download),
        cancelled: matches!(outcome.end, RelayEnd::Cancelled),
        remote_failed: remote_failed.then(|| started.elapsed().unwrap_or_default()),
    }
}

pub(crate) fn classify(tap: SmartFlow, head: &[u8]) -> SmartFlow {
    tap.with_tls(head.first() == Some(&TLS_RECORD))
}

pub(crate) fn patience(head: &[u8], port: u16) -> Option<u64> {
    if head.first() == Some(&TLS_RECORD) {
        return Some(TLS_PATIENCE);
    }
    // The client can be too late for the first read, but port 80 carries requests.
    let request = if head.is_empty() {
        port == 80
    } else {
        is_http_request(head)
    };
    request.then_some(HTTP_PATIENCE)
}

fn is_http_request(head: &[u8]) -> bool {
    let method = head.iter().take_while(|b| b.is_ascii_uppercase()).count();
    (3..=7).contains(&method)
        && head.get(method) == Some(&b' ')
        && matches!(head.get(method + 1), Some(b'/' | b'*' | b'h'))
}

fn attempt_deadline(started: Instant, overall: Instant, budget: Option<Duration>) -> Instant {
    match budget {
        Some(budget) => overall.min(started + budget),
        None => overall,
    }
}

/// An attempt that only ran out of its own shortened budget says "slower than usual", not "broken".
fn budget_ran_out(err: &io::Error, deadline: Instant, overall: Instant, now: Instant) -> bool {
    err.kind() == io::ErrorKind::TimedOut && deadline < overall && now >= deadline
}

/// What a dial's failure is judged against, read as the dial begins.
#[derive(Clone, Copy)]
pub(crate) struct Before {
    pub(crate) epoch: u64,
    proxied: u64,
}

impl Before {
    pub fn now(inner: &Inner, outbounds: &Outbounds) -> Self {
        #[cfg(test)]
        tests::BEFORE_READS.with(|reads| reads.set(reads.get() + 1));
        Before {
            epoch: outbounds.network_epoch(),
            proxied: inner.table.total(true).1,
        }
    }

    fn corroborated(self, inner: &Inner) -> bool {
        inner.table.total(true).1 > self.proxied
    }
}

/// An attempt to open a datagram session, whose failure the groups its chain went through hear of.
pub(crate) struct Associating {
    started: Instant,
    before: Option<Before>,
}

impl Associating {
    pub fn begin(inner: &Inner, outbounds: &Outbounds, decision: &Decision) -> Self {
        Associating {
            started: Instant::now(),
            before: decision.smart.then(|| Before::now(inner, outbounds)),
        }
    }

    pub(crate) fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    pub(crate) fn epoch(&self) -> Option<u64> {
        self.before.map(|b| b.epoch)
    }

    pub fn failed(
        self,
        inner: &Inner,
        outbounds: &Outbounds,
        decision: &Decision,
        err: &io::Error,
    ) {
        let chain = &decision.chain;
        if let Some(before) = self.before {
            outbounds.smart_dial_failed(
                before.epoch,
                chain,
                None,
                err,
                self.started.elapsed(),
                before.corroborated(inner),
            );
        }
        let kind = decision.leaf.info().kind;
        outbounds.note_dial_failed(chain, kind, Network::Udp, err);
    }
}

struct Attempt<'a> {
    inner: &'a Inner,
    runtime: &'a Runtime,
    site: Option<&'a str>,
}

impl Attempt<'_> {
    fn connected(
        &self,
        remote: BoxStream,
        decision: Decision,
        tap: Option<SmartFlow>,
        elapsed: Duration,
    ) -> Dialed {
        let outbounds = &self.runtime.outbounds;
        let tap = tap.filter(|_| decision.smart);
        outbounds.smart_dial_succeeded(&decision.chain, tap.as_ref(), elapsed);
        let kind = decision.leaf.info().kind;
        let remote = outbounds.watch_first_write(&decision.chain, kind, remote);
        (remote, decision, tap)
    }

    fn report_failure(
        &self,
        decision: &Decision,
        err: &io::Error,
        elapsed: Duration,
        before: Before,
    ) {
        self.report(
            &decision.chain,
            decision.leaf.info().kind,
            err,
            elapsed,
            before,
            before.corroborated(self.inner),
        );
    }

    fn report(
        &self,
        chain: &[Arc<str>],
        kind: OutboundKind,
        err: &io::Error,
        elapsed: Duration,
        before: Before,
        corroborated: bool,
    ) {
        let outbounds = &self.runtime.outbounds;
        outbounds.smart_dial_failed(before.epoch, chain, self.site, err, elapsed, corroborated);
        outbounds.note_dial_failed(chain, kind, Network::Tcp, err);
    }
}
pub(crate) fn next_route(
    out: &Outbounds,
    flow: &FlowState,
    initial: &Decision,
    plan: &concord_group::SmartRetries,
    tried: &mut Vec<Arc<str>>,
) -> Option<Decision> {
    let (route, member) = out.smart_retry_from(
        &initial.chain,
        &flow.meta,
        flow.host.as_deref(),
        tried,
        Some(plan),
    )?;
    tried.push(member);
    let mut next = initial.clone();
    next.reroute(out, route);
    Some(next)
}

/// Retry only before handing a connection to its client; never replay a script or a payload.
pub(crate) struct TunnelRetry {
    pub(crate) deadline: Instant,
    round: usize,
    swept: bool,
}
impl TunnelRetry {
    pub(crate) fn new(limit: Duration) -> Self {
        Self {
            deadline: Instant::now() + limit,
            round: 0,
            swept: false,
        }
    }
    fn width(&self) -> usize {
        if self.swept { LATER_WIDTH } else { usize::MAX }
    }
    fn dialed(&mut self, attempts: usize) {
        self.swept |= attempts > LATER_WIDTH;
    }
    pub(crate) async fn next(
        &mut self,
        out: &Outbounds,
        flow: &FlowState,
        previous: &Decision,
    ) -> Option<Decision> {
        let now = Instant::now();
        // DNSDialer and internal fetches call the group directly, without tunnel.retry.
        if flow.meta.inbound.kind == concord_common::InboundKind::Inner || now >= self.deadline {
            return None;
        }
        let wake = now + SmartRetries::tunnel_wait(self.round, rand::random());
        self.round += 1;
        // Back off only between attempts. A wake at the deadline cannot start another dial.
        if self.round >= SmartRetries::TUNNEL_CALLS || wake >= self.deadline {
            return None;
        }
        tokio::time::sleep_until(wake).await;
        if Instant::now() >= self.deadline {
            return None;
        }
        let Resolved::Route(route) = out.resolve(
            &previous.target,
            &flow.meta,
            flow.host.as_deref(),
            concord_group::Touch::Yes,
        ) else {
            return None;
        };
        if !out.has_smart(&route.chain) || (flow.meta.network == Network::Udp && !route.udp) {
            return None;
        }
        let mut next = previous.clone();
        next.reroute(out, route);
        Some(next)
    }
}

pub(crate) struct Missed {
    pub error: io::Error,
    pub retry: bool,
    pub dialed: Option<Duration>,
}

fn udp_repeats(count: usize, policy: &TunnelRetry, flow: &FlowState) -> usize {
    if count == 1 && !policy.swept && flow.meta.inbound.kind != concord_common::InboundKind::Inner {
        SmartRetries::udp_attempts(count) - 1
    } else {
        0
    }
}
/// Race only the handshakes: a winning NAT publication must preempt every sibling send.
pub(crate) async fn associate_udp<T, F>(
    out: &Outbounds,
    flow: &FlowState,
    mut first: Decision,
    limit: Duration,
    start: impl Fn(Decision, Instant) -> F,
) -> io::Result<T>
where
    F: Future<Output = Result<T, Missed>>,
{
    let mut policy = TunnelRetry::new(limit);
    let host = flow.host.as_deref();
    loop {
        let epoch = out.network_epoch();
        let mut tried: Vec<_> = out.smart_member(&first.chain).into_iter().collect();
        let plan = out.smart_retries(&first.chain, &flow.meta, host, &tried, true);
        let count = plan
            .as_ref()
            .map_or(1, SmartRetries::total)
            .min(policy.width());
        let mut repeats = udp_repeats(count, &policy, flow);
        let mut route = Some(first.clone());
        let mut stop = None;
        let mut pending = Vec::new();
        let mut last = None;
        let mut attempts = 0;
        let mut missed: Vec<(Box<[Arc<str>]>, Duration)> = Vec::new();
        while route.is_some() || !pending.is_empty() {
            let mut wake = policy.deadline;
            if let Some(candidate) = route.take() {
                let now = Instant::now();
                if now >= policy.deadline {
                    break;
                }
                if tried.len() < count {
                    let estimate = out
                        .smart_timeout(&candidate.chain, &flow.meta, host)
                        .unwrap_or(Duration::from_secs(1));
                    let slots = (count - tried.len() + 1).min(SmartRetries::MAX_ATTEMPTS);
                    wake = now + estimate.min((policy.deadline - now) / slots as u32);
                }
                attempts += 1;
                pending.push((
                    candidate.chain.clone(),
                    Box::pin(start(candidate, policy.deadline)),
                ));
            }
            let ready = std::future::poll_fn(|cx| {
                for (i, (_, attempt)) in pending.iter_mut().enumerate() {
                    if let std::task::Poll::Ready(result) = attempt.as_mut().poll(cx) {
                        return std::task::Poll::Ready((i, result));
                    }
                }
                std::task::Poll::Pending
            });
            match timeout_at(wake, ready).await {
                Ok((i, Ok(session))) => {
                    let (winner, _) = pending.swap_remove(i);
                    if flow.meta.inbound.kind != concord_common::InboundKind::Inner {
                        for (chain, elapsed) in missed.iter().filter(|(c, _)| *c != winner) {
                            out.smart_attempt_failed(epoch, chain, &winner, &flow.meta, *elapsed);
                        }
                    }
                    return Ok(session);
                }
                Ok((
                    i,
                    Err(Missed {
                        error: err,
                        retry,
                        dialed,
                    }),
                )) => {
                    let (chain, _) = pending.swap_remove(i);
                    missed.extend(dialed.map(|elapsed| (chain, elapsed)));
                    let unsupported = matches!(
                        concord_common::CoreError::find(&err),
                        Some(concord_common::CoreError::UdpUnsupported(_))
                    );
                    if retry || (unsupported && tried.len() < count) {
                        last = Some(err);
                    } else {
                        stop = Some(err);
                    }
                }
                Err(_) if Instant::now() >= policy.deadline => {
                    last = Some(io::ErrorKind::TimedOut.into());
                    break;
                }
                Err(_) => {}
            }
            if stop.is_some() {
                continue;
            }
            if repeats > 0 {
                repeats -= 1;
                route = Some(first.clone());
            } else if tried.len() < count {
                route = plan
                    .as_ref()
                    .and_then(|p| next_route(out, flow, &first, p, &mut tried));
            }
        }
        drop(pending);
        if let Some(err) = stop {
            return Err(err);
        }
        out.smart_unpin(epoch, &first.chain, &flow.meta, host);
        policy.dialed(attempts);
        let Some(next) = policy.next(out, flow, &first).await else {
            return Err(last.unwrap_or_else(|| io::ErrorKind::TimedOut.into()));
        };
        first = next;
    }
}

pub(crate) async fn dial(
    inner: &Inner,
    runtime: &Runtime,
    flow: &mut FlowState,
    mut decision: Decision,
    dst: Address,
    upstream: Option<Upstream<'_>>,
) -> Result<Dialed, FailedDial> {
    let mut retry = TunnelRetry::new(DIAL_TIMEOUT);
    loop {
        match batch::dial_group(
            inner,
            runtime,
            flow,
            decision.clone(),
            dst.clone(),
            upstream.clone(),
            &mut retry,
        )
        .await
        {
            Ok(result) => return Ok(result),
            Err(failed) => {
                if !Outbounds::smart_retryable(&failed.error) {
                    return Err(failed);
                }
                let Some(next) = retry.next(&runtime.outbounds, flow, &decision).await else {
                    return Err(failed);
                };
                decision = next;
            }
        }
    }
}
mod batch;
#[cfg(test)]
pub(crate) mod tests {
    mod attached;

    use super::*;
    use crate::runtime::Tunnel;
    use crate::sniff::{Dispatcher, DispatcherConfig};
    use crate::table::ConnTable;
    use crate::udp::tests::lifecycle::{GateOutbound, test_runtime_with_profile};
    use concord_common::{DialCx, NullSink, Outbound, OutboundInfo, PacketSession};
    use concord_group::{DelayTarget, DelayTest, TestUrl};
    use concord_net::LoopbackGuard;
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
    use tokio::sync::{mpsc, oneshot};

    thread_local! {
        pub(crate) static BEFORE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    type PendingDial = oneshot::Sender<io::Result<DuplexStream>>;

    async fn next_dial(pending: &mut mpsc::UnboundedReceiver<PendingDial>) -> PendingDial {
        tokio::time::timeout(DIAL_TIMEOUT, pending.recv())
            .await
            .expect("expected the tunnel to start a dial")
            .unwrap()
    }

    struct SlowConnect {
        direct: Arc<GateOutbound>,
        pending: Option<mpsc::UnboundedSender<PendingDial>>,
    }

    #[async_trait::async_trait]
    impl Outbound for SlowConnect {
        fn info(&self) -> &OutboundInfo {
            self.direct.info()
        }

        async fn connect(&self, _: &DialCx<'_>, dst: &Address) -> io::Result<BoxStream> {
            if dst.port() != 80
                && let Some(pending) = &self.pending
            {
                let (accept, stream) = oneshot::channel();
                pending.send(accept).unwrap();
                return Ok(Box::new(stream.await.unwrap()?));
            }
            let (stream, mut peer) = tokio::io::duplex(1024);
            if dst.port() == 80 {
                tokio::spawn(async move {
                    peer.read_u8().await.unwrap();
                    peer.write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                        .await
                        .unwrap();
                });
            } else {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
            Ok(Box::new(stream))
        }

        async fn associate(
            &self,
            _: &DialCx<'_>,
            _: &Address,
        ) -> io::Result<Arc<dyn PacketSession>> {
            unreachable!()
        }
    }

    async fn smart_tunnel(
        pending: Option<mpsc::UnboundedSender<PendingDial>>,
    ) -> (Tunnel, Arc<Runtime>) {
        smart_tunnel_with(pending, "").await
    }

    async fn smart_tunnel_with(
        pending: Option<mpsc::UnboundedSender<PendingDial>>,
        options: &str,
    ) -> (Tunnel, Arc<Runtime>) {
        let table = ConnTable::new(Arc::new(NullSink), crate::test_tasks());
        let tunnel =
            Tunnel::with_udp_flows(table, LoopbackGuard::new(false), crate::test_tasks(), None);
        let profile = concord_config::load_str(
            &format!(
                "proxy-groups:
  - {{name: backup, type: select, proxies: [DIRECT]}}
  - {{name: s, type: smart, proxies: [DIRECT, backup], url: 'http://probe.test/'{options}}}
  - {{name: outer, type: smart, proxies: [s, backup], url: 'http://probe.test/'}}
rules: ['DOMAIN,nested.org,outer', 'MATCH,s']"
            ),
            &Default::default(),
        )
        .unwrap();
        let runtime = test_runtime_with_profile(
            &tunnel,
            tunnel.inner(),
            Arc::new(SlowConnect {
                direct: GateOutbound::direct(false),
                pending,
            }),
            Dispatcher::new(DispatcherConfig::default()),
            profile,
        );
        let probe = DelayTest::new(
            Some(runtime.outbounds.clone()),
            TestUrl::new("http://probe.test/").unwrap(),
            Default::default(),
            Duration::from_secs(5),
        );
        for name in ["DIRECT", "backup", "s"] {
            assert_eq!(probe.run(&DelayTarget::Named, name).await.value, 1);
        }
        tunnel.set_live(Default::default());
        (tunnel, runtime)
    }

    #[tokio::test(start_paused = true)]
    async fn two_slow_successful_tunnel_dials_change_the_next_sites_first_choice() {
        let (tunnel, runtime) = smart_tunnel(None).await;
        for (site, expected) in [
            ("x.org", "DIRECT"),
            ("y.org", "DIRECT"),
            ("z.org", "backup"),
        ] {
            let mut flow = crate::inner::inner_flow(&Address::new(site, 443), Network::Tcp, None);
            let (_, decision, _) =
                crate::tcp::dial_traced(tunnel.inner(), &runtime, &mut flow, &Default::default())
                    .await
                    .map_err(|failed| failed.error)
                    .unwrap();
            assert_eq!(
                &*runtime.outbounds.smart_member(&decision.chain).unwrap(),
                expected
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_still_pending_at_network_change_cannot_lend_its_reply_to_the_new_site() {
        let (send, mut pending) = mpsc::unbounded_channel();
        let (tunnel, runtime) = smart_tunnel(Some(send)).await;
        let group = runtime.outbounds.group("s").unwrap();
        let outer = runtime.outbounds.group("outer").unwrap();
        let mut meta =
            crate::inner::inner_flow(&Address::new("nested.org", 443), Network::Tcp, None).meta;
        meta.inbound.kind = concord_common::InboundKind::Socks5;
        let start = || {
            let inner = tunnel.inner().clone();
            let meta = meta.clone();
            tokio::spawn(async move {
                let (mut client, stream) = tokio::io::duplex(64);
                client.write_u8(TLS_RECORD).await.unwrap();
                client.shutdown().await.unwrap();
                crate::tcp::handle(inner, meta, Box::new(stream), None, None).await;
                assert_eq!(client.read_u8().await.unwrap(), 1);
            })
        };
        let answer = |accept: PendingDial, ms| async move {
            let (mut peer, stream) = tokio::io::duplex(64);
            accept.send(Ok(stream)).unwrap();
            assert_eq!(peer.read_u8().await.unwrap(), TLS_RECORD);
            tokio::time::advance(Duration::from_millis(ms)).await;
            peer.write_u8(1).await.unwrap();
        };
        let old = start();
        let delayed = next_dial(&mut pending).await;
        runtime.outbounds.network_changed();
        let fresh = start();
        answer(next_dial(&mut pending).await, 50).await;
        fresh.await.unwrap();
        answer(delayed, 900).await;
        old.await.unwrap();
        for (expected, enclosing) in [("DIRECT", "s"), ("backup", "backup")] {
            let next = start();
            answer(next_dial(&mut pending).await, 900).await;
            next.await.unwrap();
            assert_eq!(group.now(&meta), expected);
            assert_eq!(outer.now(&meta), enclosing);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_retry_books_the_connect_time_on_the_winning_chain_in_both_smart_groups() {
        let (send, mut pending) = mpsc::unbounded_channel();
        let (tunnel, runtime) = smart_tunnel(Some(send)).await;
        let mut flow =
            crate::inner::inner_flow(&Address::new("nested.org", 443), Network::Tcp, None);
        let live = runtime.live();
        let dial = crate::tcp::dial_traced(tunnel.inner(), &runtime, &mut flow, &live);
        let (result, ()) = tokio::join!(dial, async {
            let first = next_dial(&mut pending).await;
            first
                .send(Err(io::ErrorKind::ConnectionRefused.into()))
                .unwrap();
            let retry = next_dial(&mut pending).await;
            tokio::time::advance(Duration::from_millis(100)).await;
            retry.send(Ok(tokio::io::duplex(64).0)).unwrap();
        });
        let (_, decision, _) = result.map_err(|failed| failed.error).unwrap();
        let chain = &decision.chain;
        assert_eq!(
            chain.iter().map(AsRef::as_ref).collect::<Vec<_>>(),
            ["DIRECT", "backup", "s", "outer"]
        );
        let budget = |chain: &[Arc<str>]| {
            runtime
                .outbounds
                .smart_attempt_budget(chain, &flow.meta, None, &[])
        };
        assert_eq!(budget(chain), Some(Duration::from_secs(1)));
        assert_eq!(budget(&chain[2..]), Some(Duration::from_secs(1)));
        assert_eq!(budget(&[chain[0].clone(), chain[2].clone()]), None);
    }

    async fn choice_after_a_refused_dial(network_changes: bool) -> String {
        let (send, mut pending) = mpsc::unbounded_channel();
        let (tunnel, runtime) = smart_tunnel_with(Some(send), ", max-failed-times: 1").await;
        let mut flow = crate::inner::inner_flow(&Address::new("x.org", 443), Network::Tcp, None);
        let live = runtime.live();
        let dial = crate::tcp::dial_traced(tunnel.inner(), &runtime, &mut flow, &live);
        let (result, ()) = tokio::join!(dial, async {
            let first = next_dial(&mut pending).await;
            if network_changes {
                runtime.outbounds.network_changed();
            }
            first
                .send(Err(io::ErrorKind::ConnectionRefused.into()))
                .unwrap();
            let retry = next_dial(&mut pending).await;
            retry.send(Ok(tokio::io::duplex(64).0)).unwrap();
        });
        assert!(result.is_ok());
        let fresh = crate::inner::inner_flow(&Address::new("fresh.org", 443), Network::Tcp, None);
        runtime.outbounds.group("s").unwrap().now(&fresh.meta)
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_dial_ejects_the_member() {
        assert_eq!(choice_after_a_refused_dial(false).await, "backup");
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_refused_after_the_network_changed_is_not_booked() {
        assert_eq!(choice_after_a_refused_dial(true).await, "DIRECT");
    }

    async fn choice_after_a_dial_outran_its_budget(network_changes: bool) -> String {
        let (send, mut pending) = mpsc::unbounded_channel();
        let (tunnel, runtime) = smart_tunnel_with(Some(send), ", max-failed-times: 1").await;
        let live = runtime.live();
        let mut flow = crate::inner::inner_flow(&Address::new("x.org", 443), Network::Tcp, None);
        let dial = crate::tcp::dial_traced(tunnel.inner(), &runtime, &mut flow, &live);
        let (result, ()) = tokio::join!(dial, async {
            let sample = next_dial(&mut pending).await;
            tokio::time::advance(Duration::from_millis(100)).await;
            sample.send(Ok(tokio::io::duplex(64).0)).unwrap();
        });
        assert!(result.is_ok());
        let mut flow = crate::inner::inner_flow(&Address::new("y.org", 443), Network::Tcp, None);
        let dial = crate::tcp::dial_traced(tunnel.inner(), &runtime, &mut flow, &live);
        let (result, ()) = tokio::join!(dial, async {
            let _outlasted = next_dial(&mut pending).await;
            let retry = next_dial(&mut pending).await;
            if network_changes {
                runtime.outbounds.network_changed();
            }
            retry.send(Ok(tokio::io::duplex(64).0)).unwrap();
        });
        assert!(result.is_ok());
        let fresh = crate::inner::inner_flow(&Address::new("fresh.org", 443), Network::Tcp, None);
        runtime.outbounds.group("s").unwrap().now(&fresh.meta)
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_that_outran_its_budget_ejects_the_member_once_another_connects() {
        assert_eq!(choice_after_a_dial_outran_its_budget(false).await, "backup");
    }

    #[tokio::test(start_paused = true)]
    async fn a_budget_timeout_settled_after_the_network_changed_is_not_booked() {
        assert_eq!(choice_after_a_dial_outran_its_budget(true).await, "DIRECT");
    }

    fn outcome(end: RelayEnd, first_finished: Option<Direction>) -> RelayOutcome {
        RelayOutcome {
            upload: 10,
            download: 20,
            end,
            first_finished,
        }
    }

    #[test]
    fn remote_finishing_first_is_reported() {
        let end = flow_end(
            &outcome(RelayEnd::Eof, Some(Direction::Download)),
            SystemTime::now(),
        );
        assert_eq!(end.download, 20);
        assert_eq!(end.remote_first, Some(true));
        assert!(!end.cancelled);
    }

    #[test]
    fn local_finishing_first_is_reported() {
        let end = flow_end(
            &outcome(RelayEnd::Eof, Some(Direction::Upload)),
            SystemTime::now(),
        );
        assert_eq!(end.remote_first, Some(false));
    }

    #[test]
    fn a_cancelled_relay_has_no_direction() {
        let end = flow_end(&outcome(RelayEnd::Cancelled, None), SystemTime::now());
        assert_eq!(end.remote_first, None);
        assert!(end.cancelled);
    }

    #[test]
    fn an_attached_relay_reports_no_direction() {
        let end = flow_end(
            &outcome(RelayEnd::Error(io::Error::other("reset")), None),
            SystemTime::now(),
        );
        assert_eq!(end.remote_first, None);
        assert!(!end.cancelled);
    }

    #[test]
    fn only_a_tls_hello_or_an_http_request_calls_for_an_answer() {
        assert_eq!(patience(&[0x16, 3, 1], 8443), Some(TLS_PATIENCE));
        for head in [
            &b"GET / HTTP/1.1\r\n"[..],
            b"OPTIONS * HTTP/1.1\r\n",
            b"POST http://a.test/ HTTP/1.1\r\n",
            b"PRI * HTTP/2.0\r\n",
        ] {
            assert_eq!(patience(head, 8080), Some(HTTP_PATIENCE));
        }
        assert_eq!(patience(b"", 80), Some(HTTP_PATIENCE));
        for (head, port) in [
            (&b""[..], 8080),
            (b"SSH-2.0-x\r\n", 22),
            (b"EHLO a\r\n", 25),
            (b"USER a b c d\r\n", 6667),
            (b"GET", 8080),
            (b"\x00\x01", 80),
        ] {
            assert_eq!(patience(head, port), None, "{head:?}");
        }
    }

    #[test]
    fn the_attempt_deadline_is_the_shorter_of_budget_and_overall() {
        let started = Instant::now();
        let overall = started + Duration::from_secs(5);
        assert_eq!(
            attempt_deadline(started, overall, Some(Duration::from_secs(2))),
            started + Duration::from_secs(2)
        );
        assert_eq!(
            attempt_deadline(started, overall, Some(Duration::from_secs(9))),
            overall
        );
        assert_eq!(attempt_deadline(started, overall, None), overall);
    }

    #[test]
    fn only_a_timeout_at_a_shortened_deadline_is_slow_not_broken() {
        let now = Instant::now();
        let overall = now + Duration::from_secs(5);
        let timed_out = io::Error::from(io::ErrorKind::TimedOut);
        let refused = io::Error::from(io::ErrorKind::ConnectionRefused);
        let early = now + Duration::from_secs(1);
        let later = early + Duration::from_millis(1);
        assert!(budget_ran_out(&timed_out, early, overall, later));
        assert!(!budget_ran_out(&timed_out, overall, overall, overall));
        assert!(!budget_ran_out(&timed_out, early, overall, now));
        assert!(!budget_ran_out(&refused, early, overall, later));
    }
}
