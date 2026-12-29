// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::smart::{
    response::{Action, Verdict},
    store::Records,
};
impl Jobs {
    pub(super) fn new(shared: &Shared, learning: &Learning, stop: CancellationToken) -> Self {
        Self {
            tasks: shared.tasks.clone(),
            stop,
            fetcher: shared.fetcher.clone(),
            geo: learning.geo.get().cloned(),
            sender: learning.sender.clone(),
            epoch: learning.epoch.clone(),
            responses: Arc::new(tokio::sync::Semaphore::new(4)),
            traces: Arc::new(tokio::sync::Semaphore::new(2)),
            bucket: Default::default(),
        }
    }
    pub(super) fn launch(&mut self, subject: &exits::Subject, kind: exits::Kind) -> bool {
        let status = kind.is_status();
        if !matches!(kind, exits::Kind::Node) && !exits::probe_host(&subject.host) {
            return false;
        }
        let pool = if status {
            &self.responses
        } else {
            &self.traces
        };
        let Ok(permit) = pool.clone().try_acquire_owned() else {
            return false;
        };
        if status
            && !self.bucket.take(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as u64,
            )
        {
            return false;
        }
        let epoch = self.epoch.load(Ordering::Relaxed);
        let subject = subject.clone();
        let stop = self.stop.clone();
        let sender = self.sender.clone();
        let geo = self.geo.clone();
        let fetcher = self.fetcher.clone();
        self.tasks.spawn(async move {
            let _permit = permit;
            let request = exits::probe(&subject, kind, fetcher, geo);
            let answer = tokio::select! {
                _ = stop.cancelled() => return,
                result = tokio::time::timeout(Duration::from_secs(8), request) => match result {
                    Ok(answer) => answer,
                    Err(_) if status => exits::Answer::Verdict(crate::smart::response::error(
                        &concord_download::FetchError::new(
                            concord_download::FetchErrorKind::Timeout, "deadline".to_owned(),
                        ),
                    )),
                    Err(_) => exits::Answer::Miss(false),
                }
            };
            let _ = sender
                .send(Event::Probe(epoch, Box::new((subject, kind, answer))))
                .await;
        });
        true
    }
}
impl Worker {
    pub(super) fn answer(&mut self, epoch: u64, (sub, kind, answer): ProbeResult) {
        let exits::Answer::Verdict(v) = answer else {
            return self.apply(epoch, (sub, kind, answer));
        };
        let v = kind.filter_verdict(v);
        if matches!(kind, exits::Kind::AfterData) && v.action == Action::Ignore {
            return;
        }
        for (sub, kind, v) in self.compare(epoch, sub, kind, v) {
            self.apply(epoch, (sub, kind, exits::Answer::Verdict(v)));
        }
    }
    /// The verdicts that count now that this one is in. A refusal waits for another member's
    /// answer and is dropped when the site refuses them too.
    fn compare(
        &mut self,
        epoch: u64,
        sub: exits::Subject,
        kind: exits::Kind,
        v: Verdict,
    ) -> Vec<(exits::Subject, exits::Kind, Verdict)> {
        let Some(out) = self.out.upgrade() else {
            return Vec::new();
        };
        let Some(group) = out.group(&sub.group) else {
            return Vec::new();
        };
        let members = group.members();
        let control = matches!(kind, exits::Kind::Control);
        // Looks into nested groups, so it runs before any record is locked.
        let mut candidates: Vec<Arc<str>> = if v.action != Action::Reachable
            && (control || v.unproven || v.action == Action::Record)
        {
            members
                .nodes()
                .iter()
                .filter(|n| {
                    *n.name() != sub.node
                        && n.health().alive_for(group.url())
                        && out.always_proxied(n)
                })
                .map(|n| n.name().clone())
                .collect()
        } else {
            Vec::new()
        };
        let Some(m) = self.learning.state.groups.get(&sub.group) else {
            return Vec::new();
        };
        let _guard = lock(&self.learning.state.update);
        if !self.learning.accepts(epoch) {
            return Vec::new();
        }
        let mut r = lock(m);
        let at = self.learning.time();
        let limit = (members.nodes().len() / 3).max(2);
        if !control {
            r.throttle.finish(&sub.site, &sub.node, v, at);
        }
        if members.find(&sub.node).is_none()
            || self.selections.get(&sub.group).is_some()
            || r.blocked(&sub.site, false, limit, at)
        {
            return Vec::new();
        }
        let v = Verdict {
            comparison: control && v.action != Action::Reachable,
            ..v
        };
        let judged = r.throttle.judge(&sub, v, control, at);
        // A control the site refused while serving others is refused like any member.
        let own = if v.action == Action::Reachable {
            kind
        } else {
            exits::Kind::Status
        };
        let counted: Vec<_> = judged
            .own
            .then(|| (sub.clone(), own, v))
            .into_iter()
            .chain(
                judged
                    .others
                    .into_iter()
                    .map(|(sub, v)| (sub, exits::Kind::Status, v)),
            )
            .collect();
        if !judged.compare {
            return counted;
        }
        candidates.retain(|name| !r.status(&sub.site, &sub.target, name, false, at));
        // A refusal by region is best compared with an exit known to be elsewhere.
        let region = |name: &str| r.exits.get(name).map_or("", |l| l.region.as_str());
        let here = region(&sub.node);
        candidates.sort_by_key(|name| {
            let there = region(name);
            here.is_empty() || there.is_empty() || there == here
        });
        if let Some(node) = r.throttle.next_control(&sub.host, &candidates) {
            let other = exits::Subject {
                node,
                ..sub.clone()
            };
            if !self
                .probes
                .as_mut()
                .is_some_and(|j| j.launch(&other, exits::Kind::Control))
            {
                r.throttle.skip_control(&other.host, &other.node);
            }
            return counted;
        }
        for spared in r.throttle.settle(&sub.host, at).unwrap_or_default() {
            let scope = Records::scope(&spared.site, false);
            if let Some(map) = r.hosts.get_mut(&scope)
                && map.get(&spared.node).is_some_and(|f| f.code == 2)
            {
                map.remove(&spared.node);
                if let Some(map) = r.answer_hosts.get_mut(&spared.site) {
                    map.remove(&spared.node);
                }
                self.changes += 1;
            }
        }
        counted
    }
    fn apply(&mut self, epoch: u64, (sub, kind, answer): ProbeResult) {
        let exits::Subject {
            group: g,
            node,
            site,
            target: _,
            host: _,
            prefer,
        } = &sub;
        let Some(group) = self.out.upgrade().and_then(|o| o.group(g)) else {
            return;
        };
        let members = group.members();
        let Some(m) = self.learning.state.groups.get(g) else {
            return;
        };
        let _guard = lock(&self.learning.state.update);
        if !self.learning.accepts(epoch) {
            return;
        }
        let mut r = lock(m);
        let at = self.learning.time();
        let limit = (members.nodes().len() / 3).max(2);
        if let exits::Answer::Verdict(v) = answer {
            if v.comparison && v.silent()
                || v.action == Action::Ignore && !v.unproven
                || members.find(node).is_none()
                || self.selections.get(g).is_some()
                || r.blocked(site, false, limit, at)
            {
                return;
            }

            if !Self::record_verdict(&mut r, &sub, kind, v, at, limit, &mut self.changes) {
                return;
            }
            Self::localize(&mut r, &sub, v, at, &mut self.probes);
            return;
        }
        if members.find(node).is_none() {
            return;
        }
        if matches!(kind, exits::Kind::Node) {
            if let exits::Answer::Label(l) = answer {
                r.exits.insert(node.clone(), l);
            } else if let Some(l) = r.exits.get_mut(node) {
                l.tried = at;
            }
            self.changes += 1;
        } else if let Some(w) = r.sites.get_mut(site) {
            w.complete(node, answer, at);
        }
        let fallback = r.exits.get(node).cloned();
        let mut reset = Vec::new();
        for (name, w) in &mut r.sites {
            if let Some(&(control, time)) = w.held.get(node)
                && w.label(node, fallback.as_ref()).is_some()
                && !w.tracing(node)
            {
                w.held.remove(node);
                if at.saturating_sub(time) <= 600
                    && w.apply(node, fallback.as_ref(), control, *prefer, at)
                {
                    reset.push(name.clone());
                }
            }
        }
        for site in reset {
            r.drop_exit_pins(&site);
        }
    }

