//! On-demand configuration evidence. Never send packets, bind ports or change firewall rules.
use crate::config::{self, Config};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    net::IpAddr,
    process::{Command, Stdio},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ports {
    first: u16,
    last: u16,
}
impl Ports {
    fn parse(text: &str) -> Result<Self> {
        let (first, last) = text.split_once('-').unwrap_or((text, text));
        ensure!(
            !first.is_empty()
                && !last.is_empty()
                && first
                    .bytes()
                    .chain(last.bytes())
                    .all(|b| b.is_ascii_digit()),
            "ポートは数値または開始-終了で指定してください"
        );
        let (first, last) = (first.parse()?, last.parse()?);
        ensure!(
            first > 0 && first <= last,
            "固定UDPポートは1〜65535の昇順で指定してください"
        );
        Ok(Self { first, last })
    }
    fn contains(self, port: u16) -> bool {
        (self.first..=self.last).contains(&port)
    }
}
impl fmt::Display for Ports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.first == self.last {
            write!(f, "{}", self.first)
        } else {
            write!(f, "{}-{}", self.first, self.last)
        }
    }
}
#[derive(Debug)]
struct Udp {
    local: Ports,
    external: Ports,
    mapped: bool,
}
impl Udp {
    fn parse(text: &str) -> Result<Option<Self>> {
        let text = text.trim();
        if text.is_empty() {
            return Ok(None);
        }
        let (external, local, mapped) = if let Some((prefix, local)) = text.rsplit_once(':') {
            let external = if let Some((address, external)) = prefix.rsplit_once(':') {
                let address = if let Some(address) = address.strip_prefix('[') {
                    address
                        .strip_suffix(']')
                        .context("外部アドレスの括弧が不正です")?
                } else {
                    address
                };
                address
                    .parse::<IpAddr>()
                    .context("外部アドレスが不正です")?;
                external
            } else {
                prefix
            };
            (external, local, true)
        } else {
            (text, text, false)
        };
        let (external, local) = (Ports::parse(external)?, Ports::parse(local)?);
        ensure!(
            external.last - external.first == local.last - local.first,
            "外部・内部UDP範囲のポート数が一致しません"
        );
        Ok(Some(Self {
            local,
            external,
            mapped,
        }))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Match,
    Mismatch,
    Unknown,
}
impl fmt::Display for State {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Match => "一致",
            Self::Mismatch => "不一致",
            Self::Unknown => "未確認",
        })
    }
}
struct Finding {
    label: String,
    state: State,
    detail: String,
    blocks: bool,
}
pub(crate) struct Report {
    findings: Vec<Finding>,
}
impl Report {
    fn add(
        &mut self,
        label: impl Into<String>,
        state: State,
        detail: impl Into<String>,
        blocks: bool,
    ) {
        self.findings.push(Finding {
            label: label.into(),
            state,
            detail: detail.into(),
            blocks,
        });
    }
    fn ensure_valid_settings(&self) -> Result<()> {
        ensure!(
            !self.findings.iter().any(|f| f.blocks),
            "通信設定に明確な不整合があります。停止前に設定を確認してください"
        );
        Ok(())
    }
}
impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for item in &self.findings {
            writeln!(
                f,
                "[{}] {}: {}{}",
                item.state,
                item.label,
                item.detail,
                if item.blocks {
                    "（停止前の解決が必要）"
                } else {
                    ""
                }
            )?;
        }
        writeln!(
            f,
            "設定の部分照合です。待受・UDP疎通・Minecraftへの参加成功は検査していません。"
        )
    }
}

