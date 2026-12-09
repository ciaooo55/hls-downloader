//! Network.

use super::*;

/// 局域网成员的唯一定义：对端是否落在**本机真实网卡自己持有的「地址 + 前缀」**上。
///
/// 这里刻意**不维护任何网段表**（RFC1918、100.64/10、192.0.2.0/24……）。这是个要
/// 装到别人机器上的产品：用户的局域网可能是手机热点分下来的 100.64/10、公司内网的
/// 8.8.0.0/12、实验室的 192.0.2.0/24。任何一张写死的表都会在某一类人手上失灵，而
/// 表越长越像占卜。和"我这台机器"真正相关的答案只有一个：**这个地址是否就在我某块
/// 网卡的同一个网段上**。所以规则从网卡来，不从数字来。
///
/// 顺带比"是否私有地址"更严也更准：
///   * 8.8.8.8 / 1.1.1.1 不在我任何网段内 → 拒绝，SSRF 边界**没有放宽**；
///   * 云元数据 169.254.169.254 同样不在（网卡枚举本来就把 link-local 排除了）；
///   * 本机确实在 100.64/10 上时，同段的热点设备顺理成章地可用，不需要为它加白名单。
///
/// `networks` 由调用方传入，是为了让规则本身可单测：真实网卡列表随机器而变，
/// 判据不能跟着变。
pub(super) fn address_is_on_link(networks: &[(Ipv4Addr, u8)], peer: Ipv4Addr) -> bool {
    // 这几类地址**自己先出局**，不依赖网卡枚举：本函数是纯函数，任何人拿到一份
    // networks 就能判定，所以边界必须自带。link-local 出局尤其重要——它是云元数据
    // 169.254.169.254 所在的段，一旦某块网卡的列表里混进了 169.254.x，"同网段"
    // 这个判据就会把它放进来。
    if peer.is_link_local() || peer.is_multicast() || peer.is_unspecified() || peer.is_broadcast() {
        return false;
    }
    networks.iter().any(|(local, prefix)| {
        *local == peer || (*prefix > 0 && ipv4_network_contains(*local, *prefix, peer))
    })
}

/// 上面那条规则配上本机此刻的真实网卡列表——局域网判定的唯一事实来源。
pub fn is_lan_ipv4(peer: Ipv4Addr) -> bool {
    address_is_on_link(&lan_ipv4_networks(), peer)
}

/// 字符串形态的局域网判定，供 URL 与手工端点校验使用。本机回环仍然算合法：
/// 媒体服务器本来就监听在 127.0.0.1 上，界面上也允许填 localhost。
pub fn is_lan_host(host: &str) -> bool {
    match host.parse::<Ipv4Addr>() {
        Ok(addr) => addr.is_loopback() || is_lan_ipv4(addr),
        Err(_) => false,
    }
}

/// 路由探测：问操作系统"要到 10.255.255.255 该从哪块网卡出去"，拿到的就是本机
/// 在这个方向上的地址。**不看地址落在哪个段**——同一个理由：用户在哪个段是未知的，
/// 这个函数只负责"操作系统挑中的那个地址"。是不是局域网，交给
/// [address_is_on_link] 按真实网卡判。
pub fn primary_lan_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("10.255.255.255:1").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    }
}

/// Prefer a physical LAN adapter for address publication. On Windows the
/// discovery list excludes loopback, tunnels, common VPNs, WSL and Hyper-V
/// adapters. Other platforms use the operating system's selected route.
pub fn preferred_lan_ipv4() -> Option<Ipv4Addr> {
    #[cfg(windows)]
    {
        lan_ipv4_networks()
            .into_iter()
            .map(|(address, _)| address)
            .next()
    }
    #[cfg(not(windows))]
    {
        primary_lan_ipv4()
    }
}

