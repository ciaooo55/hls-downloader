use super::*;
use std::net::TcpListener;

#[test]
fn rejects_public_cast_hosts() {
    let server = MediaServer::start().unwrap();
    // 公网地址永远不能当投屏主机 / 被通告给电视 —— 这条判据和本机在哪个段无关。
    assert!(!is_lan_host("8.8.8.8"));
    assert!(!is_lan_host("1.1.1.1"));
    assert!(!is_lan_host("203.0.113.9"));
    // 云元数据地址同样拒绝：它不在任何一块真实网卡的网段上（link-local 本来就被
    // 排除在网卡列表之外），所以这条 SSRF 边界是按网卡收紧的，不是照抄私有段。
    assert!(!is_lan_host("169.254.169.254"));
    assert!(lan_media_url(&server, "t", "8.8.8.8").is_err());
}

// ===== 局域网判据：从网卡来，不从写死的网段来 =====
//
// 以前这些用例里写满了 192.168.1.8 / 10.0.0.2 / 172.16.1.9：它们能过，只是因为
// 开发机恰好在 192.168.2.0/24 上。换个在 100.64/10（手机热点）或者 8.8.0.0/12
// （公司内网）上跑 CI 的人，同一批断言全红。局域网判据必须变成"本机网卡说了算"，
// 否则就是在用开发机的网络形态给所有用户下断言。

#[test]
fn lan_membership_comes_from_the_machine_not_a_range_table() {
    let networks = lan_ipv4_networks();
    if networks.is_empty() {
        eprintln!(
            "skip: this machine reports no usable LAN adapter, so there is nothing \
             to assert membership against"
        );
        return;
    }
    // 同网段里的一个邻居（翻转最后一位，一定不是本机自己，也一定在 /30 以内）。
    let (own, _) = networks[0];
    let neighbour = Ipv4Addr::from(u32::from(own) ^ 1);
    assert!(
        is_lan_host(&own.to_string()),
        "本机自己的地址必须是局域网成员：{own}"
    );
    assert!(
        is_lan_host(&neighbour.to_string()),
        "同一网段的邻居必须是局域网成员：{neighbour}（本机 {own}）"
    );
    assert!(is_lan_ipv4(neighbour));
    assert!(endpoint_lan_ipv4(&format!("{neighbour}:9978")).is_some());
}
#[test]
fn a_tunnel_only_machine_is_not_treated_as_a_dead_end() {
    // lan_ipv4_state() 会把隧道网卡整个过滤掉，所以"本机只剩 TUN"时送进
    // 来的就是空表。以前空表还要再看一眼 !tun_mode_active() 才兜底，于是
    // TUN 一开兜底也没了。现在兜底与 TUN 状态彻底脱钩：只要没有可用的
    // 物理地址，就一定退回 0.0.0.0。
    let only_a_tunnel_adapter: Vec<(Ipv4Addr, u8)> = Vec::new();
    assert_eq!(
        effective_discovery_interfaces(&only_a_tunnel_adapter),
        vec![Ipv4Addr::UNSPECIFIED],
        "只剩隧道网卡也必须有一个能发发现请求的地址"
    );
    // 198.18.0.0/15 是各家 TUN 客户端最爱用的段，Rust 的 is_private() 不认它，
    // 所以它本来就进不来；这里把"它偶然出现在输入里"也一并钉住：照样不改变
    // "空表必须有兜底"这条规则——有地址就按地址发，没有就兜底。
    let tun_address = [(Ipv4Addr::new(198, 18, 0, 1), 24u8)];
    assert_eq!(
        effective_discovery_interfaces(&tun_address),
        vec![Ipv4Addr::new(198, 18, 0, 1)]
    );
}

// ===== 设备发现的网卡来源：TUN 开关都不能让它失灵 =====
//
// 这三个用例盯的是同一处病根的两半：以前 `discovery_interface_addresses()` 是
// `addresses.is_empty() && !tun_mode_active()` 才兜底，`discover_tvboxes()` 又是
// `networks.is_empty()` 就 return。于是"TUN 开着 + 物理地址枚举不到"时，
// M-SEARCH、mDNS 查询、SSDP 通告、TCP 扫描四条路同时归零——电视和盒子
// 一个都找不到，而 UI 只说"没有发现设备"。

#[test]
fn a_machine_with_no_usable_physical_address_still_has_a_discovery_interface() {
    // 空表必须兜到 0.0.0.0，让操作系统挑出口，而不是一条请求都不发。
    assert_eq!(
        effective_discovery_interfaces(&[]),
        vec![Ipv4Addr::UNSPECIFIED]
    );
}

#[test]
fn discovery_interfaces_cover_every_physical_address_in_a_stable_order() {
    // Wi-Fi + 有线双网卡：两个地址都要各建一个 socket，重复项去重，顺序固定
    // （测试才对结果稳定，不用依赖网卡枚举顺序）。
    let networks = [
        (Ipv4Addr::new(192, 168, 1, 20), 24u8),
        (Ipv4Addr::new(10, 0, 0, 5), 16u8),
        (Ipv4Addr::new(192, 168, 1, 20), 24u8),
    ];
    assert_eq!(
        effective_discovery_interfaces(&networks),
        vec![Ipv4Addr::new(10, 0, 0, 5), Ipv4Addr::new(192, 168, 1, 20)]
    );
}

#[test]
fn tvbox_sweep_keeps_targets_when_no_physical_interface_qualifies() {
    // 物理地址为空时必须退回路由探测拿到的本机地址（按 /24 推同网段主机），
    // 不能一个 TCP 连接都不发。
    let routed = Some(Ipv4Addr::new(192, 168, 31, 7));
    assert_eq!(
        effective_scan_networks(&[], routed),
        vec![(Ipv4Addr::new(192, 168, 31, 7), 24u8)]
    );
    // 有物理地址时优先用物理地址，路由探测只作兜底。
    let physical = vec![(Ipv4Addr::new(10, 1, 2, 3), 24u8)];
    assert_eq!(effective_scan_networks(&physical, routed), physical);
    // 连路由探测都没有时允许为空——此时 SSDP/mDNS 的 0.0.0.0 兜底仍然在跑。
    assert!(effective_scan_networks(&[], None).is_empty());
}

