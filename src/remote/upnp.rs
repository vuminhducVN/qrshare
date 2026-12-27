use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct UpnpMapping {
    pub external_ip: Ipv4Addr,
    pub external_port: u16,
    pub is_public: bool,
    pub gateway_name: String,
}

pub fn is_private_or_cgnat(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_unspecified()
        || (o[0] == 100 && (o[1] & 0xC0) == 64)
}

/// Attempts fast (~200-800ms) automatic UPnP IGD port mapping on the local router.
pub fn try_upnp_map_udp(local_port: u16, local_ip: Ipv4Addr) -> Option<UpnpMapping> {
    let location = discover_igd_location()?;
    let xml = fetch_text(&location)?;
    let (service_type, control_path, friendly_name) = parse_igd_control_url(&xml)?;
    let control_url = resolve_url(&location, &control_path)?;

    let mapped = soap_add_port_mapping(&control_url, &service_type, local_port, local_ip, 3600)
        || soap_add_port_mapping(&control_url, &service_type, local_port, local_ip, 0);
    if !mapped {
        return None;
    }

    let ext_ip = soap_get_external_ip(&control_url, &service_type)?;
    Some(UpnpMapping {
        external_ip: ext_ip,
        external_port: local_port,
        is_public: !is_private_or_cgnat(ext_ip),
        gateway_name: friendly_name,
    })
}

/// Asks the router for a port and STUN for our public address at the same time.
pub fn look_outside(socket: &UdpSocket, lan_ip: Option<Ipv4Addr>) -> (Option<UpnpMapping>, Option<super::stun::StunNatProbe>) {
    let port = socket.local_addr().map(|a| a.port()).unwrap_or(0);
    std::thread::scope(|s| {
        let upnp = s.spawn(move || lan_ip.and_then(|ip| try_upnp_map_udp(port, ip)));
        let nat = super::stun::probe_public_nat(socket).ok();
        (upnp.join().ok().flatten(), nat)
    })
}

fn discover_igd_location() -> Option<String> {
    let sock = UdpSocket::bind("0.0.0.0:0").ok()?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(450)));
    let mcast = SocketAddr::from(([239, 255, 255, 250], 1900));

    let targets = [
        "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
        "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ];
    for st in &targets {
        let req = format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: 1\r\nST: {}\r\n\r\n",
            st
        );
        let _ = sock.send_to(req.as_bytes(), mcast);
    }

    let mut buf = [0u8; 4096];
    for _ in 0..6 {
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            break;
        };
        let Ok(resp) = std::str::from_utf8(&buf[..n]) else {
            continue;
        };
        for line in resp.lines() {
            let trimmed = line.trim();
            if trimmed.len() > 9 && trimmed[..9].eq_ignore_ascii_case("location:") {
                let loc = trimmed[9..].trim();
                if loc.starts_with("http://") {
                    return Some(loc.to_string());
                }
            }
        }
    }
    None
}

fn fetch_text(url: &str) -> Option<String> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(1200))
        .build();
    agent.get(url).call().ok()?.into_string().ok()
}

fn parse_igd_control_url(xml: &str) -> Option<(String, String, String)> {
    let friendly_name = extract_tag_value(xml, "friendlyName")
        .or_else(|| extract_tag_value(xml, "modelName"))
        .unwrap_or_else(|| "Router UPnP".to_string());

    let preferred = [
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ];

    let mut search_pos = 0;
    while let Some(rel_start) = xml[search_pos..].find("<service>") {
        let start = search_pos + rel_start;
        let Some(rel_end) = xml[start..].find("</service>") else {
            break;
        };
        let block = &xml[start..start + rel_end];
        search_pos = start + rel_end + 10;

        if let Some(st) = extract_tag_value(block, "serviceType") {
            let st_trim = st.trim();
            if preferred.iter().any(|&p| p.eq_ignore_ascii_case(st_trim)) {
                if let Some(ctrl) = extract_tag_value(block, "controlURL") {
                    let ctrl_trim = ctrl.trim();
                    if !ctrl_trim.is_empty() {
                        return Some((
                            st_trim.to_string(),
                            ctrl_trim.to_string(),
                            friendly_name,
                        ));
                    }
                }
            }
        }
    }
    None
}

