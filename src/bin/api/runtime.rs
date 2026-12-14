use futures::{Future, FutureExt};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use tokio::task::JoinHandle;
use tokio::time::Duration;
use tracing::{debug, error, info};

use super::{http::routes::Http, metrics::MetricWorker, service::Service, tasks::Tasks};
use fcore::{
    Connection, ConnectionApiOperations, ConnectionBaseOperations, NodeStorageOperations, Result,
    Subscriber, Subscription, SubscriptionOperations, Topic,
};

fn spawn_task<F>(name: &'static str, future: F) -> JoinHandle<()>
where
    F: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        info!("{name} started");

        if let Err(panic) = AssertUnwindSafe(future).catch_unwind().await {
            let payload = panic
                .downcast_ref::<&str>()
                .map(|s| *s)
                .or_else(|| panic.downcast_ref::<String>().map(|s| s.as_str()))
                .unwrap_or("unknown panic payload");
            error!("{name} panicked: {payload}");
        }

        error!("{name} unexpectedly stopped");
    })
}

impl<N, C, S> Service<N, C, S>
where
    N: NodeStorageOperations + Send + Sync + Clone + 'static + std::default::Default,
    C: ConnectionBaseOperations
        + ConnectionApiOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + From<Connection>
        + Into<Connection>
        + serde::Serialize
        + 'static,
    S: SubscriptionOperations
        + Send
        + Sync
        + Clone
        + 'static
        + PartialEq
        + Default
        + From<Subscription>
        + 'static,
    Connection: From<C>,
    Vec<(uuid::Uuid, Connection)>: FromIterator<(uuid::Uuid, C)>,
{
    pub async fn run(self: Arc<Self>) -> Result<()> {
        spawn_task("metric_storage_gc", {
            let metrics_storage = Arc::clone(&self.metrics);

            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(60));

                loop {
                    interval.tick().await;

                    let storage = Arc::clone(&metrics_storage);

                    tokio::task::spawn_blocking(move || {
                        debug!("Starting MetricStorage GC...");
                        storage.perform_gc();
                        debug!("MetricStorage GC finished.");
                    });
                }
            }
        });

        spawn_task("metric_storage_snapshot", {
            let metrics_storage = Arc::clone(&self.metrics);
            let snapshot_path = self.settings.metrics.snapshot_path.clone();

            async move {
                let mut interval = tokio::time::interval(Duration::from_secs(60));

                loop {
                    interval.tick().await;

                    debug!("Starting MetricStorage Snapshot");

                    if let Err(err) = metrics_storage.save_snapshot(&snapshot_path).await {
                        error!("Snapshot save failed: {}", err);
                    }

                    debug!("MetricStorage Snapshot finished");
                }
            }
        });

        spawn_task("monitor_node_heartbeats", {
            let service = Arc::clone(&self);

            let check_interval = self.settings.tasks.monitor_nodes_interval;

            let offline_threshold = self.settings.tasks.heartbeat_node_offline_threshold_sec;

            async move {
                service
                    .monitor_node_heartbeats(check_interval, offline_threshold)
                    .await;
            }
        });

        if self.settings.alerts.can_deliver() {
            spawn_task("monitor_alerts", {
                let service = Arc::clone(&self);
                // Правила оповещений: проверка раз в 30 секунд.
                async move {
                    service.monitor_alerts(30).await;
                }
            });
        } else {
            tracing::warn!("alerts: task not started (no telegram token/chat_id)");
        }

        spawn_task("deliver_support_messages", {
            let service = Arc::clone(&self);
            // Раз в минуту: юзер ждёт ответа в поддержке, а не в базе.
            async move {
                service.deliver_support_messages(60).await;
            }
        });

        spawn_task("purge_block_observations", {
            let service = Arc::clone(&self);
            // Раз в сутки: сырые наблюдения живут 30 дней.
            async move {
                service.purge_block_observations(86_400).await;
            }
        });

        spawn_task("purge_alert_events", {
            let service = Arc::clone(&self);
            // Раз в сутки: история алертов живёт 180 дней.
            async move {
                service.purge_alert_events(86_400).await;
            }
        });

        spawn_task("persist_exit_usage", {
            let service = Arc::clone(&self);
            // Раз в час: история «кто через какой выход ходил».
            async move {
                service.persist_exit_usage(3_600).await;
            }
        });

        spawn_task("purge_usage", {
            let service = Arc::clone(&self);
            async move {
                service.purge_usage(86_400).await;
            }
        });

        spawn_task("cleanup_expired_connections", {
            let interval = self.settings.tasks.connection_expire_interval;
            let service = Arc::clone(&self);
            async move {
                service.cleanup_expired_connections(interval).await;
            }
        });

        spawn_task("cleanup_expired_subscriptions", {
            let interval = self.settings.tasks.subscription_expire_interval;
            let service = Arc::clone(&self);
            async move {
                service.cleanup_expired_subscriptions(interval).await;
            }
        });

        // Long-expired subscriptions: their connections are history, and the
        // tombstone `cleanup_expired_subscriptions` leaves is never read again.
        spawn_task("purge_expired_connections", {
            let interval = self.settings.tasks.connection_purge_interval_sec;
            let service = Arc::clone(&self);
            async move {
                service.purge_expired_connections(interval).await;
            }
        });

        spawn_task("restore_subscriptions", {
            let interval = self.settings.tasks.subscription_restore_interval;
            let service = Arc::clone(&self);
            async move {
                service.restore_subscriptions(interval).await;
            }
        });

        spawn_task("reconcile_enabled_connections", {
            let interval = self.settings.tasks.conns_reconcile_interval_sec;
            let service = Arc::clone(&self);
            async move {
                service.reconcile_enabled_connections(interval).await;
            }
        });

        spawn_task("republish_conn_deletes", {
            let interval = self.settings.tasks.tombstone_republish_interval_sec;
            let service = Arc::clone(&self);
            async move {
                service.republish_conn_deletes(interval).await;
            }
        });

        spawn_task("periodic_db_sync", {
            let interval = self.settings.tasks.db_sync_interval_sec;
            let service = Arc::clone(&self);

            async move {
                service.periodic_db_sync(interval).await;
            }
        });

        spawn_task("persist_connection_traffic", {
            let interval = self.settings.tasks.traffic_persist_interval_sec;
            let service = Arc::clone(&self);

            async move {
                service.persist_connection_traffic(interval).await;
            }
        });

        if self.settings.service.peers.enabled {
            spawn_task("persist_peer_traffic", {
                // Separate knob, same default as the connection persister.
                let interval = self.settings.tasks.peer_traffic_interval_sec();
                let service = Arc::clone(&self);

                async move {
                    service.persist_peer_traffic(interval).await;
                }
            });

            // Expired terms and spent quotas: nothing else revokes a grant, so a
            // payer who ran out keeps a working tunnel until this runs.
            spawn_task("expire_grants", {
                let interval = self.settings.tasks.traffic_limit_interval_sec;
                let service = Arc::clone(&self);

                async move {
                    service.expire_grants(interval).await;
                }
            });

            // Whole-subscription share links: suspend on owner non-payment /
            // link expiry / traffic exhaustion, restore on renewal. Cheapest
            // possible cadence is fine — the serving path re-checks too.
            spawn_task("enforce_share_links", {
                let interval = self.settings.tasks.traffic_limit_interval_sec;
                let service = Arc::clone(&self);

                async move {
                    service.enforce_share_links(interval).await;
                }
            });

            // Installations nobody uses any more: without this the device cap
            // of a subscription fills with phones that were wiped long ago.
            spawn_task("reap_stale_devices", {
                let interval = self.settings.tasks.stale_device_interval_sec;
                let service = Arc::clone(&self);

                async move {
                    service.reap_stale_devices(interval).await;
                }
            });

            // Peer addresses are a lease: a tunnel that stopped carrying
            // traffic, or whose subscription/grant is gone, is revoked and
            // the node told to drop it. Batched, and the batch size is fixed
            // in the task.
            spawn_task("reap_idle_peers", {
                let interval = self.settings.tasks.peer_reap_interval_sec;
                let service = Arc::clone(&self);

                async move {
                    service.reap_idle_peers(interval).await;
                }
            });

            // A node that missed a peer announcement serves a subset of its pool
            // while its heartbeat stays green, and the client only sees «this
            // server never connects». The node publishes how many peers it
            // holds; this task compares that with what the api has live and
            // re-announces the authoritative set to that node alone.
            spawn_task("resync_node_peers", {
                let service = Arc::clone(&self);

                async move {
                    service.resync_node_peers(120).await;
                }
            });
        }

        spawn_task("enforce_traffic_limits", {
            let interval = self.settings.tasks.traffic_limit_interval_sec;
            let service = Arc::clone(&self);

            async move {
                service.enforce_traffic_limits(interval).await;
            }
        });

        if self.settings.tasks.device_limit_enabled {
            spawn_task("enforce_device_limit", {
                let interval = self.settings.tasks.device_limit_interval_sec;
                let max_ticks = self.settings.tasks.device_limit_max_ticks;
                let service = Arc::clone(&self);

                async move {
                    service.enforce_device_limit(interval, max_ticks).await;
                }
            });
        }

        spawn_task("node_score", {
            let service = Arc::clone(&self);
            let interval = self.settings.score.interval_secs.max(1);

            async move {
                let mut tick = tokio::time::interval(Duration::from_secs(interval));
                let mut smooth = std::collections::HashMap::new();
                loop {
                    tick.tick().await;
                    let views = {
                        let mem = service.sync.memory.read().await;
                        mem.nodes
                            .iter_nodes()
                            .map(|(_, node)| fcore::score::NodeView::from(node))
                            .collect::<Vec<_>>()
                    };
                    let now = chrono::Utc::now().timestamp_millis();
                    fcore::score::tick(
                        &views,
                        &service.metrics,
                        &service.settings.score,
                        &mut smooth,
                        now,
                    );
                }
            }
        });

        spawn_task("metric_worker", {
            let metrics = Arc::clone(&self.metrics);
            let receiver = self.settings.metrics.reciever.clone();
            let usage = self.sync.db.usage();

            async move {
                match Subscriber::new_bound(&receiver, vec![Topic::Metrics, Topic::Entries]) {
                    Ok(subscriber) => {
                        MetricWorker::start(metrics, subscriber, usage).await;
                    }
                    Err(err) => {
                        error!("Failed to start MetricWorker: {}", err);
                    }
                }
            }
        });

        let service = Arc::clone(&self);
        let service_handle = tokio::spawn(async move {
            if let Err(e) = service.run_http().await {
                error!("API server exited with error: {}", e);
            }
        });

        tokio::select! {
                    _ = service_handle => {
                        println!("API server finished");
                        Ok(())
                    }
                    _ = tokio::signal::ctrl_c() => {
            info!("Saving metrics snapshot...");

            if let Err(err) =
                self.metrics
                    .save_snapshot(&self.settings.metrics.snapshot_path)
                    .await
            {
                error!("Failed to save snapshot: {}", err);
            }

            Ok(())
        }
                }
    }
}