#[test]
fn cast_and_default_modes_keep_the_full_scan() {
    assert_eq!(
        discovery_scan_plan("cast"),
        DiscoveryPlan {
            chromecast: true,
            tvbox_sweep: false
        }
    );
    assert_eq!(
        discovery_scan_plan(""),
        DiscoveryPlan {
            chromecast: true,
            tvbox_sweep: true
        }
    );
    assert_eq!(
        discovery_scan_plan(" TVBox "),
        DiscoveryPlan {
            chromecast: false,
            tvbox_sweep: true
        }
    );
}

// 这条只验"地址从哪种端点写法里被抠出来"，不掺局域网判断（那部分由
// lan_membership_comes_from_the_machine_not_a_range_table 覆盖）。
// 端点里的具体数字换成本机真实网段，否则又是拿开发机的网络形态当通用断言。
#[test]
fn extracts_receiver_addresses_across_cast_protocols() {
    let networks = lan_ipv4_networks();
    let Some((own, _)) = networks.first().copied() else {
        eprintln!("skip: no LAN adapter to derive a peer address from");
        return;
    };
    let peer = Ipv4Addr::from(u32::from(own) ^ 1);
    assert_eq!(
        peer_ipv4_from_endpoint(&format!("http://{peer}:8008/upnp/control/AVTransport")),
        Some(peer)
    );
    assert_eq!(peer_ipv4_from_endpoint(&format!("{peer}:8009")), Some(peer));
    assert_eq!(
        peer_ipv4_from_endpoint(&format!("http://{peer}:9978/action")),
        Some(peer)
    );
    // 公网地址：不解析成本地对端（和本机在哪一段无关，永远成立）。
    assert_eq!(peer_ipv4_from_endpoint("http://8.8.8.8:80/action"), None);
    assert_eq!(peer_ipv4_from_endpoint("not-an-endpoint"), None);
    assert_eq!(routed_lan_ipv4(Ipv4Addr::new(8, 8, 8, 8)), None);
    assert_eq!(routed_lan_ipv4(Ipv4Addr::LOCALHOST), None);

    let chromecast = CastDeviceInfo {
        id: "chromecast:kitchen".into(),
        label: "Kitchen".into(),
        location: format!("https://{peer}:8009"),
        control_url: format!("{peer}:8009"),
        service_type: "chromecast".into(),
    };
    assert_eq!(device_peer_ipv4(&chromecast), Some(peer));
}

// address_is_on_link 是纯函数，所以下面这批**与机器无关**：无论 CI 跑在哪里，
// 断言结果都一样。这才配得上叫回归测试。
#[test]
fn a_host_on_a_hotspot_segment_counts_as_lan_while_that_host_is_the_machine() {
    // 手机热点 / 蜂窝 CGNAT 分下来的 100.64/10。以前整条链路都拒绝它。
    let hotspot = [(Ipv4Addr::new(100, 64, 12, 5), 10u8)];
    assert!(address_is_on_link(&hotspot, Ipv4Addr::new(100, 64, 12, 5)));
    assert!(address_is_on_link(&hotspot, Ipv4Addr::new(100, 64, 99, 7)));
    assert!(address_is_on_link(
        &hotspot,
        Ipv4Addr::new(100, 127, 255, 254)
    ));
    assert!(!address_is_on_link(&hotspot, Ipv4Addr::new(100, 128, 0, 1)));
    assert!(!address_is_on_link(&hotspot, Ipv4Addr::new(192, 168, 1, 5)));
    assert!(!address_is_on_link(&hotspot, Ipv4Addr::new(8, 8, 8, 8)));
}

#[test]
fn an_ordinary_home_router_segment_still_works() {
    let home = [(Ipv4Addr::new(192, 168, 2, 6), 24u8)];
    assert!(address_is_on_link(&home, Ipv4Addr::new(192, 168, 2, 5)));
    assert!(address_is_on_link(&home, Ipv4Addr::new(192, 168, 2, 6)));
    // 隔壁网段的电视：不在我任何网卡上，就不算局域网。
    assert!(!address_is_on_link(&home, Ipv4Addr::new(192, 168, 1, 5)));
    assert!(!address_is_on_link(&home, Ipv4Addr::new(192, 168, 3, 5)));
}

#[test]
fn every_network_this_machine_holds_is_listed_not_just_the_first() {
    // Wi-Fi + 有线同时在线：两块网卡的网段都要算局域网。
    let dual = [
        (Ipv4Addr::new(192, 168, 2, 6), 24u8),
        (Ipv4Addr::new(10, 5, 0, 7), 24u8),
    ];
    assert!(address_is_on_link(&dual, Ipv4Addr::new(192, 168, 2, 9)));
    assert!(address_is_on_link(&dual, Ipv4Addr::new(10, 5, 0, 200)));
    assert!(!address_is_on_link(&dual, Ipv4Addr::new(10, 6, 0, 1)));
    // 空表：没有任何网卡时谁都不是局域网（而不是"谁都算"）。
    assert!(!address_is_on_link(&[], Ipv4Addr::new(192, 168, 2, 5)));
}

#[test]
fn cloud_metadata_and_other_link_local_peers_are_never_lan_members() {
    // 169.254.169.254 是云元数据地址。它既不在用户网段里，也不该被
    // "link-local 算局域网"这种历史判断放进来。
    let machine = [(Ipv4Addr::new(100, 64, 12, 5), 10u8)];
    assert!(!address_is_on_link(
        &machine,
        Ipv4Addr::new(169, 254, 169, 254)
    ));
    // 即便网卡列表里混进了一个 link-local 地址，元数据地址也不算同网段 ——
    // 这条由判据自己出局保证，不依赖上游过滤（判据是纯函数，边界必须自带）。
    let polluted = [
        (Ipv4Addr::new(192, 168, 2, 6), 24u8),
        (Ipv4Addr::new(169, 254, 1, 1), 16u8),
    ];
    assert!(!address_is_on_link(
        &polluted,
        Ipv4Addr::new(169, 254, 169, 254)
    ));
    // 多播组地址和 0.0.0.0 也一样：不能因为某块网卡在 224.0.0.251 邻域就放行。
    assert!(!address_is_on_link(&polluted, Ipv4Addr::UNSPECIFIED));
    assert!(!address_is_on_link(&polluted, Ipv4Addr::BROADCAST));
}

