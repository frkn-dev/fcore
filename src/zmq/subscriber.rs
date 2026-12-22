use std::sync::Arc;
use tokio::sync::Mutex;
use zmq::Error;
use zmq::Socket as ZmqSocket;

use super::topic::Topic;

/// How often libzmq sends a ZMTP PING on an idle connection.
///
/// Without it a SUB socket that only reads cannot notice a half-dead pipe: the
/// TCP state stays ESTAB, nothing arrives, and libzmq never reconnects, so the
/// node stays subscribed on paper and deaf in practice.
pub(crate) const HEARTBEAT_IVL_MS: i32 = 10_000;

/// Silence after which the peer is considered gone and the pipe is rebuilt.
/// Three missed pings — generous enough for a loaded box, short enough that a
/// deaf node heals itself in half a minute instead of waiting for a human.
pub(crate) const HEARTBEAT_TIMEOUT_MS: i32 = 30_000;


pub struct Subscriber {
    socket: Arc<Mutex<ZmqSocket>>,
    pub topics: Vec<Topic>,
}

impl Subscriber {
    /// ZMTP heartbeats, so a half-dead connection is noticed and re-established.
    ///
    /// A SUB socket only reads, so it cannot tell that the peer is gone: after
    /// an api restart a NAT/firewall along the way can leave the TCP connection
    /// in ESTAB while nothing is ever delivered again. libzmq then never
    /// reconnects, and because subscriptions are only replayed on a new
    /// connection, the node stays deaf for good — online by heartbeat, applying
    /// nothing.
    ///
    /// With `ZMQ_HEARTBEAT_IVL` set, libzmq pings the peer itself; the peer
    /// answers at the protocol level (ZMTP 3.1 PING/PONG needs no configuration
    /// on its side). No answer within `ZMQ_HEARTBEAT_TIMEOUT` tears the
    /// connection down and the socket reconnects — resending the subscriptions.
    /// Set before `connect`: the options are read when the pipe is created.
    fn apply_heartbeat(socket: &zmq::Socket) {
        socket
            .set_heartbeat_ivl(HEARTBEAT_IVL_MS)
            .expect("Failed to set ZMQ heartbeat interval");
        socket
            .set_heartbeat_timeout(HEARTBEAT_TIMEOUT_MS)
            .expect("Failed to set ZMQ heartbeat timeout");
    }

    pub fn new(endpoint: &str, topics: Vec<Topic>) -> Result<Self, Error> {
        let context = zmq::Context::new();
        let socket = context
            .socket(zmq::SUB)
            .expect("Failed to create SUB socket");

        Self::apply_heartbeat(&socket);

        tracing::debug!("Connecting SUB {} {:?}", endpoint, topics);
        socket
            .connect(endpoint)
            .expect("Failed to connect SUB socket");

        tracing::debug!("Subscribed to topics: {:?}", topics);

        for topic in &topics {
            socket
                .set_subscribe(&topic.as_bytes())
                .expect("Failed to subscribe to topic");
        }

        Ok(Self {
            socket: Arc::new(Mutex::new(socket)),
            topics,
        })
    }

    pub async fn recv(&self) -> Option<(Vec<u8>, Vec<u8>)> {
        let socket = self.socket.clone();

        let result = tokio::task::spawn_blocking(move || {
            let socket = socket.blocking_lock();

            let topic = match socket.recv_bytes(0) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!("ZMQ recv topic failed: {}", e);
                    return None;
                }
            };

            let payload = match socket.recv_bytes(0) {
                Ok(p) => p,
                Err(e) => {
                    tracing::error!("ZMQ recv payload failed: {}", e);
                    return None;
                }
            };

            Some((topic, payload))
        })
        .await;

        match result {
            Ok(Some(pair)) => Some(pair),
            Ok(None) => {
                tracing::warn!("ZMQ multipart recv returned None");
                None
            }
            Err(e) => {
                tracing::error!("ZMQ recv_multipart join error: {}", e);
                None
            }
        }
    }

    pub fn new_bound(endpoint: &str, topics: Vec<Topic>) -> Result<Self, Error> {
        let context = zmq::Context::new();
        let socket = context
            .socket(zmq::SUB)
            .expect("Failed to create SUB socket");

        Self::apply_heartbeat(&socket);
        socket.bind(endpoint).expect("Failed to bind SUB socket");
        socket.set_rcvhwm(5000)?;

        for topic in &topics {
            socket
                .set_subscribe(&topic.as_bytes())
                .expect("Failed to subscribe to topic");
        }
        tracing::debug!("Subscribed to topics: {:?}", topics);

        Ok(Self {
            socket: Arc::new(Mutex::new(socket)),
            topics,
        })
    }
}

impl Clone for Subscriber {
    fn clone(&self) -> Self {
        Self {
            socket: Arc::clone(&self.socket),
            topics: self.topics.clone(),
        }
    }
}
