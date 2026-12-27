// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::group::Group;
use crate::smart::{CandidateView, store::Records};

struct RouteContext<'a> {
    name: &'a Arc<str>,
    flow: &'a FlowMeta,
    group: &'a Group,
    p: &'a Policy,
    endpoint: &'a PinKey,
    data: &'a Mutex<Records>,
    wildcard: &'a String,
    place: std::borrow::Cow<'a, str>,
    at: u64,
    udp: bool,
    retry: Option<(&'a str, bool)>,
}
struct Selection {
    pin: Option<Arc<[Arc<str>]>>,
    scout: bool,
    doubted: bool,
    members: u64,
    epoch: u64,
    cacheable: bool,
}
struct Evidence {
    known: bool,
    unanswered: Option<Arc<str>>,
    doubts: Vec<Option<u64>>,
}
impl Learning {
    pub fn adjust(
        &self,
        group: &crate::group::Group,
        flow: &FlowMeta,
        host: Option<&str>,
        view: &mut CandidateView<'_>,
        out: Option<&Outbounds>,
        retry: Option<(&str, bool)>,
    ) {
        // Before background startup keep the synchronous group preview free of
        // history, DNS lookups and extra health reads.
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let name = group.name();
        let Some(p) = self.policies.get(name) else {
            return;
        };
        let Some(data) = self.state.groups.get(name) else {
            return;
        };
        let (named, cached) = p.named_target(flow, host);
        let fresh;
        let (wildcard, endpoint) = if let Some(last) = &cached {
            view.site = last.site.clone();
            (&last.wildcard, &last.endpoint)
        } else {
            let s = flow_target(flow, host);
            if !s.udp && s.host.is_empty() && s.rule.is_empty() {
                return;
            }
            let key = if p.prefer {
                let asn = self.lookup(s.asn_ip.or_else(|| s.ip.parse().ok())).0;
                lock(data)
                    .links
                    .resolve(true, &asn, &s.rule, &s.host, &s, false)
            } else {
                target::key(false, "", &s.rule, &s.host, false, false)
            };
            let endpoint = PinKey::new(&key, &s);
            if let Some(c) = named {
                view.site = Outbounds::smart_site(flow, host);
                p.last.store(Some(Arc::new(NamedTarget {
                    host: c.host.clone(),
                    rule: c.rule.clone(),
                    payload: c.payload.clone(),
                    port: s.port,
                    site: view.site.clone(),
                    wildcard: s.host.clone(),
                    endpoint: endpoint.clone(),
                })));
            }
            fresh = (s.host, endpoint);
            (&fresh.0, &fresh.1)
        };

        let context = RouteContext {
            name,
            group,
            flow,
            p,
            endpoint,
            data,
            wildcard,
            place: crate::smart::doubt::place(wildcard, flow.network == Network::Udp),
            at: self.time(),
            udp: flow.network == Network::Udp,
            retry,
        };
        let Some(mut pick) = context.prepare(self, view) else {
            return;
        };
        let udp = context.udp;
        // UDP capability checks may recursively resolve a nested group.
        let mut entries: Vec<_> = view
            .members()
            .nodes()
            .iter()
            .enumerate()
            .map(|(i, n)| Entry {
                name: n.name().clone(),
                weight: 0.,
                last: 0,
                factor: view.members().factor(i),
                floor: ranking::floor(view.members().factor(i)),
                delay: n.health().last_delay_for(group.url()),
                live: n.health().alive_for(group.url()),
                udp: !udp || out.is_none_or(|o| o.udp_for(n, flow, host)),
                excluded: false,
                deferred: false,
                blocked: false,
            })
            .collect();

        let evidence = context.observe(self, &mut entries, &mut pick);
        context.rank(view, entries, pick, evidence);
    }
}
impl RouteContext<'_> {
    fn cold(&self, r: &Records) -> bool {
        let wildcard = self.wildcard;
        let key = &self.endpoint.target;
        let at = self.at;
        !r.targets.contains_key(key)
            && !r.sites.contains_key(wildcard)
            && !r.doubted(wildcard, false)
            && !r.stability.values().any(|(_, until)| *until > at)
            && (r.hosts.is_empty()
                || (!r.hosts.contains_key(&Records::scope(wildcard, false))
                    && !r.hosts.contains_key(&Records::scope(key, false))))
            && (r.prefetch.is_empty() || !r.prefetch.contains_key(&Records::scope(key, false)))
    }
    fn slot(&self) -> &Mutex<Option<ColdOrder>> {
        let [initial, redial] = &self.p.cold;
        if self.retry.is_some() {
            redial
        } else {
            initial
        }
    }
    fn prepare(&self, learning: &Learning, view: &mut CandidateView<'_>) -> Option<Selection> {
        let Self {
            name,
            flow,
            group,
            p,
            endpoint,
            data,
            wildcard,
            at,
            udp,
            retry,
            ..
        } = *self;
        let key = &endpoint.target;
        let mut records = lock(data);
        if records.trials.settle(at) {
            records.flood = Default::default();
        }
        // It leaves no trace, so it does not renew the winner either.
        let scout = !udp && retry.is_none() && records.trials.scout((flow.src, wildcard), at);
        let (mut pin, expired) = records.lookup(endpoint, at);
        if expired && !scout && learning.current_generation() {
            records.request_refresh(endpoint, || {
                learning
                    .sender
                    .try_send(Event::Refresh(name.clone(), endpoint.clone()))
                    .is_ok()
            });
        }
        // Look past a stalled dial only for this retry. Leave the shared
        // winner intact until a dial succeeds or the attempt actually fails.
        if let Some((node, true)) = retry
            && pin
                .as_ref()
                .is_some_and(|names| names.first().is_some_and(|n| &**n == node))
        {
            pin = None;
        }
        let place = &self.place;
        let doubted = records.doubted(place, udp);
        if doubted
            && pin
                .as_deref()
                .and_then(|n| n.first())
                .is_some_and(|n| records.doubt(place, udp, n, at).is_some())
        {
            pin = None;
        }
        // A single healthy cached TCP winner needs no ranking or per-member
        // allocation. Keep exit rechecks, exclusion and health semantics.
        if !udp
            && !scout
            && let Some([winner]) = pin.as_deref()
            && !records.sites.contains_key(wildcard)
            && (records.hosts.is_empty() || !records.status(wildcard, key, winner, false, at))
            && !records
                .stability
                .get(winner)
                .is_some_and(|(_, until)| *until > at)
            && view.members().has_unique_names()
            && let Some(i) = view.index_of(winner)
            && view
                .members()
                .nodes()
                .get(i)
                .is_some_and(|n| n.health().alive_for(group.url()))
        {
            view.order = Some(vec![i]);
            return None;
        }
        // Reuse only the destination-independent TCP order. A probe or a
        // provider replacement invalidates it. UDP capability can vary by target.
        let members = view.members().id();
        let epoch = group.health_watch().epoch();
        let slot = self.slot();
        let cacheable = !udp && !scout && pin.is_none() && self.cold(&records);
        if cacheable {
            if flow.inbound.smart_destination.is_none() && p.priority.is_empty() {
                return None;
            }
            if let Some(hit) = lock(slot).as_ref()
                && hit.members == members
                && hit.epoch == epoch
            {
                view.order = Some(hit.order.clone());
                return None;
            }
        }

        Some(Selection {
            pin,
            scout,
            doubted,
            members,
            epoch,
            cacheable,
        })
    }
    fn observe(
        &self,
        learning: &Learning,
        entries: &mut [Entry],
        pick: &mut Selection,
    ) -> Evidence {
        let Self {
            name,
            p,
            endpoint,
            data,
            wildcard,
            at,
            udp,
            ..
        } = *self;
        let key = &endpoint.target;
        let mut records = lock(data);
        if udp
            && pick
                .pin
                .as_deref()
                .and_then(|n| n.first())
                .is_some_and(|n| entries.iter().any(|e| e.name == *n && !e.udp))
        {
            pick.pin = None;
        }
        pick.cacheable = pick.cacheable && self.cold(&records);
        let unanswered = if udp {
            records.unanswered(endpoint, at)
        } else {
            None
        };
        let known = records.targets.contains_key(key);
        let limit = (entries.len() / 3).max(2);
        let blocked = records.blocked(wildcard, udp, limit, at);
        if let Some(w) = records.sites.get_mut(wildcard)
            && !w.host.is_empty()
            && at.saturating_sub(w.backfill) >= 2
            && learning.current_generation()
        {
            w.backfill = at;
            learning.enqueue(Event::Backfill(name.clone(), wildcard.clone()));
        }
        {
            let excluded = records.exclusions(wildcard, key, udp, at);
            for e in entries.iter_mut() {
                e.blocked = records
                    .stability
                    .get(&e.name)
                    .is_some_and(|(_, until)| *until > at);
                e.excluded = !blocked && excluded(&e.name);
            }
        }
        // Unlike an exclusion this holds however many members the site stopped answering through.
        let doubts: Vec<Option<u64>> = if pick.doubted {
            let place = &self.place;
            entries
                .iter()
                .map(|e| records.doubt(place, udp, &e.name, at))
                .collect()
        } else {
            Vec::new()
        };
        for (e, doubt) in entries.iter_mut().zip(&doubts) {
            e.excluded |= doubt.is_some();
        }
        let Records { sites, exits, .. } = &mut *records;
        if let Some(w) = sites.get_mut(wildcard) {
            for e in entries.iter_mut() {
                e.deferred = w.defer(&e.name, exits.get(&e.name), p.prefer, at);
            }
        }
        if let Some(nodes) = records.targets.get(key) {
            for e in entries.iter_mut() {
                if let Some(h) = nodes
                    .get(&e.name)
                    .filter(|h| at.saturating_sub(h.last) <= crate::smart::store::WEEK)
                {
                    e.last = h.last;
                    e.weight = h.protocol_weight(udp);
                }
            }
        }
        if let Some(pre) = records.prefetch.get(&Records::scope(key, udp)) {
            for e in entries.iter_mut() {
                e.weight = pre.get(&e.name).copied().unwrap_or(0.);
                e.last = at;
            }
        }

        Evidence {
            known,
            unanswered,
            doubts,
        }
    }
    fn rank(
        &self,
        view: &mut CandidateView<'_>,
        entries: Vec<Entry>,
        pick: Selection,
        evidence: Evidence,
    ) {
        let Selection {
            pin,
            scout,
            doubted,
            members,
            epoch,
            cacheable,
        } = pick;
        let Evidence {
            known,
            unanswered,
            doubts,
        } = evidence;
        let Self {
            flow,
            group,
            p,
            data,
            wildcard,
            at,
            udp,
            retry,
            ..
        } = *self;
        if !udp
            && !scout
            && !known
            && pin.is_none()
            && p.priority.is_empty()
            && entries
                .iter()
                .all(|e| e.weight == 0. && !e.excluded && !e.deferred && !e.blocked)
            && (flow.inbound.smart_destination.is_none()
                || entries
                    .iter()
                    .enumerate()
                    .any(|(i, e)| !e.live && view.base_score(i).is_some()))
        {
            return;
        }
        let mut order = ranking::order(&entries, at, udp, p.tolerance, pin.as_deref());

        if order.len() < 10 && pin.is_none() && entries.iter().any(|e| e.deferred) {
            self.append_deferred(&entries, &mut order);
        }
        if doubted {
            Self::prioritize_replies(&entries, &doubts, &mut order);
        }
        if scout {
            let usable = |e: &Entry| (e.live && !e.excluded).then(|| e.name.clone());
            let members: Vec<_> = entries.iter().map(usable).collect();
            lock(data).trials.send(wildcard, &members, &mut order);
        }

        if retry.is_some() && pin.is_none() && order.len() < 10 {
            Self::append_backups(&entries, &mut order);
        }
        // Even the last resort (all exits deferred) must stay on UDP.
        if udp && order.is_empty() {
            order.extend(
                entries
                    .iter()
                    .enumerate()
                    .filter(|(_, e)| e.udp)
                    .map(|(i, _)| i)
                    .take(10),
            );
        }
        if let Some(node) = unanswered
            && let [first, second, ..] = order.as_mut_slice()
            && entries.get(*first).is_some_and(|e| e.name == node)
        {
            std::mem::swap(first, second);
        }
        if !order.is_empty() {
            if cacheable && epoch == group.health_watch().epoch() {
                *lock(self.slot()) = Some(ColdOrder {
                    members,
                    epoch,
                    order: order.clone(),
                });
            }
            view.order = Some(order);
        }
    }

    fn append_deferred(&self, entries: &[Entry], order: &mut Vec<usize>) {
        let (data, p, wildcard, at) = (self.data, self.p, self.wildcard, self.at);
        let mut candidates: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(_, e)| e.deferred && e.live && e.udp)
            .map(|(i, _)| i)
            .collect();
        crate::smart::stable::stable(&mut candidates, |i, j| {
            let Some((a, b)) = entries.get(i).zip(entries.get(j)) else {
                return false;
            };
            if a.factor != b.factor {
                a.factor > b.factor
            } else if a.delay.abs_diff(b.delay) <= p.tolerance {
                i < j
            } else {
                a.delay < b.delay
            }
        });
        let mut r = lock(data);
        let Records { sites, exits, .. } = &mut *r;
        if let Some(w) = sites.get_mut(wildcard) {
            for i in candidates {
                if let Some(e) = entries.get(i)
                    && w.fallback(&e.name, exits.get(&e.name), p.prefer, at)
                {
                    order.push(i);
                    break;
                }
            }
        }
    }

    fn prioritize_replies(entries: &[Entry], doubts: &[Option<u64>], order: &mut Vec<usize>) {
        let since = |i: usize| doubts.get(i).copied().flatten().unwrap_or(0);
        let clean = |i: usize| entries.get(i).is_some_and(|e| !e.excluded);
        if !order.iter().any(|&i| clean(i)) {
            // Nobody is left without a mark: members that still get replies first, then the
            // one that failed the longest ago, so that every member gets its turn. A failed
            // test of the group's own URL says nothing here when every member failed it.
            let alive = entries.iter().any(|e| e.live && e.udp);
            let mut turn: Vec<usize> = (0..entries.len())
                .filter(|&i| entries.get(i).is_some_and(|e| e.udp && (e.live || !alive)))
                .collect();
            crate::smart::stable::stable(&mut turn, |i, j| {
                let delay = |i: usize| entries.get(i).map_or(u16::MAX, |e| e.delay);
                (since(i), delay(i)) < (since(j), delay(j))
            });
            if !turn.is_empty() {
                turn.truncate(10);
                *order = turn;
            }
        } else if order.iter().any(|&i| since(i) > 0) {
            order.sort_by_key(|&i| since(i));
        }
    }
    // URL checks can finish between the initial pick and the retry
    // snapshot. A failed probe alone must not remove the only working
    // backup. Keep these members behind the normal candidates.
    fn append_backups(entries: &[Entry], order: &mut Vec<usize>) {
        let mut backups: Vec<_> = entries
            .iter()
            .enumerate()
            .filter(|(i, e)| {
                !e.live && e.udp && !e.excluded && !e.deferred && !e.blocked && !order.contains(i)
            })
            .map(|(i, _)| i)
            .collect();
        crate::smart::stable::stable(&mut backups, |i, j| {
            entries
                .get(i)
                .zip(entries.get(j))
                .is_some_and(|(a, b)| a.factor > b.factor)
        });
        order.extend(backups.into_iter().take(10 - order.len()));
    }
}
