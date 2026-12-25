use core::fmt;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

use crate::error::Error;
use crate::memory::env::Env;

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq)]
pub enum Topic {
    Auth,
    Metrics,
    /// Наблюдения о входах: с какого адреса клиент подключён к ноде.
    Entries,
    Updates(Env),
    Init(uuid::Uuid),
    /// Connection families: one broadcast per handler a node can hold, so a
    /// node subscribes exactly to the protocols its build serves. The api
    /// picks the family by the message tag (`Topic::family_for`); the legacy
    /// `Updates` env broadcast rides along until every node is upgraded.
    /// Hysteria2 token conns live on `Auth` and mtproto is retired, so they
    /// have no family.
    UpdatesXray(Env),
    UpdatesWg(Env),
    UpdatesAwg(Env),
    /// Live peer stream: one env, narrowed to one pool when the node has one.
    ///
    /// The pool is part of the identity of a tunnel on the node (`us` and `eu`
    /// may hold different addresses of one key), so a pool node must not hear
    /// another pool's changes. `None` is the env-wide stream a node without a
    /// pool subscribes to.
    PeersUpdates(Env, Option<String>),
    /// Authoritative full set for one node: apply everything, then prune.
    PeersInit(uuid::Uuid),
}

impl fmt::Display for Topic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auth => write!(f, "auth"),
            Self::Metrics => write!(f, "metrics",),
            Self::Entries => write!(f, "entries",),
            Self::Updates(env) => write!(f, "updates-{}", env),
            Self::UpdatesXray(env) => write!(f, "updates-{}-xray", env),
            Self::UpdatesWg(env) => write!(f, "updates-{}-wg", env),
            Self::UpdatesAwg(env) => write!(f, "updates-{}-awg", env),
            Self::Init(uuid) => write!(f, "init-{}", uuid),
            Self::PeersUpdates(env, pool) => write!(f, "{}", peers_topic(env, pool.as_deref())),
            Self::PeersInit(uuid) => write!(f, "peers-init-{}", uuid),
        }
    }
}

/// `peers-update-<env>` without a pool, `peers-update-<env>-<pool>` with one.
fn peers_topic(env: &Env, pool: Option<&str>) -> String {
    match pool {
        Some(pool) => format!("peers-update-{}-{}", env, pool),
        None => format!("peers-update-{}", env),
    }
}

use std::str::FromStr;

impl FromStr for Topic {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.to_lowercase();

        if s == "auth" {
            return Ok(Topic::Auth);
        }
        if s == "metrics" {
            return Ok(Topic::Metrics);
        }
        if s == "entries" {
            return Ok(Topic::Entries);
        }

        if let Some(env_str) = s.strip_prefix("updates-") {
            // Family suffix first: `updates-<env>-xray|wg|awg`. The env name may
            // contain dashes, so the suffix is stripped before parsing the env.
            if let Some(env_str) = env_str.strip_suffix("-xray") {
                return Ok(Topic::UpdatesXray(Env::from_str(env_str)?));
            }
            if let Some(env_str) = env_str.strip_suffix("-wg") {
                return Ok(Topic::UpdatesWg(Env::from_str(env_str)?));
            }
            if let Some(env_str) = env_str.strip_suffix("-awg") {
                return Ok(Topic::UpdatesAwg(Env::from_str(env_str)?));
            }
            let env = Env::from_str(env_str)?;
            return Ok(Topic::Updates(env));
        }

        if let Some(rest) = s.strip_prefix("peers-update-") {
            // `peers-update-<env>` (env-wide) or `peers-update-<env>-<pool>`.
            // Both env and pool names may contain '-' and this string is the
            // only thing a subscriber gets, so the split is a heuristic: take
            // the longest prefix that parses as an env name. A node does not
            // depend on it — it compares the whole topic string with the one it
            // subscribed to (`peer_plane::peers_topic`) — but keep the order
            // stable so the same string always decodes to the same variant.
            for (idx, _) in rest.rmatch_indices('-') {
                let (env_part, pool_part) = (&rest[..idx], &rest[idx + 1..]);
                if pool_part.is_empty() {
                    continue;
                }
                if let Ok(env) = Env::from_str(env_part) {
                    return Ok(Topic::PeersUpdates(env, Some(pool_part.to_string())));
                }
            }
            if let Ok(env) = Env::from_str(rest) {
                return Ok(Topic::PeersUpdates(env, None));
            }
            return Err(Error::Custom(format!("Unknown peers-update topic: {}", s)));
        }

