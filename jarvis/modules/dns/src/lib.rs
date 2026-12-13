//! Прямые подключения колонки используют IPv4 через роутер и DNS из resolv.conf.
//! Для SOCKS5h имя разрешает удалённая сторона.
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const MAX_TTL: Duration = Duration::from_secs(30);
const DNS_BUDGET: Duration = Duration::from_secs(4);
type Cache = Mutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>;

#[derive(Default)]
pub struct RouterDns {
    cache: Arc<Cache>,
}

impl RouterDns {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Resolve for RouterDns {
    fn resolve(&self, name: Name) -> Resolving {
        let cache = self.cache.clone();
        let host = name.as_str().trim_end_matches('.').to_ascii_lowercase();
        Box::pin(async move {
            if let Some(ips) = fresh(&cache, &host) {
                return Ok(to_addrs(ips));
            }
            if let Ok(ip) = host.parse::<Ipv4Addr>() {
                return Ok(to_addrs(vec![ip]));
            }
            if !valid_host(&host) {
                return Err(
                    io::Error::new(io::ErrorKind::InvalidInput, "dns: неверное имя").into(),
                );
            }
            // Локальные имена, mDNS и не-Linux платформы оставляем системному резолверу.
            if cfg!(target_os = "linux") && host.contains('.') && !host.ends_with(".local") {
                let (resolv, route, hosts) = tokio::join!(
                    tokio::fs::read_to_string("/etc/resolv.conf"),
                    tokio::fs::read_to_string("/proc/net/route"),
                    tokio::fs::read_to_string("/etc/hosts")
                );
                let listed = hosts.unwrap_or_default();
                let pinned = listed.lines().any(|line| {
                    line.split('#')
                        .next()
                        .unwrap_or_default()
                        .split_whitespace()
                        .skip(1)
                        .any(|entry| entry.eq_ignore_ascii_case(&host))
                });
                let servers = dns_servers(&resolv.unwrap_or_default(), &route.unwrap_or_default());
                if !pinned && !servers.is_empty() {
                    let servers: Vec<_> = servers
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip.into(), 53))
                        .collect();
                    let (ips, ttl) = lookup_a(&host, &servers).await?;
                    remember(&cache, &host, &ips, ttl);
                    return Ok(to_addrs(ips));
                }
            }
            let addresses: Vec<_> = tokio::net::lookup_host((host.as_str(), 0)).await?.collect();
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

fn to_addrs(ips: Vec<Ipv4Addr>) -> Addrs {
    Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip.into(), 0)))
}

fn fresh(cache: &Cache, host: &str) -> Option<Vec<Ipv4Addr>> {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let (until, ips) = map.get(host)?;
    if Instant::now() >= *until {
        map.remove(host);
        return None;
    }
    Some(ips.clone())
}

fn remember(cache: &Cache, host: &str, ips: &[Ipv4Addr], ttl: Duration) {
    if ips.is_empty() || ttl.is_zero() {
        return;
    }
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() >= 64 {
        map.retain(|_, (until, _)| *until > Instant::now());
        if map.len() >= 64 {
            let key = map.keys().next().unwrap().clone();
            map.remove(&key);
        }
    }
    map.insert(
        host.to_string(),
        (Instant::now() + ttl.min(MAX_TTL), ips.to_vec()),
    );
}

async fn lookup_a(host: &str, servers: &[SocketAddr]) -> io::Result<(Vec<Ipv4Addr>, Duration)> {
    let deadline = tokio::time::Instant::now() + DNS_BUDGET;
    let mut last = io::Error::new(io::ErrorKind::TimedOut, "dns: нет ответа");
    // Сначала пробуем каждый доступный сервер, затем повторяем потерянный запрос.
    for _ in 0..2 {
        for &server in servers.iter().take(4) {
            let end = deadline.min(tokio::time::Instant::now() + Duration::from_millis(900));
            if tokio::time::Instant::now() >= end {
                return Err(last);
            }
            match tokio::time::timeout_at(end, ask(server, host)).await {
                Ok(Ok(Answer::Ips(ips, ttl))) => return Ok((ips, ttl)),
                Ok(Ok(Answer::Nx)) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "dns: имя не найдено",
                    ));
                }
                Ok(Ok(_)) => last = io::Error::new(io::ErrorKind::NotFound, "dns: нет IPv4-адреса"),
                Ok(Err(e)) => last = io::Error::new(e.kind(), format!("dns: {e}")),
                Err(_) => last = io::Error::new(io::ErrorKind::TimedOut, "dns: нет ответа"),
            }
        }
    }
    Err(last)
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

#[derive(Debug)]
pub(crate) enum Answer {
    Ips(Vec<Ipv4Addr>, Duration),
    Nx,
    Empty,
    Truncated,
}

