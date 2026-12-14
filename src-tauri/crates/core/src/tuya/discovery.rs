//! Finding Tuya devices on the local network. Port of `src/main/tuya/discovery.ts` (UDP
//! announcements on 6666 / 6667 / 7000, plus a solicitation for silent 3.5 devices) and
//! `src/main/tuya/probe.ts` (which hosts of the local /24 accept TCP 6668).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpStream, UdpSocket};
use tokio::time::Instant;

use super::lan::{BoxFuture, PORT};
use super::protocol::{decode_broadcast, is_lan_ip, pack_frame, Version, UDP_KEY};

pub const UDP_PORTS: [u16; 3] = [6666, 6667, 7000];
pub const DEFAULT_SCAN: Duration = Duration::from_millis(6000);
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
/// Command of the "who is there" broadcast 3.5 devices answer.
const SOLICIT: u32 = 0x25;
const PROBE_WORKERS: usize = 24;
const MAX_SUBNETS: usize = 4;

/// One IPv4 address of this computer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Interface {
    pub address: Ipv4Addr,
    pub netmask: Ipv4Addr,
    pub internal: bool,
}

/// The IPv4 addresses of this computer's network adapters.
pub fn system_interfaces() -> Vec<Interface> {
    if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|interface| match interface.addr {
            if_addrs::IfAddr::V4(v4) => Some(Interface {
                address: v4.ip,
                netmask: v4.netmask,
                internal: v4.is_loopback(),
            }),
            _ => None,
        })
        .collect()
}

fn prefix(address: Ipv4Addr) -> String {
    let [a, b, c, _] = address.octets();
    format!("{a}.{b}.{c}")
}

fn lan_addresses(interfaces: &[Interface]) -> Vec<Ipv4Addr> {
    interfaces
        .iter()
        .filter(|entry| !entry.internal && is_lan_ip(&entry.address.to_string()))
        .map(|entry| entry.address)
        .collect()
}

/// Up to four `a.b.c` prefixes worth scanning. When the PC is on a 192.168 network, 172.16–31
/// addresses are left out: they are virtual adapters (Docker, WSL, Hyper-V).
pub fn local_subnets(interfaces: &[Interface]) -> Vec<String> {
    let addresses = lan_addresses(interfaces);
    let home = addresses.iter().any(|ip| ip.octets()[0] == 192);
    let mut subnets: Vec<String> = Vec::new();
    for address in addresses.into_iter().filter(|ip| !(home && ip.octets()[0] == 172)) {
        let prefix = prefix(address);
        if !subnets.contains(&prefix) {
            subnets.push(prefix);
        }
    }
    subnets.truncate(MAX_SUBNETS);
    subnets
}

/// Tells whether a host accepts a TCP connection on the Tuya port.
pub trait PortOpener: Send + Sync {
    fn open<'a>(&'a self, ip: &'a str) -> BoxFuture<'a, bool>;
}

pub struct TcpOpener;

impl PortOpener for TcpOpener {
    fn open<'a>(&'a self, ip: &'a str) -> BoxFuture<'a, bool> {
        Box::pin(async move { TcpStream::connect((ip, PORT)).await.is_ok() })
    }
}

