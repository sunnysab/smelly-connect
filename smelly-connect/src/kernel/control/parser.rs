use std::net::{IpAddr, Ipv4Addr};

use roxmltree::Document;

use super::messages::{LoginAuthChallenge, ResourceDocument};
use crate::RouteProtocol;
use crate::error::{AuthError, LoginRejectionReason};
use crate::resource::{DomainRule, IpRule, ResourceSet};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ControlParseError {
    MissingTag(&'static str),
    InvalidRsaExponent,
}

pub fn parse_login_auth_challenge(body: &str) -> Result<LoginAuthChallenge, ControlParseError> {
    let twfid = extract_tag(body, "TwfID").ok_or(ControlParseError::MissingTag("TwfID"))?;
    let rsa_key_hex = extract_tag(body, "RSA_ENCRYPT_KEY")
        .ok_or(ControlParseError::MissingTag("RSA_ENCRYPT_KEY"))?;
    let rsa_exp = extract_tag(body, "RSA_ENCRYPT_EXP")
        .unwrap_or("65537")
        .parse()
        .map_err(|_| ControlParseError::InvalidRsaExponent)?;
    let csrf_rand_code = extract_tag(body, "CSRF_RAND_CODE").map(ToOwned::to_owned);
    let legacy_cipher_hint =
        extract_nested_tag(body, "SSLCipherSuite", "EC").map(ToOwned::to_owned);
    let requires_captcha = extract_tag(body, "RndImg") == Some("1");

    Ok(LoginAuthChallenge {
        twfid: twfid.to_owned(),
        rsa_key_hex: rsa_key_hex.to_owned(),
        rsa_exp,
        csrf_rand_code,
        legacy_cipher_hint,
        requires_captcha,
    })
}

pub fn parse_login_success(body: &str, current_twfid: &str) -> Result<String, AuthError> {
    parse_login_response(body, current_twfid, &[])
}

pub(crate) fn parse_login_response(
    body: &str,
    current_twfid: &str,
    sensitive: &[&str],
) -> Result<String, AuthError> {
    let doc = Document::parse(body).map_err(|_| AuthError::InvalidLoginResponse)?;
    let root = doc.root_element();
    // 只接受响应的唯一直接子字段，避免把注释、消息或嵌套标记当成登录结论。
    let field = |name: &str| {
        let mut fields = root.children().filter(|node| node.has_tag_name(name));
        let Some(node) = fields.next() else {
            return Ok(None);
        };
        if fields.next().is_some() || node.children().any(|child| !child.is_text()) {
            return Err(AuthError::InvalidLoginResponse);
        }
        Ok(node.text().map(str::trim).filter(|text| !text.is_empty()))
    };
    let code = field("Result")?.ok_or(AuthError::InvalidLoginResponse)?;
    let result: i32 = code.parse().map_err(|_| AuthError::InvalidLoginResponse)?;
    if code != result.to_string() {
        return Err(AuthError::InvalidLoginResponse);
    }
    let twfid = field("TwfID")?;
    if result != 1 {
        let message = match field("Message")? {
            Some(text) => Some(text),
            None => field("Note")?,
        };
        // 先判断完整提示，再脱敏。用户名可能恰好是固定提示的一部分。
        let reason = match (result, message) {
            (0, Some("密码错误" | "Invalid username or password!")) => {
                LoginRejectionReason::InvalidCredentials
            }
            (0, Some("Number of licensed users has reached the upper limit!")) => {
                LoginRejectionReason::GatewayAtCapacity
            }
            _ => LoginRejectionReason::Unknown,
        };
        let message = message.map(|text| {
            // 截断前先检查完整消息，防止只记录了敏感值的前半部分。
            if [current_twfid, twfid.unwrap_or_default()]
                .into_iter()
                .chain(sensitive.iter().copied())
                .any(|value| !value.is_empty() && text.contains(value))
            {
                return "[redacted]".to_owned();
            }
            match text.char_indices().nth(256) {
                Some((end, _)) => format!("{}…", &text[..end]),
                None => text.to_owned(),
            }
        });
        return Err(AuthError::LoginRejected {
            result,
            reason,
            message,
        });
    }

    twfid
        .or_else(|| (!current_twfid.is_empty()).then_some(current_twfid))
        .map(str::to_owned)
        .ok_or(AuthError::MissingTwfId)
}

pub fn parse_resource_document(body: &str) -> Result<ResourceDocument, roxmltree::Error> {
    let doc = Document::parse(body)?;
    let mut resources = ResourceSet::default();

    for rc in doc.descendants().filter(|n| n.has_tag_name("Rc")) {
        let protocol = match rc.attribute("proto").unwrap_or("-1") {
            "-1" => RouteProtocol::All,
            "0" => RouteProtocol::Tcp,
            "1" => RouteProtocol::Udp,
            _ => RouteProtocol::All,
        };
        let hosts = rc.attribute("host").unwrap_or_default().split(';');
        let ports = rc.attribute("port").unwrap_or_default().split(';');

        for (host, port_range) in hosts.zip(ports) {
            let (port_min, port_max) = parse_port_range(port_range);
            if let Some((ip_min, ip_max)) = parse_ip_rule(host) {
                resources.ip_rules.push(IpRule {
                    ip_min,
                    ip_max,
                    port_min,
                    port_max,
                    protocol,
                });
                continue;
            }

            let domain = normalize_domain(host);
            if !domain.is_empty() {
                resources.domain_rules.insert(
                    domain,
                    DomainRule {
                        port_min,
                        port_max,
                        protocol,
                    },
                );
            }
        }
    }

    if let Some(dns) = doc.descendants().find(|n| n.has_tag_name("Dns")) {
        if let Some(remote) = dns.attribute("dnsserver") {
            resources.remote_dns_server = Some(remote.to_string());
        }
        for entry in dns.attribute("data").unwrap_or_default().split(';') {
            let mut parts = entry.splitn(3, ':');
            let _ = parts.next();
            let host = parts.next();
            let ip = parts.next();
            if let (Some(host), Some(ip)) = (host, ip)
                && let Ok(parsed) = ip.parse::<IpAddr>()
            {
                resources.static_dns.insert(host.to_string(), parsed);
            }
        }
    }

    Ok(resources)
}

fn normalize_domain(value: &str) -> String {
    let trimmed = value
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://");
    let host = trimmed.split('/').next().unwrap_or_default();
    let host = host.split(['?', '#']).next().unwrap_or_default().trim();
    let host = match host.rsplit_once(':') {
        Some((head, tail)) if !head.is_empty() && tail.chars().all(|ch| ch.is_ascii_digit()) => {
            head
        }
        _ => host,
    };
    host.trim_matches('*').trim().to_string()
}

fn extract_tag<'a>(body: &'a str, tag: &str) -> Option<&'a str> {
    let start_tag = format!("<{tag}>");
    let end_tag = format!("</{tag}>");
    let start = body.find(&start_tag)? + start_tag.len();
    let end = body[start..].find(&end_tag)? + start;
    Some(body[start..end].trim())
}

fn extract_nested_tag<'a>(body: &'a str, parent: &str, child: &str) -> Option<&'a str> {
    let parent_body = extract_tag(body, parent)?;
    extract_tag(parent_body, child)
}

fn parse_port_range(value: &str) -> (u16, u16) {
    let mut parts = value.split('~');
    let min = parts.next().and_then(|v| v.parse().ok()).unwrap_or(1);
    let max = parts.next().and_then(|v| v.parse().ok()).unwrap_or(min);
    (min, max)
}

fn parse_ip_rule(value: &str) -> Option<(IpAddr, IpAddr)> {
    if let Ok(ip) = value.parse::<IpAddr>() {
        return Some((ip, ip));
    }

    let mut parts = value.split('~');
    let start = parts.next()?.parse::<Ipv4Addr>().ok()?;
    let end = parts.next()?.parse::<Ipv4Addr>().ok()?;
    Some((IpAddr::V4(start), IpAddr::V4(end)))
}
