//! Real nftables tests confined to private network namespaces.
use super::fixture::linux_root;
use crate::command::{self, cmd};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream, UdpSocket},
    time::Duration,
};

pub fn run_all(binary: &std::path::Path) -> Result<()> {
    linux_root()?;
    for kind in ["ban", "history", "config"] {
        let output = command::run(cmd!(
            "unshare",
            "--net",
            std::env::current_exe()?,
            "_network",
            kind
        ))?;
        println!("{output}");
    }
    println!(
        "{}",
        command::run(cmd!(
            "unshare",
            "--net",
            std::env::current_exe()?,
            "_network",
            "network-check",
            binary
        ))?
    );
    Ok(())
}
fn private() -> Result<()> {
    linux_root()?;
    ensure!(
        fs::read_link("/proc/self/ns/net")? != fs::read_link("/proc/1/ns/net")?,
        "ホストのネットワークでは実行しません"
    );
    Ok(())
}
pub fn inside(args: &[String]) -> Result<()> {
    private()?;
    match args.first().map(String::as_str) {
        Some("network-check") => network_check(std::path::Path::new(
            args.get(1).context("BDSCTLが必要です")?,
        )),
        Some("ban") => ban(),
        Some("history") => history(),
        Some("config") => super::network_config::run(),
        Some("send") => {
            ensure!(args.len() == 5, "send SOURCE DEST PROTOCOL PORT");
            send(&args[1], &args[2], &args[3], args[4].parse()?)
        }
        Some("join-http") => {
            let mut s =
                TcpStream::connect_timeout(&"127.0.0.1:29132".parse()?, Duration::from_secs(5))?;
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            s.write_all(b"GET /v1/join HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
            std::io::copy(&mut s, &mut std::io::sink())?;
            Ok(())
        }
        _ => anyhow::bail!("不明なネットワーク試験"),
    }
}
fn network_check(binary: &std::path::Path) -> Result<()> {
    let work = command::temporary("bds-network-check-")?;
    let mut config = bdsctl::config::Config::default();
    config.paths.store = work.0.canonicalize()?.join("store");
    fs::create_dir_all(config.data())?;
    fs::write(
        config.data().join("server.properties"),
        "transport=nethernet\nserver-port=19132\nserver-udp-ports=19132\n",
    )?;
    let path = work.0.join("config.toml");
    fs::write(&path, toml::to_string_pretty(&config)?)?;
    for name in ["ufw-ipban.nft.example", "ufw-ip-history.nft.example"] {
        apply(&fs::read_to_string(asset(name))?)?;
    }
    let before = table("bds_ipban")?;
    let history_before = table("bds_ip_history")?;
    let output = command::run(cmd!(binary, "--isolated-config", &path, "network-check"))?;
    for name in ["bds_ipban", "bds_ip_history"] {
        ensure!(
            output.contains(&format!("[一致] {name}のudp受信ポート")),
            "稼働中のnftablesと照合できません: {output}\n{before}\n{history_before}"
        );
    }
    ensure!(
        table("bds_ipban")? == before && table("bds_ip_history")? == history_before,
        "通信設定チェックが規則を変更しました"
    );
    fs::write(
        config.data().join("server.properties"),
        "transport=nethernet\nserver-udp-ports=19132-19133:32000-32000\n",
    )?;
    ensure!(
        !command::output(cmd!(binary, "--isolated-config", &path, "network-check"))?
            .status
            .success(),
        "矛盾するUDP範囲を拒否しません"
    );
    println!(
        "PASS on-demand network configuration check reads actual nftables selectors without mutation and rejects invalid UDP mappings"
    );
    Ok(())
}
fn asset(name: &str) -> std::path::PathBuf {
    command::root().join("bdsctl/assets").join(name)
}
fn input(program: &str, args: &[&str], text: &str, success: bool) -> Result<String> {
    use std::process::Stdio;
    let work = command::temporary("bds-nft-input-")?;
    let path = work.0.join("input");
    fs::write(&path, text)?;
    let mut c = std::process::Command::new(program);
    c.args(args).stdin(Stdio::from(fs::File::open(path)?));
    let output = command::output(c)?;
    ensure!(
        output.status.success() == success,
        "{program}の結果が違います: {} {}",
        output.stdout,
        output.stderr
    );
    Ok(output.stdout)
}
pub(super) fn apply(text: &str) -> Result<()> {
    input("nft", &["--check", "-f", "-"], text, true)?;
    input("nft", &["-f", "-"], text, true)?;
    Ok(())
}
fn table(name: &str) -> Result<Value> {
    Ok(serde_json::from_str::<Value>(&command::run(cmd!(
        "nft", "-j", "list", "table", "inet", name
    ))?)?["nftables"]
        .clone())
}
fn stable(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("packets");
            map.remove("bytes");
            for v in map.values_mut() {
                *v = stable(v.take());
            }
        }
        Value::Array(items) => {
            for v in items {
                *v = stable(v.take());
            }
        }
        _ => {}
    }
    value
}
fn connect(source: &str, target: SocketAddr) -> Result<TcpStream> {
    let socket = Socket::new(
        Domain::for_address(target),
        Type::STREAM,
        Some(Protocol::TCP),
    )?;
    socket.bind(&SocketAddr::new(source.parse()?, 0).into())?;
    socket.connect_timeout(&target.into(), Duration::from_millis(350))?;
    socket.set_read_timeout(Some(Duration::from_millis(350)))?;
    socket.set_write_timeout(Some(Duration::from_millis(350)))?;
    Ok(socket.into())
}
fn pair(source: &str, listener: &TcpListener) -> Result<(TcpStream, TcpStream)> {
    let client = connect(source, listener.local_addr()?)?;
    let (accepted, _) = listener.accept()?;
    accepted.set_read_timeout(Some(Duration::from_millis(350)))?;
    Ok((client, accepted))
}
fn exchange(pair: &mut (TcpStream, TcpStream)) -> Result<()> {
    pair.0.write_all(b"a")?;
    let mut byte = [0];
    pair.1.read_exact(&mut byte)?;
    ensure!(byte == *b"a", "TCP受信が違います");
    pair.1.write_all(b"b")?;
    pair.0.read_exact(&mut byte)?;
    ensure!(byte == *b"b", "TCP返信が違います");
    Ok(())
}
fn no_tcp(stream: &mut TcpStream) -> Result<()> {
    let result = stream.read(&mut [0; 16]);
    ensure!(
        result.is_err_and(|e| matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )),
        "拒否したTCPが届きました"
    );
    Ok(())
}
fn no_udp(socket: &UdpSocket) -> Result<()> {
    let result = socket.recv(&mut [0; 16]);
    ensure!(
        result.is_err_and(|e| matches!(
            e.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        )),
        "拒否したUDPが届きました"
    );
    Ok(())
}
fn udp(ip: &str, port: u16) -> Result<UdpSocket> {
    let socket = UdpSocket::bind(SocketAddr::new(ip.parse()?, port))?;
    socket.set_read_timeout(Some(Duration::from_millis(350)))?;
    Ok(socket)
}
fn ban() -> Result<()> {
    let text = fs::read_to_string(asset("ufw-ipban.nft.example"))?;
    let block = regex::Regex::new(r"(?s)set blocked_v4\s*\{(.*?)\}")?
        .captures(&text)
        .context("IPv4集合がありません")?
        .get(1)
        .unwrap()
        .as_str()
        .to_string();
    let banned: Vec<_> = regex::Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b")?
        .find_iter(&block)
        .map(|m| m.as_str().to_string())
        .collect();
    ensure!(banned.len() >= 2, "試験用IPが足りません");
    let port: u16 = regex::Regex::new(r"define minecraft_port\s*=\s*(\d+)")?
        .captures(&text)
        .context("ポートがありません")?[1]
        .parse()?;
    let server = "198.18.0.1";
    let control = "198.18.0.2";
    command::run(cmd!("ip", "link", "set", "lo", "up"))?;
    for ip in [server, control]
        .into_iter()
        .chain(banned.iter().map(String::as_str))
    {
        command::run(cmd!("ip", "addr", "add", format!("{ip}/32"), "dev", "lo"))?;
    }
    apply(
        "table inet acceptance {
 chain input { type filter hook input priority 0; policy accept; ct state established,related accept; tcp dport 2525 drop; }
 chain output { type filter hook output priority 0; policy accept; ct state established,related accept; }
}
",
    )?;
    let listener = TcpListener::bind((server, port))?;
    let receiver = udp(server, port)?;
    let allowed = udp(control, 0)?;
    let mut pairs = Vec::new();
    let mut datagrams = Vec::new();
    for ip in &banned {
        let mut p = pair(ip, &listener)?;
        exchange(&mut p)?;
        pairs.push(p);
        let socket = udp(ip, 0)?;
        socket.send_to(b"a", (server, port))?;
        let mut buf = [0; 16];
        let (n, peer) = receiver.recv_from(&mut buf)?;
        ensure!(&buf[..n] == b"a", "UDP試験の経路がありません");
        receiver.send_to(b"b", peer)?;
        ensure!(socket.recv(&mut buf)? == 1, "UDP返信がありません");
        datagrams.push((socket, peer));
    }
    let mut permitted = pair(control, &listener)?;
    apply(&text)?;
    for p in &mut pairs {
        p.0.write_all(b"x")?;
        no_tcp(&mut p.1)?;
        let _ = p.1.write_all(b"y");
        no_tcp(&mut p.0)?;
    }
    for (socket, peer) in &datagrams {
        socket.send_to(b"x", (server, port))?;
        no_udp(&receiver)?;
        let _ = receiver.send_to(b"y", peer);
        no_udp(socket)?;
    }
    exchange(&mut permitted)?;
    allowed.send_to(b"a", (server, port))?;
    let mut buf = [0; 16];
    let (n, peer) = receiver.recv_from(&mut buf)?;
    ensure!(
        n == 1 && peer.ip() == control.parse::<IpAddr>()?,
        "対象外UDPが拒否されました"
    );
    receiver.send_to(b"b", peer)?;
    ensure!(allowed.recv(&mut buf)? == 1, "対象外UDP返信がありません");
    println!("PASS established TCP/UDP blocked both ways while control traffic survives");
    for ip in &banned {
        ensure!(
            connect(ip, listener.local_addr()?).is_err(),
            "拒否した新規TCPが接続しました"
        );
        let c = udp(ip, 0)?;
        c.send_to(b"new", (server, port))?;
        no_udp(&receiver)?;
    }
    for management_port in [22, 80, 443] {
        let service = TcpListener::bind((server, management_port))?;
        for ip in &banned {
            let mut p = pair(ip, &service)?;
            exchange(&mut p)?;
        }
    }
    let service = TcpListener::bind((server, 2525))?;
    ensure!(
        connect(control, service.local_addr()?).is_err(),
        "後段の拒否を迂回しました"
    );
    println!(
        "PASS new game flows are blocked, management ports work and later firewall denies remain effective"
    );
    apply(&text)?;
    apply(&text)?;
    let rules = table("bds_ipban")?;
    let items = rules.as_array().unwrap();
    ensure!(
        items.iter().filter(|i| i.get("chain").is_some()).count() == 2
            && items.iter().filter(|i| i.get("rule").is_some()).count() == 4
            && items
                .iter()
                .filter_map(|i| i.get("chain"))
                .all(|i| i["prio"] == -10),
        "拒否表が重複・変更されました"
    );
    input(
        "nft",
        &["-f", "-"],
        &(text.clone() + "\nadd rule inet bds_ipban missing_chain drop\n"),
        false,
    )?;
    ensure!(
        stable(table("bds_ipban")?) == stable(rules),
        "不正な設定が稼働中の拒否を変更しました"
    );
    drop(pairs);
    let unbanned = regex::Regex::new(r"elements\s*=\s*\{[^}]*\}")?
        .replacen(&text, 1, "")
        .into_owned();
    apply(&unbanned)?;
    for ip in &banned {
        let mut p = pair(ip, &listener)?;
        exchange(&mut p)?;
    }
    for (socket, peer) in datagrams {
        socket.send_to(b"a", (server, port))?;
        let (n, source) = receiver.recv_from(&mut buf)?;
        ensure!(n == 1 && source == peer, "解除後UDPが届きません");
        receiver.send_to(b"b", peer)?;
        ensure!(socket.recv(&mut buf)? == 1, "解除後の返信がありません");
    }
    println!("PASS atomic reapply, invalid-config preservation and single-set unban");
    Ok(())
}
fn send(source: &str, target: &str, protocol: &str, port: u16) -> Result<()> {
    let target = SocketAddr::new(target.parse()?, port);
    if protocol == "tcp" {
        connect(source, target)?.write_all(b"x")?;
    } else {
        udp(source, 0)?.send_to(b"x", target)?;
    }
    Ok(())
}
struct Peer {
    address: String,
    protocol: &'static str,
    tcp: Option<TcpListener>,
    udp: Option<UdpSocket>,
}
impl Peer {
    fn new(ip: &str, protocol: &'static str, port: u16) -> Result<Self> {
        let addr = SocketAddr::new(ip.parse()?, port);
        let socket = Socket::new(
            Domain::for_address(addr),
            if protocol == "tcp" {
                Type::STREAM
            } else {
                Type::DGRAM
            },
            None,
        )?;
        socket.set_reuse_address(true)?;
        if addr.is_ipv6() {
            socket.set_only_v6(true)?;
        }
        socket.bind(&addr.into())?;
        socket.set_read_timeout(Some(Duration::from_millis(350)))?;
        if protocol == "tcp" {
            socket.listen(16)?;
            Ok(Self {
                address: ip.into(),
                protocol,
                tcp: Some(socket.into()),
                udp: None,
            })
        } else {
            Ok(Self {
                address: ip.into(),
                protocol,
                tcp: None,
                udp: Some(socket.into()),
            })
        }
    }
    fn delivered(&self) -> Result<()> {
        let mut byte = [0];
        if let Some(tcp) = &self.tcp {
            let (mut peer, _) = tcp.accept()?;
            peer.set_read_timeout(Some(Duration::from_millis(350)))?;
            peer.read_exact(&mut byte)?;
        } else {
            ensure!(
                self.udp.as_ref().unwrap().recv(&mut byte)? == 1,
                "UDPが届きません"
            );
        }
        ensure!(byte == *b"x", "試験データが違います");
        Ok(())
    }
}
fn counter(name: &str) -> Result<u64> {
    let t = table("bds_ip_history")?;
    t.as_array()
        .unwrap()
        .iter()
        .find_map(|i| {
            i.get("counter")
                .filter(|c| c["name"] == name)
                .and_then(|c| c["packets"].as_u64())
        })
        .context("カウンターがありません")
}
fn history() -> Result<()> {
    let text = fs::read_to_string(asset("ufw-ip-history.nft.example"))?;
    let ns = format!("bds-xtask-net-{}", &bdsctl::util::nonce()?[..8]);
    command::run(cmd!("ip", "netns", "add", &ns))?;
    struct Namespace(String);
    impl Drop for Namespace {
        fn drop(&mut self) {
            let _ = command::cleanup(cmd!("ip", "netns", "del", &self.0));
        }
    }
    let _cleanup = Namespace(ns.clone());
    let server4 = "198.18.0.1";
    let client4 = "198.18.0.2";
    let server6 = "fd00:bd5::1";
    let client6 = "fd00:bd5::2";
    for args in [
        vec!["link", "set", "lo", "up"],
        vec![
            "link", "add", "server0", "type", "veth", "peer", "name", "client0",
        ],
        vec!["link", "set", "client0", "netns", &ns],
        vec!["addr", "add", "198.18.0.1/24", "dev", "server0"],
        vec![
            "-6",
            "addr",
            "add",
            "fd00:bd5::1/64",
            "dev",
            "server0",
            "nodad",
        ],
        vec!["link", "set", "server0", "up"],
        vec!["route", "add", "192.0.2.0/24", "dev", "server0"],
        vec!["-n", &ns, "link", "set", "lo", "up"],
        vec!["-n", &ns, "addr", "add", "198.18.0.2/24", "dev", "client0"],
        vec![
            "-n",
            &ns,
            "-6",
            "addr",
            "add",
            "fd00:bd5::2/64",
            "dev",
            "client0",
            "nodad",
        ],
        vec!["-n", &ns, "addr", "add", "192.0.2.10/32", "dev", "client0"],
        vec!["-n", &ns, "link", "set", "client0", "up"],
        vec!["-n", &ns, "route", "add", "default", "via", server4],
    ] {
        let mut c = cmd!("ip");
        c.args(args);
        command::run(c)?;
    }
    let send = |source: &str, protocol: &str, port: u16, blocked: bool| -> Result<()> {
        let target = if source.contains(':') {
            server6
        } else {
            server4
        };
        let out = command::output(cmd!(
            "ip",
            "netns",
            "exec",
            &ns,
            std::env::current_exe()?,
            "_network",
            "send",
            source,
            target,
            protocol,
            port.to_string()
        ))?;
        if blocked && protocol == "tcp" {
            ensure!(!out.status.success(), "拒否したTCPが接続しました");
        } else if !blocked {
            ensure!(out.status.success(), "送信に失敗しました: {}", out.stderr);
        }
        Ok(())
    };
    let mut peers = Vec::new();
    for ip in [server4, server6] {
        for protocol in ["tcp", "udp"] {
            peers.push(Peer::new(ip, protocol, 19132)?);
        }
    }
    apply(&text)?;
    for peer in &peers {
        for _ in 0..2 {
            send(
                if peer.address.contains(':') {
                    client6
                } else {
                    client4
                },
                peer.protocol,
                19132,
                false,
            )?;
            peer.delivered()?;
        }
    }
    ensure!(
        counter("log_attempted")? == 4 && counter("candidates")? == 4,
        "IPv4/IPv6・TCP/UDPの重複制御が違います"
    );
    let web = Peer::new(server4, "tcp", 443)?;
    send(client4, "tcp", 443, false)?;
    web.delivered()?;
    udp("127.0.0.1", 0)?.send_to(b"x", (server4, 19132))?;
    peers[1].delivered()?;
    ensure!(
        counter("log_attempted")? == 4,
        "管理・ループバック通信を観測しました"
    );
    println!(
        "PASS IPv4/IPv6 and separate TCP/UDP keys, duplicate suppression, management and local-probe exclusions"
    );
    apply(
        &text
            .replace("timeout 5m", "timeout 2s")
            .replace("gc-interval 1m", "gc-interval 100ms"),
    )?;
    send(client4, "udp", 19132, false)?;
    peers[1].delivered()?;
    std::thread::sleep(Duration::from_millis(1300));
    send(client4, "udp", 19132, false)?;
    peers[1].delivered()?;
    ensure!(counter("log_attempted")? == 1, "重複の有効期限が違います");
    std::thread::sleep(Duration::from_millis(900));
    send(client4, "udp", 19132, false)?;
    peers[1].delivered()?;
    ensure!(counter("log_attempted")? == 2, "期限切れを再記録しません");
    apply(&text.replace("5/second burst 50", "1/hour burst 1"))?;
    for peer in &peers {
        send(
            if peer.address.contains(':') {
                client6
            } else {
                client4
            },
            peer.protocol,
            19132,
            false,
        )?;
        peer.delivered()?;
    }
    ensure!(
        counter("log_attempted")? == 1
            && counter("rate_limited")? >= 3
            && counter("set_add_failed")? == 0,
        "共通レート制限が違います"
    );
    apply(&text.replace("size 4096", "size 1"))?;
    for peer in &peers {
        send(
            if peer.address.contains(':') {
                client6
            } else {
                client4
            },
            peer.protocol,
            19132,
            false,
        )?;
        peer.delivered()?;
    }
    ensure!(
        counter("log_attempted")? == 2 && counter("set_add_failed")? >= 2,
        "集合満杯の扱いが違います"
    );
    println!("PASS first-observation expiry, shared rate limiting and full sets preserve delivery");
    apply(&text)?;
    for protocol in ["tcp", "udp"] {
        send("192.0.2.10", protocol, 19132, false)?;
        peers[if protocol == "tcp" { 0 } else { 1 }].delivered()?;
    }
    apply(&fs::read_to_string(asset("ufw-ipban.nft.example"))?)?;
    apply(&text)?;
    for protocol in ["tcp", "udp"] {
        send("192.0.2.10", protocol, 19132, true)?;
    }
    no_udp(peers[1].udp.as_ref().unwrap())?;
    ensure!(counter("log_attempted")? == 2, "拒否した試行を観測しません");
    send(client4, "udp", 19132, false)?;
    peers[1].delivered()?;
    apply(&text)?;
    apply(
        "table inet later_ufw {
 chain input { type filter hook input priority 0; policy accept; ip6 saddr fd00:bd5::2 meta l4proto { tcp, udp } th dport 19132 drop; }
}
",
    )?;
    for protocol in ["tcp", "udp"] {
        send(client6, protocol, 19132, true)?;
    }
    no_udp(peers[3].udp.as_ref().unwrap())?;
    ensure!(
        counter("log_attempted")? == 2,
        "IPv6の後段拒否が観測を迂回しました"
    );
    apply(&text)?;
    apply(&text)?;
    let before = table("bds_ip_history")?;
    ensure!(
        before
            .as_array()
            .unwrap()
            .iter()
            .filter(|i| i.get("chain").is_some())
            .count()
            == 2
            && before
                .as_array()
                .unwrap()
                .iter()
                .filter(|i| i.get("set").is_some())
                .count()
                == 2,
        "再適用が重複しました"
    );
    input(
        "nft",
        &["-f", "-"],
        &(text.clone() + "\nadd rule inet bds_ip_history missing_chain drop\n"),
        false,
    )?;
    ensure!(
        table("bds_ip_history")? == before,
        "不正な設定で稼働中の表を変更しました"
    );
    command::run(cmd!("nft", "destroy", "table", "inet", "bds_ip_history"))?;
    for (source, index) in [("192.0.2.10", 1), (client6, 3)] {
        send(source, "tcp", 19132, true)?;
        send(source, "udp", 19132, true)?;
        no_udp(peers[index].udp.as_ref().unwrap())?;
    }
    send(client4, "udp", 19132, false)?;
    peers[1].delivered()?;
    println!(
        "PASS IPBAN/later IPv6 denies, atomic reload, invalid-config rollback and independent observation removal"
    );
    Ok(())
}