/// Hosts `.1` to `.254` of each prefix that accept TCP 6668, at most 24 attempts at a time.
/// Stops starting attempts at `deadline`.
pub async fn probe_tcp(
    subnets: &[String],
    opener: Arc<dyn PortOpener>,
    timeout: Duration,
    deadline: Option<Instant>,
) -> Vec<String> {
    let targets: Arc<Vec<String>> = Arc::new(
        subnets
            .iter()
            .flat_map(|prefix| (1..=254).map(move |host| format!("{prefix}.{host}")))
            .collect(),
    );
    let next = Arc::new(AtomicUsize::new(0));
    let found = Arc::new(Mutex::new(Vec::new()));
    let mut workers = tokio::task::JoinSet::new();
    for _ in 0..PROBE_WORKERS.min(targets.len()) {
        let (targets, next, found, opener) = (targets.clone(), next.clone(), found.clone(), opener.clone());
        workers.spawn(async move {
            loop {
                let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
                if remaining.is_some_and(|left| left.is_zero()) {
                    break;
                }
                let Some(ip) = targets.get(next.fetch_add(1, Ordering::SeqCst)) else {
                    break;
                };
                let wait = remaining
                    .map_or(timeout, |left| left.min(timeout))
                    .max(Duration::from_millis(1));
                if tokio::time::timeout(wait, opener.open(ip)).await == Ok(true) {
                    found.lock().unwrap().push(ip.clone());
                }
            }
        });
    }
    while workers.join_next().await.is_some() {}
    let found = found.lock().unwrap().clone();
    found
}

/// A bound UDP socket.
pub trait UdpPort: Send {
    fn recv(&mut self) -> BoxFuture<'_, io::Result<(Vec<u8>, IpAddr)>>;
    fn send_to<'a>(&'a mut self, packet: &'a [u8], target: SocketAddrV4) -> BoxFuture<'a, io::Result<()>>;
}

pub trait UdpBinder: Send + Sync {
    fn bind(&self, port: u16) -> BoxFuture<'_, io::Result<Box<dyn UdpPort>>>;
}

/// Real sockets: `0.0.0.0:<port>`, address reuse (the Smart Life desktop app or another scan may
/// be listening too) and broadcast allowed.
pub struct SystemUdp;

struct SystemPort(UdpSocket);

impl UdpBinder for SystemUdp {
    fn bind(&self, port: u16) -> BoxFuture<'_, io::Result<Box<dyn UdpPort>>> {
        Box::pin(async move {
            let socket = socket2::Socket::new(
                socket2::Domain::IPV4,
                socket2::Type::DGRAM,
                Some(socket2::Protocol::UDP),
            )?;
            socket.set_reuse_address(true)?;
            socket.set_nonblocking(true)?;
            // Binding can succeed without broadcast permission; announcements are still heard.
            let _ = socket.set_broadcast(true);
            socket.bind(&SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)).into())?;
            Ok(Box::new(SystemPort(UdpSocket::from_std(socket.into())?)) as Box<dyn UdpPort>)
        })
    }
}