pub(super) fn peer_ipv4_from_endpoint(endpoint: &str) -> Option<Ipv4Addr> {
    let endpoint = endpoint.trim();
    let host = if endpoint.starts_with("http://") {
        split_http_url(endpoint).ok()?.0
    } else if endpoint.contains("://") {
        host_of(endpoint)?
    } else if let Some((host, port)) = endpoint.rsplit_once(':') {
        port.parse::<u16>().ok()?;
        host.to_string()
    } else {
        endpoint.to_string()
    };
    let peer = host.parse::<Ipv4Addr>().ok()?;
    is_lan_ipv4(peer).then_some(peer)
}

/// 解析出"这个设备/端点在我哪块网卡上"，用于给电视通告本机地址、给推送选出口。
/// 先按 [address_is_on_link] 判是否局域网成员，再让操作系统选源地址。
pub fn routed_lan_ipv4(peer: Ipv4Addr) -> Option<Ipv4Addr> {
    let networks = lan_ipv4_networks();
    if !address_is_on_link(&networks, peer) {
        return None;
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    socket.connect(SocketAddr::from((peer, 9))).ok()?;
    let routed = match socket.local_addr().ok()?.ip() {
        IpAddr::V4(ip) if !ip.is_loopback() => Some(ip),
        _ => None,
    };
    #[cfg(windows)]
    {
        physical_lan_source(&networks, peer, routed)
    }
    #[cfg(not(windows))]
    {
        routed
    }
}

pub(super) fn ipv4_network_contains(local: Ipv4Addr, prefix: u8, peer: Ipv4Addr) -> bool {
    let mask = if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - prefix.min(32))
    };
    u32::from(local) & mask == u32::from(peer) & mask
}

pub(super) fn physical_lan_source(
    networks: &[(Ipv4Addr, u8)],
    peer: Ipv4Addr,
    routed: Option<Ipv4Addr>,
) -> Option<Ipv4Addr> {
    networks
        .iter()
        .find(|(local, prefix)| ipv4_network_contains(*local, *prefix, peer))
        .map(|(local, _)| *local)
        .or_else(|| routed.filter(|route| networks.iter().any(|(local, _)| local == route)))
}

pub(super) fn tunnel_adapter_name(name: &str, description: &str) -> bool {
    let identity = format!("{name} {description}").to_ascii_lowercase();
    [
        "tun",
        "tap",
        "tunnel",
        "wintun",
        "wireguard",
        "mihomo",
        "clash",
        "sing-box",
        "tailscale",
        "zerotier",
    ]
    .iter()
    .any(|marker| identity.contains(marker))
}

pub(super) fn device_peer_ipv4(device: &CastDeviceInfo) -> Option<Ipv4Addr> {
    peer_ipv4_from_endpoint(&device.control_url)
        .or_else(|| peer_ipv4_from_endpoint(&device.location))
}

/// Resolve the local IPv4 address that Windows/Linux would use to reach the
/// selected receiver. This avoids advertising a VPN/virtual-adapter address
/// to a TV that was discovered on another interface.
pub fn device_lan_ipv4(device_id: &str) -> Option<Ipv4Addr> {
    let device = cached_devices()
        .into_iter()
        .find(|item| item.id == device_id || item.control_url == device_id)?;
    routed_lan_ipv4(device_peer_ipv4(&device)?)
}

pub fn endpoint_lan_ipv4(endpoint: &str) -> Option<Ipv4Addr> {
    routed_lan_ipv4(peer_ipv4_from_endpoint(endpoint)?)
}

