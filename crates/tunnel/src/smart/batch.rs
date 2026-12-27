use super::*;
use std::pin::Pin;
struct MissedDial {
    epoch: u64,
    chain: Box<[Arc<str>]>,
    elapsed: Duration,
}

struct Batch {
    round: usize,
    overall: Instant,
    start: Instant,
    estimate: Option<Duration>,
    wake: Instant,
    more: bool,
    cached: bool,
    outstanding: usize,
}
struct Race<'a> {
    first: Decision,
    tried: Vec<Arc<str>>,
    plan: Option<SmartRetries>,
    width: usize,
    overall: Instant,
    missed: Vec<MissedDial>,
    last: Option<(Decision, io::Error)>,
    attempt: Attempt<'a>,
}
type Slow = (Before, Instant, Duration, Box<[Arc<str>]>, OutboundKind);
type Completion = (
    usize,
    FlowState,
    Decision,
    Option<SmartFlow>,
    Option<Before>,
    Duration,
    io::Result<BoxStream>,
);
type Pending<F> = Vec<(Option<Slow>, Pin<Box<F>>)>;
impl Race<'_> {
    fn schedule(
        &mut self,
        flow: &FlowState,
        round: usize,
        has_pending: bool,
    ) -> Option<(Batch, Vec<Decision>)> {
        let out = &self.attempt.runtime.outbounds;
        let host = &flow.host;
        let Self {
            first: decision,
            tried,
            plan,
            width,
            overall,
            ..
        } = self;
        let (overall, width) = (*overall, *width);
        let total = plan.as_ref().map_or(1, SmartRetries::total).min(width);
        let pinned = plan.as_ref().is_none_or(|p| p.pinned);
        let bounds = SmartRetries::tcp_batch(total, round, pinned);
        let mut more = bounds.end < total && round + 1 < SmartRetries::MAX_ATTEMPTS;
        let mut routes = Vec::with_capacity(bounds.len());
        for index in bounds {
            if index == 0 {
                routes.push(decision.clone())
            } else if let Some(d) = plan
                .as_ref()
                .and_then(|p| next_route(out, flow, decision, p, tried))
            {
                routes.push(d)
            } else {
                more = false;
                break;
            }
        }
        let start = Instant::now();
        if start >= overall || (routes.is_empty() && !has_pending) {
            return None;
        }

        // A remembered winner can hide the rest of the group. Only look
        // beyond it after it stalls. A manual selection has no retry plan.
        let cached = round == 0 && total == 1 && pinned && plan.is_some();
        // The estimate schedules the next batch. Keep slow dials alive until
        // a sibling succeeds or the original tunnel deadline expires.
        let estimate = (more || cached)
            .then(|| {
                routes
                    .iter()
                    .filter_map(|d| {
                        out.smart_timeout(&d.chain, &flow.meta, host.as_deref())
                            .or_else(|| {
                                out.smart_attempt_budget(
                                    &d.chain,
                                    &flow.meta,
                                    host.as_deref(),
                                    tried,
                                )
                            })
                    })
                    .max()
            })
            .flatten();
        let budget = (more || cached).then(|| {
            let estimate = estimate.unwrap_or(Duration::from_secs(1));
            let rounds = (total.saturating_sub(tried.len()) + 1)
                .min(SmartRetries::MAX_ATTEMPTS - round)
                .max(2);
            estimate.min((overall - start) / rounds as u32)
        });
        let wake = attempt_deadline(start, overall, budget);
        Some((
            Batch {
                round,
                overall,
                start,
                estimate,
                wake,
                more,
                cached,
                outstanding: routes.len(),
            },
            routes,
        ))
    }
    fn confirm<F>(&self, flow: &FlowState, route: &Decision, pending: Pending<F>) {
        let out = &self.attempt.runtime.outbounds;
        for miss in &self.missed {
            out.smart_attempt_failed(
                miss.epoch,
                &miss.chain,
                &route.chain,
                &flow.meta,
                miss.elapsed,
            );
        }
        // As in native Smart, an independently successful
        // sibling corroborates a dial that outlived its budget.
        for (slow, _) in pending {
            if let Some((before, started, limit, chain, kind)) = slow
                && started.elapsed() >= limit
            {
                out.smart_attempt_failed(
                    before.epoch,
                    &chain,
                    &route.chain,
                    &flow.meta,
                    started.elapsed(),
                );
                self.attempt.report(
                    &chain,
                    kind,
                    &io::ErrorKind::TimedOut.into(),
                    started.elapsed(),
                    before,
                    true,
                );
            }
        }
    }
    async fn wait<F: Future<Output = Completion>>(
        &mut self,
        flow: &mut FlowState,
        pending: &mut Pending<F>,
        batch: Batch,
    ) -> Result<Option<Dialed>, FailedDial> {
        let out = &self.attempt.runtime.outbounds;
        let Batch {
            round,
            mut outstanding,
            mut wake,
            overall,
            more,
            cached,
            ..
        } = batch;
        let mut stop = None;
        while !pending.is_empty() {
            let ready = std::future::poll_fn(|cx| {
                for (i, (_, dial)) in pending.iter_mut().enumerate().rev() {
                    if let std::task::Poll::Ready(v) = dial.as_mut().poll(cx) {
                        return std::task::Poll::Ready((i, v));
                    }
                }
                std::task::Poll::Pending
            });
            let next = if stop.is_none() && wake < overall {
                timeout_at(wake, ready).await.map_err(io::Error::from)
            } else {
                Ok(ready.await)
            };
            let (i, (batch, mut state, route, tap, before, elapsed, result)) = match next {
                Ok(done) => done,
                Err(err) if budget_ran_out(&err, wake, overall, Instant::now()) => {
                    if cached {
                        self.plan = out.smart_retries(
                            &self.first.chain,
                            &flow.meta,
                            flow.host.as_deref(),
                            &self.tried,
                            true,
                        );
                        if self.plan.as_ref().is_none_or(|p| p.total() == 1) {
                            wake = overall;
                            continue;
                        }
                    }
                    break;
                }
                Err(err) => return Err(FailedDial::logged(flow, self.first.clone(), err)),
            };
            let (slow, _) = pending.swap_remove(i);
            match result {
                Ok(remote) => {
                    self.confirm(flow, &route, std::mem::take(pending));
                    state.smart_epoch = before.map(|b| b.epoch);
                    state.smart_dial_ms = Some(elapsed.as_millis() as u64);
                    *flow = state;
                    return Ok(Some(self.attempt.connected(remote, route, tap, elapsed)));
                }
                Err(err) if !Outbounds::smart_retryable(&err) => stop = Some((route, err)),
                Err(err) => {
                    if let Some(before) = before {
                        self.missed.push(MissedDial {
                            epoch: before.epoch,
                            chain: route.chain.clone(),
                            elapsed,
                        });
                        // A late dial that the overall deadline cut short proves nothing.
                        let fair = slow.map_or(FAIR_DIAL, |(_, _, limit, ..)| limit);
                        if Instant::now() < overall || elapsed >= fair {
                            self.attempt.report_failure(&route, &err, elapsed, before);
                        }
                    }
                    self.last = Some((route, err));
                    if batch == round {
                        outstanding -= 1;
                        // An older slow dial is still pending. Advance as soon
                        // as all members of the latest batch have failed.
                        if outstanding == 0 && more && stop.is_none() {
                            break;
                        }
                    }
                }
            }
        }
        if let Some((route, err)) = stop {
            return Err(FailedDial::logged(flow, route, err));
        }
        Ok(None)
    }
}
struct DialTarget<'a> {
    inner: &'a Inner,
    runtime: &'a Runtime,
    dst: Address,
    upstream: Option<Upstream<'a>>,
}
impl<'a> DialTarget<'a> {
    fn launch(
        &self,
        flow: &FlowState,
        mut route: Decision,
        site: Option<&Arc<str>>,
        batch: &Batch,
    ) -> (Option<Slow>, impl Future<Output = Completion> + use<'a>) {
        let (inner, runtime) = (self.inner, self.runtime);
        let out = &runtime.outbounds;
        let Batch {
            round,
            overall,
            start,
            estimate,
            ..
        } = *batch;
        let mut state = flow.clone();
        let mut dns = self.upstream.clone();
        let mut dst = self.dst.clone();
        let retry = round > 0;
        let tap = site.and_then(|site| out.smart_flow(&route.chain, site));
        let mut before = (!retry || dns.is_none()).then(|| Before::now(inner, out));
        // A speculative wake-up alone is not evidence against a node.
        // Keep the original network epoch, and never blame a DNS lookup.
        let slow = before.zip(estimate).map(|(before, limit)| {
            (
                before,
                start,
                limit,
                route.chain.clone(),
                route.leaf.info().kind,
            )
        });
        (slow, async move {
            let result: io::Result<BoxStream> = async {
                if retry && let Some(dns) = dns.as_mut() {
                    dst = match dns.aim(runtime, &mut state, &route) {
                        Some(t) => t,
                        None => timeout_at(overall, dns.lookup.lookup(&state.meta.dst)).await??,
                    };
                }
                before.get_or_insert_with(|| Before::now(inner, out));
                dial_once(runtime, &mut state, &mut route, &dst, overall).await
            }
            .await;
            (round, state, route, tap, before, start.elapsed(), result)
        })
    }
}
/// Stagger batches under one deadline. All dials are owned by this task,
/// so success or cancellation drops every unfinished sibling.
pub(super) async fn dial_group(
    inner: &Inner,
    runtime: &Runtime,
    flow: &mut FlowState,
    decision: Decision,
    dst: Address,
    upstream: Option<Upstream<'_>>,
    policy: &mut TunnelRetry,
) -> Result<Dialed, FailedDial> {
    let (overall, width) = (policy.deadline, policy.width());
    let out = &runtime.outbounds;
    let epoch = out.network_epoch();
    let site = Outbounds::smart_site(&flow.meta, flow.host.as_deref());
    let host = flow.host.clone();
    let attempt = Attempt {
        inner,
        runtime,
        site: site.as_deref(),
    };
    let tried: Vec<_> = out.smart_member(&decision.chain).into_iter().collect();
    // Internal callers have no outer retry to clear a cached winner
    // after an immediate refusal. Keep the first pick, but include its
    // alternatives in this call. A manual selection still has no plan.
    let internal = flow.meta.inbound.kind == concord_common::InboundKind::Inner;
    let plan = out.smart_retries(
        &decision.chain,
        &flow.meta,
        host.as_deref(),
        &tried,
        internal,
    );
    let mut race = Race {
        first: decision,
        tried,
        plan,
        width,
        overall,
        attempt,
        missed: Vec::new(),
        last: None,
    };
    let target = DialTarget {
        inner,
        runtime,
        dst,
        upstream,
    };
    let mut pending = Vec::new();
    for round in 0..SmartRetries::MAX_ATTEMPTS {
        let Some((batch, routes)) = race.schedule(flow, round, !pending.is_empty()) else {
            break;
        };
        let more = batch.more;
        // Reverse insertion preserves priority when the newest batch is polled first.
        for route in routes.into_iter().rev() {
            let (slow, dial) = target.launch(flow, route, site.as_ref(), &batch);
            pending.push((slow, Box::pin(dial)));
        }
        if let Some(winner) = race.wait(flow, &mut pending, batch).await? {
            return Ok(winner);
        }
        if pending.is_empty() && !more {
            break;
        }
    }
    let Race {
        first: decision,
        tried,
        last,
        ..
    } = race;
    out.smart_unpin(epoch, &decision.chain, &flow.meta, host.as_deref());
    policy.dialed(tried.len());
    let (route, err) = last.unwrap_or_else(|| (decision, io::ErrorKind::TimedOut.into()));
    Err(FailedDial::logged(flow, route, err))
}
