// SPDX-License-Identifier: GPL-3.0-or-later
//! Production Smart policy, limited queues and off-relay scoring.
use super::{
    collector::{self, Collector},
    exits,
    features::Sample,
    metrics::Measured,
    model::{LIMIT, Model},
    ranking::{self, Entry},
    store::{PinKey, State},
    target,
};
use crate::{Outbounds, priority::Priority, shared::Shared};
use concord_common::{ConnRecord, ConnStep, EndReason, FlowMeta, Network, sync::lock};
use concord_config::{Profile, group::GroupKind};
use concord_download::FetchRequest;
use concord_platform::HomeDir;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

mod feedback;
mod probes;
mod rank;
mod worker;

#[cfg(not(test))]
#[derive(Default)]
struct Clock;
#[cfg(not(test))]
impl Clock {
    fn read(&self) -> u64 {
        now()
    }
}
#[cfg(test)]
use tests::Clock;
const MODEL: &str = "Model.bin";
const LAST_GOOD: &str = "Model.bin.last-good";

// The resource UI can replace Model.bin independently. Keep the most recent
// fully parsed bytes across a restart, even if a manual update was malformed.
fn remember_model(home: &HomeDir, bytes: &[u8]) {
    use std::io::Read;
    let same = home.open_read(LAST_GOOD).ok().is_some_and(|mut f| {
        if !f.metadata().is_ok_and(|m| m.len() == bytes.len() as u64) {
            return false;
        }
        let mut buf = [0u8; 8192];
        bytes.chunks(8192).all(|part| {
            buf.get_mut(..part.len())
                .is_some_and(|out| f.read_exact(out).is_ok() && out == part)
        })
    });
    if !same && let Err(error) = home.write_private(LAST_GOOD, bytes) {
        tracing::warn!(%error,"Cannot save Smart model backup");
    }
}
fn model_time(home: &HomeDir) -> Option<SystemTime> {
    home.open_read(MODEL).ok()?.metadata().ok()?.modified().ok()
}
// Distinguish "never checked" from "the file was removed". A deletion
// must reset the expected timestamp for a subsequent atomic install.
struct LocalModel {
    stamp: Option<SystemTime>,
    loaded: Option<Model>,
    valid: bool,
}
fn read_changed_model(home: &HomeDir, checked: Option<Option<SystemTime>>) -> Option<LocalModel> {
    let stamp = model_time(home);
    if checked == Some(stamp) {
        return None;
    }
    if stamp.is_some()
        && let Ok(data) = home.read_bounded(MODEL, LIMIT)
        && let Some(loaded) = Model::parse(&data)
    {
        if model_time(home) != stamp {
            return None;
        }
        remember_model(home, &data);
        return Some(LocalModel {
            stamp,
            loaded: Some(loaded),
            valid: true,
        });
    }
    let loaded = if checked.is_none() {
        home.read_bounded(LAST_GOOD, LIMIT)
            .ok()
            .and_then(|v| Model::parse(&v))
    } else {
        None
    };
    Some(LocalModel {
        stamp,
        loaded,
        valid: false,
    })
}

fn install_model(
    home: &HomeDir,
    bytes: &[u8],
    expected: Option<SystemTime>,
    stop: &CancellationToken,
) -> Option<(Model, SystemTime)> {
    let loaded = Model::parse(bytes)?;
    if stop.is_cancelled() || model_time(home) != expected {
        return None;
    }
    home.write_private(MODEL, bytes).ok()?;
    remember_model(home, bytes);
    Some((loaded, model_time(home)?))
}

// Failures this close to a network change were the old link going away.
const HANDOVER: u64 = 10;
const FLOOD: u32 = 50;
const DNS_PAUSE: u64 = 30;
const URL: &str = "https://github.com/vernesong/mihomo/releases/download/LightGBM-Model/Model.bin";
pub(super) type Geo = Arc<dyn Fn(IpAddr) -> (String, String) + Send + Sync>;
pub(super) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
struct ColdOrder {
    members: u64,
    epoch: u64,
    order: Vec<usize>,
}

// A burst to the same destination repeats two public-suffix searches
// (Concord site and Smart wildcard). Cache only immutable derived keys,
// never a health decision, an ASN lookup, or a member index.
struct NamedTarget {
    host: Arc<str>,
    rule: Arc<str>,
    payload: Arc<str>,
    port: u16,
    site: Option<Arc<str>>,
    wildcard: String,
    endpoint: PinKey,
}

struct Policy {
    last: arc_swap::ArcSwapOption<NamedTarget>,
    // Initial ranking and retry ranking differ when probes have failed.
    cold: [Mutex<Option<ColdOrder>>; 2],
    model: bool,
    prefer: bool,
    rate: f64,
    max: u32,
    tolerance: u16,
    priority: Priority,
    test_host: OnceLock<String>,
}

impl Policy {
    fn named_target<'a>(
        &self,
        flow: &'a FlowMeta,
        host: Option<&str>,
    ) -> (
        Option<&'a concord_common::SmartDestination>,
        Option<Arc<NamedTarget>>,
    ) {
        let named = flow.inbound.smart_destination.as_deref().filter(|c| {
            !self.prefer
                && flow.network == Network::Tcp
                && !c.host.is_empty()
                && host.filter(|h| !h.is_empty()).or_else(|| flow.dst.domain()) == Some(&*c.host)
        });
        let cached = named.and_then(|c| {
            self.last.load_full().filter(|last| {
                last.host == c.host
                    && last.rule == c.rule
                    && last.payload == c.payload
                    && last.port == flow.dst.port()
            })
        });
        (named, cached)
    }
}

