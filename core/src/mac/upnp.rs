//! The router's port forward for the GeoPort line's listen port, through UPnP (an Internet
//! Gateway Device's WANIPConnection or WANPPPConnection service)
//!
//! One forward for the process: `want()` names the port, a thread finds the router, asks it to
//! forward the port to this computer, renews the lease and takes the forward away again when
//! the port changes. A Snow that quits leaves the forward to expire with its lease.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How the router's forward stands
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum RouterStatus {
    /// No port to forward
    #[default]
    Off,
    /// Looking for the router
    Searching,
    /// Forwarded; the router's public address, if it told
    Forwarded(Option<String>),
    /// Not forwarded, and why
    Failed(String),
}

/// The lease asked for, and how often it is renewed
const LEASE: u32 = 3600;
const RENEW: Duration = Duration::from_secs(20 * 60);
const TIMEOUT: Duration = Duration::from_secs(3);
const DESCRIPTION: &str = "Snow GeoPort line";

struct Forward {
    port: u16,
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<RouterStatus>>,
}

static CURRENT: Mutex<Option<Forward>> = Mutex::new(None);

/// The port to forward, or none: a new port replaces the old forward
pub fn want(port: Option<u16>) {
    if cfg!(test) {
        return;
    }
    let mut cur = CURRENT.lock().unwrap();
    if cur.as_ref().map(|f| f.port) == port {
        return;
    }
    if let Some(old) = cur.take() {
        old.stop.store(true, Ordering::Relaxed);
    }
    let Some(port) = port else {
        return;
    };
    let stop = Arc::new(AtomicBool::new(false));
    let status = Arc::new(Mutex::new(RouterStatus::Searching));
    let (s, st) = (stop.clone(), status.clone());
    if std::thread::Builder::new()
        .name("GeoPort port forward".into())
        .spawn(move || run(port, &s, &st))
        .is_ok()
    {
        *cur = Some(Forward { port, stop, status });
    }
}

/// How the forward stands
pub fn status() -> RouterStatus {
    CURRENT
        .lock()
        .unwrap()
        .as_ref()
        .map_or(RouterStatus::Off, |f| f.status.lock().unwrap().clone())
}

fn run(port: u16, stop: &AtomicBool, status: &Mutex<RouterStatus>) {
    let set = |s: RouterStatus| *status.lock().unwrap() = s;
    let gw = match Gateway::find() {
        Ok(gw) => gw,
        Err(e) => {
            log::info!("GeoPort line: no port forward: {}", e);
            set(RouterStatus::Failed(e));
            return;
        }
    };
    if let Err(e) = gw.add(port) {
        log::info!(
            "GeoPort line: the router didn't forward UDP port {}: {}",
            port,
            e
        );
        set(RouterStatus::Failed(e));
        return;
    }
    let public = gw.external_address().ok();
    log::info!(
        "GeoPort line: the router forwards UDP port {} here, public address {}",
        port,
        public.as_deref().unwrap_or("unknown")
    );
    set(RouterStatus::Forwarded(public));
    let mut renewed = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(250));
        if renewed.elapsed() >= RENEW {
            renewed = Instant::now();
            if let Err(e) = gw.add(port) {
                log::warn!("GeoPort line: the router's forward wasn't renewed: {}", e);
            }
        }
    }
    match gw.delete(port) {
        Ok(()) => log::info!(
            "GeoPort line: the router's forward of UDP port {} is gone",
            port
        ),
        Err(e) => log::info!("GeoPort line: the forward stays till its lease ends: {}", e),
    }
}

/// A router's port-forwarding service
struct Gateway {
    /// Host and port of its web server
    host: SocketAddr,
    control_path: String,
    service: String,
    /// This computer's address towards it
    local: IpAddr,
}

impl Gateway {
    fn find() -> Result<Self, String> {
        let location = discover()?;
        let (host, path) = parse_url(&location).ok_or("the router's address is unclear")?;
        let desc = http(host, "GET", &path, &[], "")?;
        let (service, control) =
            pick_service(&desc).ok_or("the router offers no port forwarding")?;
        let control_path = if control.starts_with("http://") {
            parse_url(&control).map(|(_, p)| p).unwrap_or(control)
        } else if control.starts_with('/') {
            control
        } else {
            format!("/{control}")
        };
        // The address the router sees this computer by
        let local = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
            .and_then(|s| {
                s.connect(host)?;
                s.local_addr()
            })
            .map(|a| a.ip())
            .map_err(|e| e.to_string())?;
        Ok(Self {
            host,
            control_path,
            service,
            local,
        })
    }