// Real command evidence and controlled test evidence cross this private seam as data.
struct Evidence {
    ufw: Option<String>,
    tables: BTreeMap<&'static str, Value>,
}
impl Evidence {
    fn collect() -> Self {
        let ufw = read_command("ufw", &["status", "verbose"]);
        let mut tables = BTreeMap::new();
        for name in ["bds_ipban", "bds_ip_history"] {
            if let Some(value) = read_command("nft", &["--json", "list", "table", "inet", name])
                .and_then(|s| serde_json::from_str(&s).ok())
            {
                tables.insert(name, value);
            }
        }
        Self { ufw, tables }
    }
}
fn read_command(program: &str, args: &[&str]) -> Option<String> {
    let output = Command::new("timeout")
        .args(["--kill-after=1s", "5s", program])
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}
pub(crate) fn preflight(c: &Config) -> Result<()> {
    let report = inspect(
        config::properties(&c.data().join("server.properties")),
        Evidence::collect,
    );
    print!("{report}");
    report.ensure_valid_settings()
}
fn inspect(
    properties: Result<BTreeMap<String, String>>,
    evidence: impl FnOnce() -> Evidence,
) -> Report {
    match properties {
        Ok(properties) => audit(&properties, &evidence()),
        Err(_) => {
            let mut report = report_context();
            report.add(
                "TCP/UDP設定",
                State::Unknown,
                "server.propertiesを読み取れません。設定とアクセス権を手動で確認してください",
                false,
            );
            report
        }
    }
}
fn report_context() -> Report {
    let mut report = Report {
        findings: Vec::new(),
    };
    report.add(
        "外部経路",
        State::Unknown,
        "VPS管理画面の許可・NAT転送・外部アドレス・実際のクライアント接続は別途確認してください",
        false,
    );
    report.add(
        "規則全体",
        State::Unknown,
        "独自のbefore/after規則・他のnftables表・ルーティング・永続設定との一致は評価していません",
        false,
    );
    report
}
fn audit(properties: &BTreeMap<String, String>, evidence: &Evidence) -> Report {
    let mut report = report_context();
    let tcp = match config::port_from(properties) {
        Ok(port) => port,
        Err(error) => {
            report.add(
                "TCP/transport設定",
                State::Mismatch,
                format!("{error:#}"),
                true,
            );
            return report;
        }
    };
    report.add(
        "TCP設定",
        State::Match,
        format!("NetherNetの受付ポート {tcp}"),
        false,
    );
    let udp = match Udp::parse(
        properties
            .get("server-udp-ports")
            .map(String::as_str)
            .unwrap_or(""),
    ) {
        Ok(value) => value,
        Err(error) => {
            report.add("UDP設定", State::Mismatch, format!("{error:#}"), true);
            return report;
        }
    };
    if let Some(udp) = &udp {
        report.add(
            "UDP設定",
            State::Match,
            format!(
                "ローカル {} / 外部 {}{}",
                udp.local,
                udp.external,
                if udp.mapped {
                    "（転送・広告アドレスは別途確認）"
                } else {
                    ""
                }
            ),
            false,
        );
    } else {
        report.add(
            "UDP設定",
            State::Unknown,
            "省略・空欄は動的割当です。不正ではありませんが、使用UDP範囲を静的に照合できません",
            false,
        );
    }
    for ipv6 in [false, true] {
        ufw(
            &mut report,
            evidence.ufw.as_deref(),
            Ports {
                first: tcp,
                last: tcp,
            },
            "tcp",
            ipv6,
        );
        if let Some(udp) = &udp {
            ufw(&mut report, evidence.ufw.as_deref(), udp.local, "udp", ipv6);
        }
    }
    report.add(
        "UDP送信",
        State::Unknown,
        "相手側のUDPポートは接続ごとに異なります。送信許可と戻り通信の経路を別途確認してください",
        false,
    );
    for name in ["bds_ipban", "bds_ip_history"] {
        for (protocol, ports) in [
            (
                "tcp",
                Some(Ports {
                    first: tcp,
                    last: tcp,
                }),
            ),
            ("udp", udp.as_ref().map(|u| u.local)),
        ] {
            let label = format!("{name}の{protocol}受信ポート");
            let Some(ports) = ports else {
                report.add(
                    label,
                    State::Unknown,
                    "動的UDP割当のため照合できません",
                    false,
                );
                continue;
            };
            let Some(table) = evidence.tables.get(name) else {
                report.add(
                    label,
                    State::Unknown,
                    "未導入または稼働中の表を取得できません",
                    false,
                );
                continue;
            };
            match table_ports(table, protocol) {
                Some(covered) => {
                    let complete =
                        (ports.first..=ports.last).all(|p| covered.iter().any(|r| r.contains(p)));
                    report.add(label, if complete { State::Match } else { State::Mismatch },
                        if complete { "ルール内の受信対象ポート指定が設定範囲を含みます。規則全体の有効性の保証ではありません" } else { "ルール内の受信対象ポート指定が設定範囲を含みません。任意の観測・BAN設定は手動で確認してください" }, false);
                }
                None => report.add(
                    label,
                    State::Unknown,
                    "対応していない式があり対象ポートを断定できません",
                    false,
                ),
            }
        }
    }
    report.add(
        "IPBAN送信側",
        State::Unknown,
        "この確認は受信ルールのポート指定だけを照合します。送信側の対象も別途確認してください",
        false,
    );
    report
}