enum Event {
    Probe(u64, Box<ProbeResult>),
    Refresh(Arc<str>, PinKey),
    Backfill(Arc<str>, String),
    Opened(u64, Arc<ConnRecord>),
    Closed(u64, Arc<ConnRecord>, Measured, bool),
    NoReply(u64, Arc<ConnRecord>),
    Failed(u64, Arc<str>, Arc<str>, Box<Sample>),
}
pub(crate) struct Learning {
    policies: HashMap<Arc<str>, Policy>,
    state: Arc<State>,
    generation: u64,
    geo: OnceLock<Geo>,
    sender: mpsc::Sender<Event>,
    receiver: Mutex<Option<mpsc::Receiver<Event>>>,
    clock: Clock,
    epoch: Arc<AtomicU64>,
    // Skip the optional ASN lookups until then, so a dead resolver delays
    // one connection instead of every one.
    dns_retry: AtomicU64,
    active: AtomicBool,
    pub(crate) any_asn: bool,
    dropped: AtomicU64,
    limit: u64,
    auto: bool,
    interval: Duration,
    url: String,
}
fn flow_target(flow: &FlowMeta, host: Option<&str>) -> Sample {
    let context = flow.inbound.smart_destination.as_deref();
    let ip = context.map_or_else(|| flow.dst.ip(), |c| c.ip);
    let raw = context
        .map(|c| c.host.as_ref())
        .filter(|v| !v.is_empty())
        .or(host)
        .or_else(|| flow.dst.domain())
        .unwrap_or("");
    let ip = ip.map(|v| v.to_string()).unwrap_or_default();
    Sample {
        rule_count: context.map_or(0, |ctx| ctx.rule_count),
        asn_ip: context.and_then(|ctx| ctx.asn_ip),
        host: target::wildcard(raw, &ip),
        raw_host: raw.into(),
        ip,
        udp: flow.network == Network::Udp,
        port: flow.dst.port(),
        rule: context
            .map(|c| target::rule(&c.rule, &c.payload))
            .unwrap_or_default(),
        ..Default::default()
    }
}
fn raw_host(meta: &concord_common::ConnMeta) -> &str {
    if meta.sniff_host.is_empty() {
        meta.host.as_str()
    } else {
        meta.sniff_host.as_str()
    }
}
// NAT expiry is a normal end of a UDP session. The scanner uses
// ConnEnd::new(Timeout), while transport errors use ConnEnd::of_error.
fn close_sample(udp: bool, download: u64, end: Option<&concord_common::ConnEnd>) -> Option<bool> {
    let failed = end.is_some_and(|e| match e.reason {
        EndReason::Timeout => !udp || !e.message.is_empty(),
        EndReason::Reset | EndReason::Error | EndReason::Failed => true,
        _ => false,
    });
    (failed || !udp || download > 0).then_some(failed)
}
// How long after its last reply byte a connection counts as idle rather than mid-response.
const SETTLED: u64 = 5000;
// An idle connection is often reset long after its last reply, several at once when a device
// wakes, and a peer may answer the client's own close with a reset. Neither says anything
// about the member. Any other reset can have cut a reply short and stays a failure.
fn reset_when_done(r: &ConnRecord, m: &Measured) -> bool {
    r.meta.network == Network::Tcp
        && r.download.load(Ordering::Relaxed) > 0
        && r.end().is_some_and(|e| e.reason == EndReason::Reset)
        && (m.client_closed || m.idle_ms.is_some_and(|ms| ms >= SETTLED))
}
// DNS and QUIC normally require a reply. Ignore an association its client gave
// up at once, such as the losing side of a race with TCP.
fn no_reply(r: &ConnRecord) -> bool {
    r.meta.network == Network::Udp
        && matches!(r.meta.dst_port, 53 | 443 | 853)
        && r.upload.load(Ordering::Relaxed) > 0
        && r.download.load(Ordering::Relaxed) == 0
        && r.start.elapsed().unwrap_or_default() >= Duration::from_secs(2)
}

