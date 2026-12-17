//! История срабатываний правил (`alert_events`).

use chrono::{DateTime, Utc};
use std::sync::Arc;
use tokio::sync::Mutex;

use fcore::Result;

use super::pg::PgClientManager;

pub struct PgAlerts {
    pub manager: Arc<Mutex<PgClientManager>>,
}

impl PgAlerts {
    pub fn new(manager: Arc<Mutex<PgClientManager>>) -> Self {
        Self { manager }
    }

    pub async fn ensure_table(&self) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .batch_execute(
                r#"
                CREATE TABLE IF NOT EXISTS alert_events (
                    id          bigserial PRIMARY KEY,
                    rule        text NOT NULL,
                    node_id     uuid,
                    hostname    text,
                    env         text,
                    duration_sec bigint,
                    delivered   boolean NOT NULL DEFAULT false,
                    details     jsonb,
                    created_at  timestamptz NOT NULL DEFAULT now()
                );

                CREATE INDEX IF NOT EXISTS alert_events_rule_time
                    ON alert_events (rule, created_at DESC);
                CREATE INDEX IF NOT EXISTS alert_events_node_time
                    ON alert_events (node_id, created_at DESC);

                -- Последний heartbeat по ноде: переживает рестарт api, чтобы
                -- правило «нода молчит» работало и после перезапуска.
                CREATE TABLE IF NOT EXISTS node_heartbeats (
                    node_id    uuid PRIMARY KEY,
                    last_ms    bigint NOT NULL,
                    updated_at timestamptz NOT NULL DEFAULT now()
                );

                -- Куда владелец личной (selfhosted) ноды хочет получать алерты
                -- по своим серверам. Одна строка на подписку.
                CREATE TABLE IF NOT EXISTS subscription_alert_chats (
                    subscription_id uuid PRIMARY KEY,
                    telegram_chat_id text NOT NULL,
                    enabled     boolean NOT NULL DEFAULT true,
                    created_at  timestamptz NOT NULL DEFAULT now(),
                    updated_at  timestamptz NOT NULL DEFAULT now()
                );
                "#,
            )
            .await?;

        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    /// Ретенция истории алертов: сколько дней держим.
    pub const RETENTION_DAYS: i64 = 180;

    /// Удаляет события старше `days` дней.
    pub async fn purge_old(&self, days: i64) -> Result<u64> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let deleted = client
            .execute(
                "DELETE FROM alert_events WHERE created_at < now() - ($1 || ' days')::interval",
                &[&days.to_string()],
            )
            .await?;