// Only simple numeric public IN rules are conclusive here; profiles and qualifiers stay unknown.
fn ufw(report: &mut Report, text: Option<&str>, ports: Ports, protocol: &str, ipv6: bool) {
    let label = format!(
        "UFW公開受信 {} {protocol} {ports}",
        if ipv6 { "IPv6" } else { "IPv4" }
    );
    let Some(text) = text.filter(|s| s.lines().any(|l| l == "Status: active")) else {
        report.add(
            label,
            State::Unknown,
            "UFWが無効または情報を取得できません",
            false,
        );
        return;
    };
    let mut remaining: Vec<_> = (ports.first..=ports.last).collect();
    let mut saw_family = false;
    for line in text.lines() {
        let fields: Vec<_> = line.split_whitespace().collect();
        let Some(action) = fields
            .iter()
            .position(|s| matches!(*s, "ALLOW" | "DENY" | "REJECT" | "LIMIT"))
        else {
            continue;
        };
        if fields.get(action + 1) != Some(&"IN") {
            continue;
        }
        if fields.contains(&"(v6)") != ipv6 {
            continue;
        }
        saw_family = true;
        let target = fields[..action]
            .iter()
            .filter(|s| **s != "(v6)")
            .copied()
            .collect::<Vec<_>>();
        let source = fields[action + 2..]
            .iter()
            .filter(|s| **s != "(v6)")
            .copied()
            .collect::<Vec<_>>();
        if target.len() != 1 {
            report.add(
                label,
                State::Unknown,
                "送信元・インターフェース等の条件付き規則があります",
                false,
            );
            return;
        }
        let target = target[0];
        let (range, kind) = target.split_once('/').unwrap_or((target, protocol));
        if kind != protocol {
            continue;
        }
        let rule_ports = if range == "Anywhere" {
            Ports {
                first: 1,
                last: 65535,
            }
        } else {
            let Ok(value) = Ports::parse(&range.replace(':', "-")) else {
                report.add(
                    label,
                    State::Unknown,
                    "アプリプロファイルまたは解釈できないポート指定があります",
                    false,
                );
                return;
            };
            value
        };
        if !remaining.iter().any(|p| rule_ports.contains(*p)) {
            continue;
        }
        if source != ["Anywhere"] || fields[action] == "LIMIT" {
            report.add(
                label,
                State::Unknown,
                "送信元制限またはLIMIT等の条件付き規則があります",
                false,
            );
            return;
        }
        if fields[action] != "ALLOW" {
            report.add(
                label,
                State::Mismatch,
                "対応する公開受信規則がALLOWではありません。UFW設定の整合を確認してください",
                false,
            );
            return;
        }
        remaining.retain(|p| !rule_ports.contains(*p));
        if remaining.is_empty() {
            report.add(
                label,
                State::Match,
                "UFWの公開受信ALLOW指定が範囲を含みます。他の規則は未確認です",
                false,
            );
            return;
        }
    }
    report.add(
        label,
        State::Unknown,
        if !saw_family && ipv6 {
            "IPv6の有効化状態・受信許可を確認できません"
        } else {
            "範囲全体の公開受信ALLOWを確認できません。独自規則・既定方針を含めて確認してください"
        },
        false,
    );
}

