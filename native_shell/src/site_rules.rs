//! Per-host download rules. Secrets stay in the credential vault and are
//! referenced by `credential_ref`; the serialized rule list is UI-safe.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SiteRule {
    #[serde(default)]
    pub host: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub speed_limit_kib: u32,
    #[serde(default)]
    pub concurrency: u32,
    #[serde(default)]
    pub proxy: String,
    #[serde(default = "default_proxy_mode")]
    pub proxy_mode: String,
    #[serde(default)]
    pub download_dir: String,
    #[serde(default)]
    pub user_agent: String,
    #[serde(default)]
    pub referer: String,
    #[serde(default)]
    pub origin: String,
    #[serde(default)]
    pub credential_ref: String,
}

impl Default for SiteRule {
    fn default() -> Self {
        Self {
            host: String::new(),
            enabled: true,
            speed_limit_kib: 0,
            concurrency: 0,
            proxy: String::new(),
            proxy_mode: default_proxy_mode(),
            download_dir: String::new(),
            user_agent: String::new(),
            referer: String::new(),
            origin: String::new(),
            credential_ref: String::new(),
        }
    }
}

fn default_proxy_mode() -> String {
    "inherit".into()
}

fn default_true() -> bool {
    true
}

pub fn parse_site_rules(raw: &str) -> Vec<SiteRule> {
    let text = raw.trim();
    if text.is_empty() {
        return Vec::new();
    }
    if let Ok(rules) = serde_json::from_str::<Vec<SiteRule>>(text) {
        return rules.into_iter().filter_map(sanitize_rule).collect();
    }
    Vec::new()
}

fn sanitize_rule(mut rule: SiteRule) -> Option<SiteRule> {
    rule.host = rule.host.trim().to_ascii_lowercase();
    if site_rule_match_host(&rule.host).is_empty() || !setting_text_ok(&rule.host) {
        return None;
    }
    if !setting_text_ok(&rule.proxy) {
        rule.proxy.clear();
    }
    if !setting_text_ok(&rule.download_dir) {
        rule.download_dir.clear();
    }
    if !setting_text_ok(&rule.user_agent) {
        rule.user_agent.clear();
    }
    if !setting_text_ok(&rule.referer) {
        rule.referer.clear();
    }
    if !setting_text_ok(&rule.origin) {
        rule.origin.clear();
    }
    if !setting_text_ok(&rule.credential_ref) {
        rule.credential_ref.clear();
    }
    if !matches!(
        rule.proxy_mode.as_str(),
        "inherit" | "direct" | "system" | "manual"
    ) {
        return None;
    }
    if rule.proxy_mode != "manual" {
        rule.proxy.clear();
    }
    Some(rule)
}

fn setting_text_ok(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

pub(crate) fn site_rule_match_host(host: &str) -> String {
    let trimmed = host
        .trim()
        .strip_prefix("*.")
        .unwrap_or(host.trim())
        .trim_start_matches('.')
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if let Some(address) = trimmed
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        if let Ok(ip) = address.parse::<std::net::Ipv6Addr>() {
            return format!("[{ip}]");
        }
    }
    trimmed
}

pub(crate) fn valid_site_rule_host(host: &str) -> bool {
    let wildcard = host.starts_with("*.");
    let host = host.strip_prefix("*.").unwrap_or(host);
    if site_rule_match_host(host).is_empty()
        || host.len() > 255
        || host.chars().any(char::is_whitespace)
        || host.contains(['/', '\\', '@', '*', '\0'])
    {
        return false;
    }
    if let Some(address) = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        return !wildcard && address.parse::<std::net::Ipv6Addr>().is_ok();
    }
    !host.contains([':', '[', ']'])
}

