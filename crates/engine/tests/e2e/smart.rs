use super::*;

#[derive(Clone)]
enum Hold {
    Delay(Duration),
    Until(tokio::sync::watch::Receiver<bool>),
}

/// A SOCKS5 server that holds its answer to the n-th CONNECT for `target` according to `holds[n]`
/// (the last one for every later connection), then relays like `upstream_socks`. Other targets,
/// such as the group's tests, are not held.
async fn held_socks(target: SocketAddr, holds: Vec<Hold>) -> (u16, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let wanted = target.to_string();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let log = log.clone();
            let holds = holds.clone();
            let wanted = wanted.clone();
            tokio::spawn(async move {
                let mut greeting = [0u8; 2];
                client.read_exact(&mut greeting).await.ok()?;
                let mut methods = vec![0u8; usize::from(greeting[1])];
                client.read_exact(&mut methods).await.ok()?;
                client.write_all(&[5, 0]).await.ok()?;
                let target = read_socks_target(&mut client).await?;
                let earlier = {
                    let mut log = lock(&log);
                    let earlier = log.iter().filter(|seen| **seen == wanted).count();
                    log.push(target.clone());
                    earlier
                };
                if target == wanted {
                    match holds.get(earlier).or(holds.last()).cloned() {
                        Some(Hold::Delay(delay)) => tokio::time::sleep(delay).await,
                        Some(Hold::Until(mut open)) => {
                            let _ = open.wait_for(|&released| released).await;
                        }
                        None => {}
                    }
                }
                // Never forward a background exit probe outside the fixture.
                let addr = target.parse::<SocketAddr>().ok()?;
                if !addr.ip().is_loopback() {
                    return None;
                }
                let mut remote = TcpStream::connect(addr).await.ok()?;
                client
                    .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                    .await
                    .ok()?;
                tokio::io::copy_bidirectional(&mut client, &mut remote)
                    .await
                    .ok()
            });
        }
    });
    (port, seen)
}

async fn slow_socks(target: SocketAddr, delays: Vec<Duration>) -> (u16, Arc<Mutex<Vec<String>>>) {
    held_socks(target, delays.into_iter().map(Hold::Delay).collect()).await
}