    fn soap(&self, action: &str, args: &[(&str, String)]) -> Result<String, String> {
        let mut body = format!(
            "<?xml version=\"1.0\"?><s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" \
             s:encodingStyle=\"http://schemas.xmlsoap.org/soap/encoding/\"><s:Body><u:{action} \
             xmlns:u=\"{}\">",
            self.service
        );
        for (k, v) in args {
            body.push_str(&format!("<{k}>{v}</{k}>"));
        }
        body.push_str(&format!("</u:{action}></s:Body></s:Envelope>"));
        let soap_action = format!("\"{}#{action}\"", self.service);
        http(
            self.host,
            "POST",
            &self.control_path,
            &[
                ("Content-Type", "text/xml; charset=\"utf-8\""),
                ("SOAPAction", &soap_action),
            ],
            &body,
        )
    }

    fn add(&self, port: u16) -> Result<(), String> {
        let args = |lease: u32| {
            vec![
                ("NewRemoteHost", String::new()),
                ("NewExternalPort", port.to_string()),
                ("NewProtocol", "UDP".to_string()),
                ("NewInternalPort", port.to_string()),
                ("NewInternalClient", self.local.to_string()),
                ("NewEnabled", "1".to_string()),
                ("NewPortMappingDescription", DESCRIPTION.to_string()),
                ("NewLeaseDuration", lease.to_string()),
            ]
        };
        match self.soap("AddPortMapping", &args(LEASE)) {
            // 725: only leases without an end
            Err(e) if e.contains("725") => self.soap("AddPortMapping", &args(0)).map(|_| ()),
            Err(e) if e.contains("718") => Err(format!(
                "the router already forwards UDP port {port} to another computer"
            )),
            r => r.map(|_| ()),
        }
    }

    fn delete(&self, port: u16) -> Result<(), String> {
        self.soap(
            "DeletePortMapping",
            &[
                ("NewRemoteHost", String::new()),
                ("NewExternalPort", port.to_string()),
                ("NewProtocol", "UDP".to_string()),
            ],
        )
        .map(|_| ())
    }

    fn external_address(&self) -> Result<String, String> {
        let r = self.soap("GetExternalIPAddress", &[])?;
        tag(&r, "NewExternalIPAddress")
            .filter(|a| !a.is_empty())
            .ok_or_else(|| "no address".to_string())
    }
}

/// Finds a router by SSDP: the location of its description
fn discover() -> Result<String, String> {
    let sock = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(Duration::from_millis(300)))
        .map_err(|e| e.to_string())?;
    let to: SocketAddr = (Ipv4Addr::new(239, 255, 255, 250), 1900).into();
    let search = |st: &str| {
        format!(
            "M-SEARCH * HTTP/1.1\r\nHOST: 239.255.255.250:1900\r\nMAN: \"ssdp:discover\"\r\nMX: \
             2\r\nST: {st}\r\n\r\n"
        )
    };
    let until = Instant::now() + TIMEOUT;
    let mut buf = [0u8; 2048];
    let mut sent = None;
    while Instant::now() < until {
        // Asked again now and then: a datagram can get lost
        if sent.is_none_or(|t: Instant| t.elapsed() > Duration::from_secs(1)) {
            for st in [
                "urn:schemas-upnp-org:device:InternetGatewayDevice:1",
                "urn:schemas-upnp-org:device:InternetGatewayDevice:2",
            ] {
                let _ = sock.send_to(search(st).as_bytes(), to);
            }
            sent = Some(Instant::now());
        }
        let Ok((n, _)) = sock.recv_from(&mut buf) else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf[..n]);
        if let Some(loc) = text.lines().find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("location")
                .then(|| v.trim().to_string())
        }) {
            return Ok(loc);
        }
    }
    Err("no router answered (is UPnP on in the router?)".into())
}

/// The web server and the path of an http:// URL
fn parse_url(url: &str) -> Option<(SocketAddr, String)> {
    let rest = url.strip_prefix("http://")?;
    let (hostport, path) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].to_string()),
        None => (rest, "/".to_string()),
    };
    let addr = if hostport.contains(':') {
        hostport.to_socket_addrs().ok()?.next()?
    } else {
        (hostport, 80).to_socket_addrs().ok()?.next()?
    };
    Some((addr, path))
}

