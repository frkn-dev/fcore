use base64::Engine;
use serde::{Deserialize, Serialize};
use std::{fs::File, io::Read};
use url::Url;

use crate::error::{Error, Result};
use crate::memory::connection::conn::Conn as Connection;
use crate::memory::connection::operation::base::Operations;
use crate::memory::tag::ProtoTag as Tag;
use crate::utils::get_uuid_last_octet_simple;

use crate::config::amnezia_wg::AmneziaWgSettings;
use crate::config::h2::H2Settings;
use crate::config::wireguard::WireguardSettings;

/// Resolvers handed to a tunnel config when its inbound declares none.
///
/// The pair matches what the client app falls back to for a card without its
/// own DNS, so a router config and the phone config behave the same.
pub const DEFAULT_TUNNEL_DNS: &str = "1.1.1.1,1.0.0.1";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    Xhttp,
    Grpc,
    Tcp,
    Ws,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct StreamSettings {
    pub network: Network,
    #[serde(rename = "tcpSettings")]
    pub tcp_settings: Option<TcpSettings>,
    #[serde(rename = "realitySettings")]
    pub reality_settings: Option<RealitySettings>,
    #[serde(rename = "grpcSettings")]
    pub grpc_settings: Option<GrpcSettings>,
    #[serde(rename = "xhttpSettings")]
    pub xhttp_settings: Option<XhttpSettings>,
    #[serde(rename = "tlsSettings")]
    pub tls_settings: Option<TlsSettings>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct GrpcSettings {
    #[serde(rename = "serviceName")]
    pub service_name: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct RealitySettings {
    #[serde(rename = "serverNames")]
    pub server_names: Vec<String>,
    #[serde(rename = "privateKey")]
    pub private_key: String,
    #[serde(rename = "publicKey")]
    pub public_key: String,
    #[serde(rename = "shortIds")]
    pub short_ids: Vec<String>,
    pub target: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct XhttpSettings {
    pub path: String,
    pub mode: Option<String>,
    pub extra: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TlsSettings {
    #[serde(rename = "serverName")]
    pub server_name: Option<String>,
    /// ALPN the TLS leg offers (`["h2"]` behind an HTTPS CDN). Optional: an
    /// inbound registered before this field existed announces nothing, and an
    /// empty list means the client keeps its own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alpn: Option<Vec<String>>,
    pub certificates: Vec<Certificate>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Certificate {
    #[serde(rename = "certificateFile")]
    pub certificate_file: String,
    #[serde(rename = "keyFile")]
    pub key_file: String,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TcpSettings {
    pub header: Option<TcpHeader>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TcpHeader {
    pub r#type: String,
    pub request: Option<TcpRequest>,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct TcpRequest {
    pub method: String,
    pub path: Vec<String>,
    pub headers: Option<std::collections::HashMap<String, Vec<String>>>,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct Inbound {
    pub tag: Tag,
    pub port: u16,
    #[serde(rename = "streamSettings")]
    pub stream_settings: Option<StreamSettings>,
    pub wg: Option<WireguardSettings>,
    pub awg: Option<AmneziaWgSettings>,
    pub h2: Option<H2Settings>,
    pub mtproto_secret: Option<String>,
}

impl Inbound {
    pub fn as_inbound_response(&self) -> InboundResponse {
        InboundResponse {
            port: self.port,
            stream_settings: self.stream_settings.clone(),
            tag: self.tag,
            wg: self.wg.clone(),
            awg: self.awg.clone(),
            h2: self.h2.clone(),
            mtproto_secret: self.mtproto_secret.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct InboundResponse {
    pub tag: Tag,
    pub port: u16,
    pub stream_settings: Option<StreamSettings>,
    pub wg: Option<WireguardSettings>,
    pub awg: Option<AmneziaWgSettings>,
    pub h2: Option<H2Settings>,
    pub mtproto_secret: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Api {
    pub listen: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Settings {
    pub inbounds: Vec<Inbound>,
    pub api: Api,
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        Ok(())
    }

    pub fn from_file(file_path: &str) -> Result<Settings> {
        let mut file = File::open(file_path)?;
        let mut contents = String::new();

        file.read_to_string(&mut contents)?;

        let settings: Settings = serde_json::from_str(&contents)?;

        Ok(settings)
    }
}

pub trait InboundConnLink {
    fn create_link(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn vless_xtls(
        &self,
        conn_id: &uuid::Uuid,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn vless_grpc(
        &self,
        conn_id: &uuid::Uuid,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn vless_xhttp(
        &self,
        conn_id: &uuid::Uuid,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn vless_xhttp_cdn(
        &self,
        conn_id: &uuid::Uuid,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn h2(&self, hostname: &str, label: &str, conn: &Connection) -> Result<String>;
    fn vmess(
        &self,
        conn_id: &uuid::Uuid,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn mtproto(&self, hostname: &str, host: &str, label: &str) -> Result<String>;
    fn wireguard(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
    fn amneziawg(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String>;
}

impl InboundConnLink for Inbound {
    fn create_link(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        match self.tag {
            Tag::VlessTcpReality => self.vless_xtls(conn_id, hostname, host, label),
            Tag::VlessGrpcReality => self.vless_grpc(conn_id, hostname, host, label),
            Tag::VlessXhttpReality => self.vless_xhttp(conn_id, hostname, host, label),
            Tag::VlessXhttpCdn => self.vless_xhttp_cdn(conn_id, hostname, host, label),
            Tag::Hysteria2 => self.h2(hostname, label, conn),
            Tag::Wireguard => self.wireguard(conn_id, conn, hostname, host, label),
            Tag::AmneziaWg => self.amneziawg(conn_id, conn, hostname, host, label),
            Tag::AmneziaWgMobile => self.amneziawg(conn_id, conn, hostname, host, label),
            Tag::Mtproto => self.mtproto(hostname, host, label),
            Tag::Vmess => self.vmess(conn_id, hostname, host, label),
            _ => Err(Error::Custom("Unsupported protocol tag".into())),
        }
    }

    fn amneziawg(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        tracing::debug!("Trying to print AWG conn");

        if let Some(awg_conn) = conn.get_amneziawg() {
            let private_key = awg_conn.keys.privkey.clone();
            let client_ip = awg_conn.address.clone();

            if let Some(awg) = &self.awg {
                let server_pubkey = awg.interface.private_key.pubkey()?;
                let port = awg.interface.listen_port;

                let dns = awg
                    .interface
                    .dns
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                // A tunnel with no `DNS =` leaves the client on its own
                // resolvers, and those are unreachable from the far side: the
                // router connects, pings by IP, and resolves nothing ("nothing
                // loads"). Every other transport ships resolvers, so default to
                // the same pair the client app uses when a card carries none.
                let dns = if dns.is_empty() {
                    DEFAULT_TUNNEL_DNS.to_string()
                } else {
                    dns
                };

                let mut config = format!(
                    r#"[Interface]
PrivateKey = {private_key}
Address = {client_ip}
"#,
                );

                if let Some(mtu) = awg.interface.mtu {
                    config.push_str(&format!("MTU = {}\n", mtu));
                }

                config.push_str(&format!("DNS = {}\n", dns));

                if let Some(obf) = &awg.obfuscation {
                    config.push_str(&format!(
                        r#"
Jc = {}
Jmin = {}
Jmax = {}
S1 = {}
S2 = {}
S3 = {}
S4 = {}
H1 = {}
H2 = {}
H3 = {}
H4 = {}
I1 = {}
I2 = {}
I3 = {}
I4 = {}
I5 = {}
"#,
                        obf.jc,
                        obf.jmin,
                        obf.jmax,
                        obf.s1,
                        obf.s2,
                        obf.s3,
                        obf.s4,
                        obf.h1,
                        obf.h2,
                        obf.h3,
                        obf.h4,
                        obf.i1,
                        obf.i2,
                        obf.i3,
                        obf.i4,
                        obf.i5,
                    ));

                    // AWG 3.1 flags are emitted only when enabled: clients
                    // older than 3.1 reject unknown config keys, and "off"
                    // is the default anyway.
                    if obf.random_trailers == Some(true) {
                        config.push_str("RandomTrailers = on\n");
                    }
                    if obf.disable_cookies == Some(true) {
                        config.push_str("DisableCookies = on\n");
                    }

                    // AWG 3.0 params: emitted only when set on the node.
                    // HeaderProtectionKey is validated at parse time
                    // (requires S1..S4 >= 12); timings/padding are ranges
                    // like "110-130" and pass through verbatim.
                    if let Some(v) = &obf.header_protection_key {
                        config.push_str(&format!("HeaderProtectionKey = {}\n", v));
                    }
                    if let Some(v) = &obf.content_padding_addition {
                        config.push_str(&format!("ContentPaddingAddition = {}\n", v));
                    }
                    if let Some(v) = &obf.rekey_after_time {
                        config.push_str(&format!("RekeyAfterTime = {}\n", v));
                    }
                    if let Some(v) = &obf.rekey_timeout {
                        config.push_str(&format!("RekeyTimeout = {}\n", v));
                    }
                    if let Some(v) = &obf.reject_after_time {
                        config.push_str(&format!("RejectAfterTime = {}\n", v));
                    }
                    if let Some(v) = &obf.keepalive_timeout {
                        config.push_str(&format!("KeepaliveTimeout = {}\n", v));
                    }
                    if let Some(v) = &obf.max_handshake_attempts {
                        config.push_str(&format!("MaxHandshakeAttempts = {}\n", v));
                    }
                }

                let keepalive = awg.keepalive.unwrap_or(25);
                config.push_str(&format!(
                    r#"
[Peer]
PublicKey = {server_pubkey}
Endpoint = {host}:{port}
AllowedIPs = 0.0.0.0/0, ::/0
PersistentKeepalive = {keepalive}
"#
                ));

                config.push_str(&format!("\n# {} — conn_id: {}\n", label, conn_id));

                Ok(config)
            } else {
                Err(Error::Custom("AWG Inbound is not configured".into()))
            }
        } else {
            Err(Error::Custom("AWG Conn is not configured".into()))
        }
    }

    fn wireguard(
        &self,
        conn_id: &uuid::Uuid,
        conn: &Connection,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        tracing::debug!("Trying to print WG conn");
        if let Some(wg_conn) = conn.get_wireguard() {
            let private_key = wg_conn.keys.privkey.clone();
            let client_ip = wg_conn.address.clone();

            if let Some(wg) = &self.wg {
                let server_pubkey = wg.keys.pubkey()?;
                let port = wg.port;

                let dns = wg
                    .dns
                    .iter()
                    .map(|d| d.to_string())
                    .collect::<Vec<_>>()
                    .join(",");
                // Same reason as AWG above: an empty `DNS =` line leaves the
                // client resolving through a resolver the tunnel cannot reach.
                let dns = if dns.is_empty() {
                    DEFAULT_TUNNEL_DNS.to_string()
                } else {
                    dns
                };

                let keepalive = wg.keepalive.unwrap_or(25);

                let config = format!(
                    r#"
    [Interface]
    PrivateKey = {private_key}
    Address    = {client_ip}
    DNS        = {dns}

    [Peer]
    PublicKey           = {server_pubkey}
    Endpoint            = {host}:{port}
    AllowedIPs          = 0.0.0.0/0, ::/0
    PersistentKeepalive = {keepalive}

    # {label} — conn_id: {conn_id}
    "#
                );

                Ok(config)
            } else {
                Err(Error::Custom("WG Inbound is not configured".into()))
            }
        } else {
            Err(Error::Custom("WG Conn is not configured".into()))
        }
    }

    fn vmess(
        &self,
        conn_id: &uuid::Uuid,
        _hostname: &str,
        _host: &str,
        label: &str,
    ) -> Result<String> {
        let port = self.port;
        let stream_settings = self
            .stream_settings
            .clone()
            .ok_or(Error::Custom("VMESS: stream settings error".into()))?;
        let tcp_settings = stream_settings
            .tcp_settings
            .ok_or(Error::Custom("VMESS: stream tcp settings error".into()))?;
        let header = tcp_settings
            .header
            .ok_or(Error::Custom("VMESS: header tcp settings error".into()))?;
        let req = header
            .request
            .ok_or(Error::Custom("VMESS: header req settings error".into()))?;
        let headers = req
            .headers
            .ok_or(Error::Custom("VMESS: headers settings error".into()))?;

        let host = headers
            .get("Host")
            .ok_or(Error::Custom("VMESS: host settings error".into()))?
            .first()
            .ok_or(Error::Custom("VMESS: Host stream settings error".into()))?;
        let path = req
            .path
            .first()
            .ok_or(Error::Custom("VMESS: path settings error".into()))?;

        #[derive(Serialize)]
        struct VmessConnection {
            v: String,
            ps: String,
            add: String,
            port: String,
            id: String,
            aid: String,
            scy: String,
            net: String,
            r#type: String,
            host: String,
            path: String,
            tls: String,
        }

        let conn = VmessConnection {
            v: "2".into(),
            ps: format!("Vmess {}", label),
            add: host.to_string(),
            port: port.to_string(),
            id: conn_id.to_string(),
            aid: "0".into(),
            scy: "auto".into(),
            net: "tcp".into(),
            r#type: "http".into(),
            host: host.to_string(),
            path: path.to_string(),
            tls: "none".into(),
        };

        let json_str = serde_json::to_string(&conn)
            .ok()
            .ok_or(Error::Custom("VMESS serde json error".into()))?;
        let base64_str = base64::engine::general_purpose::STANDARD.encode(json_str);

        Ok(format!("vmess://{base64_str}#{label}"))
    }

    fn vless_xtls(
        &self,
        conn_id: &uuid::Uuid,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        let s = self
            .stream_settings
            .as_ref()
            .ok_or(Error::Custom("Missing stream settings".into()))?;
        let r = s
            .reality_settings
            .as_ref()
            .ok_or(Error::Custom("Missing reality settings".into()))?;

        let pbk = &r.public_key;
        let sid = r
            .short_ids
            .first()
            .ok_or(Error::Custom("Missing SID".into()))?;
        let sni = r
            .server_names
            .first()
            .ok_or(Error::Custom("Missing SNI".into()))?;

        let mut url = Url::parse(&format!("vless://{conn_id}@{host}:{}", self.port))?;
        url.query_pairs_mut()
            .append_pair("security", "reality")
            .append_pair("flow", "xtls-rprx-vision")
            .append_pair("type", "tcp")
            .append_pair("sni", sni)
            .append_pair("fp", "chrome")
            .append_pair("pbk", pbk)
            .append_pair("sid", sid);

        url.set_fragment(Some(&format!(
            "{} | {} XTLS",
            label,
            get_uuid_last_octet_simple(conn_id)
        )));
        Ok(url.to_string())
    }

    fn vless_grpc(
        &self,
        conn_id: &uuid::Uuid,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        let s = self
            .stream_settings
            .as_ref()
            .ok_or(Error::Custom("Missing stream settings".into()))?;
        let r = s
            .reality_settings
            .as_ref()
            .ok_or(Error::Custom("Missing reality settings".into()))?;
        let g = s
            .grpc_settings
            .as_ref()
            .ok_or(Error::Custom("Missing gRPC settings".into()))?;

        let mut url = Url::parse(&format!("vless://{conn_id}@{host}:{}", self.port))?;
        url.query_pairs_mut()
            .append_pair("security", "reality")
            .append_pair("type", "grpc")
            .append_pair("serviceName", &g.service_name)
            .append_pair("sni", r.server_names.first().unwrap_or(&"".to_string()))
            .append_pair("pbk", &r.public_key)
            .append_pair("sid", r.short_ids.first().unwrap_or(&"".to_string()));

        url.set_fragment(Some(&format!(
            "{} | {} GRPC",
            label,
            get_uuid_last_octet_simple(conn_id)
        )));
        Ok(url.to_string())
    }

    fn vless_xhttp(
        &self,
        conn_id: &uuid::Uuid,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        let s = self
            .stream_settings
            .as_ref()
            .ok_or(Error::Custom("Missing stream settings".into()))?;
        let r = s
            .reality_settings
            .as_ref()
            .ok_or(Error::Custom("Missing reality settings".into()))?;
        let x = s
            .xhttp_settings
            .as_ref()
            .ok_or(Error::Custom("Missing xHTTP settings".into()))?;

        let mut url = Url::parse(&format!("vless://{conn_id}@{host}:{}", self.port))?;
        url.query_pairs_mut()
            .append_pair("security", "reality")
            .append_pair("type", "xhttp")
            .append_pair("path", &x.path)
            .append_pair("pbk", &r.public_key);

        url.set_fragment(Some(&format!(
            "{} | {} XHTTP",
            label,
            get_uuid_last_octet_simple(conn_id)
        )));
        Ok(url.to_string())
    }

    fn vless_xhttp_cdn(
        &self,
        conn_id: &uuid::Uuid,
        _hostname: &str,
        host: &str,
        label: &str,
    ) -> Result<String> {
        let s = self
            .stream_settings
            .as_ref()
            .ok_or(Error::Custom("Missing stream settings".into()))?;
        let x = s
            .xhttp_settings
            .as_ref()
            .ok_or(Error::Custom("Missing xHTTP settings".into()))?;

        let cdn_host = s
            .tls_settings
            .as_ref()
            .and_then(|t| t.server_name.clone())
            .unwrap_or_else(|| host.to_string());

        let mut url = Url::parse(&format!("vless://{conn_id}@{cdn_host}:{}", self.port))?;
        let mut builder = url.query_pairs_mut();
        builder
            .append_pair("encryption", "none")
            .append_pair("security", "tls")
            .append_pair("type", "xhttp")
            .append_pair("host", &cdn_host)
            .append_pair("path", &x.path)
            .append_pair("sni", &cdn_host);

        if let Some(mode) = &x.mode {
            builder.append_pair("mode", mode);
        }

        drop(builder);

        if let Some(extra) = &x.extra {
            let extra_json = serde_json::to_string(extra)?;
            url.query_pairs_mut().append_pair("extra", &extra_json);
        }

        url.set_fragment(Some(&format!(
            "{} | {} XHTTP-CDN",
            label,
            get_uuid_last_octet_simple(conn_id)
        )));
        Ok(url.to_string())
    }

    fn h2(&self, _hostname: &str, label: &str, conn: &Connection) -> Result<String> {
        let h2 = self
            .h2
            .as_ref()
            .ok_or(Error::Custom("Hysteria2 settings missing".into()))?;

        if let Some(token) = conn.get_token() {
            let mut url = Url::parse(&format!("hysteria2://{token}@{}:{}", h2.host, self.port))?;
            {
                let mut q = url.query_pairs_mut();
                q.append_pair("insecure", &h2.insecure.to_string())
                    .append_pair("up-mbps", &h2.up_mbps.unwrap_or(0).to_string());
                // Third-party clients dial this URI: without the salamander PSK
                // they time out on the QUIC handshake instead of failing loudly.
                if let Some(obfs) = h2.obfs.as_ref().filter(|o| !o.r#type.is_empty()) {
                    q.append_pair("obfs", &obfs.r#type);
                    if !obfs.password.is_empty() {
                        q.append_pair("obfs-password", &obfs.password);
                    }
                }
            }

            url.set_fragment(Some(&format!(
                "{} | {} H2",
                label,
                get_uuid_last_octet_simple(&token)
            )));
            Ok(url.to_string())
        } else {
            Err(Error::Custom("H2 Token is required".into()))
        }
    }

    fn mtproto(&self, _hostname: &str, host: &str, label: &str) -> Result<String> {
        let port = self.port;

        let secret = self
            .mtproto_secret
            .as_ref()
            .ok_or(Error::Custom("Mtproto settings missing".into()))?;

        let mut url = Url::parse(&format!(
            "https://t.me/proxy?server={host}&port={port}&secret={secret}"
        ))?;

        url.set_fragment(Some(label));

        Ok(url.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::amnezia_wg::{AwgInterfaceConfig, AwgObfuscationParams};
    use crate::memory::connection::proto::Proto;
    use crate::memory::connection::wireguard::{Keys as WgKeys, Param as WgParam};
    use crate::memory::env::Env;

    fn awg_inbound(obfuscation: Option<AwgObfuscationParams>) -> Inbound {
        Inbound {
            tag: Tag::AmneziaWg,
            port: 51820,
            stream_settings: None,
            wg: None,
            awg: Some(AmneziaWgSettings {
                interface: AwgInterfaceConfig {
                    interface: "awg0".into(),
                    address: "10.0.0.1/24".parse().unwrap(),
                    listen_port: 51820,
                    mtu: None,
                    private_key: WgKeys::default(),
                    dns: vec![],
                },
                obfuscation,
                keepalive: None,
            }),
            h2: None,
            mtproto_secret: None,
        }
    }

    fn awg_obfuscation(
        random_trailers: Option<bool>,
        disable_cookies: Option<bool>,
    ) -> AwgObfuscationParams {
        AwgObfuscationParams {
            jc: 4,
            jmin: 56,
            jmax: 134,
            s1: 70,
            s2: 55,
            s3: 11,
            s4: 12,
            h1: "100000-200000".into(),
            h2: "300000-400000".into(),
            h3: "500000-600000".into(),
            h4: "700000-800000".into(),
            i1: "<r 128>".into(),
            i2: "0".into(),
            i3: "0".into(),
            i4: "0".into(),
            i5: "0".into(),
            random_trailers,
            disable_cookies,
            header_protection_key: None,
            content_padding_addition: None,
            rekey_after_time: None,
            rekey_timeout: None,
            reject_after_time: None,
            keepalive_timeout: None,
            max_handshake_attempts: None,
        }
    }

    fn awg_conn() -> Connection {
        Connection::new(
            &Env::Dev,
            None,
            Proto::AmneziaWg {
                param: WgParam::new("100.64.0.4/32".parse().unwrap()),
            },
            None,
        )
    }

    #[test]
    fn test_awg31_flags_rendered_when_enabled() {
        let inbound = awg_inbound(Some(awg_obfuscation(Some(true), Some(true))));
        let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let config = inbound
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();

        assert!(config.contains("RandomTrailers = on\n"), "config: {config}");
        assert!(config.contains("DisableCookies = on\n"), "config: {config}");
    }

    /// A tunnel config without `DNS =` makes the client resolve through a
    /// resolver it cannot reach — the router connects, pings by IP and loads
    /// nothing. The default must be present even when the inbound declares
    /// no resolvers, and an explicit list must win over it.
    #[test]
    fn test_awg_dns_defaults_when_inbound_has_none() {
        let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();

        let empty = awg_inbound(None);
        let config = empty
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();
        assert!(
            config.contains(&format!("DNS = {DEFAULT_TUNNEL_DNS}\n")),
            "config: {config}"
        );

        let mut explicit = awg_inbound(None);
        explicit.awg.as_mut().unwrap().interface.dns = vec![
            "9.9.9.9".parse().unwrap(),
            "149.112.112.112".parse().unwrap(),
        ];
        let config = explicit
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();
        assert!(
            config.contains("DNS = 9.9.9.9,149.112.112.112\n"),
            "config: {config}"
        );
        assert!(!config.contains(DEFAULT_TUNNEL_DNS), "config: {config}");
    }

    #[test]
    fn test_keepalive_rendered_from_settings() {
        let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();

        // Unset: default 25.
        let inbound = awg_inbound(None);
        let config = inbound
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();
        assert!(
            config.contains("PersistentKeepalive = 25\n"),
            "config: {config}"
        );

        // Set on the inbound: rendered as-is.
        let mut inbound = awg_inbound(None);
        inbound.awg.as_mut().unwrap().keepalive = Some(10);
        let config = inbound
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();
        assert!(
            config.contains("PersistentKeepalive = 10\n"),
            "config: {config}"
        );
    }

    #[test]
    fn test_awg31_flags_not_rendered_when_unset_or_off() {
        for (rt, dc) in [
            (None, None),
            (Some(false), Some(false)),
            (Some(false), None),
        ] {
            let inbound = awg_inbound(Some(awg_obfuscation(rt, dc)));
            let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
            let config = inbound
                .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
                .unwrap();

            assert!(!config.contains("RandomTrailers"), "config: {config}");
            assert!(!config.contains("DisableCookies"), "config: {config}");
        }
    }

    #[test]
    fn test_awg30_params_rendered_only_when_set() {
        let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();

        // Unset: nothing leaks into the client config.
        let inbound = awg_inbound(Some(awg_obfuscation(None, None)));
        let config = inbound
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();
        for key in [
            "HeaderProtectionKey",
            "ContentPaddingAddition",
            "RekeyAfterTime",
            "RekeyTimeout",
            "RejectAfterTime",
            "KeepaliveTimeout",
            "MaxHandshakeAttempts",
        ] {
            assert!(!config.contains(key), "config has {key}: {config}");
        }

        // Set: rendered verbatim (ranges and all).
        let mut obf = awg_obfuscation(None, None);
        obf.header_protection_key = Some("cHVibGljLWtleQ==".into());
        obf.content_padding_addition = Some("5-25".into());
        obf.rekey_after_time = Some("110-130".into());
        obf.max_handshake_attempts = Some("18".into());
        let inbound = awg_inbound(Some(obf));
        let config = inbound
            .amneziawg(&conn_id, &awg_conn(), "node", "node.example.com", "Test")
            .unwrap();

        assert!(
            config.contains("HeaderProtectionKey = cHVibGljLWtleQ==\n"),
            "config: {config}"
        );
        assert!(
            config.contains("ContentPaddingAddition = 5-25\n"),
            "config: {config}"
        );
        assert!(
            config.contains("RekeyAfterTime = 110-130\n"),
            "config: {config}"
        );
        assert!(
            config.contains("MaxHandshakeAttempts = 18\n"),
            "config: {config}"
        );
        assert!(!config.contains("RekeyTimeout"), "config: {config}");
    }

    #[test]
    fn test_vless_xhttp_cdn_link() {
        let inbound = Inbound {
            tag: Tag::VlessXhttpCdn,
            port: 443,
            stream_settings: Some(StreamSettings {
                network: Network::Xhttp,
                tcp_settings: None,
                reality_settings: None,
                grpc_settings: None,
                xhttp_settings: Some(XhttpSettings {
                    path: "/cdn".into(),
                    mode: Some("auto".into()),
                    extra: Some(serde_json::json!({"scMaxEachPostBytes": 1000000})),
                }),
                tls_settings: Some(TlsSettings {
                    server_name: Some("cdn.example.com".into()),
                    alpn: None,
                    certificates: vec![],
                }),
            }),
            wg: None,
            awg: None,
            h2: None,
            mtproto_secret: None,
        };

        let conn_id = uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap();
        let link = inbound
            .vless_xhttp_cdn(&conn_id, "node", "node.example.com", "Test")
            .unwrap();

        assert!(
            link.starts_with("vless://550e8400-e29b-41d4-a716-446655440000@cdn.example.com:443?"),
            "unexpected link start: {}",
            link
        );
        assert!(
            link.contains("encryption=none"),
            "missing encryption: {}",
            link
        );
        assert!(link.contains("security=tls"), "missing security: {}", link);
        assert!(link.contains("type=xhttp"), "missing type: {}", link);
        assert!(
            link.contains("host=cdn.example.com"),
            "missing host: {}",
            link
        );
        assert!(link.contains("path=%2Fcdn"), "missing path: {}", link);
        assert!(link.contains("mode=auto"), "missing mode: {}", link);
        assert!(link.contains("extra="), "missing extra: {}", link);
        assert!(
            link.contains("sni=cdn.example.com"),
            "missing sni: {}",
            link
        );
        assert!(
            link.ends_with("#Test%20|%20446655440000%20XHTTP-CDN"),
            "unexpected fragment: {}",
            link
        );
    }
}

#[cfg(test)]
mod h2_link_tests {
    use super::*;
    use crate::config::h2::H2Obfs;
    use crate::memory::connection::proto::Proto;
    use crate::memory::env::Env;

    fn h2_inbound(obfs: Option<H2Obfs>) -> Inbound {
        Inbound {
            tag: Tag::Hysteria2,
            port: 8443,
            stream_settings: None,
            wg: None,
            awg: None,
            h2: Some(H2Settings {
                host: "prem-0001.beacon.frkn.org".into(),
                port: 8443,
                sni: Some("prem-0001.beacon.frkn.org".into()),
                insecure: false,
                obfs,
                alpn: None,
                up_mbps: None,
                down_mbps: None,
                auth_info: None,
            }),
            mtproto_secret: None,
        }
    }

    fn conn() -> Connection {
        Connection::new(
            &Env::Dev,
            None,
            Proto::Hysteria2 {
                token: uuid::Uuid::parse_str("550e8400-e29b-41d4-a716-446655440000").unwrap(),
            },
            None,
        )
    }

    /// A third-party client dials this URI: the salamander PSK must be in it,
    /// otherwise the QUIC handshake times out with no hint why.
    #[test]
    fn h2_link_carries_the_salamander_psk() {
        let inbound = h2_inbound(Some(H2Obfs {
            r#type: "salamander".into(),
            password: "pool-psk".into(),
        }));
        let uri = inbound.h2("node", "Test", &conn()).unwrap();
        assert!(uri.starts_with("hysteria2://"), "uri: {uri}");
        assert!(uri.contains("obfs=salamander"), "uri: {uri}");
        assert!(uri.contains("obfs-password=pool-psk"), "uri: {uri}");
    }

    #[test]
    fn h2_link_stays_plain_without_obfs() {
        let uri = h2_inbound(None).h2("node", "Test", &conn()).unwrap();
        assert!(!uri.contains("obfs"), "uri: {uri}");
    }
}
