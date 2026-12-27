// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
impl Worker {
    fn maintenance(&mut self, minute: u64) {
        let Some(out) = self.out.upgrade() else {
            return;
        };
        let at = self.learning.time();
        for (name, mutex) in &self.learning.state.groups {
            let Some(group) = out.group(name) else {
                continue;
            };
            let members = group.members();
            let mut r = lock(mutex);
            if !self.learning.current_generation() {
                return;
            }
            if r.cleanup_due(at) {
                r.clean(at);
            }
            if minute % 15 == 5 {
                r.prefetch(at, |node| members.find(node).is_some());
                self.changes += 1;
            }
            if minute % 30 == 15
                && let Some(jobs) = self.probes.as_mut()
            {
                for (site, map) in &r.answer_hosts {
                    let Some(status) = r
                        .hosts
                        .get(&crate::smart::store::Records::scope(site, false))
                    else {
                        continue;
                    };
                    for (node, host) in map {
                        if status
                            .get(node)
                            .is_some_and(|h| h.code == 2 && h.until > at && h.until - at <= 72000)
                            && members.find(node).is_some()
                            && !r.throttle.held(host, at)
                            && rand::random::<bool>()
                        {
                            jobs.launch(
                                &exits::Subject {
                                    group: name.clone(),
                                    node: node.clone(),
                                    host: host.clone(),
                                    site: site.clone(),
                                    target: site.clone(),
                                    prefer: self.learning.prefer_asn(name),
                                },
                                exits::Kind::Status,
                            );
                        }
                    }
                }
            }
            if minute % 10 == 5 && r.flood.1 < FLOOD {
                r.stability.retain(|n, _| members.find(n).is_some());
                for n in members.nodes() {
                    if !n.health().alive_for(group.url()) {
                        continue;
                    }
                    let delays = n.health().smart_delays(group.url());
                    if delays.is_empty() {
                        continue;
                    }
                    let (anomaly, unstable, _, grade) = ranking::mad(&delays);
                    let (previous, until) = r.stability.entry(n.name().clone()).or_default();
                    if anomaly
                        || unstable
                        || (*previous > 0 && grade > *previous)
                        || (*previous <= 2 && grade > 2)
                    {
                        *until = at + crate::smart::store::UNSTABLE;
                    }
                    if grade > 0 {
                        *previous = grade;
                    }
                    self.changes += 1;
                }
            }
        }
    }

