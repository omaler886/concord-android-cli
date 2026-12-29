// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::smart::{features::History, store::Records};
struct Observation<'a> {
    node: &'a Arc<str>,
    p: &'a Policy,
    record: Option<&'a Arc<ConnRecord>>,
    place: &'a str,
    key: &'a str,
    at: u64,
    start: u64,
    silent: bool,
    manual: bool,
}
impl Worker {
    /// Whether `node` is a Smart group that has a member left to try for `place`.
    fn can_move(&self, node: &str, place: &str, udp: bool, at: u64) -> bool {
        let Some(inner) = self.learning.state.groups.get(node) else {
            return false;
        };
        let Some(group) = self.out.upgrade().and_then(|o| o.group(node)) else {
            return false;
        };
        if self.selections.get(node).is_some() {
            return false;
        }
        let members = group.members();
        let records = lock(inner);
        let live = || {
            let nodes = members.nodes().iter();
            nodes.filter(|n| n.health().alive_for(group.url()))
        };
        !records.trials.exhausted(live().map(|n| &**n.name()))
            && live().any(|n| records.doubt(place, udp, n.name(), at).is_none())
    }
    fn prepare_sample(
        &self,
        p: &Policy,
        node: &Arc<str>,
        s: &mut Sample,
        opened: bool,
        record: Option<&Arc<ConnRecord>>,
    ) -> Option<(u64, String, u64, bool)> {
        if matches!(&**node, "REJECT" | "PASS" | "REJECT-DROP" | "COMPATIBLE")
            || p.test_host
                .get()
                .is_some_and(|test| test.eq_ignore_ascii_case(&s.raw_host))
        {
            return None;
        }
        if s.asn.is_empty() || s.country.is_empty() {
            let (asn, country) = self.learning.lookup(s.asn_ip.or_else(|| s.ip.parse().ok()));
            if s.asn.is_empty() && p.prefer {
                s.asn = asn;
            }
            if s.country.is_empty() {
                s.country = country;
            }
        }
        if s.asn == "unknown" {
            s.asn.clear();
        }
        let at = self.learning.time();
        let place = crate::smart::doubt::place(&s.host, s.udp).into_owned();
        let start = record.map_or(at, |r| {
            at.saturating_sub(r.start.elapsed().unwrap_or_default().as_secs())
        });
        // Without an end the client left and the node keeps the connection, see `abandoned`.
        let silent = s.unanswered
            || s.download == 0.
                && !opened
                && record.is_some_and(|r| {
                    let end = r.end();
                    s.failed || s.unserved(end.is_some_and(|e| e.reason == EndReason::Remote))
                });
        // A Smart group inside this one changes its own member first.
        let silent = silent && !self.can_move(node, &place, s.udp, at);
        Some((at, place, start, silent))
    }
    fn collect(
        &self,
        g: &str,
        node: &str,
        s: &Sample,
        f: &crate::smart::model::Features,
        (mut w, used, at): (f64, bool, u64),
        penalized: bool,
    ) {
        if penalized {
            if w >= crate::smart::weight::ALLOWED {
                w *= 0.1;
            } else if w == 0. {
                w = rand::random::<f64>() * crate::smart::weight::ALLOWED;
            }
        }
        let line = collector::row(f, g, node, s, w, used, at);
        let mut csv = lock(&self.csv);
        if let Err(e) = csv.append(&self.home, self.learning.limit, at, &line) {
            *csv = Collector::default();
            tracing::warn!(error=%e,"Smart sample write failed");
        }
    }
    fn group_limits(&self, g: &str) -> (bool, usize) {
        let members = self
            .out
            .upgrade()
            .and_then(|o| o.group(g))
            .map(|group| group.members());
        let manual = self
            .selections
            .get(g)
            .is_some_and(|pin| members.as_ref().is_some_and(|m| m.find(&pin).is_some()));
        (
            manual,
            members.as_ref().map_or(2, |m| (m.nodes().len() / 3).max(2)),
        )
    }
    pub(super) fn record(
        &mut self,
        epoch: u64,
        g: &Arc<str>,
        node: &Arc<str>,
        mut s: Sample,
        opened: bool,
        record: Option<&Arc<ConnRecord>>,
    ) {
        let Some(p) = self.learning.policies.get(g) else {
            return;
        };
        let Some(data) = self.learning.state.groups.get(g) else {
            return;
        };
        let Some((at, place, start, silent)) = self.prepare_sample(p, node, &mut s, opened, record)
        else {
            return;
        };
        let update = lock(&self.learning.state.update);
        if !self.learning.accepts(epoch) {
            return;
        }
        let mut records = lock(data);
        let key = records
            .links
            .resolve(p.prefer, &s.asn, &s.rule, &s.host, &s, true);
        if key.is_empty() {
            return;
        }

        let mut obs = Observation {
            node,
            p,
            record,
            place: &place,
            key: &key,
            at,
            start,
            silent,
            manual: (if opened {
                s.unanswered && silent
            } else {
                !s.udp && record.is_some()
            }) && self.selections.get(g).is_some(),
        };
        if opened {
            return obs.open(&s, &mut records);
        }
        if !obs.learnable(&s, &mut records) {
            return;
        }
        let host = &s.host;
        let raw_host = &s.raw_host;
        let sub = std::cell::LazyCell::new(|| exits::Subject {
            group: g.clone(),
            node: node.clone(),
            site: host.clone(),
            target: key.clone(),
            host: raw_host.clone(),
            prefer: p.prefer,
        });

        obs.label(
            (&mut s.exit_country, &mut s.exit_asn),
            host,
            &mut records,
            &mut self.probes,
            &sub,
        );
        let mut h = records
            .targets
            .get(&key)
            .and_then(|n| n.get(node))
            .filter(|h| at.saturating_sub(h.last) <= crate::smart::store::WEEK)
            .cloned()
            .unwrap_or_default();
        drop(records);
        h.observe(&s);
        let factor = crate::priority::normalize_factor(p.priority.factor(node));
        let model = self.model.load();
        let model = if p.model { model.as_deref() } else { None };
        let collect = p.rate > 0. && (p.rate == 1. || rand::random::<f64>() <= p.rate);
        let features = (collect || model.is_some()).then(|| h.features(&s, at));
        let (score, used) = ranking::score(&h, &s, at, factor, model, features.as_ref());
        let limit;
        (obs.manual, limit) = self.group_limits(g);
        let mut records = lock(data);
        let (blocked, code) = obs.update(
            &s,
            &h,
            (score / factor.min(1.), limit),
            &mut records,
            &mut self.probes,
            &sub,
        );
        h.last = at;
        let [tcp, udp] = &mut h.weights;
        let weight = if s.udp { udp } else { tcp };
        *weight = ranking::ema(*weight, score);
        if blocked || code == 4 {
            records.unpin_member(&PinKey::new(&key, &s), node);
        }
        records.store_history(key, node.clone(), h, at);
        drop(records);
        drop(update);
        self.changes += 1;
        if collect && let Some(f) = features {
            self.collect(
                g,
                node,
                &s,
                &f,
                (score / factor, used, at),
                blocked || matches!(code, 4..=6),
            );
        }
    }
}