pub fn host_of(url: &str) -> String {
    if let Some(auth) = crate::net_policy::parse_url_authority(url) {
        return auth.bracketed_host();
    }
    let trimmed = url.trim();
    if trimmed.contains("://") || trimmed.contains(':') || trimmed.chars().any(char::is_control) {
        return String::new();
    }
    trimmed
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .rsplit('@')
        .next()
        .unwrap_or("")
        .trim()
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

pub fn upsert_site_rule(rules: &mut Vec<SiteRule>, rule: SiteRule) {
    let rule_host = site_rule_match_host(&rule.host);
    if rule_host.is_empty() {
        return;
    }
    if let Some(existing) = rules
        .iter_mut()
        .find(|item| site_rule_match_host(&item.host) == rule_host)
    {
        existing.enabled = rule.enabled;
        if rule.speed_limit_kib > 0 {
            existing.speed_limit_kib = rule.speed_limit_kib;
        }
        if rule.concurrency > 0 {
            existing.concurrency = rule.concurrency;
        }
        if matches!(rule.proxy_mode.as_str(), "direct" | "system") {
            existing.proxy_mode = rule.proxy_mode;
            existing.proxy.clear();
        } else {
            if !rule.proxy.is_empty() {
                existing.proxy = rule.proxy;
            }
            if rule.proxy_mode != "inherit" {
                existing.proxy_mode = rule.proxy_mode;
            }
        }
        if !rule.download_dir.is_empty() {
            existing.download_dir = rule.download_dir;
        }
        if !rule.user_agent.is_empty() {
            existing.user_agent = rule.user_agent;
        }
        if !rule.referer.is_empty() {
            existing.referer = rule.referer;
        }
        if !rule.origin.is_empty() {
            existing.origin = rule.origin;
        }
        if !rule.credential_ref.is_empty() {
            existing.credential_ref = rule.credential_ref;
        }
        return;
    }
    rules.insert(0, rule);
}

pub fn format_site_rules(rules: &[SiteRule]) -> String {
    serde_json::to_string_pretty(rules).expect("site rules serialize to JSON")
}

pub fn matching_rule<'a>(rules: &'a [SiteRule], url: &str) -> Option<&'a SiteRule> {
    let host = host_of(url);
    rules
        .iter()
        .filter(|rule| rule.enabled)
        .filter_map(|rule| {
            let needle = site_rule_match_host(&rule.host);
            (!needle.is_empty() && (host == needle || host.ends_with(&format!(".{needle}"))))
                .then_some((needle.len(), rule))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, rule)| rule)
}

pub fn credential_ref_for_host(host: &str) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in host.trim().to_ascii_lowercase().as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("settings:site-rule:{hash:016x}")
}