/// A port nothing listens on: a dial to it is refused at once.
fn closed_port() -> u16 {
    std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Every test of the group fails, so no member has a delay and the group's first member is the default.
fn smart_group(members: &str) -> String {
    format!(
        "proxy-groups:\n  - {{name: s, type: smart, proxies: [{members}], url: 'http://127.0.0.1:{}/', interval: 0}}\nrules:\n  - MATCH,s\n",
        closed_port()
    )
}

fn socks(name: &str, port: u16) -> String {
    format!("  - {{name: {name}, type: socks5, server: 127.0.0.1, port: {port}}}\n")
}

fn chain_of(rig: &Rig) -> Vec<String> {
    rig.engine.connections()[0]
        .chains
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// How many flows to `target` a SOCKS stub carried; the group's tests through it are left out.
fn carried(seen: &Mutex<Vec<String>>, target: SocketAddr) -> usize {
    let target = target.to_string();
    lock(seen).iter().filter(|seen| **seen == target).count()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_smart_group_redials_its_next_member_when_the_first_refuses() {
    let echo = tcp_echo().await;
    let (up, seen) = held_socks(echo, vec![]).await;
    let rig = Rig::new();
    let config = format!(
        "proxies:\n{}{}{}",
        socks("dead", closed_port()),
        socks("up", up),
        smart_group("dead, up")
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    let mut stream = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut stream).await;
    assert_eq!(carried(&seen, echo), 1);
    assert!(eventually(|| rig.engine.connection_count() == 1).await);
    assert_eq!(chain_of(&rig), vec!["up", "s"]);
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_warm_member_within_its_historical_budget_can_connect() {
    let echo = tcp_echo().await;
    let (slow, seen) = slow_socks(
        echo,
        vec![Duration::from_millis(400), Duration::from_millis(1500)],
    )
    .await;
    let rig = Rig::new();
    let config = format!("proxies:\n{}{}", socks("slow", slow), smart_group("slow"));
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    let mut first = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut first).await;
    drop(first);
    let mut second = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut second).await;
    assert_eq!(
        carried(&seen, echo),
        2,
        "the slow answer must not be cut short"
    );
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_member_slower_than_its_budget_gives_way_to_the_next() {
    let echo = tcp_echo().await;
    let (release_tx, release_rx) = tokio::sync::watch::channel(false);
    let (slow, slow_seen) = held_socks(
        echo,
        vec![
            Hold::Delay(Duration::from_millis(80)),
            Hold::Until(release_rx),
        ],
    )
    .await;
    let (up, up_seen) = held_socks(echo, vec![]).await;
    let rig = Rig::new();
    let config = format!(
        "proxies:\n{}{}{}",
        socks("slow", slow),
        socks("up", up),
        smart_group("slow, up")
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    let mut first = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut first).await;
    drop(first);
    assert_eq!(carried(&slow_seen, echo), 1);
    let mut second = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut second).await;
    assert_eq!(
        carried(&up_seen, echo),
        1,
        "the redial must reach the next member while the slow member is still held"
    );
    release_tx.send_replace(true);
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_smart_group_does_not_redial_another_member() {
    let echo = tcp_echo().await;
    let (up, seen) = held_socks(echo, vec![]).await;
    let rig = Rig::new();
    let config = format!(
        "proxies:\n{}{}{}",
        socks("up", up),
        socks("dead", closed_port()),
        smart_group("up, dead")
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    rig.engine.select("s", "dead").await.unwrap();
    assert_eq!(rig.selected("s").as_deref(), Some("dead"));
    assert!(refused(rig.mixed, echo).await);
    assert_eq!(rig.selected("s").as_deref(), Some("dead"));
    assert_eq!(carried(&seen, echo), 0, "the flow left the pinned member");
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_network_change_tests_every_member_of_a_smart_group() {
    let (server, hits) = http_server(HashMap::from([("/ok", "ok".to_string())])).await;
    let rig = Rig::new();
    let config = format!(
        "proxies:\n  - {{name: a, type: direct}}\n  - {{name: b, type: direct}}\nproxy-groups:\n  - {{name: s, type: smart, proxies: [a, b], url: 'http://{server}/ok', interval: 300, lazy: false}}\nrules:\n  - MATCH,s\n"
    );
    rig.apply(&config).await.unwrap();
    assert!(eventually(|| hits.load(Ordering::SeqCst) >= 2).await);
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let before = hits.load(Ordering::SeqCst);
    rig.engine.network_changed();
    assert!(
        eventually(|| hits.load(Ordering::SeqCst) >= before + 2).await,
        "hits stayed at {}",
        hits.load(Ordering::SeqCst)
    );
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_member_is_not_cut_short_for_an_ejected_one() {
    let echo = tcp_echo().await;
    let (slow, seen) = slow_socks(
        echo,
        vec![Duration::from_millis(400), Duration::from_millis(1500)],
    )
    .await;
    let rig = Rig::new();
    let config = format!(
        "proxies:\n{}{}proxy-groups:\n  - {{name: s, type: smart, proxies: [dead, slow], url: 'http://127.0.0.1:{}/', interval: 0, max-failed-times: 1}}\nrules:\n  - MATCH,s\n",
        socks("dead", closed_port()),
        socks("slow", slow),
        closed_port()
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    let mut first = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut first).await;
    drop(first);
    assert_eq!(carried(&seen, echo), 1);
    let mut second = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut second).await;
    assert_eq!(
        carried(&seen, echo),
        2,
        "each flow connected once through the slow member"
    );
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smart_reaches_the_sixth_member_in_the_parallel_batch() {
    let echo = tcp_echo().await;
    let (up, seen) = held_socks(echo, vec![]).await;
    let dead = closed_port();
    let proxies = format!(
        "proxies:\n{}{}{}{}{}{}{}",
        socks("d1", dead),
        socks("d2", dead),
        socks("d3", dead),
        socks("d4", dead),
        socks("d5", dead),
        socks("up", up),
        smart_group("d1, d2, d3, d4, up")
    );
    let rig = Rig::new();
    rig.apply(&proxies).await.unwrap();
    rig.engine.start_listeners().await;
    let mut stream = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut stream).await;
    assert_eq!(carried(&seen, echo), 1);
    rig.engine.shutdown().await;

    let proxies = format!(
        "proxies:\n{}{}{}{}{}{}{}",
        socks("d1", dead),
        socks("d2", dead),
        socks("d3", dead),
        socks("d4", dead),
        socks("d5", dead),
        socks("up", up),
        smart_group("d1, d2, d3, d4, d5, up")
    );
    let rig = Rig::new();
    rig.apply(&proxies).await.unwrap();
    rig.engine.start_listeners().await;
    let mut stream = socks_connect(rig.mixed, echo).await.unwrap();
    round_trip(&mut stream).await;
    assert_eq!(carried(&seen, echo), 2);
    assert_eq!(chain_of(&rig), vec!["up", "s"]);
    rig.engine.shutdown().await;
}

/// A SOCKS5 node on a fixed port that can be closed, refusing every connect, and opened again. A named target
/// goes to `echo` at once; an address, which is what the group's tests reach, is answered after `test_delay`.
struct Switched {
    port: u16,
    echo: SocketAddr,
    test_delay: Duration,
    serving: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Switched {
    async fn new(echo: SocketAddr, test_delay: Duration) -> Arc<Switched> {
        let node = Arc::new(Switched {
            port: closed_port(),
            echo,
            test_delay,
            serving: Mutex::new(None),
        });
        node.open().await;
        node
    }

    async fn open(&self) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, self.port))
            .await
            .unwrap();
        let (echo, test_delay) = (self.echo, self.test_delay);
        let task = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut greeting = [0u8; 2];
                    client.read_exact(&mut greeting).await.ok()?;
                    let mut methods = vec![0u8; usize::from(greeting[1])];
                    client.read_exact(&mut methods).await.ok()?;
                    client.write_all(&[5, 0]).await.ok()?;
                    let target = read_socks_target(&mut client).await?;
                    let to = match target.parse::<SocketAddr>() {
                        Ok(addr) if addr.ip().is_loopback() => {
                            tokio::time::sleep(test_delay).await;
                            addr
                        }
                        Ok(_) => return None,
                        Err(_) => echo,
                    };
                    let mut remote = TcpStream::connect(to).await.ok()?;
                    client
                        .write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0])
                        .await
                        .ok()?;
                    tokio::io::copy_bidirectional(&mut client, &mut remote)
                        .await
                        .ok()
                });
            }
        });
        *lock(&self.serving) = Some(task);
    }

    async fn close(&self) {
        let task = lock(&self.serving).take();
        if let Some(task) = task {
            task.abort();
            let _ = task.await;
        }
    }
}