#[test]
fn prefix_length_changes_what_counts_as_the_same_network() {
    // /10 和 /24 的同一个起点，覆盖范围完全不同——判据用的是网卡报的前缀，
    // 不是猜一个"常见掩码"。10.0.0.0/10 覆盖 10.0.0.0–10.63.255.255，
    // 所以 10.63.x 在里面、10.64.x 在外面（第二段 63=0b00111111 / 64=0b01000000，
    // 头两位就是分界）。
    let wide = [(Ipv4Addr::new(10, 1, 2, 3), 10u8)];
    assert!(address_is_on_link(&wide, Ipv4Addr::new(10, 63, 7, 7)));
    assert!(address_is_on_link(&wide, Ipv4Addr::new(10, 1, 2, 99)));
    assert!(!address_is_on_link(&wide, Ipv4Addr::new(10, 64, 0, 1)));
    assert!(!address_is_on_link(&wide, Ipv4Addr::new(10, 200, 7, 7)));
    let narrow = [(Ipv4Addr::new(10, 1, 2, 3), 24u8)];
    assert!(address_is_on_link(&narrow, Ipv4Addr::new(10, 1, 2, 99)));
    assert!(!address_is_on_link(&narrow, Ipv4Addr::new(10, 1, 3, 99)));
}

#[test]
fn tun_mode_keeps_receiver_traffic_on_the_physical_lan() {
    let networks = [(Ipv4Addr::new(192, 168, 2, 6), 24)];
    assert!(tunnel_adapter_name("Mihomo", "Meta Tunnel"));
    assert!(tunnel_adapter_name("Ethernet 3", "WireGuard Tunnel"));
    assert!(!tunnel_adapter_name(
        "WLAN",
        "Intel(R) Dual Band Wireless-AC 3168"
    ));
    assert_eq!(
        physical_lan_source(
            &networks,
            Ipv4Addr::new(192, 168, 2, 5),
            Some(Ipv4Addr::new(198, 18, 0, 1))
        ),
        Some(Ipv4Addr::new(192, 168, 2, 6))
    );
    assert_eq!(
        physical_lan_source(
            &networks,
            Ipv4Addr::new(10, 0, 0, 8),
            Some(Ipv4Addr::new(198, 18, 0, 1))
        ),
        None
    );
}

#[test]
fn parses_ssdp_location_header() {
    let response = "HTTP/1.1 200 OK\r\nCACHE-CONTROL: max-age=100\r\nLOCATION: http://192.168.1.20:8008/desc.xml\r\nST: urn:schemas-upnp-org:service:AVTransport:1\r\n\r\n";
    assert_eq!(
        parse_ssdp_location(response).as_deref(),
        Some("http://192.168.1.20:8008/desc.xml")
    );
    assert!(parse_ssdp_location("LOCATION: http://8.8.8.8/desc.xml").is_some());
    assert!(!is_lan_url("http://8.8.8.8/desc.xml"));
    assert!(!address_is_on_link(
        &[(Ipv4Addr::LOCALHOST, 0)],
        Ipv4Addr::new(8, 8, 8, 8)
    ));
}

#[test]
fn parses_avtransport_device_xml() {
    let xml = r#"<?xml version="1.0"?>
<root xmlns="urn:schemas-upnp-org:device-1-0">
  <device>
<friendlyName>客厅电视</friendlyName>
<URLBase>http://192.168.1.20:8008/</URLBase>
<serviceList>
  <service>
    <serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType>
    <controlURL>/upnp/control/AVTransport</controlURL>
  </service>
</serviceList>
  </device>
</root>"#;
    let device = parse_device_description(xml, "http://192.168.1.20:8008/desc.xml").unwrap();
    assert!(parse_device_description(
        &xml.replace("/upnp/control/AVTransport", "http://127.0.0.1/control"),
        "http://192.168.1.20:8008/desc.xml"
    )
    .is_none());
    assert_eq!(device.label, "客厅电视");
    assert_eq!(
        device.control_url,
        "http://192.168.1.20:8008/upnp/control/AVTransport"
    );
    assert!(device.service_type.contains("AVTransport"));

    let bare_origin = xml
        .replace("http://192.168.1.20:8008/", "http://192.168.1.20:8008")
        .replace(
            "/upnp/control/AVTransport",
            "_urn:schemas-upnp-org:service:AVTransport_control",
        );
    let device =
        parse_device_description(&bare_origin, "http://192.168.1.20:8008/desc.xml").unwrap();
    assert_eq!(
        device.control_url,
        "http://192.168.1.20:8008/_urn:schemas-upnp-org:service:AVTransport_control"
    );
}

#[test]
fn soap_envelope_escapes_media_url() {
    let xml = didl_lite("http://10.0.0.2/media/a&b", "A <B>");
    assert!(xml.contains("&amp;"));
    assert!(xml.contains("&lt;"));
    assert!(split_http_url("http://192.168.1.8/av\r\nHost: x").is_err());
    assert!(ssdp_notify("http://10.0.0.2/\r\nLOCATION: http://evil").is_err());
    assert!(soap_name_ok("urn:schemas-upnp-org:service:AVTransport:1"));
    assert!(!soap_name_ok("urn:x\"><evil"));
    assert!(didl_lite("http://10.0.0.2/media/index.m3u8", "Live")
        .contains("http-get:*:application/vnd.apple.mpegurl:*"));
    let audio = didl_lite("http://10.0.0.2/media/audio.mp3", "Audio");
    assert!(audio.contains("http-get:*:audio/mpeg:*") && audio.contains("object.item.audioItem"));
}

