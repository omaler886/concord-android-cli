//! Exercise the Android descriptor path without a privileged interface or any external routes.
#![cfg(target_os = "android")]

mod support;

use std::os::unix::net::UnixDatagram;
use std::sync::Arc;
use std::time::Duration;

use concord_common::Tasks;
use concord_tun::{Congestion, DeviceSource, DnsHijack, Prefix, TunDeps, TunOptions, TunRunner};
use tokio::time::timeout;

struct Echo;

#[async_trait::async_trait]
impl DnsHijack for Echo {
    async fn answer(&self, query: &[u8]) -> Option<Vec<u8>> {
        Some(query.to_vec())
    }
}

#[tokio::test]
async fn android_descriptor_carries_both_ip_families_and_closes_on_stop() {
    let (peer, device) = UnixDatagram::pair().unwrap();
    peer.set_nonblocking(true).unwrap();
    let peer = tokio::net::UnixDatagram::from_std(peer).unwrap();
    let (sink, _tcp, mut udp) = support::channel_sink();
    let deps = TunDeps {
        sink,
        dns: Some(Arc::new(Echo)),
        congestion: Congestion::Cubic,
        exclusion: None,
        address_sets: None,
        tasks: Tasks::current(Default::default(), Default::default()),
    };
    let options = TunOptions {
        mtu: 1500,
        auto_route: false,
        inet4_address: vec![Prefix::parse("198.18.0.1/30").unwrap()],
        inet6_address: vec![Prefix::parse("fdfe:dcba:9876::1/126").unwrap()],
        dns_hijack: vec!["any:53".into()],
        ..TunOptions::default()
    };
    let start = TunRunner::start(&options, DeviceSource::Adopt(device.into()), deps);
    let finished = start.finished();
    let runner = start.wait().await.unwrap();
    let limit = Duration::from_secs(5);
    for (src, dst) in [
        ("198.18.0.1:53000", "192.0.2.10:53"),
        ("[fdfe:dcba:9876::1]:53000", "[2001:db8::10]:53"),
    ] {
        let src = src.parse().unwrap();
        let mut dst: std::net::SocketAddr = dst.parse().unwrap();
        let packet = support::udp_packet(src, dst, &[42; 12]);
        peer.send(&packet).await.unwrap();
        let mut reply = [0; 1500];
        let n = timeout(limit, peer.recv(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let response = support::parse_udp(&reply[..n]).unwrap();
        assert_eq!((response.src, response.dst), (dst, src));
        assert_eq!(response.payload, [42; 12]);
        dst.set_port(9000);
        peer.send(&support::udp_packet(src, dst, b"ordinary UDP"))
            .await
            .unwrap();
        let (_, data, _) = timeout(limit, udp.recv()).await.unwrap().unwrap();
        assert_eq!(data.as_slice(), b"ordinary UDP");
    }
    timeout(limit, runner.stop()).await.unwrap();
    timeout(limit, finished.wait()).await.unwrap();
    assert!(peer.send(b"closed").await.is_err());
}