impl Observation<'_> {
    fn open(&self, s: &Sample, records: &mut Records) {
        let Self {
            p,
            record,
            place,
            key,
            at,
            start,
            silent,
            node,
            manual,
            ..
        } = *self;
        let endpoint = PinKey::new(key, s);
        let sequence = record.map_or(0, |r| r.seq);
        if s.unanswered {
            if silent && !manual {
                records.doubts.unanswered(place, node, start, at);
            }
            records.no_reply(endpoint, node, at, sequence);
            return;
        }
        if s.udp {
            // Only a reply opens a UDP session here.
            records.doubts.answered(place, node, start, at);
        } else if record.is_some_and(|r| records.trials.opened(&s.host, node, start, r)) {
            return;
        }
        if let Some(previous) = records
            .lookup(&endpoint, at)
            .0
            .and_then(|v| v.first().cloned())
            && previous != *node
            && (records.status(&s.host, key, &previous, s.udp, at)
                || records.sites.get(&s.host).is_some_and(|w| {
                    w.suspect(&previous, records.exits.get(&previous), p.prefer, at)
                }))
        {
            return;
        }
        // Only new dials follow an automatic exit change. A late success or a
        // low score on a sibling must not cancel a healthy in-flight TCP/UDP relay.
        records.pin_open(endpoint, node, at, sequence);
    }
    fn learnable(&self, s: &Sample, records: &mut Records) -> bool {
        let Self {
            p,
            record,
            key,
            at,
            start,
            silent,
            node,
            manual,
            ..
        } = *self;
        let picked = !s.udp && record.is_some() && !manual;
        if picked {
            let sent = records.trials.sent(&s.host, node, start);
            if records.trials.settle(at)
                || s.download > 0. && records.trials.replied(node, start, at)
            {
                records.flood = Default::default();
            }
            // Where a trial sent it says nothing about where it belongs.
            if sent && s.download > 0. || silent && records.trials.failed(node, start, at) {
                return false;
            }
        }
        // Resets of finished connections are part of a local outage too, and still mark one.
        if s.failed || s.reset {
            let (last, n, start) = records.flood;
            let (count, start) = if at.saturating_sub(last) > 2 {
                (1, at)
            } else {
                (n.saturating_add(1), start)
            };
            records.flood = (at, count, start);
            if count == FLOOD {
                // As ClearFloodRecordsByGroup, also take back what led here.
                records.forget_failures(start);
            }
            if count >= FLOOD && picked && silent {
                records.trials.begin(node, at);
            }
            // A reset that is no evidence neither trains the member nor asks about its site.
            if s.reset || count >= FLOOD {
                return false;
            }
        } else {
            records.flood = Default::default();
            if p.prefer {
                records.links.success(key, &s.asn);
            }
        }

        true
    }
    fn label(
        &self,
        (exit_country, exit_asn): (&mut String, &mut String),
        host: &str,
        records: &mut Records,
        probes: &mut Option<Jobs>,
        sub: &std::cell::LazyCell<exits::Subject, impl FnOnce() -> exits::Subject>,
    ) {
        let Self { node, at, p, .. } = *self;
        if records.exits.len() < 4096 || records.exits.contains_key(node) {
            let label = records.exits.entry(node.clone()).or_default();
            if label.due(at)
                && probes
                    .as_mut()
                    .is_some_and(|p| p.launch(sub, exits::Kind::Node))
            {
                label.tried = at;
            }
            *exit_country = label.region.clone();
            if p.prefer {
                *exit_asn = label.asn.clone();
            }
        }

        if let Some(label) = records.sites.get(host).and_then(|w| w.label(node, None)) {
            *exit_country = label.region.clone();
            if p.prefer {
                *exit_asn = label.asn.clone();
            }
        }
    }
    fn update(
        &self,
        s: &Sample,
        h: &History,
        (quality, limit): (f64, usize),
        records: &mut Records,
        probes: &mut Option<Jobs>,
        sub: &std::cell::LazyCell<exits::Subject, impl FnOnce() -> exits::Subject>,
    ) -> (bool, u8) {
        let Self {
            node,
            manual,
            key,
            at,
            record,
            start,
            place,
            silent,
            p,
            ..
        } = *self;
        let host_blocked = records.blocked(&s.host, s.udp, limit, at);
        let excluded = records.status(&s.host, key, node, s.udp, at);
        let suspected = records
            .sites
            .get(&s.host)
            .is_some_and(|w| w.suspect(node, records.exits.get(node), p.prefer, at));
        // Exclusions are scoped to the site and rule in Records::hosts.
        let mut code = if manual || host_blocked {
            0
        } else {
            // A low factor orders the member, it says nothing about how well it works.
            ranking::quality(s, h, quality)
        };
        if excluded && code >= 5 {
            code = 0;
        }
        if matches!(code, 0 | 5)
            && !manual
            && !host_blocked
            && !excluded
            && status_eligible(s, suspected)
        {
            code = 0;
            if !records.throttle.held(&s.raw_host, at) {
                // The verdict decides once it has been compared, see `compare`.
                if records.throttle.allow(&s.host, node, at)
                    && let Some(jobs) = probes.as_mut()
                    && jobs.launch(sub, exits::Kind::status(s.download > 0.))
                    && let Some(end) = record.and_then(|r| r.end())
                {
                    records.throttle.require_since(&s.raw_host, end.at);
                }
            }
        }
        // A low score still unpins the member below, but a failed connection
        // must keep advancing the same error counter as its first failure.
        let blocked = records.mark_failure(crate::smart::store::FailureEvent {
            site: &s.host,
            target: key,
            node,
            code: if code == 4 && s.failed { 3 } else { code },
            udp: s.udp,
            now: at,
            max: p.max,
            limit,
        });
        if !manual && record.is_some() {
            if silent {
                records.doubts.unanswered(place, node, start, at);
            } else if s.failed && s.download > 0. && !s.udp {
                records.doubts.cut(place, node, start, at);
            } else if s.download > 0. {
                records.doubts.answered(place, node, start, at);
            }
            if (silent || s.failed) && records.doubts.since(place, node, at).is_some() {
                records.unpin_member(&PinKey::new(key, s), node);
            }
        }

        (blocked, code)
    }
}

fn status_eligible(s: &Sample, suspected: bool) -> bool {
    (s.upload > 0. || s.download > 0.)
        && (s.eligible()
            || suspected && !s.udp && !s.inner && !s.raw_host.is_empty() && s.port == 443)
}

#[cfg(test)]
mod tests {
    use super::{Sample, status_eligible};

    #[test]
    fn suspicion_only_relaxes_the_download_limit() {
        let mut s = Sample {
            raw_host: "site.test".into(),
            port: 443,
            ..Default::default()
        };
        assert!(!status_eligible(&s, true));
        s.upload = 1.;
        assert!(status_eligible(&s, false));
        s.download = 1.;
        assert!(!status_eligible(&s, false));
        assert!(status_eligible(&s, true));
        s.port = 80;
        assert!(!status_eligible(&s, true));
        s.port = 443;
        s.udp = true;
        assert!(!status_eligible(&s, true));
        s.udp = false;
        s.inner = true;
        assert!(!status_eligible(&s, true));
        s.inner = false;
        s.raw_host.clear();
        assert!(!status_eligible(&s, true));
    }
}