#[test]
fn parses_mdns_googlecast_records() {
    let query = mdns_googlecast_query();
    assert_eq!(&query[query.len() - 2..], &[0x80, 0x01]);

    let mut packet = vec![0, 0, 0x84, 0, 0, 0, 0, 3, 0, 0, 0, 0];
    packet.extend(dns_labels("_googlecast._tcp.local"));
    packet.extend_from_slice(&12u16.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    let ptr = dns_labels("Kitchen._googlecast._tcp.local");
    packet.extend_from_slice(&(ptr.len() as u16).to_be_bytes());
    packet.extend(ptr);
    packet.extend(dns_labels("Kitchen._googlecast._tcp.local"));
    packet.extend_from_slice(&33u16.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    let mut srv = vec![0, 0, 0, 0, 0x1F, 0x49];
    srv.extend(dns_labels("Kitchen.local"));
    packet.extend_from_slice(&(srv.len() as u16).to_be_bytes());
    packet.extend(srv);
    packet.extend(dns_labels("Kitchen.local"));
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&1u16.to_be_bytes());
    packet.extend_from_slice(&0u32.to_be_bytes());
    packet.extend_from_slice(&4u16.to_be_bytes());
    packet.extend_from_slice(&[192, 168, 1, 20]);
    let devices = parse_mdns_chromecasts(&packet);
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0].service_type, "chromecast");
    assert_eq!(devices[0].control_url, "192.168.1.20:8009");
    assert!(devices[0].label.contains("Kitchen"));
}

#[test]
fn cast_v2_frame_roundtrips_json_payload() {
    let frame = encode_cast_message(CAST_NS_MEDIA, "web-1", r#"{"type":"LOAD","requestId":3}"#);
    let (namespace, payload) = decode_cast_payload(&frame).unwrap();
    assert_eq!(namespace, CAST_NS_MEDIA);
    assert!(payload.contains("LOAD"));
    assert_eq!(
        chromecast_mime("http://10.0.0.2/local.m3u8", "live"),
        "application/vnd.apple.mpegurl"
    );
}

#[test]
fn cast_v2_frame_rejects_a_length_that_would_overflow() {
    // A field length near usize::MAX must be refused, not wrapped. `at + nlen`
    // wraps in release builds and survives only because `body.get(..)` then
    // returns None; an overflow-checked build panics on the add instead. The
    // checked add makes the refusal deliberate.
    let mut frame = 15u32.to_be_bytes().to_vec();
    // tag: field 4, wire type 2 (0x22)
    frame.push(0x22);
    // a complete varint for u64::MAX
    frame.extend_from_slice(&[0xFF; 9]);
    frame.push(0x01);
    frame.extend_from_slice(b"abcd");
    assert_eq!(frame.len() - 4, 15);
    assert!(decode_cast_payload(&frame).is_none());

    // A frame body that claims to be longer than the buffer is refused too.
    let mut frame = 64u32.to_be_bytes().to_vec();
    frame.extend_from_slice(b"short");
    assert!(decode_cast_payload(&frame).is_none());
}

#[test]
fn read_cast_returns_err_on_eof_and_none_on_timeout() {
    struct ErrorReader(std::io::ErrorKind);
    impl Read for ErrorReader {
        fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(self.0, "simulated"))
        }
    }
    assert_eq!(
        read_cast(&mut ErrorReader(std::io::ErrorKind::WouldBlock)).unwrap(),
        None
    );
    assert_eq!(
        read_cast(&mut ErrorReader(std::io::ErrorKind::TimedOut)).unwrap(),
        None
    );
    let mut empty = std::io::Cursor::new(Vec::<u8>::new());
    let err = read_cast(&mut empty).unwrap_err();
    assert!(err.contains("Chromecast 连接已断开"), "{err}");
}

#[test]
fn a_changed_chromecast_certificate_is_refused() {
    // The whole point of pinning: blanket acceptance accepted any certificate,
    // which is exactly what an on-path LAN attacker presents.
    let endpoint = "192.168.2.11:8009";
    assert!(check_cast_certificate(None, endpoint, "AAAA").is_ok());
    assert!(check_cast_certificate(Some("AAAA"), endpoint, "AAAA").is_ok());
    let error = check_cast_certificate(Some("AAAA"), endpoint, "BBBB").unwrap_err();
    assert!(error.contains("TLS 证书已变化"), "{error}");
    assert!(error.contains(CAST_TLS_PIN_FILE), "{error}");
    // A re-paired device must be recoverable, and the message has to say how.
    assert!(error.contains("删除"), "{error}");
}

#[test]
fn the_chromecast_handshake_does_not_blanket_accept_certificates() {
    // A canary for the security invariant itself, which cannot be exercised
    // without a real receiver: the Schannel callback must consult the pin, and
    // must never be a bare `Ok(())`. Reintroducing blanket acceptance fails here
    // instead of silently opening the cast channel to an on-path LAN attacker.
    let source = include_str!("chromecast.rs");
    // The needles are assembled at runtime so this test cannot match its own
    // literals, which would make every assertion vacuously true.
    let blanket_accept = ["verify_callback(|_| Ok(", "())"].concat();
    let pin_check = ["check_cast_", "certificate("].concat();
    let fingerprint = ["cast_certificate_", "fingerprint("].concat();
    assert!(
        !source.contains(&blanket_accept),
        "the Chromecast TLS handshake accepts every certificate again"
    );
    assert!(
        source.contains(&pin_check),
        "the Chromecast TLS handshake no longer checks the pinned certificate"
    );
    assert!(
        source.contains(&fingerprint),
        "the Chromecast TLS handshake no longer fingerprints the certificate"
    );
}