#[cfg(windows)]
pub(super) fn lan_ipv4_state() -> (Vec<(Ipv4Addr, u8)>, bool) {
    use windows_sys::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, NO_ERROR};
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetAdaptersAddresses, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER,
        GAA_FLAG_SKIP_MULTICAST, IF_TYPE_SOFTWARE_LOOPBACK, IF_TYPE_TUNNEL,
        IP_ADAPTER_ADDRESSES_LH,
    };
    use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows_sys::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    /// # Safety
    /// `pointer` must either be null or point to a valid NUL-terminated UTF-16 string
    /// remaining live for the duration of this call (bounded to 512 UTF-16 code units).
    unsafe fn wide_text(pointer: *const u16) -> String {
        if pointer.is_null() {
            return String::new();
        }
        let mut len = 0usize;
        // SAFETY: Caller guarantees `pointer` addresses a valid NUL-terminated UTF-16 string;
        // stepping one `u16` at a time stops at the first NUL or 512 units without over-reading.
        let slice = unsafe {
            while len < 512 && *pointer.add(len) != 0 {
                len += 1;
            }
            std::slice::from_raw_parts(pointer, len)
        };
        String::from_utf16_lossy(slice)
    }

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut bytes = 16 * 1024u32;
    // Allocate `u64` words so the backing buffer satisfies the 8-byte alignment required
    // by `IP_ADAPTER_ADDRESSES_LH` (`ULONGLONG` alignment union and embedded pointers).
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(std::mem::size_of::<u64>()).max(1)];
    let mut status = ERROR_BUFFER_OVERFLOW;
    for _ in 0..3 {
        let words = (bytes as usize).div_ceil(std::mem::size_of::<u64>()).max(1);
        if buffer.len() < words {
            buffer.resize(words, 0);
        }
        bytes = u32::try_from(buffer.len() * std::mem::size_of::<u64>()).unwrap_or(u32::MAX);
        // SAFETY: `buffer` is non-empty, 8-byte aligned (`align_of::<u64>() ==
        // align_of::<IP_ADAPTER_ADDRESSES_LH>()`), and writable for `bytes` bytes.
        status = unsafe {
            GetAdaptersAddresses(
                AF_INET as u32,
                flags,
                std::ptr::null(),
                buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>(),
                &mut bytes,
            )
        };
        if status != ERROR_BUFFER_OVERFLOW {
            break;
        }
    }
    if status != NO_ERROR || bytes == 0 {
        return (
            primary_lan_ipv4()
                .map(|address| vec![(address, 24)])
                .unwrap_or_default(),
            false,
        );
    }

    let mut networks = Vec::new();
    let mut tun_active = false;
    let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
    while !adapter.is_null() {
        // SAFETY: `GetAdaptersAddresses` succeeded (`NO_ERROR`) into our 8-byte-aligned
        // `buffer`, so `adapter` and every `Next` link form a valid linked list within `buffer`.
        let item = unsafe { &*adapter };
        // SAFETY: `FriendlyName` and `Description` are either null or NUL-terminated UTF-16
        // strings stored inside `buffer` by `GetAdaptersAddresses`.
        let name = unsafe { wide_text(item.FriendlyName) }.to_ascii_lowercase();
        // SAFETY: Same lifetime and NUL-termination invariant as `FriendlyName`.
        let description = unsafe { wide_text(item.Description) }.to_ascii_lowercase();
        let tunnel = item.IfType == IF_TYPE_TUNNEL || tunnel_adapter_name(&name, &description);
        if item.OperStatus == IfOperStatusUp && tunnel {
            tun_active = true;
        }
        let ignored_name = ["virtual", "vpn", "loopback", "wsl", "hyper-v", "虚拟"]
            .iter()
            .any(|marker| name.contains(marker) || description.contains(marker));
        if item.OperStatus == IfOperStatusUp
            && item.IfType != IF_TYPE_SOFTWARE_LOOPBACK
            && !tunnel
            && !ignored_name
        {
            let mut unicast = item.FirstUnicastAddress;
            while !unicast.is_null() {
                // SAFETY: `unicast` is a non-null node in `item`'s unicast linked list
                // populated inside `buffer` by `GetAdaptersAddresses`.
                let address = unsafe { &*unicast };
                let socket = address.Address.lpSockaddr;
                let socket_len = usize::try_from(address.Address.iSockaddrLength).unwrap_or(0);
                if !socket.is_null() && socket_len >= std::mem::size_of::<SOCKADDR_IN>() {
                    // SAFETY: `socket` is non-null and `iSockaddrLength` covers at least
                    // `size_of::<SOCKADDR_IN>()`, so reading `sa_family` and (when `AF_INET`)
                    // the `SOCKADDR_IN` octets union inside `buffer` is valid and aligned.
                    let ipv4_octets = unsafe {
                        if (*socket).sa_family == AF_INET {
                            let ipv4 = &*(socket.cast::<SOCKADDR_IN>());
                            Some(ipv4.sin_addr.S_un.S_un_b)
                        } else {
                            None
                        }
                    };
                    if let Some(octets) = ipv4_octets {
                        let value =
                            Ipv4Addr::new(octets.s_b1, octets.s_b2, octets.s_b3, octets.s_b4);
                        let prefix = address.OnLinkPrefixLength.min(32);
                        // 这里**不按地址的数字范围挑**，只按适配器本身挑——是不是环回口、
                        // 是不是隧道口（TUN/TAP/Wintun/VPN/WSL/Hyper-V）、名字是不是虚拟，
                        // 这些在上面已经判完了。理由：用户的局域网在哪个段是未知的，热点
                        // 会发 100.64/10，公司会用 8.8.0.0/12，实验室甚至有 192.0.2.0/24。
                        // 以前这里写着 `value.is_private()`，等于替所有用户断言"你的局域网
                        // 一定在 RFC1918 里"——断言错的那天，表现就是"插着网线、电视开着，
                        // 却一个设备都扫不到"，而界面只会说"没有发现设备"。
                        // 前缀上限 30 保留：/8、/0 这类会把"扫同网段"变成永远做不完的动作。
                        if !value.is_loopback()
                            && !value.is_link_local()
                            && prefix <= 30
                            && !networks.contains(&(value, prefix))
                        {
                            networks.push((value, prefix));
                        }
                    }
                }
                unicast = address.Next;
            }
        }
        adapter = item.Next;
    }
    if networks.is_empty() && !tun_active {
        if let Some(address) = primary_lan_ipv4() {
            networks.push((address, 24));
        }
    }
    (networks, tun_active)
}