        Ok(deleted)
    }

    pub async fn record(
        &self,
        rule: &str,
        node_id: Option<uuid::Uuid>,
        hostname: Option<&str>,
        env: Option<&str>,
        duration_sec: i64,
        delivered: bool,
        details: &serde_json::Value,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .execute(
                r#"
                INSERT INTO alert_events
                    (rule, node_id, hostname, env, duration_sec, delivered, details, created_at)
                VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
                "#,
                &[
                    &rule,
                    &node_id,
                    &hostname,
                    &env,
                    &duration_sec,
                    &delivered,
                    &details,
                    &at,
                ],
            )
            .await?;

        Ok(())
    }

    /// Сохраняет последние heartbeat-ы (по одной записи на ноду).
    pub async fn upsert_heartbeats(&self, rows: &[(uuid::Uuid, i64)]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }

        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let ids: Vec<uuid::Uuid> = rows.iter().map(|(id, _)| *id).collect();
        let stamps: Vec<i64> = rows.iter().map(|(_, ms)| *ms).collect();

        client
            .execute(
                r#"
                INSERT INTO node_heartbeats (node_id, last_ms, updated_at)
                SELECT * FROM unnest($1::uuid[], $2::bigint[]) AS t(node_id, last_ms), now()
                ON CONFLICT (node_id) DO UPDATE SET last_ms = EXCLUDED.last_ms, updated_at = now()
                "#,
                &[&ids, &stamps],
            )
            .await?;

        Ok(())
    }

    /// Состояние текущего эпизода «нода лежит»: последнее правило, сколько
    /// писем по нему уже ушло в этом эпизоде и когда было последнее.
    ///
    /// Нужно лестнице повторов: она живёт в БД, а не в памяти, иначе каждый
    /// рестарт api начинал бы считать заново и слал дубли.
    pub async fn last_offline_state(
        &self,
        node_id: uuid::Uuid,
    ) -> Result<Option<(String, i64, DateTime<Utc>)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                WITH episode AS (
                    SELECT coalesce(
                        (SELECT max(created_at) FROM alert_events
                          WHERE node_id = $1 AND rule = 'node_recovered'),
                        'epoch'::timestamptz
                    ) AS since
                )
                SELECT rule, count(*) AS sent, max(created_at) AS last
                FROM alert_events, episode
                WHERE node_id = $1
                  AND rule IN ('node_offline', 'node_offline_long')
                  AND created_at > episode.since
                GROUP BY rule
                ORDER BY max(created_at) DESC
                LIMIT 1
                "#,
                &[&node_id],
            )
            .await?;

        Ok(row.map(|r| {
            (
                r.get::<_, String>("rule"),
                r.get::<_, i64>("sent"),
                r.get::<_, DateTime<Utc>>("last"),
            )
        }))
    }

    /// Последние известные heartbeat-ы (для затравки движка после рестарта).
    pub async fn load_heartbeats(&self) -> Result<Vec<(uuid::Uuid, i64)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query("SELECT node_id, last_ms FROM node_heartbeats", &[])
            .await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, uuid::Uuid>("node_id"),
                    r.get::<_, i64>("last_ms"),
                )
            })
            .collect())
    }

    /// Ноды, по которым последнее событие — «упала» (то есть алерт уже был и
    /// отбоя не последовало). Нужно, чтобы рестарт не спамил теми же авариями.
    pub async fn nodes_with_open_offline_alert(&self) -> Result<Vec<uuid::Uuid>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT node_id FROM (
                    SELECT DISTINCT ON (node_id) node_id, rule
                    FROM alert_events
                    WHERE node_id IS NOT NULL
                    ORDER BY node_id, created_at DESC
                ) last WHERE rule = 'node_offline'
                "#,
                &[],
            )
            .await?;

        Ok(rows
            .iter()
            .map(|r| r.get::<_, uuid::Uuid>("node_id"))
            .collect())
    }

    /// Последнее exit-событие по паре (группа, нода). Нужно, чтобы рестарт
    /// api посреди аварии не начал дедупликацию с нуля и не написал то же
    /// письмо второй раз.
    pub async fn latest_exit(
        &self,
        group: &str,
        node: &str,
    ) -> Result<Option<(String, DateTime<Utc>)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let row = client
            .query_opt(
                r#"
                SELECT rule, created_at FROM alert_events
                WHERE rule IN ('exit_dead', 'exit_degraded', 'exit_recovered')
                  AND details->>'group' = $1
                  AND hostname = $2
                ORDER BY created_at DESC
                LIMIT 1
                "#,
                &[&group, &node],
            )
            .await?;

        Ok(row.map(|r| {
            (
                r.get::<_, String>("rule"),
                r.get::<_, DateTime<Utc>>("created_at"),
            )
        }))
    }

    /// Последние срабатывания — для отладки и будущей админки.
    pub async fn recent(&self, limit: i64) -> Result<Vec<serde_json::Value>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                r#"
                SELECT rule, node_id, hostname, env, duration_sec, delivered, created_at
                FROM alert_events
                ORDER BY created_at DESC
                LIMIT $1
                "#,
                &[&limit],
            )
            .await?;

        Ok(rows
            .iter()
            .map(|r| {
                serde_json::json!({
                    "rule": r.get::<_, String>("rule"),
                    "node_id": r.get::<_, Option<uuid::Uuid>>("node_id"),
                    "hostname": r.get::<_, Option<String>>("hostname"),
                    "env": r.get::<_, Option<String>>("env"),
                    "duration_sec": r.get::<_, Option<i64>>("duration_sec"),
                    "delivered": r.get::<_, bool>("delivered"),
                    "at": r.get::<_, DateTime<Utc>>("created_at"),
                })
            })
            .collect())
    }

    /// Привязать чат владельца к подписке: алерты по его личным нодам уйдут
    /// туда, а не в наш общий чат.
    pub async fn set_alert_chat(
        &self,
        subscription_id: uuid::Uuid,
        chat_id: &str,
        enabled: bool,
    ) -> Result<()> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        client
            .execute(
                r#"
                INSERT INTO subscription_alert_chats (subscription_id, telegram_chat_id, enabled)
                VALUES ($1, $2, $3)
                ON CONFLICT (subscription_id) DO UPDATE
                    SET telegram_chat_id = EXCLUDED.telegram_chat_id,
                        enabled = EXCLUDED.enabled,
                        updated_at = now()
                "#,
                &[&subscription_id, &chat_id, &enabled],
            )
            .await?;

        Ok(())
    }

    /// Снять привязку: алерты по ноде больше не уходят владельцу.
    pub async fn clear_alert_chat(&self, subscription_id: uuid::Uuid) -> Result<bool> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let removed = client
            .execute(
                "DELETE FROM subscription_alert_chats WHERE subscription_id = $1",
                &[&subscription_id],
            )
            .await?;

        Ok(removed > 0)
    }

    /// Одна привязка — для ответа админ-ручки.
    pub async fn alert_chat(&self, subscription_id: uuid::Uuid) -> Result<Option<(String, bool)>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                "SELECT telegram_chat_id, enabled FROM subscription_alert_chats WHERE subscription_id = $1",
                &[&subscription_id],
            )
            .await?;

        Ok(rows.first().map(|r| {
            (
                r.get::<_, String>("telegram_chat_id"),
                r.get::<_, bool>("enabled"),
            )
        }))
    }

    /// Все включённые привязки: подписка → чат. Читается на каждом тике
    /// алерт-движка, поэтому только `enabled`.
    pub async fn load_alert_chats(&self) -> Result<std::collections::HashMap<uuid::Uuid, String>> {
        let mut manager = self.manager.lock().await;
        let client = manager.get_client().await?;

        let rows = client
            .query(
                "SELECT subscription_id, telegram_chat_id FROM subscription_alert_chats WHERE enabled",
                &[],
            )
            .await?;

        Ok(rows
            .iter()
            .map(|r| {
                (
                    r.get::<_, uuid::Uuid>("subscription_id"),
                    r.get::<_, String>("telegram_chat_id"),
                )
            })
            .collect())
    }
}