#[test]
fn chromecast_pins_survive_a_restart_and_reject_corruption() {
    let dir = std::env::temp_dir().join(format!(
        "hls-cast-pins-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(read_cast_pins(&dir).unwrap().is_empty());

    remember_cast_tls_pin(&dir, "192.168.2.11:8009", "AAAA").unwrap();
    remember_cast_tls_pin(&dir, "192.168.2.12:8009", "BBBB").unwrap();
    let pins = read_cast_pins(&dir).unwrap();
    assert_eq!(
        pins.get("192.168.2.11:8009").map(String::as_str),
        Some("AAAA")
    );

    assert!(remember_cast_tls_pin(&dir, "192.168.2.11:8009", "CCCC").is_err());
    assert_eq!(read_cast_pins(&dir).unwrap(), pins);
    std::fs::write(dir.join(CAST_TLS_PIN_FILE), b"{ not json").unwrap();
    assert!(remember_cast_tls_pin(&dir, "192.168.2.11:8009", "CCCC").is_err());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_cast_actions_and_playback_durations() {
    assert_eq!(parse_control_action("seek:-15"), ("seek", -15));
    assert_eq!(parse_control_action("seek_to:125"), ("seek_to", 125));
    assert_eq!(parse_control_action("seek_forward"), ("seek", 10));
    assert_eq!(parse_duration("18446744073709551615:00:00"), None);
    assert_eq!(parse_duration("01:02:03.250"), Some(3723));
    assert_eq!(parse_duration("02:05"), Some(125));
    assert_eq!(parse_duration("00:99:00"), None);
    assert_eq!(format_duration(3723), "01:02:03");
}

#[test]
fn rejects_explicit_tvbox_failure_bodies() {
    assert!(validate_tvbox_response(&TvboxHttpResponse {
        status: 500,
        body: String::new()
    })
    .is_err());
    assert!(validate_tvbox_response(&TvboxHttpResponse {
        status: 200,
        body: r#"{"ok":false,"message":"busy"}"#.into()
    })
    .is_err());
    assert!(validate_tvbox_response(&TvboxHttpResponse {
        status: 200,
        body: r#"{"code":503,"msg":"offline"}"#.into()
    })
    .is_err());
    assert!(validate_tvbox_response(&TvboxHttpResponse {
        status: 200,
        body: "FAILED unavailable".into()
    })
    .is_err());
    assert!(validate_tvbox_response(&TvboxHttpResponse {
        status: 200,
        body: r#"{"ok":true}"#.into()
    })
    .is_ok());
}

#[test]
fn tvbox_http_response_rejects_truncated_content_length_at_eof() {
    use std::net::TcpListener;

    // A valid-looking success body (or an empty one) is not a complete
    // response when the receiver promised more bytes before closing.
    for body in ["", r#"{"ok":true}"#] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len() + 1
            )
            .unwrap();
        });

        let response = tvbox_http_request("GET", &endpoint, "", Duration::from_secs(2));
        server.join().unwrap();
        assert_eq!(
            response.unwrap_err(),
            "TVBox 返回了不完整 Content-Length 响应"
        );
    }
}

#[test]
fn tvbox_http_response_preserves_zero_length_and_eof_framing() {
    use std::net::TcpListener;

    for (length_header, body) in [("Content-Length: 0\r\n", ""), ("", r#"{"ok":true}"#)] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\n{length_header}Connection: close\r\n\r\n{body}"
            )
            .unwrap();
        });

        let response = tvbox_http_request("GET", &endpoint, "", Duration::from_secs(2));
        server.join().unwrap();
        let response = response.unwrap();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, body);
    }
}

#[test]
fn tvbox_http_response_finishes_at_content_length_without_eof() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let body = r#"{"ok":true}"#;
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        thread::sleep(Duration::from_millis(450));
    });

    let started = Instant::now();
    let response = tvbox_http_request("GET", &endpoint, "", Duration::from_millis(180)).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, r#"{"ok":true}"#);
    assert!(
        elapsed < Duration::from_millis(350),
        "TVBox response waited for EOF after Content-Length: {elapsed:?}"
    );
    server.join().unwrap();
}

#[test]
fn tvbox_http_response_decodes_chunked_without_eof() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let response = concat!(
            "HTTP/1.1 200 OK\r\n",
            "Transfer-Encoding: Chunked\r\n",
            "Connection: keep-alive\r\n",
            "\r\n",
            "6;source=tvbox\r\n{\"ok\":\r\n",
            "4\r\ntrue\r\n",
            "1\r\n}\r\n",
            "0\r\nX-TVBox-Test: complete\r\n\r\n"
        );
        stream.write_all(response.as_bytes()).unwrap();
        thread::sleep(Duration::from_millis(450));
    });

    let started = Instant::now();
    let response = tvbox_http_request("GET", &endpoint, "", Duration::from_millis(180)).unwrap();
    let elapsed = started.elapsed();
    assert_eq!(response.status, 200);
    assert_eq!(response.body, r#"{"ok":true}"#);
    assert!(
        elapsed < Duration::from_millis(350),
        "TVBox chunked response waited for EOF: {elapsed:?}"
    );
    server.join().unwrap();
}

#[test]
fn tvbox_http_response_rejects_unknown_transfer_encoding() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        stream
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: gzip\r\nConnection: close\r\n\r\nbody",
            )
            .unwrap();
    });

    let error = tvbox_http_request("GET", &endpoint, "", Duration::from_secs(1)).unwrap_err();
    assert!(error.contains("不支持的 Transfer-Encoding"), "{error}");
    server.join().unwrap();
}

#[test]
fn tvbox_http_response_has_total_read_deadline() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let _ =
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\na");
        for byte in *b"bcd" {
            thread::sleep(Duration::from_millis(90));
            let _ = stream.write_all(&[byte]);
        }
    });

    let started = Instant::now();
    let error = tvbox_http_request("GET", &endpoint, "", Duration::from_millis(150)).unwrap_err();
    let elapsed = started.elapsed();
    assert_eq!(error, "读取 TVBox 响应超时");
    assert!(
        elapsed < Duration::from_millis(400),
        "TVBox response read exceeded total deadline: {elapsed:?}"
    );
    server.join().unwrap();
}

#[test]
fn tvbox_http_response_is_bounded() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/action", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0u8; 1024];
        let _ = stream.read(&mut request);
        let body = vec![b'x'; MAX_TVBOX_HTTP_RESPONSE_BYTES + 4096];
        let headers = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(headers.as_bytes());
        let _ = stream.write_all(&body);
    });

    let error = tvbox_http_request("GET", &endpoint, "", Duration::from_secs(1)).unwrap_err();
    assert_eq!(error, "TVBox 响应过大");
    server.join().unwrap();
}