        if let Some(uuid_str) = s.strip_prefix("peers-init-") {
            let id = uuid::Uuid::parse_str(uuid_str)
                .map_err(|_| Error::Custom("Invalid UUID in peers-init topic".into()))?;
            return Ok(Topic::PeersInit(id));
        }

        if let Some(uuid_str) = s.strip_prefix("init-") {
            let id = uuid::Uuid::parse_str(uuid_str)
                .map_err(|_| Error::Custom("Invalid UUID in topic".into()))?;
            return Ok(Topic::Init(id));
        }

        Err(Error::Custom(format!("Unknown topic string: {}", s)))
    }
}

impl TryFrom<&str> for Topic {
    type Error = Error;
    fn try_from(s: &str) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl TryFrom<String> for Topic {
    type Error = Error;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        Topic::try_from(s.as_str())
    }
}

impl From<uuid::Uuid> for Topic {
    fn from(u: uuid::Uuid) -> Self {
        Topic::Init(u)
    }
}

impl From<Env> for Topic {
    fn from(e: Env) -> Self {
        Topic::Updates(e)
    }
}
impl Topic {
    /// The connection family of a message tag: which broadcast the api must
    /// publish it to. One family = one handler client a node can hold (xray,
    /// plain wg, amneziawg); a tag without a family has no per-node consumer
    /// on the connection plane (hysteria2 rides on `Auth`, mtproto is retired).
    /// The legacy env-wide `Updates` topic is not returned here: the api keeps
    /// publishing it separately until every node is upgraded.
    pub fn family_for(tag: &crate::memory::tag::ProtoTag, env: &Env) -> Option<Topic> {
        use crate::memory::tag::ProtoTag as Tag;
        match tag {
            Tag::VlessTcpReality
            | Tag::VlessGrpcReality
            | Tag::VlessXhttpReality
            | Tag::VlessXhttpCdn
            | Tag::Vmess
            | Tag::Shadowsocks => Some(Topic::UpdatesXray(env.clone())),
            Tag::Wireguard => Some(Topic::UpdatesWg(env.clone())),
            Tag::AmneziaWg | Tag::AmneziaWgMobile => Some(Topic::UpdatesAwg(env.clone())),
            Tag::Hysteria2 | Tag::Mtproto => None,
            // Peers travel on their own topics, never on a connection family.
            Tag::AmneziaPeer | Tag::AmneziaPeer31 | Tag::WireguardPeer => None,
        }
    }

    pub fn as_string(&self) -> String {
        match self {
            Topic::Auth => "auth".to_string(),
            Topic::Metrics => "metrics".to_string(),
            Topic::Entries => "entries".to_string(),
            Topic::Updates(s) => format!("updates-{}", s),
            Topic::UpdatesXray(env) => format!("updates-{}-xray", env),
            Topic::UpdatesWg(env) => format!("updates-{}-wg", env),
            Topic::UpdatesAwg(env) => format!("updates-{}-awg", env),
            Topic::Init(s) => format!("init-{}", s),
            Topic::PeersUpdates(env, pool) => peers_topic(env, pool.as_deref()),
            Topic::PeersInit(s) => format!("peers-init-{}", s),
        }
    }