impl UdpPort for SystemPort {
    fn recv(&mut self) -> BoxFuture<'_, io::Result<(Vec<u8>, IpAddr)>> {
        Box::pin(async move {
            let mut buffer = vec![0u8; 2048];
            let (size, source) = self.0.recv_from(&mut buffer).await?;
            buffer.truncate(size);
            Ok((buffer, source.ip()))
        })
    }

    fn send_to<'a>(&'a mut self, packet: &'a [u8], target: SocketAddrV4) -> BoxFuture<'a, io::Result<()>> {
        Box::pin(async move { self.0.send_to(packet, target).await.map(|_| ()) })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LanAddress {
    pub id: String,
    pub ip: String,
    pub version: Option<Version>,
}

#[derive(Debug, Default)]
pub struct Discovery {
    /// Device id → where it answered from.
    pub found: HashMap<String, LanAddress>,
    /// Datagrams received, decodable or not.
    pub packets: usize,
    /// Which of [`UDP_PORTS`] could be bound.
    pub bound: [bool; 3],
    /// Ports the operating system refused to this app.
    pub blocked: Vec<u16>,
}

impl Discovery {
    /// One line saying what the scan could open and what it heard.
    pub fn summary(&self) -> String {
        let ports = |open: bool| {
            let list: Vec<String> = UDP_PORTS
                .iter()
                .zip(self.bound)
                .filter(|(_, bound)| *bound == open)
                .map(|(port, _)| port.to_string())
                .collect();
            if list.is_empty() {
                "none".to_string()
            } else {
                list.join(",")
            }
        };
        format!(
            "Tuya discovery: listening={} closed={} packets={} devices={}",
            ports(true),
            ports(false),
            self.packets,
            self.found.len()
        )
    }

    /// Lines for the log when the scan could not hear the network.
    pub fn warnings(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .blocked
            .iter()
            .map(|port| {
                format!("Tuya discovery: UDP {port} blocked; allow inbound UDP 6666, 6667 and 7000 for this app in Windows Firewall")
            })
            .collect();
        if self.packets == 0 && self.bound.iter().any(|bound| *bound) {
            lines.push(
                "Tuya discovery: no UDP announcements on 6666/6667/7000; check Windows Firewall inbound UDP rules for this app"
                    .into(),
            );
        }
        lines
    }
}

/// Broadcast address of `address` under `netmask`.
fn broadcast_of(address: Ipv4Addr, netmask: Ipv4Addr) -> Ipv4Addr {
    Ipv4Addr::from(u32::from(address) | !u32::from(netmask))
}

struct Heard {
    found: HashMap<String, LanAddress>,
    packets: usize,
}

/// Receives until the socket fails; a failed socket is simply dropped.
async fn listen(port: &mut dyn UdpPort, heard: &Mutex<Heard>) {
    while let Ok((packet, source)) = port.recv().await {
        let mut heard = heard.lock().unwrap();
        heard.packets += 1;
        let source = source.to_string();
        if let Some(device) = decode_broadcast(&packet).filter(|_| is_lan_ip(&source)) {
            // The sender's address is trusted over the one written inside the packet.
            heard.found.insert(
                device.id.clone(),
                LanAddress {
                    id: device.id,
                    ip: source,
                    version: device.version,
                },
            );
        }
    }
}

/// A port that could not be bound never yields anything.
async fn hear(port: Option<&mut Box<dyn UdpPort>>, heard: &Mutex<Heard>) {
    match port {
        Some(port) => listen(port.as_mut(), heard).await,
        None => std::future::pending().await,
    }
}

/// Listens for `duration` and returns every device heard.
pub async fn discover_lan(duration: Duration, binder: &dyn UdpBinder, interfaces: &[Interface]) -> Discovery {
    let mut result = Discovery::default();
    let mut ports: Vec<Option<Box<dyn UdpPort>>> = Vec::new();
    for (index, number) in UDP_PORTS.into_iter().enumerate() {
        match binder.bind(number).await {
            Ok(port) => {
                result.bound[index] = true;
                ports.push(Some(port));
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::PermissionDenied {
                    result.blocked.push(number);
                }
                ports.push(None);
            }
        }
    }
    if let Some(port) = ports[2].as_mut() {
        let preferred = local_subnets(interfaces);
        let entries = interfaces
            .iter()
            .filter(|entry| {
                !entry.internal && is_lan_ip(&entry.address.to_string()) && preferred.contains(&prefix(entry.address))
            })
            .take(MAX_SUBNETS);
        for entry in entries {
            let body = format!(r#"{{"from":"app","ip":"{}"}}"#, entry.address);
            let Ok(packet) = pack_frame(Version::V35, &UDP_KEY, 1, SOLICIT, body.as_bytes(), None) else {
                continue;
            };
            let target = SocketAddrV4::new(broadcast_of(entry.address, entry.netmask), UDP_PORTS[2]);
            // A failed solicitation still leaves the announcements.
            let _ = port.send_to(&packet, target).await;
        }
    }
    let heard = Mutex::new(Heard {
        found: HashMap::new(),
        packets: 0,
    });
    {
        let mut slots = ports.iter_mut();
        let mut next = || slots.next().and_then(|slot| slot.as_mut());
        let (first, second, third) = (next(), next(), next());
        let all = async { tokio::join!(hear(first, &heard), hear(second, &heard), hear(third, &heard)) };
        let _ = tokio::time::timeout(duration, all).await;
    }
    let heard = heard.into_inner().unwrap();
    result.found = heard.found;
    result.packets = heard.packets;
    result
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    #[test]
    fn the_summary_names_open_and_closed_ports_and_what_was_heard() {
        let mut scan = Discovery {
            bound: [true, false, true],
            packets: 4,
            ..Discovery::default()
        };
        scan.found.insert(
            "one".into(),
            LanAddress {
                id: "one".into(),
                ip: "192.168.0.9".into(),
                version: None,
            },
        );
        assert_eq!(
            scan.summary(),
            "Tuya discovery: listening=6666,7000 closed=6667 packets=4 devices=1"
        );
        assert_eq!(
            Discovery::default().summary(),
            "Tuya discovery: listening=none closed=6666,6667,7000 packets=0 devices=0"
        );
    }

    use super::super::protocol::unpack_frame;
    use super::*;

    fn interface(address: [u8; 4]) -> Interface {
        Interface {
            address: address.into(),
            netmask: [255, 255, 255, 0].into(),
            internal: false,
        }
    }

    type Datagram = (Vec<u8>, IpAddr);
    type Inbox = Arc<Mutex<VecDeque<io::Result<Datagram>>>>;
    type Sent = Arc<Mutex<Vec<(u16, Vec<u8>, SocketAddrV4)>>>;

    /// A scripted socket: yields the queued datagrams, then stays silent.
    struct FakePort {
        number: u16,
        inbox: Inbox,
        sent: Sent,
        /// Datagrams that arrive on this socket after it sends something.
        replies: Vec<Datagram>,
    }

    impl UdpPort for FakePort {
        fn recv(&mut self) -> BoxFuture<'_, io::Result<(Vec<u8>, IpAddr)>> {
            Box::pin(async move {
                let next = self.inbox.lock().unwrap().pop_front();
                match next {
                    Some(item) => item,
                    None => std::future::pending().await,
                }
            })
        }

        fn send_to<'a>(&'a mut self, packet: &'a [u8], target: SocketAddrV4) -> BoxFuture<'a, io::Result<()>> {
            Box::pin(async move {
                self.sent.lock().unwrap().push((self.number, packet.to_vec(), target));
                self.inbox.lock().unwrap().extend(self.replies.drain(..).map(Ok));
                Ok(())
            })
        }
    }

    #[derive(Default)]
    struct FakeBinder {
        bound: Mutex<Vec<u16>>,
        denied: Option<io::ErrorKind>,
        inboxes: HashMap<u16, Inbox>,
        replies: Mutex<HashMap<u16, Vec<Datagram>>>,
        sent: Sent,
    }

    impl FakeBinder {
        fn deliver(mut self, port: u16, item: io::Result<(Vec<u8>, IpAddr)>) -> Self {
            self.inboxes.entry(port).or_default().lock().unwrap().push_back(item);
            self
        }
    }

    impl UdpBinder for FakeBinder {
        fn bind(&self, port: u16) -> BoxFuture<'_, io::Result<Box<dyn UdpPort>>> {
            Box::pin(async move {
                if let Some(kind) = self.denied {
                    return Err(io::Error::from(kind));
                }
                self.bound.lock().unwrap().push(port);
                Ok(Box::new(FakePort {
                    number: port,
                    inbox: self.inboxes.get(&port).cloned().unwrap_or_default(),
                    sent: self.sent.clone(),
                    replies: self.replies.lock().unwrap().remove(&port).unwrap_or_default(),
                }) as Box<dyn UdpPort>)
            })
        }
    }

    fn announcement(ip: &str, version: &str) -> Vec<u8> {
        let body = format!(r#"{{"gwId":"light-1","ip":"{ip}","version":"{version}"}}"#);
        pack_frame(Version::V35, &UDP_KEY, 1, 19, body.as_bytes(), None).unwrap()
    }

    fn from(ip: [u8; 4]) -> IpAddr {
        IpAddr::V4(ip.into())
    }

    #[tokio::test(start_paused = true)]
    async fn listens_on_all_three_ports_and_uses_the_packet_source_address() {
        let binder = FakeBinder::default().deliver(
            7000,
            Ok((announcement("192.168.15.99", "3.5"), from([192, 168, 15, 9]))),
        );
        let scan = discover_lan(Duration::from_millis(10), &binder, &[]).await;
        assert_eq!(*binder.bound.lock().unwrap(), [6666, 6667, 7000]);
        assert_eq!(scan.bound, [true; 3]);
        assert_eq!(
            scan.found.values().collect::<Vec<_>>(),
            [&LanAddress {
                id: "light-1".into(),
                ip: "192.168.15.9".into(),
                version: Some(Version::V35)
            }]
        );
        assert!(scan.warnings().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn ignores_an_announcement_that_arrives_from_a_public_address() {
        let binder =
            FakeBinder::default().deliver(6667, Ok((announcement("192.168.15.9", "3.3"), from([203, 0, 113, 10]))));
        let scan = discover_lan(Duration::from_millis(10), &binder, &[]).await;
        assert!(scan.found.is_empty());
        assert_eq!(scan.packets, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn solicits_silent_3_5_devices_on_7000_and_accepts_the_unicast_reply() {
        let binder = FakeBinder::default();
        binder.replies.lock().unwrap().insert(
            7000,
            vec![(announcement("192.168.15.9", "3.5"), from([192, 168, 15, 9]))],
        );
        let scan = discover_lan(Duration::from_millis(1), &binder, &[interface([192, 168, 15, 40])]).await;

        let sent = binder.sent.lock().unwrap();
        assert_eq!(sent.len(), 1);
        let (port, packet, target) = &sent[0];
        assert_eq!(*port, 7000);
        assert_eq!(*target, SocketAddrV4::new([192, 168, 15, 255].into(), 7000));
        let frame = unpack_frame(Version::V35, &UDP_KEY, packet).unwrap();
        assert_eq!(frame.cmd, 0x25);
        assert_eq!(frame.payload, br#"{"from":"app","ip":"192.168.15.40"}"#);
        assert_eq!(scan.found["light-1"].ip, "192.168.15.9");
    }

    #[tokio::test(start_paused = true)]
    async fn solicits_only_real_home_networks() {
        let binder = FakeBinder::default();
        let mut loopback = interface([192, 168, 9, 1]);
        loopback.internal = true;
        let interfaces = [
            interface([192, 168, 15, 40]),
            interface([172, 20, 0, 1]),
            interface([8, 8, 8, 8]),
            loopback,
        ];
        discover_lan(Duration::from_millis(1), &binder, &interfaces).await;
        let targets: Vec<SocketAddrV4> = binder.sent.lock().unwrap().iter().map(|sent| sent.2).collect();
        assert_eq!(targets, [SocketAddrV4::new([192, 168, 15, 255].into(), 7000)]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_socket_error_after_binding_is_contained() {
        let binder = FakeBinder::default()
            .deliver(6666, Err(io::Error::other("UDP failed")))
            .deliver(6667, Ok((announcement("192.168.15.9", "3.3"), from([192, 168, 15, 9]))));
        let scan = discover_lan(Duration::from_millis(10), &binder, &[]).await;
        assert_eq!(scan.found.len(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_denied_bind_produces_the_windows_firewall_hint() {
        let binder = FakeBinder {
            denied: Some(io::ErrorKind::PermissionDenied),
            ..Default::default()
        };
        let scan = discover_lan(Duration::from_millis(1), &binder, &[interface([192, 168, 15, 40])]).await;
        assert_eq!(scan.bound, [false; 3]);
        assert_eq!(scan.blocked, [6666, 6667, 7000]);
        assert!(scan.warnings().iter().all(|line| line.contains("Windows Firewall")));
        assert_eq!(scan.warnings().len(), 3);
        assert!(binder.sent.lock().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn silence_on_bound_ports_is_reported() {
        let scan = discover_lan(Duration::from_millis(1), &FakeBinder::default(), &[]).await;
        assert_eq!(scan.warnings().len(), 1);
        assert!(scan.warnings()[0].contains("no UDP announcements"));
    }

    #[test]
    fn prefers_the_home_network_over_virtual_adapters() {
        assert_eq!(
            local_subnets(&[interface([192, 168, 15, 40]), interface([172, 20, 0, 1])]),
            ["192.168.15"]
        );
        assert_eq!(
            local_subnets(&[interface([172, 20, 0, 1]), interface([10, 0, 0, 5])]),
            ["172.20.0", "10.0.0"]
        );
        assert_eq!(
            local_subnets(&[interface([192, 168, 1, 2]), interface([192, 168, 1, 3])]),
            ["192.168.1"]
        );
        let many: Vec<Interface> = (1..=6).map(|n| interface([10, 0, n, 1])).collect();
        assert_eq!(local_subnets(&many).len(), 4);
        assert!(local_subnets(&[interface([8, 8, 8, 8])]).is_empty());
    }

    #[test]
    fn computes_the_broadcast_address_from_the_netmask() {
        assert_eq!(
            broadcast_of([192, 168, 15, 40].into(), [255, 255, 255, 0].into()),
            Ipv4Addr::new(192, 168, 15, 255)
        );
        assert_eq!(
            broadcast_of([10, 1, 2, 3].into(), [255, 255, 0, 0].into()),
            Ipv4Addr::new(10, 1, 255, 255)
        );
    }

    struct FakeOpener {
        open: &'static str,
        delay: Duration,
        visited: Mutex<Vec<String>>,
        in_flight: AtomicUsize,
        peak: AtomicUsize,
    }

    impl FakeOpener {
        fn new(open: &'static str, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                open,
                delay,
                visited: Mutex::default(),
                in_flight: AtomicUsize::new(0),
                peak: AtomicUsize::new(0),
            })
        }
    }

    impl PortOpener for FakeOpener {
        fn open<'a>(&'a self, ip: &'a str) -> BoxFuture<'a, bool> {
            Box::pin(async move {
                self.visited.lock().unwrap().push(ip.to_string());
                let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                self.peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                self.in_flight.fetch_sub(1, Ordering::SeqCst);
                ip == self.open
            })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn probes_every_host_of_the_given_prefix_with_bounded_parallelism() {
        let opener = FakeOpener::new("192.168.15.9", Duration::from_millis(5));
        let found = probe_tcp(&["192.168.15".into()], opener.clone(), DEFAULT_PROBE_TIMEOUT, None).await;
        assert_eq!(found, ["192.168.15.9"]);
        let visited = opener.visited.lock().unwrap();
        assert_eq!(visited.len(), 254);
        assert!(visited.iter().all(|ip| ip.starts_with("192.168.15.")));
        assert!(opener.peak.load(Ordering::SeqCst) <= 24);
    }

    #[tokio::test(start_paused = true)]
    async fn a_host_slower_than_the_timeout_counts_as_closed() {
        let opener = FakeOpener::new("192.168.15.9", Duration::from_millis(500));
        let found = probe_tcp(&["192.168.15".into()], opener, DEFAULT_PROBE_TIMEOUT, None).await;
        assert!(found.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn stops_starting_attempts_at_the_deadline() {
        let opener = FakeOpener::new("192.168.15.250", Duration::from_millis(150));
        let deadline = Instant::now() + Duration::from_millis(400);
        let started = Instant::now();
        let found = probe_tcp(
            &["192.168.15".into()],
            opener.clone(),
            DEFAULT_PROBE_TIMEOUT,
            Some(deadline),
        )
        .await;
        assert!(found.is_empty());
        assert!(started.elapsed() <= Duration::from_millis(400));
        assert!(opener.visited.lock().unwrap().len() < 254);
    }
}