async fn ask(server: SocketAddr, host: &str) -> io::Result<Answer> {
    let id = getrandom::u32().map_err(|_| io::Error::other("dns: нет ID запроса"))? as u16;
    let query =
        encode_query(host, id).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let sock = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    sock.connect(server).await?;
    sock.send(&query).await?;
    let mut buf = [0u8; 4096];
    loop {
        let n = sock.recv(&mut buf).await?;
        match decode_a(&buf[..n], &query) {
            None => continue,
            Some(Answer::Truncated) => {
                let mut tcp = tokio::net::TcpStream::connect(server).await?;
                tcp.write_u16(query.len() as u16).await?;
                tcp.write_all(&query).await?;
                let mut packet = vec![0; tcp.read_u16().await? as usize];
                tcp.read_exact(&mut packet).await?;
                return decode_a(&packet, &query)
                    .ok_or_else(|| io::Error::other("dns: некорректный ответ TCP"));
            }
            Some(answer) => return Ok(answer),
        }
    }
}

pub(crate) fn dns_servers(resolv: &str, route: &str) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    if let Some(gw) = default_gateway(route) {
        push(&mut out, gw);
    }
    let listed = resolv_nameservers(resolv);
    for ip in &listed {
        if private(*ip) {
            push(&mut out, *ip);
        }
    }
    for ip in &listed {
        if !private(*ip) {
            push(&mut out, *ip);
        }
    }
    out
}

fn push(out: &mut Vec<Ipv4Addr>, ip: Ipv4Addr) {
    if !ip.is_unspecified() && !ip.is_broadcast() && !out.contains(&ip) {
        out.push(ip);
    }
}

fn private(ip: Ipv4Addr) -> bool {
    ip.is_private() || ip.is_loopback() || ip.is_link_local()
}

pub(crate) fn resolv_nameservers(resolv: &str) -> Vec<Ipv4Addr> {
    resolv
        .lines()
        .filter_map(|line| {
            let line = line.split('#').next()?.trim();
            let mut parts = line.split_whitespace();
            if !parts.next()?.eq_ignore_ascii_case("nameserver") {
                return None;
            }
            parts.next()?.parse().ok()
        })
        .collect()
}

pub(crate) fn default_gateway(route: &str) -> Option<Ipv4Addr> {
    route
        .lines()
        .filter_map(|line| {
            let mut f = line.split_whitespace();
            let dest = f.nth(1)?;
            let gw = parse_route_ip(f.next()?)?;
            let flags = u16::from_str_radix(f.next()?, 16).ok()?;
            let metric = f.nth(2)?.parse::<u32>().ok()?;
            let mask = f.next()?;
            (dest == "00000000" && mask == "00000000" && flags & 3 == 3 && !gw.is_unspecified())
                .then_some((metric, gw))
        })
        .min_by_key(|(metric, _)| *metric)
        .map(|(_, ip)| ip)
}

fn parse_route_ip(hex: &str) -> Option<Ipv4Addr> {
    if hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(Ipv4Addr::from(n.to_le_bytes()))
}

pub(crate) fn encode_query(host: &str, id: u16) -> Result<Vec<u8>, String> {
    if !valid_host(host) {
        return Err("неверное имя".into());
    }
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&id.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    for label in host.split('.') {
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes());
    Ok(out)
}

pub(crate) fn decode_a(buf: &[u8], query: &[u8]) -> Option<Answer> {
    if buf.len() < 12 || buf.get(..2)? != query.get(..2)? {
        return None;
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    if flags & 0xf800 != 0x8000 || buf[4..6] != [0, 1] {
        return None;
    }
    let question = query.get(12..)?;
    if !buf.get(12..query.len())?.eq_ignore_ascii_case(question) {
        return None;
    }
    if flags & 0x0200 != 0 {
        return Some(Answer::Truncated);
    }
    let rcode = flags & 0x000F;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = query.len();
    let mut ttl = MAX_TTL;
    if rcode == 3 {
        return Some(Answer::Nx);
    }
    if rcode != 0 {
        return Some(Answer::Empty);
    }
    let mut ips = Vec::new();
    for _ in 0..ancount {
        skip_name(buf, &mut pos)?;
        if pos + 10 > buf.len() {
            return None;
        }
        let typ = u16::from_be_bytes([buf[pos], buf[pos + 1]]);
        let class = u16::from_be_bytes([buf[pos + 2], buf[pos + 3]]);
        let seconds = u32::from_be_bytes(buf[pos + 4..pos + 8].try_into().ok()?);
        ttl = ttl.min(Duration::from_secs(seconds.into()));
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        let end = pos.checked_add(rdlen)?;
        if end > buf.len() {
            return None;
        }
        if typ == 1 && class == 1 && rdlen == 4 {
            let ip = Ipv4Addr::new(buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]);
            if !ip.is_unspecified() && !ip.is_broadcast() && !ips.contains(&ip) {
                ips.push(ip);
            }
        }
        pos = end;
    }
    Some(if ips.is_empty() {
        Answer::Empty
    } else {
        Answer::Ips(ips, ttl)
    })
}