    pub fn as_str(&self) -> Cow<'_, str> {
        match self {
            Topic::Auth => Cow::Borrowed("auth"),
            Topic::Metrics => Cow::Borrowed("metrics"),
            Topic::Entries => Cow::Borrowed("entries"),
            Topic::Updates(env) => format!("updates-{}", env).into(),
            Topic::UpdatesXray(env) => format!("updates-{}-xray", env).into(),
            Topic::UpdatesWg(env) => format!("updates-{}-wg", env).into(),
            Topic::UpdatesAwg(env) => format!("updates-{}-awg", env).into(),
            Topic::Init(uuid) => Cow::Owned(format!("init-{}", uuid)),
            Topic::PeersUpdates(env, pool) => Cow::Owned(peers_topic(env, pool.as_deref())),
            Topic::PeersInit(uuid) => Cow::Owned(format!("peers-init-{}", uuid)),
        }
    }
    pub fn as_bytes(&self) -> Vec<u8> {
        match self {
            Topic::Auth => b"auth".to_vec(),
            Topic::Metrics => b"metrics".to_vec(),
            Topic::Entries => b"entries".to_vec(),
            _ => self.as_str().as_bytes().to_vec(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> Env {
        Env::from_str(name).expect("valid env")
    }

    #[test]
    fn peers_topic_round_trips_with_and_without_pool() {
        let env_wide = Topic::PeersUpdates(env("production"), None);
        assert_eq!(env_wide.to_string(), "peers-update-production");
        assert_eq!(
            "peers-update-production".parse::<Topic>().unwrap(),
            env_wide
        );

        // The shard id of the peers plane is opaque (`0001`), the pool is the
        // card key (`us`): this is what both sides actually carry.
        let scoped = Topic::PeersUpdates(env("0001"), Some("us".to_string()));
        assert_eq!(scoped.to_string(), "peers-update-0001-us");
        assert_eq!("peers-update-0001-us".parse::<Topic>().unwrap(), scoped);

        // A dash inside the pool is indistinguishable from a dash inside the
        // env: the longest env prefix wins. Pinned so this stays a known,
        // documented limit instead of drifting — and harmless, because the node
        // filters on the whole topic string, never on the parsed parts.
        let dashed = Topic::PeersUpdates(env("0001"), Some("eu-west".to_string()));
        assert_eq!(dashed.to_string(), "peers-update-0001-eu-west");
        assert_eq!(
            "peers-update-0001-eu-west".parse::<Topic>().unwrap(),
            Topic::PeersUpdates(env("0001-eu"), Some("west".to_string()))
        );
    }

    #[test]
    fn node_matches_its_own_topic_string_not_the_split() {
        // "standard-01" is a legal env name and also decodes as env "standard"
        // + pool "01", so a split is not a reliable filter. The node compares
        // the whole string with what it subscribed to instead.
        let env_wide = Topic::PeersUpdates(env("standard-01"), None).to_string();
        assert_eq!(env_wide, "peers-update-standard-01");
        assert_ne!(
            env_wide.parse::<Topic>().unwrap(),
            Topic::PeersUpdates(env("standard-01"), None),
            "documents why the node must not filter on the parsed parts"
        );
    }

    #[test]
    fn family_topics_round_trip() {
        for (topic, wire) in [
            (
                Topic::UpdatesXray(env("production")),
                "updates-production-xray",
            ),
            (Topic::UpdatesWg(env("ru")), "updates-ru-wg"),
            (Topic::UpdatesAwg(env("0001")), "updates-0001-awg"),
        ] {
            assert_eq!(topic.to_string(), wire);
            assert_eq!(wire.parse::<Topic>().unwrap(), topic);
        }
        // The legacy env-wide form still parses and never collides with a
        // family of an env whose name ends in a suffix.
        assert_eq!(
            "updates-ru".parse::<Topic>().unwrap(),
            Topic::Updates(env("ru"))
        );
        assert_eq!(
            "updates-ru-wg".parse::<Topic>().unwrap(),
            Topic::UpdatesWg(env("ru")),
            "an env named 'ru-wg' would be ambiguous; fleet envs do not end in -wg/-awg/-xray"
        );
    }

    #[test]
    fn family_follows_the_handler_client() {
        use crate::memory::tag::ProtoTag as Tag;
        let prod = env("production");
        // xray tags + shadowsocks share the xray family: one handler client.
        assert_eq!(
            Topic::family_for(&Tag::VlessXhttpCdn, &prod),
            Some(Topic::UpdatesXray(prod.clone()))
        );
        assert_eq!(
            Topic::family_for(&Tag::Shadowsocks, &prod),
            Some(Topic::UpdatesXray(prod.clone()))
        );
        // Plain wg and amneziawg are different clients, hence different families.
        assert_eq!(
            Topic::family_for(&Tag::Wireguard, &prod),
            Some(Topic::UpdatesWg(prod.clone()))
        );
        assert_eq!(
            Topic::family_for(&Tag::AmneziaWgMobile, &prod),
            Some(Topic::UpdatesAwg(prod.clone()))
        );
        // Token conns ride on Auth, peers on their own topics.
        assert_eq!(Topic::family_for(&Tag::Hysteria2, &prod), None);
        assert_eq!(Topic::family_for(&Tag::AmneziaPeer, &prod), None);
    }
}