#[test]
fn tvbox_push_falls_back_from_post_to_get() {
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = thread::spawn(move || {
        let mut requests = Vec::new();
        for status in ["405 Method Not Allowed", "200 OK"] {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_millis(300)))
                .ok();
            let mut buffer = [0u8; 4096];
            let count = stream.read(&mut buffer).unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..count]).to_string());
            let body = if status.starts_with("200") {
                r#"{"ok":true}"#
            } else {
                ""
            };
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
        requests
    });
    push_tvbox(&endpoint, "https://cdn.test/video.mp4", "video").unwrap();
    let requests = server.join().unwrap();
    assert!(requests[0].starts_with("POST /action HTTP/1.1"));
    assert!(requests[1]
        .starts_with("GET /action?do=push&url=https%3A%2F%2Fcdn.test%2Fvideo.mp4 HTTP/1.1"));
}

#[test]
fn tvbox_probe_rejects_generic_http_and_accepts_push_service() {
    fn serve(body: &'static str) -> (SocketAddr, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        (address, worker)
    }
    let (generic, generic_worker) = serve("plain web service");
    let deadline = Instant::now().checked_add(Duration::from_secs(1)).unwrap();
    assert!(probe_tvbox_until(
        generic,
        &[Ipv4Addr::LOCALHOST],
        deadline,
        Duration::from_secs(1)
    )
    .is_none());
    generic_worker.join().unwrap();
    let (tvbox, tvbox_worker) = serve("TVBox player /action push");
    let device = probe_tvbox_until(
        tvbox,
        &[Ipv4Addr::LOCALHOST],
        deadline,
        Duration::from_secs(1),
    )
    .unwrap();
    assert_eq!(device.service_type, "tvbox");
    tvbox_worker.join().unwrap();
}

#[test]
fn tvbox_probe_budget_uses_shared_deadline_and_cap() {
    let expired = Instant::now()
        .checked_sub(Duration::from_millis(1))
        .unwrap();
    assert!(tvbox_remaining_timeout(expired, Duration::from_millis(140)).is_none());

    let future = Instant::now().checked_add(Duration::from_secs(2)).unwrap();
    let budget = tvbox_remaining_timeout(future, Duration::from_millis(140)).unwrap();
    assert!(budget > Duration::ZERO);
    assert!(budget <= Duration::from_millis(140));
}

#[test]
fn tvbox_scan_targets_prioritize_local_24_on_broad_subnet() {
    let local = Ipv4Addr::new(192, 168, 50, 42);
    let targets = tvbox_scan_targets(&[(local, 16)], 128);
    assert_eq!(targets.len(), 128 * TVBOX_PORTS.len());
    assert!(targets.iter().all(|target| match target.ip() {
        IpAddr::V4(ip) => {
            let octets = ip.octets();
            octets[0] == 192 && octets[1] == 168 && octets[2] == 50
        }
        IpAddr::V6(_) => false,
    }));
    assert!(targets
        .iter()
        .any(|target| target.ip() == IpAddr::V4(Ipv4Addr::new(192, 168, 50, 100))));
    assert!(targets
        .iter()
        .all(|target| target.ip() != IpAddr::V4(local)));
}

#[test]
fn tvbox_scan_targets_share_budget_across_large_subnets() {
    let networks = [
        (Ipv4Addr::new(192, 168, 10, 42), 24),
        (Ipv4Addr::new(10, 20, 30, 40), 24),
    ];
    let targets = tvbox_scan_targets(&networks, 8);
    let hosts = targets.iter().map(SocketAddr::ip).collect::<HashSet<_>>();

    assert_eq!(targets.len(), 8 * TVBOX_PORTS.len());
    assert_eq!(hosts.len(), 8);
    assert_eq!(
        hosts
            .iter()
            .filter(|ip| match **ip {
                IpAddr::V4(value) => value.octets()[0..3] == [192, 168, 10],
                IpAddr::V6(_) => false,
            })
            .count(),
        4
    );
    assert_eq!(
        hosts
            .iter()
            .filter(|ip| match **ip {
                IpAddr::V4(value) => value.octets()[0..3] == [10, 20, 30],
                IpAddr::V6(_) => false,
            })
            .count(),
        4
    );
    assert!(!hosts.contains(&IpAddr::V4(networks[0].0)));
    assert!(!hosts.contains(&IpAddr::V4(networks[1].0)));
}

#[test]
fn tvbox_scan_targets_cover_multiple_subnets_without_scanning_self() {
    let networks = [
        (Ipv4Addr::new(192, 168, 1, 4), 30),
        (Ipv4Addr::new(10, 0, 0, 1), 30),
    ];
    let targets = tvbox_scan_targets(&networks, 3);
    assert_eq!(targets.len(), 3 * TVBOX_PORTS.len());
    assert!(targets.iter().all(|target| target.ip() != networks[0].0));
    assert!(targets.iter().all(|target| target.ip() != networks[1].0));
    assert!(targets
        .iter()
        .any(|target| target.ip() == Ipv4Addr::new(192, 168, 1, 5)));
    assert!(targets
        .iter()
        .any(|target| target.ip() == Ipv4Addr::new(10, 0, 0, 2)));
}

/// 起一个只回一次的最小 HTTP 响应，响应体里带 TVBox 标记。
fn spawn_tvbox_responder() -> (SocketAddr, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            // 先读请求再回包：和真实 HTTP 服务端一致，也避免探测端的 write
            // 撞上"对端已关闭"而失败。
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request);
            let body = "tvbox";
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
            let _ = stream.flush();
        }
    });
    (address, worker)
}

#[test]
fn tvbox_probe_accepts_a_connection_that_left_via_the_lan() {
    let (address, worker) = spawn_tvbox_responder();
    let deadline = Instant::now() + Duration::from_secs(5);
    let device = probe_tvbox_until(
        address,
        &[Ipv4Addr::LOCALHOST],
        deadline,
        Duration::from_secs(2),
    );
    assert!(
        device.is_some(),
        "从本机局域网地址出去的探测必须被当成接收端"
    );
    assert!(device.unwrap().id.starts_with("tvbox:"));
    worker.join().unwrap();
}