    fn record_verdict(
        r: &mut Records,
        sub: &exits::Subject,
        kind: exits::Kind,
        v: Verdict,
        at: u64,
        limit: usize,
        changes: &mut usize,
    ) -> bool {
        let exits::Subject {
            site,
            node,
            target: key,
            host,
            ..
        } = sub;
        if v.unproven {
            r.mark_failure(crate::smart::store::FailureEvent {
                site,
                target: key,
                node,
                code: 6,
                udp: false,
                now: at,
                max: 1,
                limit,
            });
            if r.status(key, key, node, false, at) {
                r.unpin_target(key, false, node);
            }
            *changes += 1;
            return false;
        }
        let scope = Records::scope(site, false);
        // An auxiliary refusal may have waited for several other probes. Recheck
        // here so it cannot replace a traffic failure learned in the meantime.
        if v.comparison
            && r.hosts
                .get(&scope)
                .and_then(|m| m.get(node))
                .is_some_and(|f| f.has_traffic_evidence(at))
        {
            return false;
        }
        if matches!(kind, exits::Kind::Control) {
            // It carried no traffic, so its own failures stand.
        } else if v.action == Action::Reachable {
            if let Some(map) = r.answer_hosts.get_mut(site) {
                map.remove(node);
            }
            if let Some(map) = r.hosts.get_mut(&scope) {
                map.remove(node);
            }
        } else if r.hosts.len() < 4096 || r.hosts.contains_key(&scope) {
            r.hosts
                .entry(scope)
                .or_default()
                .entry(node.clone())
                .or_default()
                .record(
                    2,
                    at,
                    false,
                    1,
                    (v.ttl
                        + Duration::from_nanos(u64::from(
                            SystemTime::now()
                                .duration_since(UNIX_EPOCH)
                                .unwrap_or_default()
                                .subsec_nanos(),
                        )))
                    .as_secs(),
                );
            r.answer_hosts
                .entry(site.clone())
                .or_default()
                .insert(node.clone(), host.clone());
            if r.status(key, key, node, false, at) {
                // The HTTPS verdict belongs to the TCP scope above.
                r.unpin_target(key, false, node);
            }
        }
        *changes += 1;

        true
    }
    fn localize(
        r: &mut Records,
        sub: &exits::Subject,
        v: Verdict,
        at: u64,
        probes: &mut Option<Jobs>,
    ) {
        let exits::Subject {
            site,
            node,
            host,
            prefer,
            ..
        } = sub;
        if r.sites.len() >= 4096 && !r.sites.contains_key(site) {
            return;
        }
        let fallback = r.exits.get(node).cloned();
        let capacity = r.sites.values().map(|w| w.labels.len()).sum::<usize>() < 4096;
        let w = r.sites.entry(site.clone()).or_default();
        w.updated = at;
        if v.regional() || v.control {
            w.host = host.clone();
            let missing = w.label(node, None).is_none();
            if w.due(node, at)
                && (capacity || w.labels.contains_key(node))
                && probes
                    .as_mut()
                    .is_some_and(|j| j.launch(sub, exits::Kind::Trace))
            {
                w.begin_trace(node, at);
                if missing {
                    w.held.insert(node.clone(), (v.control, at));
                    return;
                }
            }
            if missing
                && fallback
                    .as_ref()
                    .is_none_or(|l| l.region.is_empty() && l.asn.is_empty())
            {
                if w.held.len() < 4096 {
                    w.held.insert(node.clone(), (v.control, at));
                }
                return;
            }
            if w.apply(node, fallback.as_ref(), v.control, *prefer, at) {
                r.drop_exit_pins(site);
            }
        } else if v.action == Action::Reachable
            && let Some(label) = w.label(node, fallback.as_ref()).cloned()
        {
            w.clear(&label, *prefer);
        }
    }
}