#[cfg(windows)]
/// 本机真实网卡的「地址 + 前缀」列表。**[is_lan_ipv4] 的事实来源**，也是
/// 投屏/TVBox 发现流程挑网卡的那张表。公开是为了让集成测试能按本机推导
/// 局域网正例，而不是写死一段 RFC1918。
pub fn lan_ipv4_networks() -> Vec<(Ipv4Addr, u8)> {
    lan_ipv4_state().0
}

#[cfg(windows)]
pub fn tun_mode_active() -> bool {
    lan_ipv4_state().1
}

#[cfg(not(windows))]
/// 见 windows 版本：同样必须公开，理由同上（不为测试单独造一个私有副本）。
pub fn lan_ipv4_networks() -> Vec<(Ipv4Addr, u8)> {
    primary_lan_ipv4()
        .map(|address| vec![(address, 24)])
        .unwrap_or_default()
}

#[cfg(not(windows))]
pub fn tun_mode_active() -> bool {
    false
}

#[cfg(windows)]
pub(super) fn set_multicast_interface(
    socket: &UdpSocket,
    interface: Ipv4Addr,
) -> Result<(), String> {
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{
        setsockopt, IPPROTO_IP, IP_MULTICAST_IF, SOCKET_ERROR,
    };

    let address = interface.octets();
    // SAFETY: `socket` owns a live WinSock UDP `SOCKET` for the duration of `setsockopt`,
    // and `address` is a 4-byte IPv4 `in_addr` buffer matching `IP_MULTICAST_IF`.
    let status = unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            IPPROTO_IP,
            IP_MULTICAST_IF,
            address.as_ptr(),
            address.len() as i32,
        )
    };
    if status == SOCKET_ERROR {
        Err(std::io::Error::last_os_error().to_string())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
pub(super) fn set_multicast_interface(
    _socket: &UdpSocket,
    _interface: Ipv4Addr,
) -> Result<(), String> {
    Ok(())
}

/// 算出"该在哪些本机地址上发发现请求"。
///
/// 抽成纯函数（不读网卡）是为了能对"物理地址有/无"两种组合做单元测试——
/// 这块逻辑以前一行测试都没有，而它恰好是"有没有 TUN 网卡都能不能找到设备"的分岔点。
///
/// 规则：
/// - 有物理网卡地址就逐个绑，每个地址一个 socket（`IP_MULTICAST_IF` 指到该网卡），
///   这样 Wi-Fi + 有线双网卡的机器两条路都能找到设备；
/// - 一个都没有时**必须**退回 `0.0.0.0`，让操作系统自己挑出口。
///
/// 以前这里是 `addresses.is_empty() && !tun_mode_active()`：TUN 一开就把兜底也关掉。
/// 而"TUN 开着、物理地址又枚举不到"（局域网在 100.64/10 这类非 RFC1918 段、只有
/// vEthernet/Hyper-V 虚拟交换机带地址、`GetAdaptersAddresses` 探测失败……）恰恰是
/// 最需要兜底的场景，结果是一条 M-SEARCH / mDNS 查询都发不出去，电视和盒子必然
/// 找不到，而界面只会告诉用户"没有发现设备"。所以这里不再看 TUN 状态。
pub(super) fn effective_discovery_interfaces(networks: &[(Ipv4Addr, u8)]) -> Vec<Ipv4Addr> {
    let mut addresses = networks
        .iter()
        .map(|(address, _)| *address)
        .collect::<Vec<_>>();
    addresses.sort_unstable();
    addresses.dedup();
    if addresses.is_empty() {
        addresses.push(Ipv4Addr::UNSPECIFIED);
    }
    addresses
}

pub(super) fn discovery_interface_addresses() -> Vec<Ipv4Addr> {
    #[cfg(windows)]
    {
        let (networks, _tun_active) = lan_ipv4_state();
        effective_discovery_interfaces(&networks)
    }
    #[cfg(not(windows))]
    {
        effective_discovery_interfaces(&lan_ipv4_networks())
    }
}

/// 供 TCP 扫描用的本机「地址 + 前缀」列表。与 [discovery_interface_addresses]
/// 分开：扫描必须知道前缀才能推出同网段的候选主机。
///
/// 同样不允许空：物理网卡枚举不到时退回路由探测拿到的本机地址并假定 /24。
/// 以前 `discover_tvboxes` 在这里 `networks.is_empty()` 就 `return Vec::new()`，
/// 一台连接都不发——和上面那条是同一个病根。
pub(super) fn effective_scan_networks(
    networks: &[(Ipv4Addr, u8)],
    routed: Option<Ipv4Addr>,
) -> Vec<(Ipv4Addr, u8)> {
    if !networks.is_empty() {
        return networks.to_vec();
    }
    routed
        .map(|address| vec![(address, 24)])
        .unwrap_or_default()
}

pub(super) fn discovery_scan_networks() -> Vec<(Ipv4Addr, u8)> {
    // 兜底用的路由探测地址在"当前有 TUN"时不要用：探测器只看数字，TUN 的
    // 198.18.0.1 现在是合法返回值（见 primary_lan_ipv4），拿它当 /24 去扫，
    // 扫的会是隧道网段而不是局域网。和 lan_ipv4_state() 内部那条兜底保持同一条
    // 判断：有隧道就不猜。
    let routed = if tun_mode_active() {
        None
    } else {
        primary_lan_ipv4()
    };
    effective_scan_networks(&lan_ipv4_networks(), routed)
}