fn skip_name(buf: &[u8], pos: &mut usize) -> Option<()> {
    let mut i = *pos;
    for _ in 0..32 {
        let len = *buf.get(i)? as usize;
        if len == 0 {
            *pos = i + 1;
            return Some(());
        }
        if len & 0xC0 == 0xC0 {
            if i + 1 >= buf.len() {
                return None;
            }
            *pos = i + 2;
            return Some(());
        }
        if len & 0xC0 != 0 {
            return None;
        }
        i = i.checked_add(1 + len)?;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn router_comes_before_public_dns() {
        let resolv = "nameserver 77.88.8.8\nnameserver 192.168.1.1\n# nameserver 1.1.1.1\n";
        let route = "Iface Destination Gateway Flags RefCnt Use Metric Mask MTU Window IRTT\n\
                     br0 00000000 0101A8C0 0003 0 0 0 00000000 0 0 0\n";
        assert_eq!(
            dns_servers(resolv, route),
            vec![Ipv4Addr::new(192, 168, 1, 1), Ipv4Addr::new(77, 88, 8, 8),]
        );
    }

    #[test]
    fn query_and_answer_roundtrip() {
        let query = encode_query("api.x.ai", 0x1234).unwrap();
        assert_eq!(&query[..2], &0x1234u16.to_be_bytes());
        let mut packet = query.clone();
        packet[2] = 0x81;
        packet[3] = 0x80;
        packet[6] = 0;
        packet[7] = 1;
        packet.extend_from_slice(&[0xC0, 0x0C, 0, 1, 0, 1, 0, 0, 0, 30, 0, 4, 1, 2, 3, 4]);
        match decode_a(&packet, &query) {
            Some(Answer::Ips(ips, _)) => assert_eq!(ips, vec![Ipv4Addr::new(1, 2, 3, 4)]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nxdomain_is_final() {
        let query = encode_query("api.x.ai", 7).unwrap();
        let mut packet = query.clone();
        packet[2] = 0x81;
        packet[3] = 0x83;
        assert!(matches!(decode_a(&packet, &query), Some(Answer::Nx)));
    }

    #[test]
    fn lowest_active_default_route_wins() {
        let routes = "invalid\neth0 00000000 0101A8C0 0002 0 0 0 00000000\neth1 00000000 0102A8C0 0003 0 0 90 00000000\nwlan0 00000000 0103A8C0 0003 0 0 10 00000000";
        assert_eq!(default_gateway(routes), Some(Ipv4Addr::new(192, 168, 3, 1)));
    }

    fn reply(query: &[u8], flags: u16) -> Vec<u8> {
        let mut answer = query.to_vec();
        answer[2..4].copy_from_slice(&flags.to_be_bytes());
        if flags == 0x8180 {
            answer[7] = 1;
            answer.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 7, 0, 4, 192, 0, 2, 1]);
        }
        answer
    }

    #[test]
    fn reject_unrelated_responses_and_do_not_cache_zero_ttl() {
        let query = encode_query("api.x.ai", 5).unwrap();
        let other = encode_query("api.y.ai", 5).unwrap();
        assert!(decode_a(&reply(&other, 0x8180), &query).is_none());
        assert!(decode_a(&query, &query).is_none());
        let cache = Cache::default();
        remember(&cache, "api.x.ai", &[Ipv4Addr::LOCALHOST], Duration::ZERO);
        assert!(fresh(&cache, "api.x.ai").is_none());
    }

    #[tokio::test]
    async fn lost_udp_query_is_retried_for_the_same_host() {
        let sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = sock.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0; 512];
            let _ = sock.recv_from(&mut buf).await.unwrap();
            let (n, peer) = sock.recv_from(&mut buf).await.unwrap();
            let expected = encode_query("api.x.ai", 0).unwrap();
            assert_eq!(&buf[2..n], &expected[2..]);
            sock.send_to(&reply(&buf[..n], 0x8180), peer).await.unwrap();
        });
        let (ips, _) = lookup_a("api.x.ai", &[addr]).await.unwrap();
        assert_eq!(ips, [Ipv4Addr::new(192, 0, 2, 1)]);
        task.await.unwrap();
    }

    #[tokio::test]
    async fn servfail_then_truncated_udp_retries_tcp_on_same_server() {
        let first = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let second = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let servers = [first.local_addr().unwrap(), second.local_addr().unwrap()];
        let tcp = tokio::net::TcpListener::bind(servers[1]).await.unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0; 512];
            for (sock, flags) in [(first, 0x8182), (second, 0x8380)] {
                let (n, peer) = sock.recv_from(&mut buf).await.unwrap();
                sock.send_to(&reply(&buf[..n], flags), peer).await.unwrap();
            }
            let (mut stream, _) = tcp.accept().await.unwrap();
            let n = stream.read_u16().await.unwrap() as usize;
            stream.read_exact(&mut buf[..n]).await.unwrap();
            let response = reply(&buf[..n], 0x8180);
            stream.write_u16(response.len() as u16).await.unwrap();
            stream.write_all(&response).await.unwrap();
        });
        let (ips, ttl) = lookup_a("api.x.ai", &servers).await.unwrap();
        assert_eq!(ips, [Ipv4Addr::new(192, 0, 2, 1)]);
        assert_eq!(ttl, Duration::from_secs(7));
        task.await.unwrap();
    }
}