/// The forwarding service of a router's description, and its control URL
fn pick_service(desc: &str) -> Option<(String, String)> {
    let services: Vec<(String, String)> = desc
        .split("<service>")
        .skip(1)
        .filter_map(|s| Some((tag(s, "serviceType")?, tag(s, "controlURL")?)))
        .collect();
    [
        "urn:schemas-upnp-org:service:WANIPConnection:2",
        "urn:schemas-upnp-org:service:WANIPConnection:1",
        "urn:schemas-upnp-org:service:WANPPPConnection:1",
    ]
    .iter()
    .find_map(|want| services.iter().find(|(t, _)| t == want).cloned())
}

/// The text of the first element named `name`, with any namespace prefix
fn tag(xml: &str, name: &str) -> Option<String> {
    let open = xml.find(&format!("{name}>")).filter(|&i| {
        // `<name>` or `<prefix:name>`, not a closing tag
        let before = &xml[..i];
        before.ends_with('<')
            || before
                .rsplit('<')
                .next()
                .is_some_and(|p| !p.starts_with('/'))
    })?;
    let start = open + name.len() + 1;
    let end = xml[start..].find("</")? + start;
    Some(xml[start..end].trim().to_string())
}

/// A request to the router's web server: the body of a 200 answer, or the error
fn http(
    host: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &str,
) -> Result<String, String> {
    let mut s = TcpStream::connect_timeout(&host, TIMEOUT).map_err(|e| e.to_string())?;
    s.set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    s.set_write_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;
    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    req.push_str(body);
    s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    let mut raw = Vec::new();
    // Ends at the router's close, or with a timeout once the answer is in
    let _ = s.read_to_end(&mut raw);
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, rest) = text
        .split_once("\r\n\r\n")
        .ok_or("no answer from the router")?;
    let chunked = head
        .lines()
        .any(|l| l.to_ascii_lowercase().starts_with("transfer-encoding:") && l.contains("chunked"));
    let body = if chunked {
        dechunk(rest)
    } else {
        rest.to_string()
    };
    let code = head.split_whitespace().nth(1).unwrap_or("");
    if code == "200" {
        Ok(body)
    } else {
        let detail = tag(&body, "errorCode")
            .map(|c| {
                format!(
                    "error {c}: {}",
                    tag(&body, "errorDescription").unwrap_or_default()
                )
            })
            .unwrap_or_else(|| format!("HTTP {code}"));
        Err(detail)
    }
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let Ok(n) = usize::from_str_radix(size.trim(), 16) else {
            break;
        };
        if n == 0 || rest.len() < n {
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].trim_start_matches("\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_the_ip_connection_service() {
        let desc = "<root><device><serviceList>\
            <service><serviceType>urn:schemas-upnp-org:service:Layer3Forwarding:1</serviceType>\
            <controlURL>/ctl/L3F</controlURL></service>\
            <service><serviceType>urn:schemas-upnp-org:service:WANIPConnection:1</serviceType>\
            <controlURL>/ctl/IPConn</controlURL></service></serviceList></device></root>";
        assert_eq!(
            pick_service(desc),
            Some((
                "urn:schemas-upnp-org:service:WANIPConnection:1".to_string(),
                "/ctl/IPConn".to_string()
            ))
        );
    }

    #[test]
    fn reads_elements_with_a_prefix() {
        let r = "<s:Envelope><s:Body><u:GetExternalIPAddressResponse>\
            <NewExternalIPAddress>203.0.113.9</NewExternalIPAddress>\
            </u:GetExternalIPAddressResponse></s:Body></s:Envelope>";
        assert_eq!(
            tag(r, "NewExternalIPAddress").as_deref(),
            Some("203.0.113.9")
        );
        let e = "<s:Fault><detail><UPnPError><errorCode>718</errorCode>\
            <errorDescription>ConflictInMappingEntry</errorDescription></UPnPError></detail>";
        assert_eq!(tag(e, "errorCode").as_deref(), Some("718"));
    }

    #[test]
    fn urls_and_chunks() {
        let (a, p) = parse_url("http://192.0.2.1:5000/rootDesc.xml").unwrap();
        assert_eq!(
            (a.to_string().as_str(), p.as_str()),
            ("192.0.2.1:5000", "/rootDesc.xml")
        );
        assert_eq!(
            dechunk("5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"),
            "hello world"
        );
    }
}