pub fn validate_site_rules(raw: &str) -> Result<(), String> {
    if raw.len() > 256 * 1024 {
        return Err("站点规则总大小不能超过 256 KiB".into());
    }
    let text = raw.trim();
    if text.is_empty() {
        return Ok(());
    }
    let rules: Vec<SiteRule> =
        serde_json::from_str(text).map_err(|error| format!("站点规则 JSON 无效: {error}"))?;
    if rules.len() > 100 {
        return Err("站点规则不能超过 100 条".into());
    }
    let mut hosts = std::collections::HashSet::new();
    for rule in rules {
        let host = rule.host.trim().to_ascii_lowercase();
        if !valid_site_rule_host(&host) {
            return Err("站点规则包含无效域名".into());
        }
        let match_host = site_rule_match_host(&host);
        if !hosts.insert(match_host) {
            return Err("站点规则不能包含重复域名".into());
        }
        if rule.concurrency > 128 {
            return Err("站点规则并发数不能超过 128".into());
        }
        if !matches!(
            rule.proxy_mode.as_str(),
            "inherit" | "direct" | "system" | "manual"
        ) {
            return Err("站点规则代理模式无效".into());
        }
        if rule.proxy_mode != "manual" && !rule.proxy.trim().is_empty() {
            return Err("站点代理地址仅能用于手动代理模式".into());
        }
        if rule.proxy_mode.trim().eq_ignore_ascii_case("manual") && rule.proxy.trim().is_empty() {
            return Err("站点规则手动代理模式未配置代理服务器地址".into());
        }
        for (label, value, limit) in [
            ("代理地址", rule.proxy.as_str(), 2048usize),
            ("下载目录", rule.download_dir.as_str(), 32767usize),
            ("User-Agent", rule.user_agent.as_str(), 2048usize),
            ("Referer", rule.referer.as_str(), 4096usize),
            ("Origin", rule.origin.as_str(), 1024usize),
            ("凭据引用", rule.credential_ref.as_str(), 255usize),
        ] {
            if value.len() > limit || !setting_text_ok(value) {
                return Err(format!("站点规则的{label}无效"));
            }
        }
        if !rule.download_dir.trim().is_empty() {
            crate::output_path::reject_path_escape(&rule.download_dir)?;
        }
        if !rule.origin.trim().is_empty()
            && !(rule.origin.starts_with("http://") || rule.origin.starts_with("https://"))
        {
            return Err("站点规则 Origin 必须是 HTTP(S) 地址".into());
        }
        if !crate::download_worker::proxy_url_allowed(&rule.proxy) {
            return Err("站点规则代理地址无效".into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dot_only_hosts_are_rejected_by_validation_and_loading() {
        for host in [".", "...", "*..", "*. ..."] {
            let raw = serde_json::json!([{"host":host}]).to_string();
            assert!(validate_site_rules(&raw).is_err(), "{host}");
            if !host.contains(' ') {
                assert!(parse_site_rules(&raw).is_empty(), "{host}");
            }
        }
    }

    #[test]
    fn matches_suffix_host_in_json() {
        let rules = parse_site_rules(
            r#"[{"host":"cdn.example.test","speed_limit_kib":256,"concurrency":2}]"#,
        );
        let rule = matching_rule(&rules, "https://a.cdn.example.test/file.bin").unwrap();
        assert_eq!(rule.speed_limit_kib, 256);
        assert_eq!(rule.concurrency, 2);
        assert!(matching_rule(&rules, "https://a.cdn.example.test./file.bin").is_some());
        assert!(matching_rule(&rules, "https://other.test/a").is_none());
    }

    #[test]
    fn wildcard_host_is_a_compatible_suffix_alias() {
        let rules = parse_site_rules(
            r#"[{"host":"*.example.test","speed_limit_kib":128,"concurrency":2}]"#,
        );
        let rule = matching_rule(&rules, "https://cdn.example.test/file.bin").unwrap();
        assert_eq!(rule.speed_limit_kib, 128);
        assert!(matching_rule(&rules, "https://example.test/file.bin").is_some());
        assert!(
            validate_site_rules(r#"[{"host":"*.example.test","speed_limit_kib":128}]"#).is_ok()
        );
        assert!(
            validate_site_rules(r#"[{"host":"foo*bar.example.test","speed_limit_kib":128}]"#)
                .is_err()
        );
        assert!(
            validate_site_rules(r#"[{"host":"example.test"},{"host":"*.example.test"}]"#).is_err()
        );
        assert!(
            validate_site_rules(r#"[{"host":"example.test"},{"host":"example.test."}]"#).is_err()
        );
    }

    #[test]
    fn upsert_reuses_equivalent_wildcard_host() {
        let mut rules = parse_site_rules(
            r#"[{"host":"*.example.test","speed_limit_kib":128,"concurrency":2}]"#,
        );
        upsert_site_rule(
            &mut rules,
            SiteRule {
                host: "example.test".into(),
                concurrency: 4,
                ..SiteRule::default()
            },
        );
        assert_eq!(rules.len(), 1);
        assert_eq!(rules[0].host, "*.example.test");
        assert_eq!(rules[0].concurrency, 4);
    }

    #[test]
    fn extracts_hostname_without_userinfo_or_port() {
        assert_eq!(
            host_of("https://User@Video.Example.Test:8443/watch"),
            "video.example.test"
        );
        assert_eq!(host_of("http://[2001:DB8::1]:8080/file"), "[2001:db8::1]");
        assert_eq!(host_of("https://[::1]/"), "[::1]");
    }

    #[test]
    fn supports_bracketed_ipv6_site_rules() {
        assert!(validate_site_rules(r#"[{"host":"[2001:db8::1]"}]"#).is_ok());
        assert!(validate_site_rules(r#"[{"host":"example.test:443"}]"#).is_err());
        assert!(validate_site_rules(r#"[{"host":"[not-ipv6]"}]"#).is_err());
        assert!(validate_site_rules(r#"[{"host":"[2001:db8::1"}]"#).is_err());
        let rules = parse_site_rules(r#"[{"host":"[2001:db8::1]","speed_limit_kib":64}]"#);
        let rule = matching_rule(&rules, "https://[2001:db8::1]:8443/file.bin").unwrap();
        assert_eq!(rule.speed_limit_kib, 64);
    }

    #[test]
    fn parses_json_array() {
        let rules = parse_site_rules(
            r#"[{"host":"files.test","proxy_mode":"manual","proxy":"http://127.0.0.1:8080"}]"#,
        );
        assert_eq!(rules[0].proxy, "http://127.0.0.1:8080");
        let rich = parse_site_rules(
            r#"[{"host":"cdn.test","user_agent":"UA/1","referer":"https://site.test/","download_dir":"D:\\Videos"}]"#,
        );
        assert_eq!(rich[0].user_agent, "UA/1");
        assert_eq!(rich[0].referer, "https://site.test/");
        assert_eq!(rich[0].download_dir, "D:\\Videos");
        let poisoned = parse_site_rules(
            r#"[{"host":"files.test","proxy":"http://127.0.0.1:8080\u000d\u000aX:1"}]"#,
        );
        assert_eq!(poisoned[0].host, "files.test");
        assert_eq!(poisoned[0].proxy, "");
    }

    #[test]
    fn disabled_rules_are_skipped_and_rich_fields_roundtrip() {
        let rules = parse_site_rules(
            r#"[{"host":"disabled.test","enabled":false},{"host":"cdn.test","origin":"https://site.test","proxy_mode":"direct","credential_ref":"settings:site-rule:1"}]"#,
        );
        assert!(matching_rule(&rules, "https://disabled.test/file").is_none());
        let active = matching_rule(&rules, "https://cdn.test/file").unwrap();
        assert_eq!(active.origin, "https://site.test");
        assert_eq!(active.proxy_mode, "direct");
        assert!(format_site_rules(&rules).contains("credential_ref"));
    }

    #[test]
    fn validates_duplicate_and_malformed_rules() {
        assert!(validate_site_rules(r#"[{"host":"a.test"},{"host":"a.test"}]"#).is_err());
        assert!(validate_site_rules(r#"[{"host":"bad/path"}]"#).is_err());
        assert!(validate_site_rules(r#"[{"host":"a.test","origin":"javascript:bad"}]"#).is_err());
        assert!(validate_site_rules(r#"[{"host":"a.test","proxy_mode":"direct"}]"#).is_ok());
        assert!(
            validate_site_rules(r#"[{"host":"a.test","proxy":"http://localhost:8080"}]"#).is_err()
        );
        assert!(validate_site_rules(
            r#"[{"host":"a.test","proxy_mode":"manual","proxy":"http://localhost:8080"}]"#
        )
        .is_ok());
        assert!(validate_site_rules(r#"[{"host":"a.test","proxy_mode":"inherit"}]"#).is_ok());
        assert!(validate_site_rules("not-a-rule").is_err());
        assert!(validate_site_rules("# comment only\n").is_err());
        assert!(validate_site_rules("cdn.test=speed:256,conn:2").is_err());
        assert!(parse_site_rules("cdn.test=speed:256,conn:2").is_empty());
        assert!(validate_site_rules("").is_ok());
        assert!(parse_site_rules("").is_empty());
        assert_eq!(
            credential_ref_for_host("A.Test"),
            credential_ref_for_host("a.test")
        );
        assert!(validate_site_rules(r#"[{"host":"a.test","proxy_mode":"manual"}]"#).is_err());
        assert!(
            validate_site_rules(r#"[{"host":"a.test","proxy_mode":"manual","proxy":"   "}]"#)
                .is_err()
        );
        assert!(validate_site_rules(
            r#"[{"host":"a.test","proxy_mode":"manual","proxy":"http://127.0.0.1:8080"}]"#
        )
        .is_ok());
    }

    #[test]
    fn matches_ftp_and_sftp_hosts_when_userinfo_contains_query_or_fragment_chars() {
        let rules = parse_site_rules(r#"[{"host":"files.example.test","concurrency":4}]"#);
        assert_eq!(
            host_of("ftp://alice:p?ss#1@Files.Example.Test:2121/pub/a.bin"),
            "files.example.test"
        );
        assert_eq!(
            host_of("sftp://bob:sec#ret?2@[2001:DB8::1]:2222/pub/a.bin"),
            "[2001:db8::1]"
        );
        assert!(matching_rule(
            &rules,
            "ftp://alice:p?ss#1@sub.files.example.test/pub/a.bin"
        )
        .is_some());
        assert_eq!(
            host_of("https://real.example.test?next=@files.example.test"),
            "real.example.test"
        );
    }
}