// Inspect port selectors, not packet-filter control flow or individual IP addresses.
fn table_ports(table: &Value, protocol: &str) -> Option<Vec<Ports>> {
    let entries = table.get("nftables")?.as_array()?;
    let mut covered = Vec::new();
    for entry in entries {
        let Some(rule) = entry.get("rule") else {
            continue;
        };
        if rule.get("chain")?.as_str()? != "input" {
            continue;
        }
        let expressions = rule.get("expr")?.as_array()?;
        let mut protocols: Option<Vec<&str>> = None;
        let mut ports = None;
        for expression in expressions {
            if expression.get("vmap").is_some() || expression.get("map").is_some() {
                return None;
            }
            let Some(m) = expression.get("match") else {
                continue;
            };
            if m["left"].get("concat").is_some() {
                return None;
            }
            if m["left"]["meta"]["key"] == "l4proto" {
                if m["op"] != "==" {
                    return None;
                }
                let selected = if let Some(values) = m["right"].get("set") {
                    values
                        .as_array()?
                        .iter()
                        .map(protocol_name)
                        .collect::<Option<Vec<_>>>()?
                } else {
                    vec![protocol_name(&m["right"])?]
                };
                narrow_protocols(&mut protocols, selected)?;
            }
            let payload = &m["left"]["payload"];
            let raw_port =
                payload["base"] == "th" && payload["offset"] == 16 && payload["len"] == 16;
            if payload["field"] == "dport" || raw_port {
                if m["op"] != "==" {
                    return None;
                }
                let kind = if raw_port {
                    "th"
                } else {
                    payload["protocol"].as_str()?
                };
                if kind != "th" {
                    narrow_protocols(&mut protocols, vec![kind])?;
                }
                if ports.is_some() {
                    return None;
                }
                ports = Some(json_ports(&m["right"])?);
            } else if payload["base"] == "th" {
                return None;
            }
        }
        if let Some(ports) = ports {
            if protocols?.contains(&protocol) {
                covered.extend(ports);
            }
        } else if expressions
            .iter()
            .any(|v| v.get("jump").is_some() || v.get("goto").is_some())
        {
            return None;
        }
    }
    Some(covered)
}
fn protocol_name(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| match value.as_u64() {
        Some(6) => Some("tcp"),
        Some(17) => Some("udp"),
        _ => None,
    })
}
fn narrow_protocols<'a>(
    known: &mut Option<Vec<&'a str>>,
    mut selected: Vec<&'a str>,
) -> Option<()> {
    if let Some(previous) = known {
        selected.retain(|p| previous.contains(p));
    }
    if selected.is_empty() {
        return None;
    }
    *known = Some(selected);
    Some(())
}
fn json_ports(value: &Value) -> Option<Vec<Ports>> {
    if let Some(port) = value
        .as_u64()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|p| *p > 0)
    {
        return Some(vec![Ports {
            first: port,
            last: port,
        }]);
    }
    if let Some(range) = value.get("range").and_then(Value::as_array) {
        if range.len() != 2 {
            return None;
        }
        let first = u16::try_from(range[0].as_u64()?).ok()?;
        let last = u16::try_from(range[1].as_u64()?).ok()?;
        return (first > 0 && first <= last).then_some(vec![Ports { first, last }]);
    }
    value
        .get("set")?
        .as_array()?
        .iter()
        .try_fold(Vec::new(), |mut all, value| {
            all.extend(json_ports(value)?);
            Some(all)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn properties(udp: &str) -> BTreeMap<String, String> {
        [
            ("transport".into(), "nethernet".into()),
            ("server-port".into(), "19132".into()),
            ("server-udp-ports".into(), udp.into()),
        ]
        .into()
    }
    fn evidence(rules: &str) -> Evidence {
        Evidence {
            ufw: Some(format!(
                "Status: active\nDefault: deny (incoming), allow (outgoing)\n{rules}"
            )),
            tables: BTreeMap::new(),
        }
    }
    fn finding<'a>(report: &'a Report, label: &str) -> &'a Finding {
        report.findings.iter().find(|f| f.label == label).unwrap()
    }
    #[test]
    fn documented_udp_forms_dynamic_allocation_and_invalid_mappings() {
        for (text, local, external) in [
            ("19132", "19132", "19132"),
            ("49152-49200", "49152-49200", "49152-49200"),
            ("19132-19232:32000-32100", "32000-32100", "19132-19232"),
            (
                "203.0.113.10:19132-19232:32000-32100",
                "32000-32100",
                "19132-19232",
            ),
        ] {
            let udp = Udp::parse(text).unwrap().unwrap();
            assert_eq!(udp.local.to_string(), local);
            assert_eq!(udp.external.to_string(), external);
        }
        for text in ["", "  "] {
            assert!(Udp::parse(text).unwrap().is_none());
        }
        for text in [
            "0",
            "65536",
            "9-8",
            "1-2:3-5",
            "1,2",
            "bad:1:1",
            "-1",
            "1:",
            "1-2-3",
            "[[203.0.113.10]]:19132:19132",
            "[[::1]]:19132:19132",
            "[::1:19132:19132",
            "::1]:19132:19132",
        ] {
            assert!(Udp::parse(text).is_err(), "{text}");
            assert!(
                audit(&properties(text), &evidence(""))
                    .ensure_valid_settings()
                    .is_err()
            );
        }
        let report = audit(&properties(""), &evidence(""));
        assert_eq!(finding(&report, "UDP設定").state, State::Unknown);
        report.ensure_valid_settings().unwrap();
    }
    #[test]
    fn unreadable_settings_stay_unknown_without_running_os_queries() {
        let report = inspect(Err(anyhow::anyhow!("unavailable")), || {
            panic!("OS evidence is unnecessary without settings")
        });
        assert_eq!(finding(&report, "TCP/UDP設定").state, State::Unknown);
        report.ensure_valid_settings().unwrap();
    }
    #[test]
    fn ufw_checks_local_ports_order_ipv6_and_preserves_uncertainty() {
        let properties = properties("19132-19133:32000-32001");
        let report = audit(
            &properties,
            &evidence(
                "22/tcp ALLOW IN 192.0.2.1\n19132/tcp ALLOW IN Anywhere\n32000:32001/udp ALLOW IN Anywhere\n32000:32001/udp (v6) ALLOW IN Anywhere (v6)\n",
            ),
        );
        assert_eq!(
            finding(&report, "UFW公開受信 IPv4 udp 32000-32001").state,
            State::Match
        );
        assert_eq!(
            finding(&report, "UFW公開受信 IPv6 udp 32000-32001").state,
            State::Match
        );
        report.ensure_valid_settings().unwrap();
        for action in ["DENY", "REJECT"] {
            let report = audit(
                &properties,
                &evidence(&format!(
                    "32000:32001/udp {action} IN Anywhere\n32000:32001/udp ALLOW IN Anywhere"
                )),
            );
            assert_eq!(
                finding(&report, "UFW公開受信 IPv4 udp 32000-32001").state,
                State::Mismatch
            );
            report.ensure_valid_settings().unwrap();
        }
        for rules in [
            "32000:32001/udp LIMIT IN Anywhere",
            "32000:32001/udp ALLOW IN 192.0.2.1",
            "Minecraft ALLOW IN Anywhere",
            "32000/udp ALLOW IN Anywhere",
        ] {
            let report = audit(&properties, &evidence(rules));
            assert_eq!(
                finding(&report, "UFW公開受信 IPv4 udp 32000-32001").state,
                State::Unknown
            );
            report.ensure_valid_settings().unwrap();
        }
        let report = audit(
            &properties,
            &evidence("32000:32001/udp ALLOW IN Anywhere\n32000:32001/udp DENY IN Anywhere"),
        );
        assert_eq!(
            finding(&report, "UFW公開受信 IPv4 udp 32000-32001").state,
            State::Match
        );
    }
    fn table(port: Value) -> Value {
        json!({"nftables":[{"rule":{"chain":"input","expr":[
            {"match":{"op":"==","left":{"meta":{"key":"l4proto"}},"right":{"set":["tcp","udp"]}}},
            {"match":{"op":"==","left":{"payload":{"protocol":"th","field":"dport"}},"right":port}},
            {"jump":{"target":"observe"}}
        ]}}]})
    }
    #[test]
    fn nft_port_scope_reports_mismatch_without_blocking_optional_features() {
        let mut evidence = evidence("");
        evidence
            .tables
            .insert("bds_ip_history", table(json!(19132)));
        evidence
            .tables
            .insert("bds_ipban", table(json!({"range":[32000,32010]})));
        let report = audit(&properties("32000-32010"), &evidence);
        assert_eq!(
            finding(&report, "bds_ip_historyのudp受信ポート").state,
            State::Mismatch
        );
        assert_eq!(
            finding(&report, "bds_ipbanのudp受信ポート").state,
            State::Match
        );
        report.ensure_valid_settings().unwrap();
        evidence
            .tables
            .insert("bds_ip_history", table(json!("@ports")));
        let report = audit(&properties("32000"), &evidence);
        assert_eq!(
            finding(&report, "bds_ip_historyのudp受信ポート").state,
            State::Unknown
        );
        let mut raw = table(json!(19132));
        raw["nftables"][0]["rule"]["expr"][0]["match"]["right"] = json!({"set":[6,17]});
        raw["nftables"][0]["rule"]["expr"][1]["match"]["left"] =
            json!({"payload":{"base":"th","offset":16,"len":16}});
        evidence.tables.insert("bds_ip_history", raw);
        let report = audit(&properties("19132"), &evidence);
        assert_eq!(
            finding(&report, "bds_ip_historyのudp受信ポート").state,
            State::Match
        );
        evidence.ufw = None;
        evidence.tables.clear();
        let report = audit(&properties("19132"), &evidence);
        assert_eq!(
            finding(&report, "bds_ipbanのudp受信ポート").state,
            State::Unknown
        );
        report.ensure_valid_settings().unwrap();
        let output = report.to_string();
        assert!(output.contains("VPS管理画面"));
        assert!(output.contains("参加成功は検査していません"));
    }
}