fn extract_tag_value(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{}>", tag);
    let close = format!("</{}>", tag);
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(xml[start..end].trim().to_string())
}

fn resolve_url(base_location: &str, control_path: &str) -> Option<String> {
    if control_path.starts_with("http://") || control_path.starts_with("https://") {
        return Some(control_path.to_string());
    }
    let after_scheme = base_location.strip_prefix("http://")?;
    let host_port = after_scheme.split('/').next()?;
    if control_path.starts_with('/') {
        Some(format!("http://{}{}", host_port, control_path))
    } else {
        Some(format!("http://{}/{}", host_port, control_path))
    }
}

fn soap_add_port_mapping(
    control_url: &str,
    service_type: &str,
    port: u16,
    local_ip: Ipv4Addr,
    lease_sec: u32,
) -> bool {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:AddPortMapping xmlns:u=\"{st}\">\
         <NewRemoteHost></NewRemoteHost>\
         <NewExternalPort>{port}</NewExternalPort>\
         <NewProtocol>UDP</NewProtocol>\
         <NewInternalPort>{port}</NewInternalPort>\
         <NewInternalClient>{ip}</NewInternalClient>\
         <NewEnabled>1</NewEnabled>\
         <NewPortMappingDescription>QR Share Remote P2P</NewPortMappingDescription>\
         <NewLeaseDuration>{lease}</NewLeaseDuration>\
         </u:AddPortMapping>\
         </s:Body></s:Envelope>",
        st = service_type,
        port = port,
        ip = local_ip,
        lease = lease_sec
    );

    let soap_action = format!("\"{}#AddPortMapping\"", service_type);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(1200))
        .build();
    match agent
        .post(control_url)
        .set("Content-Type", "text/xml; charset=\"utf-8\"")
        .set("SOAPACTION", &soap_action)
        .send_string(&body)
    {
        Ok(resp) => resp.status() >= 200 && resp.status() < 300,
        Err(_) => false,
    }
}

fn soap_get_external_ip(control_url: &str, service_type: &str) -> Option<Ipv4Addr> {
    let body = format!(
        "<?xml version=\"1.0\"?>\
         <s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\">\
         <s:Body>\
         <u:GetExternalIPAddress xmlns:u=\"{st}\"></u:GetExternalIPAddress>\
         </s:Body></s:Envelope>",
        st = service_type
    );
    let soap_action = format!("\"{}#GetExternalIPAddress\"", service_type);
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(1200))
        .build();
    let resp = agent
        .post(control_url)
        .set("Content-Type", "text/xml; charset=\"utf-8\"")
        .set("SOAPACTION", &soap_action)
        .send_string(&body)
        .ok()?;
    let text = resp.into_string().ok()?;
    let ip_str = extract_tag_value(&text, "NewExternalIPAddress")?;
    ip_str.parse::<Ipv4Addr>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upnp_xml_parse_and_resolve_works() {
        let sample = r#"
        <root><device><friendlyName>TL-WR840N</friendlyName>
          <serviceList>
            <service>
              <serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>
              <controlURL>/upnp/control/WANIPConn1</controlURL>
            </service>
          </serviceList>
        </device></root>"#;
        let (st, ctrl, name) = parse_igd_control_url(sample).expect("parse IGD");
        assert_eq!(st, "urn:schemas-upnp-org:service:WANIPConnection:1");
        assert_eq!(ctrl, "/upnp/control/WANIPConn1");
        assert_eq!(name, "TL-WR840N");
        assert_eq!(
            resolve_url("http://192.168.0.1:1900/gatedesc.xml", &ctrl).unwrap(),
            "http://192.168.0.1:1900/upnp/control/WANIPConn1"
        );
        assert!(is_private_or_cgnat(Ipv4Addr::new(192, 168, 1, 73)));
        assert!(is_private_or_cgnat(Ipv4Addr::new(100, 64, 12, 1)));
        assert!(!is_private_or_cgnat(Ipv4Addr::new(1, 55, 50, 59)));
    }
}
