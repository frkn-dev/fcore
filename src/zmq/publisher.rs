use std::sync::Arc;
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};
use zmq;
use zmq::Socket;

use crate::{Error, Topic};

#[derive(Clone)]
pub struct Publisher {
    socket: Arc<Mutex<Socket>>,
}

/// The env-wide legacy `updates-<env>` topic is dead traffic: family-aware
/// fnodes subscribe to `updates-<env>-{xray,wg,awg}` and nothing else reads it
/// (the auth service explicitly ignores it).  Every connection message still
/// rides its family topic from the call sites, so the legacy one is simply not
/// published — nothing in the fleet waits for it.
fn is_legacy_topic(topic: &Topic) -> bool {
    matches!(topic, Topic::Updates(_))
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
        })
    }

    pub async fn new(endpoint: &str) -> Result<Self, Error> {
        Self::bind(endpoint).await
    }

    pub async fn send_binary(&self, topic: &Topic, payload: &[u8]) -> zmq::Result<()> {
        if is_legacy_topic(topic) {
            tracing::trace!("PUB: legacy topic {} is not published any more", topic);
            return Ok(());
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
    fn the_env_wide_legacy_topic_is_never_published() {
        // Family-aware nodes read `updates-<env>-{xray,wg,awg}`; the env-wide
        // broadcast has no readers left, so it must not reach the socket.
        assert!(is_legacy_topic(&Topic::Updates(env("0002"))));
        assert!(is_legacy_topic(&Topic::Updates(
            env("custompersonal2b04fdd9cd28")
        )));
        assert!(!is_legacy_topic(&Topic::UpdatesAwg(env("0002"))));
        assert!(!is_legacy_topic(&Topic::UpdatesXray(env("0002"))));
        assert!(!is_legacy_topic(&Topic::Auth));
    }
}
