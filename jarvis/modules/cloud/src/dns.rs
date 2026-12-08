//! DNS для колонки за OpenWrt. Системный резолвер musl валит запрос,
//! если AAAA не ответил, и тогда Grok показывает «ошибка DNS».
//! Спрашиваем только A-запись: сначала шлюз (роутер), потом nameserver из resolv.conf.

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const TTL: Duration = Duration::from_secs(30);

pub struct RouterDns {
    cache: Arc<Mutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>>,
}

impl RouterDns {
    pub fn new() -> Self {
        Self { cache: Arc::new(Mutex::new(HashMap::new())) }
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
            let ips = lookup_a(&host).await.map_err(|e| -> Box<dyn std::error::Error + Send + Sync> { Box::new(e) })?;
            remember(&cache, &host, &ips);
            Ok(to_addrs(ips))
        })
    }
}

fn to_addrs(ips: Vec<Ipv4Addr>) -> Addrs {
    Box::new(ips.into_iter().map(|ip| SocketAddr::new(ip.into(), 0)))
}

fn fresh(cache: &Mutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>, host: &str) -> Option<Vec<Ipv4Addr>> {
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    let (at, ips) = map.get(host)?;
    if at.elapsed() > TTL {
        map.remove(host);
        return None;
    }
    Some(ips.clone())
}

fn remember(cache: &Mutex<HashMap<String, (Instant, Vec<Ipv4Addr>)>>, host: &str, ips: &[Ipv4Addr]) {
    if ips.is_empty() {
        return;
    }
    let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
    if map.len() > 64 {
        map.clear();
    }
    map.insert(host.to_string(), (Instant::now(), ips.to_vec()));
}

async fn lookup_a(host: &str) -> io::Result<Vec<Ipv4Addr>> {
    if let Ok(ip) = host.parse::<Ipv4Addr>() {
        return Ok(vec![ip]);
    }
    if !valid_host(host) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "dns: неверное имя"));
    }
    let servers = dns_servers(&read_file("/etc/resolv.conf"), &read_file("/proc/net/route"));
    if servers.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "dns: нет DNS роутера"));
    }
    let mut last = io::Error::new(io::ErrorKind::NotFound, "dns: роутер не ответил");
    for ip in servers {
        match ask(SocketAddr::new(ip.into(), 53), host).await {
            Ok(Answer::Ips(ips)) => {
                let ips: Vec<_> = ips.into_iter().filter(|ip| !ip.is_unspecified()).collect();
                if !ips.is_empty() {
                    return Ok(ips);
                }
                last = io::Error::new(io::ErrorKind::NotFound, "dns: пустой ответ");
            }
            Ok(Answer::Nx) => last = io::Error::new(io::ErrorKind::NotFound, "dns: этот сервер не знает имя"),
            Ok(_) => last = io::Error::new(io::ErrorKind::NotFound, "dns: пустой ответ"),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn read_file(path: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
}

#[derive(Debug)]
pub(crate) enum Answer {
    Ips(Vec<Ipv4Addr>),
    Nx,
    Empty,
}

async fn ask(server: SocketAddr, host: &str) -> io::Result<Answer> {
    let id = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u16)
        .unwrap_or(1)
        ^ 0xA5A5;
    let query = encode_query(host, id).map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let sock = tokio::net::UdpSocket::bind(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0))).await?;
    sock.connect(server).await?;
    for _ in 0..2 {
        sock.send(&query).await?;
        let mut buf = [0u8; 512];
        let read = tokio::time::timeout(Duration::from_millis(1200), sock.recv(&mut buf)).await;
        let Ok(Ok(n)) = read else { continue };
        if let Some(answer) = decode_a(&buf[..n], id) {
            return Ok(answer);
        }
    }
    Err(io::Error::new(io::ErrorKind::TimedOut, "dns: нет ответа"))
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
    for line in route.lines().skip(1) {
        let mut f = line.split_whitespace();
        let _iface = f.next()?;
        let dest = f.next()?;
        let gw = f.next()?;
        if dest == "00000000" && gw != "00000000" {
            return parse_route_ip(gw);
        }
    }
    None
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

pub(crate) fn decode_a(buf: &[u8], id: u16) -> Option<Answer> {
    if buf.len() < 12 || u16::from_be_bytes([buf[0], buf[1]]) != id {
        return None;
    }
    let flags = u16::from_be_bytes([buf[2], buf[3]]);
    let rcode = flags & 0x000F;
    let ancount = u16::from_be_bytes([buf[6], buf[7]]) as usize;
    let mut pos = 12;
    skip_name(buf, &mut pos)?;
    pos = pos.checked_add(4)?;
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
        let rdlen = u16::from_be_bytes([buf[pos + 8], buf[pos + 9]]) as usize;
        pos += 10;
        let end = pos.checked_add(rdlen)?;
        if end > buf.len() {
            return None;
        }
        if typ == 1 && class == 1 && rdlen == 4 {
            ips.push(Ipv4Addr::new(buf[pos], buf[pos + 1], buf[pos + 2], buf[pos + 3]));
        }
        pos = end;
    }
    Some(if ips.is_empty() { Answer::Empty } else { Answer::Ips(ips) })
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
            vec![
                Ipv4Addr::new(192, 168, 1, 1),
                Ipv4Addr::new(77, 88, 8, 8),
            ]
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
        match decode_a(&packet, 0x1234) {
            Some(Answer::Ips(ips)) => assert_eq!(ips, vec![Ipv4Addr::new(1, 2, 3, 4)]),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn nxdomain_is_final() {
        let mut packet = encode_query("api.x.ai", 7).unwrap();
        packet[3] = 0x83;
        assert!(matches!(decode_a(&packet, 7), Some(Answer::Nx)));
    }
}