impl Learning {
    pub fn new(profile: &Profile, home: &HomeDir) -> Option<Arc<Self>> {
        let policies: HashMap<Arc<str>, Policy> = profile
            .groups
            .iter()
            .filter(|g| g.kind == GroupKind::Smart)
            .map(|g| {
                (
                    Arc::from(g.name.as_str()),
                    Policy {
                        last: Default::default(),
                        cold: Default::default(),
                        model: g.use_lightgbm,
                        prefer: g.prefer_asn,
                        rate: if g.collect_data {
                            f64::from_bits(g.sample_rate_bits)
                        } else {
                            0.
                        },
                        max: if g.max_failed_times == 0 {
                            5
                        } else {
                            g.max_failed_times
                        },
                        tolerance: g.tolerance,
                        priority: Priority::compile(&g.policy_priority),
                        test_host: OnceLock::new(),
                    },
                )
            })
            .collect();
        if policies.is_empty() {
            return None;
        }
        let (sender, receiver) = mpsc::channel(1024);
        let url = profile.general.lgbm_url.trim();
        static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
        Some(Arc::new(Self {
            state: State::open(profile, home, now()),
            generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
            any_asn: policies.values().any(|p| p.prefer),
            policies,
            geo: OnceLock::new(),
            sender,
            receiver: Mutex::new(Some(receiver)),
            clock: Default::default(),
            epoch: Arc::default(),
            dns_retry: AtomicU64::new(0),
            active: AtomicBool::new(false),
            dropped: AtomicU64::new(0),
            limit: profile.smart_collector_bytes,
            auto: profile.general.lgbm_auto_update,
            interval: Duration::from_secs(
                u64::from(profile.general.lgbm_update_interval.max(1)) * 3600,
            ),
            url: if url.is_empty() {
                URL.into()
            } else {
                url.into()
            },
        }))
    }
    fn time(&self) -> u64 {
        self.clock.read()
    }
    pub fn set_test_url(&self, name: &str, url: &str) {
        if let Some(p) = self.policies.get(name)
            && let Ok(uri) = url.parse::<http::Uri>()
            && let Some(host) = uri.host()
        {
            let _ = p.test_host.set(host.to_owned());
        }
    }
    pub fn prefer_asn(&self, group: &str) -> bool {
        self.geo.get().is_some() && self.policies.get(group).is_some_and(|p| p.prefer)
    }
    pub fn set_geo(&self, geo: Geo) {
        let _ = self.geo.set(geo);
    }
    fn lookup(&self, ip: Option<IpAddr>) -> (String, String) {
        ip.zip(self.geo.get())
            .map(|(ip, g)| g(ip))
            .unwrap_or_default()
    }
    // Epochs restart at zero on reload, but the retiring worker can still
    // drain into the same State. Check both under the update or group lock.
    fn current_generation(&self) -> bool {
        self.generation >= self.state.min_generation.load(Ordering::Relaxed)
    }
    fn accepts(&self, epoch: u64) -> bool {
        self.current_generation() && epoch == self.epoch.load(Ordering::Relaxed)
    }
    pub fn network_changed(&self, epoch: u64) {
        // Serialize with queued observations. Keep history and user choices,
        // but do not let an old connection restore its automatic binding.
        let _guard = lock(&self.state.update);
        if !self.current_generation() {
            return;
        }
        self.state
            .min_generation
            .store(self.generation, Ordering::Relaxed);
        self.epoch.store(epoch, Ordering::Relaxed);
        for data in self.state.groups.values() {
            let mut records = lock(data);
            records.winners.clear();
            records.unanswered.clear();
            records.doubts.clear();
            records.trials = Default::default();
            records.throttle = Default::default();
            records.flood = Default::default();
            records.forget_failures(self.time().saturating_sub(HANDOVER));
        }
        self.dns_retry.store(0, Ordering::Relaxed);
    }
    pub fn dns_ready(&self) -> bool {
        // A clock set back must not stretch the pause.
        let left = self
            .dns_retry
            .load(Ordering::Relaxed)
            .saturating_sub(self.time());
        left == 0 || left > DNS_PAUSE
    }
    pub fn dns_stalled(&self) {
        self.dns_retry
            .store(self.time() + DNS_PAUSE, Ordering::Relaxed);
    }
    fn enqueue(&self, event: Event) -> bool {
        let sent = self.sender.try_send(event).is_ok();
        if !sent {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        sent
    }
    pub fn opened(&self, epoch: u64, r: &Arc<ConnRecord>) {
        self.enqueue(Event::Opened(epoch, r.clone()));
    }
    pub fn closed(&self, epoch: u64, r: &Arc<ConnRecord>, m: Measured) {
        if let Some(failed) = close_sample(
            r.meta.network == Network::Udp,
            r.download.load(Ordering::Relaxed),
            r.end(),
        ) {
            self.enqueue(Event::Closed(epoch, r.clone(), m, failed));
        } else if no_reply(r) {
            self.enqueue(Event::NoReply(epoch, r.clone()));
        }
    }
    /// The client closed its side of a connection that stays open towards the node. Counts it at
    /// once if the same wait without a reply would count at the end, and returns whether it did.
    pub fn abandoned(&self, epoch: u64, r: &Arc<ConnRecord>, m: Measured) -> bool {
        let s = Sample {
            udp: r.meta.network == Network::Udp,
            port: r.meta.dst_port,
            raw_host: raw_host(&r.meta).into(),
            minutes: r.start.elapsed().unwrap_or_default().as_millis() as f64 / 60000.,
            upload: r.upload.load(Ordering::Relaxed) as f64 / 1048576.,
            download: r.download.load(Ordering::Relaxed) as f64 / 1048576.,
            patience: m.patience,
            ..Default::default()
        };
        s.unserved(false) && self.enqueue(Event::Closed(epoch, r.clone(), m, false))
    }
    pub fn failed(
        &self,
        epoch: u64,
        group: &Arc<str>,
        node: &Arc<str>,
        flow: &FlowMeta,
        elapsed: Duration,
    ) {
        let mut s = flow_target(flow, None);
        s.failed = true;
        s.connect_ms = elapsed.as_millis() as u64;
        self.enqueue(Event::Failed(
            epoch,
            group.clone(),
            node.clone(),
            Box::new(s),
        ));
    }
    pub fn route_info(
        &self,
        group: &str,
        member: &str,
        flow: &FlowMeta,
        host: Option<&str>,
        forget_on: Option<u64>,
    ) -> Option<(bool, Option<Duration>)> {
        let policy = self.policies.get(group)?;
        let data = self.state.groups.get(group)?;
        // Reuse only the key derived by adjust. Pins and dial budgets can
        // change between ranking a member and starting its dial.
        let (_, cached) = policy.named_target(flow, host);
        let fresh;
        let mut r;
        let endpoint = if let Some(last) = &cached {
            r = lock(data);
            &last.endpoint
        } else {
            let s = flow_target(flow, host);
            let asn = if policy.prefer {
                self.lookup(s.asn_ip.or_else(|| s.ip.parse().ok())).0
            } else {
                String::new()
            };
            r = lock(data);
            let key = r
                .links
                .resolve(policy.prefer, &asn, &s.rule, &s.host, &s, false);
            fresh = PinKey::new(&key, &s);
            &fresh
        };
        let at = self.time();
        if let Some(epoch) = forget_on {
            // Check while holding the same group lock used to clear winners
            // on a network change. A later dial can pick the same member.
            if self.accepts(epoch) {
                r.unpin_member(endpoint, member);
            }
            return None;
        }
        let pin = r.lookup(endpoint, at).0;
        let budget = r
            .targets
            .get(&endpoint.target)
            .and_then(|m| m.get(member))
            .filter(|h| at.saturating_sub(h.last) <= super::store::WEEK)
            .map(|h| {
                let [tcp, udp] = h.dial_ms;
                if flow.network == Network::Udp {
                    udp
                } else {
                    tcp
                }
            })
            .filter(|&ms| ms > 0)
            .map(|ms| Duration::from_millis(ranking::timeout_ms(ms)).max(super::RTO_FLOOR));
        Some((
            pin.is_some_and(|p| p.first().is_some_and(|n| &**n == member)),
            budget,
        ))
    }
    pub fn start(
        self: &Arc<Self>,
        shared: &Shared,
        stop: CancellationToken,
        out: std::sync::Weak<Outbounds>,
    ) {
        let Some(rx) = lock(&self.receiver).take() else {
            return;
        };
        self.active.store(true, Ordering::Release);
        let this = self.clone();
        let home = shared.home.clone();
        let model = Arc::new(arc_swap::ArcSwapOption::empty());
        if self.policies.values().any(|p| p.model) {
            let task = self.clone();
            let home = home.clone();
            let fetcher = shared.fetcher.clone();
            let stop = stop.clone();
            let slot = model.clone();
            shared
                .tasks
                .spawn(task.watch_model(home, fetcher, slot, stop));
        }
        let probes = Some(Jobs::new(shared, self, stop.clone()));
        let worker = Worker {
            learning: this,
            csv: Collector::shared(&home),
            home,
            model,
            probes,
            out,
            changes: 0,
            selections: shared.selections.clone(),
        };
        shared.tasks.spawn_to_end(worker.run(rx, stop));
    }
    async fn watch_model(
        self: Arc<Self>,
        home: Arc<HomeDir>,
        fetcher: Arc<dyn concord_download::Fetcher>,
        slot: Arc<arc_swap::ArcSwapOption<Model>>,
        stop: CancellationToken,
    ) {
        static DOWNLOADING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let mut checked = None;
        let mut modified = None;
        let mut last_attempt = None;
        while !stop.is_cancelled() {
            let file = home.clone();
            if let Ok(Some(local)) =
                tokio::task::spawn_blocking(move || read_changed_model(&file, checked)).await
            {
                checked = Some(local.stamp);
                if !local.valid && local.stamp.is_some() {
                    tracing::warn!("Invalid Smart model, keeping previous weights");
                }
                modified = local.stamp.filter(|_| local.valid);
                if let Some(loaded) = local.loaded {
                    slot.store(Some(Arc::new(loaded)));
                }
            }
            let due = modified
                .is_none_or(|t| self.auto && t.elapsed().unwrap_or_default() >= self.interval);
            if due
                && let Ok(_guard) = DOWNLOADING.try_lock()
                && last_attempt
                    .is_none_or(|t: std::time::Instant| t.elapsed() >= Duration::from_secs(300))
            {
                last_attempt = Some(std::time::Instant::now());
                let mut data = Vec::new();
                let request = FetchRequest {
                    url: self.url.clone(),
                    headers: vec![],
                    via_proxy: None,
                    limit: LIMIT,
                    timeout: Duration::from_secs(60),
                };
                let response = tokio::select! {
                    _ = stop.cancelled() => return,
                    result = fetcher.get_into(request, &mut data) => result,
                };
                if response.is_ok_and(|r| r.is_success()) {
                    let file = home.clone();
                    let halt = stop.clone();
                    if let Ok(Some((loaded, time))) = tokio::task::spawn_blocking(move || {
                        install_model(&file, &data, checked.flatten(), &halt)
                    })
                    .await
                    {
                        slot.store(Some(Arc::new(loaded)));
                        modified = Some(time);
                        checked = Some(Some(time));
                    } else {
                        tracing::warn!("Smart model failed validation or could not be saved");
                    }
                } else {
                    tracing::warn!("Smart model download failed, using available scores");
                }
            }
            tokio::select! {
                _ = stop.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(30)) => {}
            }
        }
    }
}

