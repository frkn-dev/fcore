use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};
use zmq;
use zmq::Socket;

use crate::{Error, Topic};

#[derive(Clone)]
pub struct Publisher {
    socket: Arc<Mutex<Socket>>,
    /// Which envs still get the env-wide legacy `updates-<env>` topic.
    ///
    /// `None` — publish it to everyone, which is the behaviour every build
    /// before the family migration expects. `Some(envs)` restricts it to those
    /// envs, and `Some(vec![])` stops it altogether. The filter lives here, on
    /// the single choke point every connection message passes through, so no
    /// caller can forget it: a node that is already family-aware does not need
    /// the legacy topic, and one that is not keeps working as long as its env is
    /// listed.
    legacy_envs: Option<Arc<Vec<String>>>,
}

/// Should the env-wide legacy topic be published for `env`?
pub(crate) fn legacy_topic_allowed(filter: Option<&[String]>, env: &crate::memory::env::Env) -> bool {
    match filter {
        None => true,
        Some(envs) => {
            let name = env.to_string();
            envs.iter().any(|e| e == &name)
        }
    }
}

impl Publisher {
    pub async fn bind(endpoint: &str) -> Result<Self, Error> {
        Self::init(endpoint, true).await
    }

    pub async fn connect(endpoint: &str) -> Result<Self, Error> {
        Self::init(endpoint, false).await
    }

    async fn init(endpoint: &str, is_bind: bool) -> Result<Self, Error> {
        let context = zmq::Context::new();
        let publisher = context.socket(zmq::PUB).expect("Failed to create socket");

        publisher.set_sndhwm(1000)?;

        // Mirror image of the subscriber side: the api pings its subscribers so
        // a dead one is dropped instead of silently accumulating, and a live but
        // quiet one keeps its pipe verified. ZMTP PING/PONG needs nothing on the
        // peer, so this is safe against every node build in the fleet.
        publisher.set_heartbeat_ivl(crate::zmq::subscriber::HEARTBEAT_IVL_MS)?;
        publisher.set_heartbeat_timeout(crate::zmq::subscriber::HEARTBEAT_TIMEOUT_MS)?;

        let mut i = 0;
        loop {
            let result = if is_bind {
                publisher.bind(endpoint)
            } else {
                publisher.connect(endpoint)
            };

            match result {
                Ok(_) => {
                    let mode = if is_bind { "Bound to" } else { "Connected to" };
                    tracing::debug!("PUB: {} {}", mode, endpoint);
                    break;
                }
                Err(err) => {
                    if i >= 5 {
                        panic!(
                            "Failed to setup PUB socket at {}: {}. Giving up.",
                            endpoint, err
                        );
                    }
                    tracing::warn!("PUB: Setup attempt {} failed: {}", i + 1, err);
                    i += 1;
                    sleep(Duration::from_secs(5)).await;
                }
            }
        }

        sleep(Duration::from_millis(1000)).await;

        Ok(Self {
            socket: Arc::new(Mutex::new(publisher)),
            legacy_envs: None,
        })
    }

    /// Restrict the env-wide legacy `updates-<env>` topic to the given envs.
    ///
    /// `None` keeps today's behaviour (publish everywhere), `Some(vec![])`
    /// silences it for the whole fleet.
    pub fn with_legacy_envs(mut self, envs: Option<Vec<String>>) -> Self {
        self.legacy_envs = envs.map(Arc::new);
        self
    }

    pub async fn new(endpoint: &str) -> Result<Self, Error> {
        Self::bind(endpoint).await
    }

    pub async fn send_binary(&self, topic: &Topic, payload: &[u8]) -> zmq::Result<()> {
        if let Topic::Updates(env) = topic {
            let filter = self.legacy_envs.as_deref().map(|v| v.as_slice());
            if !legacy_topic_allowed(filter, env) {
                tracing::debug!("PUB: legacy topic {} suppressed for {}", topic, env);
                return Ok(());
            }
        }

        let socket = self.socket.lock().await;

        socket.send(topic.as_str().as_ref(), zmq::SNDMORE)?;
        socket.send(payload, 0)?;

        tracing::debug!("PUB: Message sent: {} | {} bytes", topic, payload.len());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> crate::memory::env::Env {
        name.parse().expect("env parses")
    }

    #[test]
    fn absent_filter_publishes_the_legacy_topic_everywhere() {
        // Every build before the migration relies on this default.
        assert!(legacy_topic_allowed(None, &env("0002")));
        assert!(legacy_topic_allowed(None, &env("custompersonal2b04fdd9cd28")));
    }

    #[test]
    fn a_list_limits_the_legacy_topic_to_its_envs() {
        let list = vec![
            "0002".to_string(),
            "custompersonal2b04fdd9cd28".to_string(),
        ];
        assert!(legacy_topic_allowed(Some(&list), &env("0002")));
        assert!(legacy_topic_allowed(
            Some(&list),
            &env("custompersonal2b04fdd9cd28")
        ));
        assert!(!legacy_topic_allowed(Some(&list), &env("0001")));
    }

    #[test]
    fn an_empty_list_silences_the_legacy_topic() {
        let empty: Vec<String> = Vec::new();
        assert!(!legacy_topic_allowed(Some(&empty), &env("0001")));
    }
}