#[test]
fn tvbox_probe_rejects_a_connection_that_did_not_leave_via_the_lan() {
    // Clash/Mihomo TUN 会替不存在的目标在本地完成握手：连接确实建立，但本地端点
    // 不是本机的局域网地址。这种情况必须放弃，否则会把隧道/代理误报成 TVBox，
    // 并且让整个扫描预算耗在幻影主机上。
    let (address, worker) = spawn_tvbox_responder();
    let declared_lan = Ipv4Addr::new(192, 168, 1, 10);
    let deadline = Instant::now() + Duration::from_secs(5);
    let device = probe_tvbox_until(address, &[declared_lan], deadline, Duration::from_secs(2));
    assert!(
        device.is_none(),
        "没有从本机局域网地址出去的连接不能被当成接收端"
    );
    worker.join().unwrap();
}

/// 绑到某个已知 TVBox 端口上，回一个没有任何标记的 200 页面。
fn serve_tvbox_port_without_marker() -> Option<(SocketAddr, thread::JoinHandle<()>)> {
    let mut listener = None;
    for port in TVBOX_PORTS {
        if let Ok(bound) = TcpListener::bind(("127.0.0.1", port)) {
            listener = Some(bound);
            break;
        }
    }
    let listener = listener?;
    let address = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            let body = "";
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    Some((address, worker))
}

#[test]
fn tvbox_probe_reports_a_known_tvbox_port_without_a_marker() {
    // v5 起就有这条规则：已知 TVBox 端口上的设备即使根页面没有任何标记也要报出来，
    // 标签降级成"局域网设备"。只靠标记匹配会把只回空白页的分支全部漏掉，
    // 这正是用户反馈"以前的版本能找到"的那一条。
    let Some((address, worker)) = serve_tvbox_port_without_marker() else {
        return;
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let device = probe_tvbox_until(
        address,
        &[Ipv4Addr::LOCALHOST],
        deadline,
        Duration::from_secs(2),
    );
    assert!(
        device.is_some(),
        "已知 TVBox 端口上的设备不能被空白页面漏掉"
    );
    let device = device.unwrap();
    assert_eq!(device.service_type, "tvbox");
    assert_eq!(device.label, "局域网设备");
    assert!(device.id.starts_with("tvbox:"));
    worker.join().unwrap();
}

#[test]
fn tvbox_probe_still_rejects_a_plain_http_service_on_another_port() {
    // 非 TVBox 端口上的普通 HTTP 服务仍然必须有标记，否则整个局域网的服务端
    // 都会被当成投屏目标列出来。
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    assert!(!TVBOX_PORTS.contains(&address.port()));
    let worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buffer = [0u8; 1024];
            let _ = stream.read(&mut buffer);
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .unwrap();
        }
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let device = probe_tvbox_until(
        address,
        &[Ipv4Addr::LOCALHOST],
        deadline,
        Duration::from_secs(2),
    );
    assert!(
        device.is_none(),
        "非 TVBox 端口且没有标记的服务不能被当成接收端"
    );
    worker.join().unwrap();
}

#[test]
fn describe_device_refuses_non_lan_redirect_and_follows_lan_redirect() {
    let bad_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let bad_addr = bad_listener.local_addr().unwrap();
    let bad_worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = bad_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://169.254.169.254/latest/meta-data/\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    assert!(
        describe_device(&format!("http://{bad_addr}/desc.xml")).is_none(),
        "302 redirect to non-LAN/metadata IP must be rejected"
    );
    bad_worker.join().unwrap();

    let target_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let target_addr = target_listener.local_addr().unwrap();
    let target_worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = target_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let xml = "<root><device><friendlyName>Living Room</friendlyName><serviceList><service><serviceType>urn:schemas-upnp-org:service:AVTransport:1</serviceType><controlURL>/ctrl</controlURL></service></serviceList></device></root>";
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{xml}",
                xml.len()
            );
        }
    });
    let redir_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let redir_addr = redir_listener.local_addr().unwrap();
    let redir_worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = redir_listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: http://{target_addr}/real.xml\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
        }
    });
    let info = describe_device(&format!("http://{redir_addr}/desc.xml")).unwrap();
    assert_eq!(info.label, "Living Room");
    assert_eq!(
        info.control_url,
        format!("http://{target_addr}/ctrl"),
        "relative controlURL must resolve against the post-redirect description URL"
    );
    redir_worker.join().unwrap();
    target_worker.join().unwrap();
}

#[test]
fn http_post_lan_rejects_non_2xx_and_oversized_responses() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let worker = thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let _ = write!(
                stream,
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfail"
            );
        }
        if let Ok((mut stream, _)) = listener.accept() {
            let mut buf = [0u8; 1024];
            let _ = stream.read(&mut buf);
            let header = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n";
            let _ = stream.write_all(header.as_bytes());
            let payload = vec![b'A'; MAX_CAST_SOAP_RESPONSE_BYTES + 128];
            let _ = stream.write_all(&payload);
        }
    });
    let url = format!("http://{addr}/control");
    let err_500 = http_post_lan(&url, "\"urn:test#Play\"", "<s/>").unwrap_err();
    assert!(err_500.contains("500"), "{err_500}");
    let err_big = http_post_lan(&url, "\"urn:test#Play\"", "<s/>").unwrap_err();
    assert!(err_big.contains("过大"), "{err_big}");
    worker.join().unwrap();
}

#[cfg(windows)]
#[test]
fn adapter_addresses_buffer_meets_win32_struct_alignment() {
    use windows_sys::Win32::NetworkManagement::IpHelper::IP_ADAPTER_ADDRESSES_LH;
    assert!(
        std::mem::align_of::<u64>() >= std::mem::align_of::<IP_ADAPTER_ADDRESSES_LH>(),
        "u64 backing buffer must satisfy IP_ADAPTER_ADDRESSES_LH alignment"
    );
    let _ = lan_ipv4_networks();
}