    pub(super) async fn run(mut self, mut rx: mpsc::Receiver<Event>, stop: CancellationToken) {
        let mut batch = Vec::with_capacity(64);
        let mut tick = tokio::time::interval(Duration::from_secs(300));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        tick.tick().await;
        let mut minute = 0;
        let mut threshold = 50;
        let mut next_save = std::time::Instant::now();
        let mut memory = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(300),
        );
        memory.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            let mut finish = false;
            let mut flush = false;
            let mut adjust = false;
            tokio::select! {
                _ = stop.cancelled() => {
                    rx.close();
                    finish = true;
                    while let Ok(event) = rx.try_recv() { batch.push(event); }
                }
                _ = tick.tick() => flush = true, _=memory.tick()=>adjust=true,
                n = rx.recv_many(&mut batch, 64) => if n == 0 { finish = true },
            }
            let result = tokio::task::spawn_blocking(move || {
                for event in batch.drain(..) {
                    survive("feedback", || self.handle(event));
                }
                if flush {
                    minute += 5;
                    survive("maintenance", || self.maintenance(minute));
                }
                if adjust {
                    let pressure = concord_platform::smart_memory_pressure();
                    for data in self.learning.state.groups.values() {
                        threshold = lock(data).adjust(pressure);
                    }
                }
                if finish
                    || flush
                    || (self.changes >= threshold && std::time::Instant::now() >= next_save)
                {
                    // Bound full-snapshot rewrites on busy relays, including repeated I/O failures.
                    next_save = std::time::Instant::now() + Duration::from_secs(30);
                    if self.changes > 0 {
                        match self.learning.state.save(&self.home) {
                            Ok(()) => self.changes = 0,
                            Err(e) => {
                                self.changes = 1;
                                tracing::warn!(error=%e,"Smart checkpoint failed");
                            }
                        }
                    }
                    if let Err(e) = lock(&self.csv).flush() {
                        tracing::warn!(error=%e,"Smart collector flush failed");
                    }
                    let dropped = self.learning.dropped.swap(0, Ordering::Relaxed);
                    if dropped > 0 {
                        tracing::warn!(dropped, "Smart feedback queue full");
                    }
                }
                (self, batch, threshold, next_save)
            })
            .await;
            let Ok(next) = result else { break };
            if finish {
                break;
            }
            (self, batch, threshold, next_save) = next;
        }
    }
    fn backfill(&mut self, name: Arc<str>, site: String) {
        if let Some(group) = self.out.upgrade().and_then(|o| o.group(&name))
            && let Some(m) = self.learning.state.groups.get(&name)
            && let Some(jobs) = self.probes.as_mut()
        {
            let mut r = lock(m);
            if !self.learning.current_generation() {
                return;
            }
            let at = self.learning.time();
            let mut remaining =
                4096usize.saturating_sub(r.sites.values().map(|s| s.labels.len()).sum::<usize>());
            let crate::smart::store::Records {
                sites,
                exits,
                throttle,
                ..
            } = &mut *r;
            if let Some(w) = sites.get_mut(&site)
                && !throttle.held(&w.host, at)
            {
                let prefer = self.learning.prefer_asn(&name);
                let members = group.members();
                if members
                    .nodes()
                    .iter()
                    .any(|n| w.suspect(n.name(), exits.get(n.name()), prefer, at))
                {
                    for n in members.nodes() {
                        if remaining == 0 {
                            break;
                        }
                        if w.due(n.name(), at) {
                            let sub = exits::Subject {
                                host: w.host.clone(),
                                group: name.clone(),
                                node: n.name().clone(),
                                site: site.clone(),
                                target: site.clone(),
                                prefer,
                            };
                            if !jobs.launch(&sub, exits::Kind::Trace) {
                                break;
                            }
                            w.begin_trace(n.name(), at);
                            remaining -= 1;
                        }
                    }
                }
            }
        }
    }
    pub(super) fn handle(&mut self, event: Event) {
        let unanswered = matches!(event, Event::NoReply(..));
        let (epoch, r, metrics) = match event {
            Event::Refresh(name, key) => {
                if let Some(m) = self.learning.state.groups.get(&name) {
                    let members = self
                        .out
                        .upgrade()
                        .and_then(|o| o.group(&name))
                        .map(|g| g.members());
                    let mut records = lock(m);
                    if !self.learning.current_generation() {
                        return;
                    }
                    records.refresh(key, self.learning.time(), |node| {
                        members.as_ref().is_some_and(|m| m.find(node).is_some())
                    });
                }
                return;
            }
            Event::Probe(epoch, answer) => return self.answer(epoch, *answer),
            Event::Backfill(name, site) => return self.backfill(name, site),
            Event::Opened(epoch, r) | Event::NoReply(epoch, r) => (epoch, r, None),
            Event::Closed(epoch, r, m, failed) => (epoch, r, Some((m, failed))),
            Event::Failed(epoch, g, n, s) => return self.record(epoch, &g, &n, *s, false, None),
        };
        if r.end().is_some_and(|e| e.reason == EndReason::Core) {
            return;
        }
        let meta = &r.meta;
        let raw = raw_host(meta);
        let ip = meta.dst_ip.map(|ip| ip.to_string()).unwrap_or_default();
        let context = meta.inbound.smart_destination.as_deref();
        let mut s = Sample {
            rule_count: context.map_or(0, |ctx| ctx.rule_count),
            asn_ip: context.and_then(|ctx| ctx.asn_ip),
            inner: meta.inbound.kind == concord_common::InboundKind::Inner,
            unanswered,
            raw_host: raw.into(),
            host: target::wildcard(raw, &ip),
            ip,
            port: meta.dst_port,
            udp: meta.network == Network::Udp,
            rule: target::rule(&r.rule, &r.rule_payload),
            asn: meta.dst_asn.clone(),
            country: meta
                .dst_geoip
                .as_ref()
                .and_then(|v| v.first())
                .cloned()
                .unwrap_or_default(),
            raw_geo: meta
                .dst_geoip
                .as_ref()
                .map(|v| v.join(","))
                .unwrap_or_default(),
            ..Default::default()
        };
        if let Some((m, failed)) = metrics {
            s.peak = m.peak;
            s.latency_ms = m.latency;
            s.patience = m.patience;
            if !s.udp
                && let Some((sent, retrans)) = m.window
                && sent > 0
            {
                s.window = m.window;
                s.loss = (retrans as f64 / sent as f64).min(1.);
            }
            if let (Some(a), Some(b)) = (
                r.timing.get(ConnStep::DialStart),
                r.timing.get(ConnStep::DialEnd),
            ) {
                s.connect_ms = u64::from(b.saturating_sub(a) / 1000);
            }
            if let Some(ms) = m.dial_ms {
                s.connect_ms = ms;
            }
            s.minutes = r
                .end()
                .map(|e| e.at)
                .unwrap_or_else(SystemTime::now)
                .duration_since(r.start)
                .unwrap_or_default()
                .as_millis() as f64
                / 60000.;
            s.upload = r.upload.load(Ordering::Relaxed) as f64 / 1048576.;
            s.download = r.download.load(Ordering::Relaxed) as f64 / 1048576.;
            s.reset = failed && reset_when_done(&r, &m);
            s.failed = failed && !s.reset;
        }
        if let [node, group] = r.chains.as_ref() {
            return self.record(epoch, group, node, s, metrics.is_none(), Some(&r));
        }
        for pair in r.chains.windows(2) {
            if let [node, group] = pair
                && self.learning.policies.contains_key(group)
            {
                self.record(epoch, group, node, s.clone(), metrics.is_none(), Some(&r));
            }
        }
    }
}