type ProbeResult = (exits::Subject, exits::Kind, exits::Answer);
struct Jobs {
    epoch: Arc<AtomicU64>,
    tasks: concord_common::Tasks,
    stop: CancellationToken,
    fetcher: Arc<dyn concord_download::Fetcher>,
    geo: Option<Geo>,
    sender: mpsc::Sender<Event>,
    responses: Arc<tokio::sync::Semaphore>,
    traces: Arc<tokio::sync::Semaphore>,
    bucket: super::response::Bucket,
}
struct Worker {
    learning: Arc<Learning>,
    home: Arc<HomeDir>,
    csv: Arc<Mutex<Collector>>,
    model: Arc<arc_swap::ArcSwapOption<Model>>,
    probes: Option<Jobs>,
    out: std::sync::Weak<Outbounds>,
    changes: usize,
    selections: Arc<crate::selection::SelectionStore>,
}
/// Runs one step of the worker. A step that panics is lost alone: a worker that ended with it would
/// leave every Smart group on the scores of that moment until the core restarts.
fn survive(what: &'static str, step: impl FnOnce()) {
    if std::panic::catch_unwind(std::panic::AssertUnwindSafe(step)).is_err() {
        tracing::error!(what, "Smart learning step panicked");
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::tests::Rig;

    #[derive(Default)]
    pub(super) struct Clock(OnceLock<u64>);
    impl Clock {
        pub(super) fn read(&self) -> u64 {
            self.0.get().copied().unwrap_or_else(now)
        }
    }
    pub const CONFIG: &str = "proxies:
  - {name: a, type: direct}
  - {name: b, type: direct}
proxy-groups:
  - {name: s, type: smart, proxies: [a,b], url: 'https://probe.test', uselightgbm: true}
  - {name: outer, type: select, proxies: [s]}";
    #[test]
    fn udp_expiry_requires_a_reply_and_preserves_transport_errors() {
        use concord_common::ConnEnd;
        let idle = ConnEnd::new(EndReason::Timeout);
        let timeout = ConnEnd::of_error(&std::io::ErrorKind::TimedOut.into());
        assert_eq!(close_sample(true, 0, Some(&idle)), None);
        assert_eq!(close_sample(true, 12, Some(&idle)), Some(false));
        assert_eq!(close_sample(true, 0, Some(&timeout)), Some(true));
        assert_eq!(
            close_sample(true, 0, Some(&ConnEnd::new(EndReason::Local))),
            None
        );
        assert_eq!(close_sample(false, 0, Some(&idle)), Some(true));
    }
    #[test]
    fn only_commit_valid_current_non_cancelled_downloads() {
        let dir = tempfile::tempdir().unwrap();
        let home = HomeDir::new(dir.path());
        let stop = CancellationToken::new();
        let data = super::super::model::TEST_TREE.as_bytes();
        let (_, time) = install_model(&home, data, None, &stop).unwrap();
        let replacement = super::super::model::TEST_TREE.replace("1 2 3", "4 5 6");
        assert!(install_model(&home, b"incomplete", Some(time), &stop).is_none());
        assert!(install_model(&home, replacement.as_bytes(), None, &stop).is_none());
        assert_eq!(home.read_bounded(MODEL, LIMIT).unwrap(), data);
        let (loaded, time) =
            install_model(&home, replacement.as_bytes(), Some(time), &stop).unwrap();
        assert_eq!(loaded.predict([0.; 32]), Some(4.));
        stop.cancel();
        assert!(install_model(&home, data, Some(time), &stop).is_none());
        assert_eq!(
            home.read_bounded(MODEL, LIMIT).unwrap(),
            replacement.as_bytes()
        );
        assert_eq!(
            home.read_bounded(LAST_GOOD, LIMIT).unwrap(),
            replacement.as_bytes()
        );
    }
    #[test]
    fn missing_or_invalid_primary_survives_restart_and_can_be_repaired() {
        let dir = tempfile::tempdir().unwrap();
        let home = HomeDir::new(dir.path());
        let stop = CancellationToken::new();
        let data = super::super::model::TEST_TREE.as_bytes();
        let (_, stamp) = install_model(&home, data, None, &stop).unwrap();
        assert!(read_changed_model(&home, Some(Some(stamp))).is_none());
        std::fs::remove_file(dir.path().join(MODEL)).unwrap();
        let removed = read_changed_model(&home, Some(Some(stamp))).unwrap();
        assert!(removed.stamp.is_none() && removed.loaded.is_none());
        assert!(read_changed_model(&home, Some(None)).is_none());
        for invalid in [false, true] {
            if invalid {
                home.write_private(MODEL, b"incomplete").unwrap();
            }
            let local = read_changed_model(&home, None).unwrap();
            assert!(!local.valid);
            assert_eq!(local.loaded.unwrap().predict([0.; 32]), Some(1.));
            install_model(&home, data, local.stamp, &stop).unwrap();
        }
    }
    pub struct Routed {
        rig: Rig,
        worker: Worker,
    }
    impl Routed {
        pub fn new(model: Option<Arc<Model>>) -> Self {
            let rig = Rig::new(CONFIG);
            let group = rig.out.group("s").unwrap();
            let shared = group.shared();
            let learning = shared.learning.get().unwrap().clone();
            // Start the same generation as Engine, with a fake fetcher and no network.
            rig.out
                .start_background(CancellationToken::new(), CancellationToken::new());
            let worker = Worker {
                learning,
                home: shared.home.clone(),
                csv: Collector::shared(&shared.home),
                model: Arc::new(arc_swap::ArcSwapOption::from(model)),
                probes: None,
                out: Arc::downgrade(&rig.out),
                changes: 0,
                selections: shared.selections.clone(),
            };
            Self { rig, worker }
        }
        pub fn freeze(&self, at: u64) {
            assert_eq!(*self.worker.learning.clock.0.get_or_init(|| at), at);
        }
        pub fn observe(&mut self, node: &str, s: Sample, open: bool) {
            self.worker.record(
                self.rig.out.network_epoch(),
                &"s".into(),
                &node.into(),
                s,
                open,
                None,
            );
        }
        pub fn leaf(&self, host: &str) -> String {
            self.rig.leaf_at("outer", host)
        }
    }
    #[test]
    fn reload_then_network_change_rejects_retiring_feedback() {
        let mut old = Routed::new(None);
        let next = Learning::new(&crate::tests::profile(CONFIG), &old.worker.home).unwrap();
        assert!(Arc::ptr_eq(&old.worker.learning.state, &next.state));
        let sample = Sample {
            raw_host: "a.test.org".into(),
            host: "*.test.org".into(),
            port: 443,
            ..Default::default()
        };
        let data = &next.state.groups["s"];
        old.observe("b", sample.clone(), true);
        assert_eq!(lock(data).winners.len(), 1);
        next.network_changed(1);
        assert!(lock(data).winners.is_empty());
        old.observe("b", sample, true);
        assert!(
            lock(data).winners.is_empty(),
            "late open restored the previous network's winner"
        );
    }
    #[test]
    fn reload_then_network_change_rejects_retiring_unpin() {
        let mut old = Routed::new(None);
        let next = Learning::new(&crate::tests::profile(CONFIG), &old.worker.home).unwrap();
        let host = "a.test.org";
        let sample = Sample {
            raw_host: host.into(),
            host: "*.test.org".into(),
            port: 443,
            ..Default::default()
        };
        next.network_changed(1);
        let prev = std::mem::replace(&mut old.worker.learning, next.clone());
        old.worker
            .record(1, &"s".into(), &"b".into(), sample, true, None);
        let data = &next.state.groups["s"];
        assert_eq!(lock(data).winners.len(), 1);
        prev.route_info("s", "b", &Rig::flow(host), Some(host), Some(0));
        assert_eq!(
            lock(data).winners.len(),
            1,
            "retiring retry cleared the new winner"
        );
        prev.network_changed(2);
        assert_eq!(lock(data).winners.len(), 1);
        next.route_info("s", "b", &Rig::flow(host), Some(host), Some(1));
        assert!(lock(data).winners.is_empty());
    }
    #[test]
    fn socket_winners_do_not_leak_across_sibling_hosts_or_ports() {
        let mut routed = Routed::new(None);
        let mut sample = Sample {
            raw_host: "a.test.org".into(),
            host: "*.test.org".into(),
            port: 443,
            ..Default::default()
        };
        routed.observe("b", sample.clone(), true);
        sample.raw_host = "b.test.org".into();
        routed.observe("a", sample.clone(), true);
        sample.raw_host = "a.test.org".into();
        sample.port = 80;
        routed.observe("a", sample, true);
        assert_eq!(routed.leaf("a.test.org"), "b");
        assert_eq!(routed.leaf("b.test.org"), "a");
    }
    use concord_common::{ConnEnd, ConnMeta, Host, InboundInfo, InboundKind};
    fn udp_record() -> Arc<ConnRecord> {
        record_on(Network::Udp)
    }
    fn record_on(network: Network) -> Arc<ConnRecord> {
        Arc::new(ConnRecord::new(
            ConnMeta {
                network,
                inbound: InboundInfo::new(InboundKind::Socks5),
                src: "127.0.0.1:1".parse().unwrap(),
                dst_ip: Some("1.2.3.4".parse().unwrap()),
                dst_port: 1,
                host: Host::default(),
                sniff_host: Host::default(),
                dns_mode: None,
                uid: None,
                process: String::new(),
                process_path: String::new(),
                remote_destination: String::new(),
                src_geoip: None,
                dst_geoip: None,
                src_asn: String::new(),
                dst_asn: String::new(),
                rematch_name: String::new(),
                special_rules: String::new(),
                special_proxy: String::new(),
            },
            Box::new([Arc::from("a"), Arc::from("s")]),
            Box::new([]),
            Arc::from("Match"),
            Arc::from(""),
            false,
            0,
        ))
    }

    #[test]
    fn only_a_reset_that_may_have_cut_a_reply_short_is_evidence() {
        use std::io::ErrorKind;
        // The download, what ended the connection, how long it had been idle and who closed first.
        type End = (Network, u64, ErrorKind, u64, bool);
        let learn = |ends: &[End]| {
            let mut r = Routed::new(None);
            r.freeze(now());
            let epoch = r.rig.out.network_epoch();
            for &(network, download, kind, idle, client_closed) in ends {
                let record = record_on(network);
                record.download.store(download, Ordering::Relaxed);
                record.set_end(ConnEnd::of_error(&kind.into()));
                let failed = close_sample(network == Network::Udp, download, record.end()).unwrap();
                let measured = Measured {
                    idle_ms: Some(idle),
                    client_closed,
                    window: Some((100, 20)),
                    ..Default::default()
                };
                r.worker
                    .handle(Event::Closed(epoch, record, measured, failed));
            }
            let at = r.worker.learning.time();
            let records = lock(r.worker.learning.state.groups.get("s").unwrap());
            let excluded = records
                .hosts
                .values()
                .any(|nodes| nodes.values().any(|f| f.until > at));
            (excluded, records.targets.is_empty())
        };
        let (tcp, reset) = (Network::Tcp, ErrorKind::ConnectionReset);
        // Idle, or closed by the client: no exclusion and no history either way.
        assert_eq!(learn(&[(tcp, 1, reset, SETTLED, false); 20]), (false, true));
        assert_eq!(learn(&[(tcp, 4096, reset, 0, true); 20]), (false, true));
        for end in [
            (tcp, 1, reset, SETTLED - 1, false),
            (tcp, 1 << 20, reset, 0, false),
            (tcp, 0, reset, SETTLED, true),
            (Network::Udp, 4096, reset, SETTLED, true),
            (tcp, 4096, ErrorKind::TimedOut, SETTLED, true),
            (tcp, 4096, ErrorKind::InvalidData, SETTLED, true),
        ] {
            assert_eq!(learn(&[end; 5]), (true, false), "{end:?}");
        }
        // An outage resets both kinds at once and still forgives them all.
        let outage: Vec<_> = (0..60)
            .map(|i| {
                (
                    tcp,
                    if i % 2 == 0 { 4096 } else { 0 },
                    reset,
                    SETTLED,
                    false,
                )
            })
            .collect();
        assert!(!learn(&outage).0);
    }
    #[test]
    fn a_connection_without_a_reply_puts_its_member_last() {
        use std::io::ErrorKind;
        let judged = |port: u16,
                      upload: u64,
                      download: u64,
                      age: u64,
                      end: ConnEnd,
                      patience: Option<u64>| {
            let mut r = Routed::new(None);
            let mut record = record_on(Network::Tcp);
            let inner = Arc::get_mut(&mut record).unwrap();
            inner.meta.dst_port = port;
            inner.start = SystemTime::now() - Duration::from_secs(age);
            record.upload.store(upload, Ordering::Relaxed);
            record.download.store(download, Ordering::Relaxed);
            record.set_end(end);
            let failed = close_sample(false, download, record.end()).unwrap();
            let epoch = r.rig.out.network_epoch();
            let measured = Measured {
                patience,
                ..Default::default()
            };
            r.worker
                .handle(Event::Closed(epoch, record, measured, failed));
            let records = lock(r.worker.learning.state.groups.get("s").unwrap());
            records.doubts.contains(&target::wildcard("", "1.2.3.4"))
        };
        let doubted =
            |port, upload, download, age, end| judged(port, upload, download, age, end, None);
        let reset = || ConnEnd::of_error(&ErrorKind::ConnectionReset.into());
        let end = ConnEnd::new;
        assert!(doubted(443, 500, 0, 1, reset()));
        assert!(doubted(443, 500, 0, 1, end(EndReason::Remote)));
        assert!(doubted(443, 500, 0, 9, end(EndReason::Local)));
        // The client changed its mind, had nothing to say, got its reply, or speaks a protocol
        // that may stay silent.
        assert!(!doubted(443, 500, 0, 1, end(EndReason::Local)));
        assert!(!doubted(443, 0, 0, 9, end(EndReason::Local)));
        assert!(!doubted(443, 500, 9, 9, end(EndReason::Remote)));
        assert!(!doubted(25, 500, 0, 1, end(EndReason::Remote)));
        // Unless it opened with something that a server answers.
        assert!(judged(8080, 500, 0, 1, end(EndReason::Remote), Some(8000)));
        assert!(!judged(8080, 500, 0, 1, end(EndReason::Local), Some(8000)));
    }
    #[test]
    fn a_client_that_gave_up_counts_while_the_node_keeps_the_connection() {
        let judged = |upload: u64, download: u64, age: u64| {
            let mut r = Routed::new(None);
            let mut record = record_on(Network::Tcp);
            let inner = Arc::get_mut(&mut record).unwrap();
            inner.meta.dst_port = 443;
            inner.start = SystemTime::now() - Duration::from_secs(age);
            record.upload.store(upload, Ordering::Relaxed);
            record.download.store(download, Ordering::Relaxed);
            let epoch = r.rig.out.network_epoch();
            let measured = Measured::default();
            let counts = r.worker.learning.abandoned(epoch, &record, measured);
            r.worker
                .handle(Event::Closed(epoch, record, measured, false));
            let records = lock(r.worker.learning.state.groups.get("s").unwrap());
            let doubted = records.doubts.contains(&target::wildcard("", "1.2.3.4"));
            assert_eq!(counts, doubted);
            counts
        };
        assert!(judged(500, 0, 9));
        // It changed its mind early, had nothing to say, or got its reply.
        assert!(!judged(500, 0, 1));
        assert!(!judged(0, 0, 9));
        assert!(!judged(500, 9, 9));
    }
    #[test]
    fn a_low_factor_neither_condemns_nor_hides_a_working_member() {
        let history = super::super::features::History {
            success: 10,
            connect_ms: 100,
            latency_ms: 200,
            ..Default::default()
        };
        let sample = Sample {
            port: 443,
            upload: 0.001,
            download: 0.009,
            minutes: 0.05,
            ..Default::default()
        };
        let (score, _) = ranking::score(&history, &sample, 0, 0.3, None, None);
        assert!(score < super::super::weight::ALLOWED);
        assert_eq!(ranking::quality(&sample, &history, score / 0.3), 0);
        let entry = |name: &str, weight, factor, excluded| Entry {
            name: name.into(),
            weight,
            last: 0,
            factor,
            floor: ranking::floor(factor),
            delay: 50,
            live: true,
            udp: true,
            excluded,
            deferred: false,
            blocked: false,
        };
        let entries = [
            entry("a", 1., 1., true),
            entry("b", score, 0.3, false),
            entry("c", 0.3, 1., false),
            // A factor above one lifts the score and does not raise the bar.
            entry("d", 0.5, 2., false),
        ];
        assert_eq!(ranking::order(&entries, 0, false, 0, None), [3, 1]);
    }
    #[tokio::test]
    async fn an_idle_reset_does_not_ask_about_the_site() {
        let sample = Sample {
            raw_host: "api.example.org".into(),
            host: "*.example.org".into(),
            port: 443,
            download: 0.01,
            ..Default::default()
        };
        for reset in [true, false] {
            let mut r = Routed::new(None);
            let group = r.rig.out.group("s").unwrap();
            let (tx, _rx) = mpsc::channel(6);
            let mut jobs = Jobs::new(group.shared(), &r.worker.learning, CancellationToken::new());
            jobs.sender = tx;
            r.worker.probes = Some(jobs);
            r.observe(
                "a",
                Sample {
                    reset,
                    ..sample.clone()
                },
                false,
            );
            // A site just asked about is not asked again, so what was left tells whether it was.
            let mut records = lock(r.worker.learning.state.groups.get("s").unwrap());
            let unasked = records.throttle.allow("*.example.org", &"a".into(), now());
            assert_eq!(unasked, reset);
        }
    }
    #[test]
    fn dns_pause_does_not_cross_a_network_change() {
        let r = Routed::new(None);
        let out = &r.rig.out;
        let epoch = out.network_epoch();
        out.smart_dns_stalled(epoch);
        assert!(!out.smart_dns_ready());
        out.network_changed();
        assert!(out.smart_dns_ready());
        out.smart_dns_stalled(epoch);
        assert!(out.smart_dns_ready());
    }
    #[test]
    fn retry_success_inside_nested_smart_does_not_penalize_the_parent() {
        let rig = Rig::new(&CONFIG.replace(
            "type: select, proxies: [s]",
            "type: smart, proxies: [s], url: 'https://probe.test'",
        ));
        let flow = Rig::flow("api.example.org");
        let group = rig.out.group("s").unwrap();
        let input = group.shared().learning.get().unwrap();
        rig.out.smart_attempt_failed(
            rig.out.network_epoch(),
            &["a".into(), "s".into(), "outer".into()],
            &["b".into(), "s".into(), "outer".into()],
            &flow,
            Duration::from_millis(10),
        );
        let mut rx = lock(&input.receiver);
        let events = rx.as_mut().unwrap();
        assert!(
            matches!(events.try_recv(),Ok(Event::Failed(_, g, n, _)) if &*g == "s" && &*n == "a")
        );
        assert!(events.try_recv().is_err());
    }
    #[test]
    fn udp_silence_only_moves_the_affected_endpoint() {
        for port in [53, 443, 5000] {
            let mut r = Routed::new(None);
            let mut rec = udp_record();
            let m = Arc::get_mut(&mut rec).unwrap();
            m.meta.dst_port = port;
            m.start -= Duration::from_secs(5);
            m.upload.store(80, Ordering::Relaxed);
            m.set_end(ConnEnd::new(EndReason::Timeout));
            let rig = Rig::new(CONFIG);
            let group = rig.out.group("s").unwrap();
            let input = group.shared().learning.get().unwrap();
            let mut f = Rig::flow("1.2.3.4");
            f.network = Network::Udp;
            f.dst = concord_common::Address::new("1.2.3.4", port);
            r.observe("a", flow_target(&f, None), true);
            input.closed(0, &rec, Measured::default());
            let event = lock(&input.receiver).as_mut().unwrap().try_recv();
            if port == 5000 {
                assert!(event.is_err());
                continue;
            }
            r.worker.handle(event.unwrap());
            let g = r.rig.out.group("s").unwrap();
            let pick = |f: &FlowMeta| {
                g.smart()
                    .unwrap()
                    .pick(&g, &g.members(), f, None, crate::Touch::Yes)
            };
            assert_eq!(pick(&f), 1);
            f.dst = concord_common::Address::new("1.2.3.4", 5000);
            assert_eq!(pick(&f), 0);
            assert!(
                lock(&r.worker.learning.state.groups["s"])
                    .targets
                    .is_empty()
            );
        }
    }
    #[tokio::test(start_paused = true)]
    async fn a_cached_winner_obeys_site_demotion() {
        let mut r = Routed::new(None);
        let f = Rig::flow("api.example.org");
        r.observe("a", flow_target(&f, None), true);
        assert_eq!(r.leaf("api.example.org"), "a");
        let err: std::io::Error = concord_common::CoreError::TargetRefused("refused".into()).into();
        let site = Outbounds::smart_site(&f, None);
        r.rig.out.smart_dial_failed(
            0,
            &["a".into(), "s".into()],
            site.as_deref(),
            &err,
            Duration::from_millis(40),
            true,
        );
        assert_eq!(r.leaf("api.example.org"), "b");
        assert_eq!(r.leaf("other.test.net"), "a");
    }
    #[test]
    fn udp_expiry_regression() {
        let mut routed = Routed::new(None);
        let record = udp_record();
        record.download.store(80, Ordering::Relaxed);
        record.set_end(ConnEnd::new(EndReason::Timeout));
        let rig = Rig::new(CONFIG);
        let group = rig.out.group("s").unwrap();
        let input = group.shared().learning.get().unwrap();
        input.closed(0, &record, Measured::default());
        let event = lock(&input.receiver).as_mut().unwrap().try_recv().unwrap();
        routed.worker.handle(event);
        let records = lock(&routed.worker.learning.state.groups["s"]);
        let h = records.targets.values().next().unwrap().get("a").unwrap();
        assert_eq!((h.success, h.failure), (1, 0));
    }

    #[test]
    fn cold_order_rechecks_exclusions_and_health_epoch() {
        let r = Routed::new(None);
        let mut flow = Rig::flow("www.example.org");
        flow.inbound.smart_destination = Some(Arc::new(concord_common::SmartDestination {
            host: "www.example.org".into(),
            ..Default::default()
        }));
        let group = r.rig.out.group("s").unwrap();
        let pick = || {
            group
                .smart()
                .unwrap()
                .pick(&group, &group.members(), &flow, None, crate::Touch::Yes)
        };
        let a = pick();
        let learning = &r.worker.learning;
        let [initial, _] = &learning.policies["s"].cold;
        let old_epoch = lock(initial).as_ref().unwrap().epoch;
        assert_eq!(pick(), a);
        group.health_watch().notify();
        assert_eq!(pick(), a);
        assert_ne!(lock(initial).as_ref().unwrap().epoch, old_epoch);
        let node = group.members().nodes()[a].name().clone();
        let mut data = lock(&learning.state.groups["s"]);
        data.mark_failure(super::super::store::FailureEvent {
            site: "*.example.org",
            target: "*.example.org",
            node: &node,
            code: 4,
            udp: false,
            now: learning.time(),
            max: 1,
            limit: 2,
        });
        drop(data);
        assert_ne!(pick(), a);
    }
    #[test]
    fn learned_target_respects_manual_selection_and_new_winner() {
        let mut routed = Routed::new(None);
        let s = Sample {
            raw_host: "test.org".into(),
            host: "*.test.org".into(),
            port: 443,
            ..Default::default()
        };
        routed.observe("b", s.clone(), true);
        assert_eq!(routed.leaf("test.org"), "b");
        routed.rig.store.set("s", "a");
        assert_eq!(routed.leaf("test.org"), "a");
        routed.rig.store.remove("s");
        assert_eq!(routed.leaf("test.org"), "b");
        routed.observe("a", s, true);
        assert_eq!(routed.leaf("test.org"), "a");
    }
    #[tokio::test]
    async fn status_and_target_exit_drive_the_next_pick() {
        let mut r = Routed::new(None);
        let group = r.rig.out.group("s").unwrap();
        let host = "api.example.org";
        let site = "*.example.org";
        r.rig
            .fetcher
            .serve_with("https://api.example.org/robots.txt", 403, &[], "");
        r.rig.fetcher.serve_with(
            "https://api.example.org/cdn-cgi/trace",
            200,
            &[],
            "ip=192.0.2.2\nloc=DE",
        );
        r.rig.fetcher.serve_with(
            "https://www.cloudflare.com/cdn-cgi/trace",
            200,
            &[],
            "ip=192.0.2.1\nloc=JP",
        );
        let answered = super::super::response::classify(
            &concord_download::FetchHead {
                status: 204,
                headers: vec![],
            },
            b"",
            now(),
        );
        // The site serves the other member, so refusing this one says something about it.
        let other = exits::Subject {
            group: "s".into(),
            node: "b".into(),
            site: site.into(),
            target: site.into(),
            host: host.into(),
            prefer: false,
        };
        r.worker.answer(
            0,
            (
                other,
                exits::Kind::Control,
                exits::Answer::Verdict(answered),
            ),
        );
        let (tx, mut rx) = mpsc::channel(6);
        let mut jobs = Jobs::new(group.shared(), &r.worker.learning, CancellationToken::new());
        jobs.sender = tx;
        r.worker.probes = Some(jobs);
        let sample = Sample {
            raw_host: host.into(),
            host: site.into(),
            port: 443,
            ..Default::default()
        };
        r.observe("a", sample.clone(), true);
        assert_eq!(r.leaf(host), "a");
        // A request was sent but the origin returned no data.
        let mut request = sample;
        request.upload = 1. / 1024.;
        r.observe("a", request, false);
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
                .unwrap();
            r.worker.handle(ev);
        }
        assert_eq!(r.leaf(host), "b");
        {
            let data = lock(r.worker.learning.state.groups.get("s").unwrap());
            let trace = data.sites.get(site).unwrap();
            assert_eq!(trace.label("a", data.exits.get("a")).unwrap().region, "de");
            assert_eq!(data.exits.get("a").unwrap().region, "jp");
            assert!(data.status(site, site, "a", false, now()));
            assert!(!data.status("other.test", "other.test", "a", false, now()));
        }
        let sub = exits::Subject {
            group: "s".into(),
            node: "a".into(),
            site: site.into(),
            target: site.into(),
            host: host.into(),
            prefer: false,
        };
        let verdict = super::super::response::classify(
            &concord_download::FetchHead {
                status: 204,
                headers: vec![],
            },
            b"",
            now(),
        );
        r.worker.answer(
            0,
            (sub, exits::Kind::Status, exits::Answer::Verdict(verdict)),
        );
        assert_eq!(r.leaf(host), "a");
    }
}