async fn socks_connect_name(port: u16, host: &str) -> std::io::Result<TcpStream> {
    socks_connect_to(port, host, 7).await
}

async fn socks_connect_to(port: u16, host: &str, to: u16) -> std::io::Result<TcpStream> {
    let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
    stream.write_all(&[5, 1, 0]).await?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await?;
    let mut request = vec![5, 1, 0, 3, u8::try_from(host.len()).unwrap()];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&to.to_be_bytes());
    stream.write_all(&request).await?;
    let mut reply = [0u8; 10];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0 {
        return Err(std::io::Error::other(format!("socks reply {}", reply[1])));
    }
    Ok(stream)
}

/// The member a flow to `host` left through, with the group's `now` read while the flow is open.
async fn exit_and_now(rig: &Rig, host: &str) -> (String, String) {
    let mut stream = socks_connect_name(rig.mixed, host).await.unwrap();
    round_trip(&mut stream).await;
    let record = rig
        .engine
        .connections()
        .into_iter()
        .find(|record| format!("{:?}", record.meta.host).contains(host))
        .expect("the flow is in the table");
    let exit = record.chains[0].to_string();
    (exit, rig.selected("g").unwrap_or_default())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn now_is_the_member_a_new_site_dials_first_while_a_redial_takes_another() {
    let echo = tcp_echo().await;
    let (server, _) = http_server(HashMap::from([("/ok", "ok".to_string())])).await;
    let first = Switched::new(echo, Duration::ZERO).await;
    // The test round a refusal starts waits on this member, so it books nothing before the five refusals.
    let second = Switched::new(echo, Duration::from_secs(2)).await;
    let rig = Rig::new();
    let url = format!("http://{server}/ok");
    let config = format!(
        "proxies:\n{}{}proxy-groups:\n  - {{name: g, type: smart, proxies: [c1, c2], url: '{url}', interval: 0}}\nrules:\n  - MATCH,g\n",
        socks("c1", first.port),
        socks("c2", second.port),
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    for name in ["c1", "c2"] {
        assert!(rig.engine.test_delay(name, &url, 5000).await.value > 0);
    }
    assert_eq!(
        exit_and_now(&rig, "warm.com").await,
        ("c1".into(), "c1".into())
    );
    first.close().await;
    for site in ["s0.com", "s1.com", "s2.com", "s3.com"] {
        assert_eq!(
            exit_and_now(&rig, site).await,
            ("c2".into(), "c1".into()),
            "{site}: the first choice refused and the redial took the other member"
        );
    }
    assert_eq!(
        exit_and_now(&rig, "s4.com").await,
        ("c2".into(), "c2".into()),
        "the fifth refusal in a row ejects the first member"
    );
    first.open().await;
    assert_eq!(
        exit_and_now(&rig, "s5.com").await,
        ("c2".into(), "c2".into())
    );
    let back = async {
        while rig.selected("g").as_deref() != Some("c1") {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    };
    timeout(Duration::from_secs(40), back)
        .await
        .expect("the ejection ends");
    assert_eq!(
        exit_and_now(&rig, "s6.com").await,
        ("c1".into(), "c1".into())
    );
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_batch_drops_the_stalled_dial() {
    let echo = tcp_echo().await;
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let (slow, _) = held_socks(echo, vec![Hold::Until(rx)]).await;
    let dead = closed_port();
    let (up, seen) = held_socks(echo, vec![]).await;
    let rig = Rig::new();
    let cfg = format!(
        "proxies:\n{}{}{}{}{}{}",
        socks("d1", dead),
        socks("d2", dead),
        socks("d3", dead),
        socks("held", slow),
        socks("up", up),
        smart_group("d1,d2,d3,held,up")
    );
    rig.apply(&cfg).await.unwrap();
    rig.engine.start_listeners().await;
    let mut stream = timeout(Duration::from_secs(3), socks_connect(rig.mixed, echo))
        .await
        .unwrap()
        .unwrap();
    round_trip(&mut stream).await;
    assert_eq!(carried(&seen, echo), 1);
    assert_eq!(chain_of(&rig), vec!["up", "s"]);
    rig.engine.shutdown().await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smart_udp_retries_before_publishing_the_nat_session() {
    let echo = udp_echo().await;
    let (up, relayed) = upstream_socks_udp().await;
    let rig = Rig::new();
    let cfg = format!(
        "proxies:\n{}{}{}",
        socks("dead", closed_port()),
        socks("up", up),
        smart_group("dead,up")
    )
    .replace("type: socks5,", "type: socks5, udp: true,");
    rig.apply(&cfg).await.unwrap();
    rig.engine.start_listeners().await;
    let assoc = associate(rig.mixed).await;
    for n in 1..=2 {
        assert!(assoc.echoes(echo).await);
        assert_eq!(relayed.load(Ordering::SeqCst), n);
        assert_eq!(chain_of(&rig), vec!["up", "s"]);
    }
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cached_winner_refusal_redials_the_policy_on_the_same_stream() {
    let echo = tcp_echo().await;
    let (server, _) = http_server(HashMap::from([("/ok", "ok".to_string())])).await;
    let primary = Switched::new(echo, Duration::ZERO).await;
    let secondary = Switched::new(echo, Duration::from_millis(120)).await;
    let rig = Rig::new();
    let url = format!("http://{server}/ok");
    let config = format!(
        "proxies:\n{}{}proxy-groups:\n  - {{name: g, type: smart, proxies: [c1, c2], url: '{url}', interval: 0}}\nrules:\n  - MATCH,g\n",
        socks("c1", primary.port),
        socks("c2", secondary.port),
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    for name in ["c1", "c2"] {
        assert!(rig.engine.test_delay(name, &url, 5000).await.value > 0);
    }
    let host = "pin.example.com";
    assert_eq!(exit_and_now(&rig, host).await.0, "c1");
    assert!(eventually(|| rig.engine.connection_count() == 0).await);
    primary.close().await;
    let started = std::time::Instant::now();
    assert_eq!(exit_and_now(&rig, host).await.0, "c2");
    assert!(started.elapsed() >= Duration::from_millis(10));
    secondary.close().await;
    rig.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smart_real_traffic_survives_restart_and_influences_selection() {
    let echo = tcp_echo().await;
    // All-down recovery ignores learned weights.
    let (server, _) = http_server(HashMap::from([("/ok", "ok".to_owned())])).await;
    let url = format!("http://{server}/ok");
    let a = Switched::new(echo, Duration::ZERO).await;
    let b = Switched::new(echo, Duration::from_millis(100)).await;
    let config = format!(
        "proxies:\n{}{}proxy-groups:\n  - {{name: s, type: smart, proxies: [a,b], url: '{url}', interval: 0, collectdata: true, sample-rate: 1}}\nrules:\n  - MATCH,s\n",
        socks("a", a.port),
        socks("b", b.port),
    );
    let rig = Rig::new();
    // The second leaf wins only after two successful connections.
    let model = "tree\nversion=v4\nnum_class=1\nobjective=regression\nfeature_names=success\ntree_sizes=1\nTree=0\nnum_leaves=2\nsplit_feature=0\nthreshold=1.5\ndecision_type=2\nleft_child=-1\nright_child=-2\nleaf_value=0.1 2.75\nend of trees\n";
    std::fs::write(rig.home.path().join("Model.bin"), model).unwrap();
    let with_model = config.replace("type: smart,", "type: smart, uselightgbm: true,");
    rig.apply_with(&with_model, BTreeMap::from([("s".into(), "b".into())]))
        .await
        .unwrap();
    rig.engine.start_listeners().await;
    assert!(eventually(|| rig.home.path().join("Model.bin.last-good").exists()).await);
    let host = "learn.example.com";
    for _ in 0..2 {
        let mut stream = socks_connect_name(rig.mixed, host).await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        let data = vec![42u8; 32768];
        stream.write_all(&data).await.unwrap();
        let mut received = vec![0u8; data.len()];
        timeout(PATIENCE, stream.read_exact(&mut received))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(data, received);
        drop(stream);
        assert!(eventually(|| rig.engine.connection_count() == 0).await);
    }
    rig.engine.shutdown().await;
    let file = std::fs::read_dir(rig.home.path())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("smart-")
                && p.extension().is_some_and(|ext| ext == "json")
        })
        .expect("Smart checkpoint");
    let snapshot: serde_json::Value =
        serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let row = &snapshot["groups"]["s"]["targets"]["*.example.com"]["b"];
    assert_eq!(row["success"], 2, "{snapshot}");
    assert_eq!(row["failure"], 0);
    assert_eq!(row["upload"], 0.0625);
    assert_eq!(row["download"], 0.0625);
    assert!(row["latency_ms"].as_u64().unwrap() >= 15);
    assert!(row["down_max"].as_f64().unwrap() > 0.);
    assert_eq!(row["weights"][0], 2.75);
    assert_eq!(row["weights"][1], 0.);
    let csv = std::fs::read_to_string(rig.home.path().join("smart_weight_data.csv")).unwrap();
    assert!(csv.contains(",2.750000,LightGBM,"));
    assert_eq!(
        csv.lines()
            .filter(|line| line.contains("example.com"))
            .count(),
        2
    );

    // Copy only the snapshot into a clean home. No manual selection or live pin survives.
    let home = tempfile::tempdir().unwrap();
    for entry in std::fs::read_dir(rig.home.path()).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with("smart-") {
            std::fs::copy(entry.path(), home.path().join(entry.file_name())).unwrap();
        }
    }
    let restarted = Rig::at(home);
    restarted.apply(&config).await.unwrap();
    restarted.engine.start_listeners().await;
    for name in ["a", "b"] {
        assert!(restarted.engine.test_delay(name, &url, 5000).await.value > 0);
    }
    for (target, expected) in [("cold.example.net", "a"), (host, "b")] {
        let mut stream = socks_connect_name(restarted.mixed, target).await.unwrap();
        round_trip(&mut stream).await;
        let winner = restarted
            .engine
            .connections()
            .into_iter()
            .find(|r| r.meta.host.as_str() == target)
            .expect("restarted stream");
        assert_eq!(winner.chains[0].as_ref(), expected, "{target}");
    }
    restarted.engine.shutdown().await;
    a.close().await;
    b.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn smart_failover_keeps_an_established_stream_alive() {
    let echo = tcp_echo().await;
    let first = Switched::new(echo, Duration::ZERO).await;
    let second = Switched::new(echo, Duration::ZERO).await;
    let config = format!(
        "proxies:\n{}{}{}",
        socks("a", first.port),
        socks("b", second.port),
        smart_group("a,b")
    );
    let rig = Rig::new();
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    let host = "live.example.org";
    let mut active = socks_connect_name(rig.mixed, host).await.unwrap();
    round_trip(&mut active).await;
    first.close().await;
    let mut next = socks_connect_name(rig.mixed, host).await.unwrap();
    round_trip(&mut next).await;
    let exits = || {
        let mut nodes: Vec<_> = rig
            .engine
            .connections()
            .into_iter()
            .filter(|r| r.meta.host.as_str() == host)
            .map(|r| r.chains[0].to_string())
            .collect();
        nodes.sort();
        nodes
    };
    assert!(eventually(|| exits() == ["a", "b"]).await);
    tokio::time::sleep(Duration::from_millis(50)).await;
    round_trip(&mut active).await;
    round_trip(&mut next).await;
    second.close().await;
    rig.engine.shutdown().await;
}

/// The node accepts every flow and passes nothing on, not even that the client left.
async fn swallowing() -> SocketAddr {
    let hole = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = hole.local_addr().unwrap();
    tokio::spawn(async move {
        let mut held = Vec::new();
        while let Ok((stream, _)) = hole.accept().await {
            held.push(stream);
        }
    });
    addr
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_leaves_a_node_that_swallows_flows_once_its_client_gives_up() {
    leaves_once_the_client_gives_up(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_site_leaves_a_node_that_swallows_flows_once_its_client_resets() {
    leaves_once_the_client_gives_up(true).await;
}

async fn leaves_once_the_client_gives_up(resets: bool) {
    let echo = tcp_echo().await;
    let (server, _) = http_server(HashMap::from([("/ok", "ok".to_string())])).await;
    let first = Switched::new(swallowing().await, Duration::ZERO).await;
    let second = Switched::new(echo, Duration::from_millis(300)).await;
    let rig = Rig::new();
    let url = format!("http://{server}/ok");
    let config = format!(
        "proxies:\n{}{}proxy-groups:\n  - {{name: g, type: smart, proxies: [c1, c2], url: '{url}', interval: 0}}\nrules:\n  - MATCH,g\n",
        socks("c1", first.port),
        socks("c2", second.port),
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    for name in ["c1", "c2"] {
        assert!(rig.engine.test_delay(name, &url, 5000).await.value > 0);
    }
    let host = "silent.example.org";
    let mut client = socks_connect_to(rig.mixed, host, 443).await.unwrap();
    client.write_all(&[0x16, 3, 1, 0, 1, 1]).await.unwrap();
    let exits = || -> Vec<String> {
        let mut flows = rig.engine.connections();
        flows.retain(|flow| flow.meta.host.as_str() == host);
        flows
            .iter()
            .map(|flow| flow.chains[0].to_string())
            .collect()
    };
    // Longer than a TLS server may take to answer.
    tokio::time::sleep(Duration::from_millis(4300)).await;
    if resets {
        client.set_zero_linger().unwrap();
    }
    drop(client);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held: &[&str] = if resets { &[] } else { &["c1"] };
    assert_eq!(exits(), held, "the node still holds it");
    let mut client = socks_connect_to(rig.mixed, host, 443).await.unwrap();
    timeout(Duration::from_secs(3), round_trip(&mut client))
        .await
        .expect("the site moved to the member that answers");
    rig.engine.shutdown().await;
}

/// Port 53 over TCP says nothing about who speaks first, and a name less than an address does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_nameserver_given_by_name_leaves_a_node_that_swallows_its_queries() {
    let nameserver = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let answers = nameserver.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = nameserver.accept().await {
            tokio::spawn(async move {
                let len = client.read_u16().await.ok()?;
                let mut query = vec![0; usize::from(len)];
                client.read_exact(&mut query).await.ok()?;
                // The question alone, answered with 1.2.3.4.
                let name = query[12..].iter().position(|&byte| byte == 0)?;
                query.truncate(12 + name + 5);
                query[2..12].copy_from_slice(&[0x81, 0x80, 0, 1, 0, 1, 0, 0, 0, 0]);
                query.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 9, 0, 4, 1, 2, 3, 4]);
                client.write_u16(query.len() as u16).await.ok()?;
                client.write_all(&query).await.ok()
            });
        }
    });
    let (server, _) = http_server(HashMap::from([("/ok", "ok".to_string())])).await;
    let first = Switched::new(swallowing().await, Duration::ZERO).await;
    let second = Switched::new(answers, Duration::from_millis(300)).await;
    let port = port_to_bind_later();
    let rig = Rig::new();
    let url = format!("http://{server}/ok");
    let config = format!(
        "dns:\n  enable: true\n  listen: 127.0.0.1:{port}\n  enhanced-mode: redir-host\n  ipv6: false\n  default-nameserver: ['127.0.0.1:1']\n  nameserver: ['tcp://dns.example:53#g']\nproxies:\n{}{}proxy-groups:\n  - {{name: g, type: smart, proxies: [c1, c2], url: '{url}', interval: 0}}\nrules:\n  - MATCH,g\n",
        socks("c1", first.port),
        socks("c2", second.port),
    );
    rig.apply(&config).await.unwrap();
    rig.engine.start_listeners().await;
    for name in ["c1", "c2"] {
        assert!(rig.engine.test_delay(name, &url, 5000).await.value > 0);
    }
    let resolves = async |name: &str| {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let to = (Ipv4Addr::LOCALHOST, port);
        socket.send_to(&dns_query(name), to).await.unwrap();
        let mut buf = [0u8; 512];
        let answer = timeout(Duration::from_secs(7), socket.recv_from(&mut buf)).await;
        answer.is_ok_and(|got| buf[..got.unwrap().0].ends_with(&[1, 2, 3, 4]))
    };
    assert!(!resolves("a.example").await);
    // What it learned is taken in off the query path.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(resolves("b.example").await, "the nameserver moved");
    rig.engine.shutdown().await;
}