#[test]
fn chromecast_transport_skips_idle_backdrop_and_waits_for_default_media_receiver() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let server = thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        let (ns1, p1) = read_cast(&mut peer).unwrap().unwrap();
        assert_eq!(ns1, CAST_NS_CONNECTION);
        assert!(p1.contains("CONNECT"));
        let (ns2, p2) = read_cast(&mut peer).unwrap().unwrap();
        assert_eq!(ns2, CAST_NS_RECEIVER);
        assert!(p2.contains("GET_STATUS"));

        // Emit Backdrop idle screen first (has transportId, but isIdleScreen=true and no media namespace).
        let backdrop = serde_json::json!({
            "type": "RECEIVER_STATUS",
            "status": {
                "applications": [{
                    "appId": "E8C28D3C",
                    "displayName": "Backdrop",
                    "isIdleScreen": true,
                    "transportId": "backdrop-transport-1",
                    "namespaces": [{"name": "urn:x-cast:com.google.cast.sse"}]
                }]
            }
        })
        .to_string();
        peer.write_all(&encode_cast_message(
            CAST_NS_RECEIVER,
            "sender-0",
            &backdrop,
        ))
        .unwrap();

        // Client must send LAUNCH for CC1AD845 instead of hijacking backdrop-transport-1.
        let (ns3, p3) = read_cast(&mut peer).unwrap().unwrap();
        assert_eq!(ns3, CAST_NS_RECEIVER);
        assert!(p3.contains("LAUNCH") && p3.contains(CAST_APP_DEFAULT_MEDIA));

        // Intermediate status while CC1AD845 is still starting must also be ignored.
        peer.write_all(&encode_cast_message(
            CAST_NS_RECEIVER,
            "sender-0",
            &backdrop,
        ))
        .unwrap();

        // Ready CC1AD845 status with media namespace.
        let media_ready = serde_json::json!({
            "type": "RECEIVER_STATUS",
            "status": {
                "applications": [
                    {
                        "appId": "E8C28D3C",
                        "isIdleScreen": true,
                        "transportId": "backdrop-transport-1"
                    },
                    {
                        "appId": CAST_APP_DEFAULT_MEDIA,
                        "isIdleScreen": false,
                        "transportId": "media-session-42",
                        "namespaces": [{"name": CAST_NS_MEDIA}]
                    }
                ]
            }
        })
        .to_string();
        peer.write_all(&encode_cast_message(
            CAST_NS_RECEIVER,
            "sender-0",
            &media_ready,
        ))
        .unwrap();
    });

    let mut client = std::net::TcpStream::connect(addr).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let transport = chromecast_transport(&mut client, true).unwrap();
    assert_eq!(transport, "media-session-42");
    server.join().unwrap();

    // Non-launch control mode rejects idle screen immediately and picks active media session at index > 0.
    let idle_only = serde_json::json!({
        "type": "RECEIVER_STATUS",
        "status": {
            "applications": [{
                "appId": "E8C28D3C",
                "isIdleScreen": true,
                "transportId": "backdrop-transport-1",
                "namespaces": [{"name": CAST_NS_MEDIA}]
            }]
        }
    });
    assert_eq!(select_chromecast_transport(&idle_only, false), None);
    let third_party_media = serde_json::json!({
        "type": "RECEIVER_STATUS",
        "status": {
            "applications": [
                {"appId": "OTHER001", "transportId": "non-media-0", "namespaces": [{"name": "urn:x-cast:other"}]},
                {"appId": "233637DE", "transportId": "yt-media-1", "namespaces": [{"name": CAST_NS_MEDIA}]}
            ]
        }
    });
    assert_eq!(
        select_chromecast_transport(&third_party_media, false).as_deref(),
        Some("yt-media-1")
    );
    // Launch mode must NOT hijack a 3rd-party app's transportId; it waits for CC1AD845.
    assert_eq!(select_chromecast_transport(&third_party_media, true), None);
}

#[test]
fn control_session_stop_clears_session_even_when_dlna_or_chromecast_is_offline() {
    let closed_port = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };

    // 1. Offline DLNA receiver: non-stop actions fail and keep session, stop succeeds and clears.
    remember_last_device(CastDeviceInfo {
        id: format!("dlna:http://127.0.0.1:{closed_port}/ctrl"),
        label: "客厅离线电视".into(),
        location: format!("http://127.0.0.1:{closed_port}/desc.xml"),
        control_url: format!("http://127.0.0.1:{closed_port}/ctrl"),
        service_type: "urn:schemas-upnp-org:service:AVTransport:1".into(),
    });
    assert!(control_session("pause").is_err());
    assert_eq!(last_device_label(), "客厅离线电视");

    let stopped_dlna = control_session("stop").unwrap();
    assert_eq!(stopped_dlna.state, "STOPPED");
    assert_eq!(stopped_dlna.device_kind, "dlna");
    assert_eq!(stopped_dlna.label, "客厅离线电视");
    assert!(!stopped_dlna.playing);
    assert!(!stopped_dlna.paused);
    assert!(last_device_label().is_empty());
    assert_eq!(control_session("status").unwrap().state, "STOPPED");

    // 2. Offline Chromecast receiver: stop also succeeds locally and releases session.
    remember_last_device(CastDeviceInfo {
        id: format!("chromecast:127.0.0.1:{closed_port}"),
        label: "Chromecast · 卧室".into(),
        location: format!("https://127.0.0.1:{closed_port}"),
        control_url: format!("127.0.0.1:{closed_port}"),
        service_type: "chromecast".into(),
    });
    assert!(control_session("pause").is_err());
    assert_eq!(last_device_label(), "Chromecast · 卧室");

    let stopped_cast = control_session("stop").unwrap();
    assert_eq!(stopped_cast.state, "STOPPED");
    assert_eq!(stopped_cast.device_kind, "chromecast");
    assert_eq!(stopped_cast.label, "Chromecast · 卧室");
    assert!(!stopped_cast.playing);
    assert!(!stopped_cast.paused);
    assert!(last_device_label().is_empty());
}
