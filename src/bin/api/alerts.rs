//! Правила оповещений: «нода пропала дольше N», «нода вернулась».
//!
//! Движок намеренно простой и живёт в api, потому что все нужные сигналы уже
//! здесь: `sys.heartbeat` по каждой ноде (MetricsStorage) и реестр нод.
//! Правило = данные (порог/окно/задержка), состояние держим в памяти, факты
//! срабатываний пишем в `alert_events`.
//!
//! Защита от шума:
//! - гистерезис: офлайн-алерт только когда нода молчит дольше `offline_threshold_sec`,
//!   отбой — после `recovery_grace_sec` стабильных heartbeat-ов;
//! - новые ноды не алертим: пока ноду видим меньше `new_node_grace_sec`, молчим;
//! - подавление повторов: не чаще `throttle_sec` на пару (нода, тип).

use std::collections::HashMap;
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use uuid::Uuid;

/// Настройки оповещений (`[alerts]` в config.toml).
#[derive(Clone, Debug, serde::Deserialize)]
pub struct AlertsConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Куда слать: токен бота и chat_id.
    #[serde(default)]
    pub telegram_bot_token: Option<String>,
    #[serde(default)]
    pub telegram_chat_id: Option<String>,
    /// Сколько нода должна молчать, чтобы считаться упавшей.
    #[serde(default = "default_offline_threshold")]
    pub offline_threshold_sec: u64,
    /// Сколько стабильных heartbeat-ов ждём для отбоя.
    #[serde(default = "default_recovery_grace")]
    pub recovery_grace_sec: u64,
    /// Ноду, которую видим меньше этого времени, не алертим.
    #[serde(default = "default_new_node_grace")]
    pub new_node_grace_sec: u64,
    /// Минимальный интервал между одинаковыми алертами по одной ноде.
    #[serde(default = "default_throttle")]
    pub throttle_sec: u64,
    /// Напоминание о группе выходов, которая всё ещё мертва: не чаще этого
    /// интервала. Используется, если лестница повторов пуста.
    #[serde(default = "default_exit_reminder")]
    pub exit_reminder_sec: u64,
    /// Сколько состояние группы выходов должно продержаться, чтобы о нём
    /// написали. Выход, который падает на 20 секунд и возвращается, — это
    /// переподнятие туннеля, а не авария: такие флапы живут только в журнале.
    #[serde(default = "default_exit_dwell")]
    pub exit_dwell_sec: u64,
    /// В группе не осталось ни одного живого выхода дольше этого времени —
    /// это уже не флап: письмо уходит мимо dwell.
    #[serde(default = "default_exit_no_exit")]
    pub exit_no_exit_sec: u64,
    /// Группа мертва дольше этого времени — письмо мимо dwell и дальше
    /// напоминания раз в час.
    #[serde(default = "default_exit_critical")]
    pub exit_critical_sec: u64,
    /// Тишина короче порога офлайна, но длиннее этого значения, считается «миганием».
    #[serde(default = "default_flap_gap")]
    pub flap_gap_sec: u64,
    /// Окно, за которое считаем мигания.
    #[serde(default = "default_flap_window")]
    pub flap_window_sec: u64,
    /// Сколько переходов offline↔online в окне считаем «нода мигает».
    #[serde(default = "default_flap_threshold")]
    pub flap_threshold: u64,
    /// Через сколько секунд офлайна шлём эскалацию.
    #[serde(default = "default_offline_long")]
    pub offline_long_sec: u64,
    /// Порог заполнения адресного бюджета шарда, проценты. Пиров больше, чем
    /// адресов, выдать нельзя — дальше новые юзеры получают `no_free_address`.
    #[serde(default = "default_shard_fill")]
    pub shard_fill_pct: f64,
    /// Ниже этого значения считаем, что шард разгрузился (гистерезис).
    #[serde(default = "default_shard_fill_reset")]
    pub shard_fill_reset_pct: f64,
    /// Порог CPU, выше которого копим время.
    #[serde(default = "default_cpu_threshold")]
    pub cpu_threshold_pct: f64,
    /// Сколько секунд держится высокая нагрузка, чтобы алертить.
    #[serde(default = "default_cpu_hold")]
    pub cpu_hold_sec: u64,
    /// Не чаще одного уведомления о смене маршрута на пару (нода, группа).
    /// 0 — не троттлить. При шторме переключений сообщения схлопываются.
    #[serde(default = "default_watchcat_switch_throttle")]
    pub watchcat_switch_throttle_sec: u64,
    /// То же для «перехват сломан»: на живых данных это самый шумный сигнал
    /// (~13 событий в час при здоровой ноде), поэтому окно длинное.
    #[serde(default = "default_watchcat_intercept_throttle")]
    pub watchcat_intercept_throttle_sec: u64,
    /// То же для «живых выходов не осталось». Само состояние длится минутами,
    /// и watchcat присылал его каждый тик: 180 сообщений за четыре минуты.
    /// Демон теперь шлёт один раз на эпизод, а здесь — страховка на случай
    /// старого демона или нескольких источников.
    #[serde(default = "default_watchcat_no_healthy_throttle")]
    pub watchcat_no_healthy_throttle_sec: u64,
    /// Ниже этого значения считаем, что нагрузка спала (гистерезис).
    #[serde(default = "default_cpu_reset")]
    pub cpu_reset_pct: f64,
    /// Порог заполнения диска, %.
    #[serde(default = "default_disk_threshold")]
    pub disk_threshold_pct: f64,
    /// Сколько секунд держится заполнение, чтобы алертить.
    #[serde(default = "default_disk_hold")]
    pub disk_hold_sec: u64,
    /// Ниже этого значения считаем, что место освободили (гистерезис).
    #[serde(default = "default_disk_reset")]
    pub disk_reset_pct: f64,
    /// База Telegram Bot API (можно подменить на прокси).
    #[serde(default = "default_api_base")]
    pub telegram_api_base: String,
    /// Envs, которые пишем только в лог и никогда не пушим в наш чат: это
    /// машины клиентов, а не наши. Сравнение по префиксу, поэтому
    /// `custompersonal` накрывает `custompersonal<uuid>`. Пустой список —
    /// пушим по всем env. Если у владельца привязан свой чат
    /// (`subscription_alert_chats`), алерт по его ноде уходит ему, а не нам.
    #[serde(default = "default_quiet_env_prefixes")]
    pub quiet_env_prefixes: Vec<String>,
    /// Белый список env, по которым вообще стоит будить: перечисляем то, что
    /// принадлежит продукту (core-шарды и премиум-слоты), а не весь парк.
    /// Сравнение по префиксу (`0001` ловит `0001`, `premium` — `premium0007`).
    /// Пустой список — старое поведение, пушим по всем env.
    #[serde(default)]
    pub envs: Vec<String>,
    /// Лестница повторов для ноды, которая всё ещё лежит: первый алерт уходит
    /// сразу, дальше — не раньше чем через первый интервал, затем следующий и
    /// так до последнего, который повторяется вечно. По умолчанию
    /// 1 ч → 6 ч → 12 ч → 24 ч, дальше раз в сутки. Пусто — берётся
    /// `throttle_sec`.
    #[serde(default = "default_throttle_schedule")]
    pub throttle_schedule_sec: Vec<u64>,
    /// Тумблеры каналов. Каналы независимы: работают оба, если оба включены
    /// и настроены.
    #[serde(default = "default_true")]
    pub telegram_enabled: bool,
    /// Почта для оповещений: второй канал, не замена телеграму.
    #[serde(default)]
    pub email: Option<AlertEmailConfig>,
}

/// SMTP для оповещений по почте (`[alerts.email]`).
#[derive(Clone, Debug, serde::Deserialize)]
pub struct AlertEmailConfig {
    /// Тумблер только для почты: позволяет выключить её, не стирая SMTP.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub smtp_host: String,
    /// 587 для STARTTLS, 465 для неявного TLS.
    #[serde(default = "default_smtp_port")]
    pub smtp_port: u16,
    pub username: String,
    pub password: String,
    pub from: String,
    /// Получатели.
    #[serde(default)]
    pub to: Vec<String>,
    /// `starttls` (587), `tls` (465) или `none`. По умолчанию `starttls`.
    #[serde(default = "default_smtp_tls")]
    pub tls: String,
}

fn default_watchcat_switch_throttle() -> u64 {
    120
}

fn default_watchcat_intercept_throttle() -> u64 {
    1800
}

fn default_watchcat_no_healthy_throttle() -> u64 {
    600
}

fn default_offline_threshold() -> u64 {
    600
}
fn default_recovery_grace() -> u64 {
    120
}
fn default_new_node_grace() -> u64 {
    600
}
fn default_throttle() -> u64 {
    1800
}
/// Лестница повторов по лежащей ноде: 1 ч → 6 ч → 12 ч → 24 ч, дальше 24 ч.
fn default_throttle_schedule() -> Vec<u64> {
    vec![3600, 21_600, 43_200, 86_400]
}
/// 30 минут: напоминание по всё ещё мёртвой группе без повторов на каждый тик.
fn default_exit_reminder() -> u64 {
    1800
}
/// 10 минут: столько должна продержаться авария выхода, чтобы стать письмом.
fn default_exit_dwell() -> u64 {
    600
}
/// 2 минуты без единого живого выхода — трафик группы некуда везти.
fn default_exit_no_exit() -> u64 {
    120
}
/// 2 часа мёртвой группы — дальше это авария, а не переподнятие туннеля.
fn default_exit_critical() -> u64 {
    7200
}
fn default_offline_long() -> u64 {
    3600
}
fn default_disk_threshold() -> f64 {
    90.0
}
fn default_disk_hold() -> u64 {
    900
}
fn default_disk_reset() -> f64 {
    85.0
}
fn default_shard_fill() -> f64 {
    85.0
}

fn default_shard_fill_reset() -> f64 {
    75.0
}

fn default_cpu_threshold() -> f64 {
    85.0
}
fn default_cpu_hold() -> u64 {
    600
}
fn default_cpu_reset() -> f64 {
    70.0
}
fn default_flap_gap() -> u64 {
    120
}
fn default_flap_window() -> u64 {
    3600
}
fn default_flap_threshold() -> u64 {
    3
}
fn default_api_base() -> String {
    "https://api.telegram.org".to_string()
}
fn default_true() -> bool {
    true
}
fn default_quiet_env_prefixes() -> Vec<String> {
    vec!["personal".to_string(), "custompersonal".to_string()]
}
fn default_smtp_port() -> u16 {
    587
}
fn default_smtp_tls() -> String {
    "starttls".to_string()
}

impl AlertsConfig {
    /// Правила exit-алертов: dwell и лестница повторов (та же, что у нод).
    pub fn exit_policy(&self) -> ExitPolicy<'_> {
        ExitPolicy {
            dwell_sec: self.exit_dwell_sec,
            reminder_sec: self.exit_reminder_sec,
            ladder: &self.throttle_schedule_sec,
        }
    }
}

impl Default for AlertsConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            telegram_bot_token: None,
            telegram_chat_id: None,
            offline_threshold_sec: default_offline_threshold(),
            recovery_grace_sec: default_recovery_grace(),
            new_node_grace_sec: default_new_node_grace(),
            throttle_sec: default_throttle(),
            exit_reminder_sec: default_exit_reminder(),
            exit_dwell_sec: default_exit_dwell(),
            exit_no_exit_sec: default_exit_no_exit(),
            exit_critical_sec: default_exit_critical(),
            offline_long_sec: default_offline_long(),
            disk_threshold_pct: default_disk_threshold(),
            disk_hold_sec: default_disk_hold(),
            disk_reset_pct: default_disk_reset(),
            watchcat_switch_throttle_sec: 120,
            watchcat_intercept_throttle_sec: 1800,
            watchcat_no_healthy_throttle_sec: 600,
            shard_fill_pct: default_shard_fill(),
            shard_fill_reset_pct: default_shard_fill_reset(),
            cpu_threshold_pct: default_cpu_threshold(),
            cpu_hold_sec: default_cpu_hold(),
            cpu_reset_pct: default_cpu_reset(),
            flap_gap_sec: default_flap_gap(),
            flap_window_sec: default_flap_window(),
            flap_threshold: default_flap_threshold(),
            telegram_api_base: default_api_base(),
            quiet_env_prefixes: default_quiet_env_prefixes(),
            envs: Vec::new(),
            throttle_schedule_sec: default_throttle_schedule(),
            telegram_enabled: true,
            email: None,
        }
    }
}

impl AlertsConfig {
    /// Telegram включён и настроен (токен и чат).
    pub fn telegram_ready(&self) -> bool {
        self.telegram_enabled
            && self.telegram_bot_token.is_some()
            && self.telegram_chat_id.is_some()
    }

    /// Почта включена и настроена (SMTP-блок и хотя бы один получатель).
    pub fn email_ready(&self) -> bool {
        self.email
            .as_ref()
            .map(|e| e.enabled && !e.to.is_empty())
            .unwrap_or(false)
    }

    /// Оповещения реально могут доставляться: включены и есть хотя бы один
    /// настроенный канал. Каналы независимы — работают все, что настроены.
    pub fn can_deliver(&self) -> bool {
        self.enabled && (self.telegram_ready() || self.email_ready())
    }

    /// Env, по которому нельзя будить людей: машина клиента, а не наша.
    /// Такие события пишем в журнал и в `alert_events`, но не пушим.
    pub fn is_quiet_env(&self, env: &str) -> bool {
        self.quiet_env_prefixes
            .iter()
            .any(|p| !p.is_empty() && env.starts_with(p.as_str()))
    }

    /// Env вообще входит в те, за которые мы отвечаем как за продукт.
    /// Пустой список — старое поведение (будим по всем).
    pub fn env_allowed(&self, env: &str) -> bool {
        if self.envs.is_empty() {
            return true;
        }
        self.envs
            .iter()
            .any(|p| !p.is_empty() && env.starts_with(p.as_str()))
    }

    /// Через сколько секунд после `sent`-го письма можно писать снова, пока
    /// нода не поднялась. Первый повтор — через первый интервал лестницы,
    /// последний элемент повторяется до отбоя.
    pub fn repeat_interval_sec(&self, sent: u64) -> u64 {
        if self.throttle_schedule_sec.is_empty() {
            return self.throttle_sec;
        }
        let idx = sent.saturating_sub(1) as usize;
        let idx = idx.min(self.throttle_schedule_sec.len() - 1);
        self.throttle_schedule_sec[idx].max(60)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AlertKind {
    NodeOffline,
    NodeRecovered,
    /// Нода лежит дольше часа — эскалация к обычному node_offline.
    NodeOfflineLong,
    /// Нода мигает: много переходов за окно (короткие обрывы, не ловимые порогом).
    NodeFlapping,
    /// CPU держится выше порога дольше заданного времени.
    NodeCpuHigh,
    /// Раздел диска заполнен выше порога дольше заданного времени.
    NodeDiskHigh,
    /// Адресный бюджет шарда почти исчерпан: скоро новые пиры получат 503.
    ShardFillHigh,
}

impl AlertKind {
    /// Same circle the message body uses, so the mailbox list and the text
    /// agree at a glance.
    pub fn emoji(&self) -> &'static str {
        match self {
            Self::NodeOffline => "🔴",
            Self::NodeOfflineLong => "🚨",
            Self::NodeRecovered => "🟢",
            Self::NodeFlapping => "🟠",
            Self::NodeCpuHigh => "🔥",
            Self::NodeDiskHigh => "💾",
            Self::ShardFillHigh => "📦",
        }
    }

    /// Short Russian label for the mail subject: the on-call person should see
    /// what happened without opening the thread.
    pub fn label_ru(&self) -> &'static str {
        match self {
            Self::NodeOffline => "офлайн",
            Self::NodeOfflineLong => "лежит > 1 ч",
            Self::NodeRecovered => "снова онлайн",
            Self::NodeFlapping => "мигает",
            Self::NodeCpuHigh => "CPU",
            Self::NodeDiskHigh => "диск",
            Self::ShardFillHigh => "шард",
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::NodeOffline => "node_offline",
            Self::NodeOfflineLong => "node_offline_long",
            Self::NodeRecovered => "node_recovered",
            Self::NodeFlapping => "node_flapping",
            Self::NodeCpuHigh => "node_cpu_high",
            Self::NodeDiskHigh => "node_disk_high",
            Self::ShardFillHigh => "shard_fill_high",
        }
    }

    /// Разбор имени правила из `alert_events` обратно в тип.
    pub fn from_rule(rule: &str) -> Option<Self> {
        Some(match rule {
            "node_offline" => Self::NodeOffline,
            "node_offline_long" => Self::NodeOfflineLong,
            "node_recovered" => Self::NodeRecovered,
            "node_flapping" => Self::NodeFlapping,
            "node_cpu_high" => Self::NodeCpuHigh,
            "node_disk_high" => Self::NodeDiskHigh,
            "shard_fill_high" => Self::ShardFillHigh,
            _ => return None,
        })
    }
}

/// Что движок решил сделать на этом тике.
#[derive(Debug, Clone, PartialEq)]
pub enum Decision {
    /// Ничего не делаем.
    Idle,
    /// Сработало правило: надо отправить и записать.
    Fire {
        kind: AlertKind,
        node_id: Uuid,
        hostname: String,
        env: String,
        /// Сколько секунд нода молчит (для офлайна) или была в алерте (для отбоя).
        duration_sec: i64,
        /// Уточнение для сообщения (раздел диска, значение).
        detail: Option<String>,
    },
}

fn throttled(track: &NodeTrack, kind: &AlertKind, now: Instant, throttle_sec: u64) -> bool {
    track
        .last_sent
        .get(kind.as_str())
        .map(|at| now.duration_since(*at).as_secs() < throttle_sec)
        .unwrap_or(false)
}

#[derive(Debug, Clone)]
struct NodeTrack {
    /// Когда мы впервые увидели ноду в этом процессе.
    first_seen: Instant,
    /// Когда нода начала молчать (None — heartbeat свежий).
    offline_since: Option<Instant>,
    /// Когда heartbeat снова стал свежим (для отбоя).
    ok_since: Option<Instant>,
    /// Уже отправили «офлайн» и ждём отбоя.
    alerted: bool,
    /// Последние переходы offline↔online (для правила «мигает»).
    transitions: std::collections::VecDeque<Instant>,
    /// Последнее наблюдённое состояние: true = онлайн.
    last_online: Option<bool>,
    /// Уже отправили алерт «мигает» и ждём, пока окно очистится.
    flap_alerted: bool,
    /// Сейчас длится эпизод тишины (чтобы не считать его много раз).
    hiccup_active: bool,
    /// Уже отправили эскалацию «лежит больше часа».
    long_alerted: bool,
    /// Последний отправленный алерт по типу — для подавления повторов.
    last_sent: HashMap<&'static str, Instant>,
}

impl NodeTrack {
    fn new(now: Instant) -> Self {
        Self {
            first_seen: now,
            offline_since: None,
            ok_since: None,
            alerted: false,
            transitions: std::collections::VecDeque::new(),
            last_online: None,
            flap_alerted: false,
            hiccup_active: false,
            long_alerted: false,
            last_sent: HashMap::new(),
        }
    }
}

/// Чистая логика правил — без побочных эффектов, чтобы её можно было тестировать.
pub struct AlertsEngine {
    cfg: AlertsConfig,
    nodes: HashMap<Uuid, NodeTrack>,
    /// Состояние правила CPU: когда нагрузка поднялась и отправлен ли алерт.
    cpu: HashMap<Uuid, CpuTrack>,
    /// Состояние правила диска: (нода, раздел) → с какого момента заполнен.
    disks: HashMap<(Uuid, String), CpuTrack>,
    /// Последний uptime ноды — для обнаружения перезапусков.
    restarts: HashMap<Uuid, RestartTrack>,
    /// Состояние правила «шард заполнен»: shard → с какого момента выше порога.
    shards: HashMap<String, CpuTrack>,
}

/// Перезапуски ноды по метрике sys.uptime (ловит короткие мигания 10–48 с).
#[derive(Debug, Clone)]
struct RestartTrack {
    last_uptime: f64,
    count: u32,
    window_start: Instant,
    alerted: bool,
}

#[derive(Debug, Clone)]
struct CpuTrack {
    high_since: std::time::Instant,
    alerted: bool,
}

impl AlertsEngine {
    pub fn new(cfg: AlertsConfig) -> Self {
        Self {
            cfg,
            nodes: HashMap::new(),
            cpu: HashMap::new(),
            disks: HashMap::new(),
            restarts: HashMap::new(),
            shards: HashMap::new(),
        }
    }

    /// Правило «адреса шарда кончаются».
    ///
    /// Пиры — единственный ресурс, который реально кончается: на 100% бюджета
    /// новые юзеры получают `no_free_address`. Правило срабатывает один раз на
    /// эпизод и сбрасывается, когда заполнение падает ниже reset-порога.
    pub fn observe_shard_fill(
        &mut self,
        shard: &str,
        title: Option<String>,
        used: u64,
        budget: u64,
    ) -> Option<Decision> {
        if budget == 0 {
            return None;
        }
        let pct = 100.0 * used as f64 / budget as f64;
        let threshold = self.cfg.shard_fill_pct;
        let reset = self.cfg.shard_fill_reset_pct.min(threshold - 1.0);
        let now = Instant::now();

        let track = self.shards.entry(shard.to_string()).or_insert(CpuTrack {
            high_since: now,
            alerted: false,
        });
        if pct >= threshold {
            if track.alerted {
                return None;
            }
            track.alerted = true;
            return Some(Decision::Fire {
                kind: AlertKind::ShardFillHigh,
                // A shard is not a node: the id is only used for dedupe keys
                // elsewhere, and the message is routed by `env`.
                node_id: Uuid::nil(),
                hostname: title.unwrap_or_else(|| shard.to_string()),
                env: shard.to_string(),
                duration_sec: 0,
                detail: Some(format!("{used} из {budget} адресов ({pct:.0}%)")),
            });
        }
        if pct < reset {
            self.shards.remove(shard);
        }
        None
    }

    /// Один тик по одной ноде.
    ///
    /// `last_heartbeat_ms` — метка последнего `sys.heartbeat` (None, если нода
    /// ещё не присылала метрик вообще).
    pub fn observe(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        last_heartbeat_ms: Option<i64>,
        now_ms: i64,
    ) -> Decision {
        let now = Instant::now();
        // читаем настройки заранее: дальше занимаем self.nodes мутабельно
        let throttle_sec = self.cfg.throttle_sec;
        let new_node_grace = self.cfg.new_node_grace_sec;
        let flap_window = Duration::from_secs(self.cfg.flap_window_sec);
        let flap_threshold = self.cfg.flap_threshold.max(2) as usize;
        let flap_gap_sec = self.cfg.flap_gap_sec.max(60) as i64;
        let track = self
            .nodes
            .entry(node_id)
            .or_insert_with(|| NodeTrack::new(now));

        // Нода, которую мы видим впервые и которая ещё не отчитывалась, —
        // это «новая нода» или нода в процессе регистрации: молчим.
        let seen_for = now.duration_since(track.first_seen);
        let new_node = seen_for < Duration::from_secs(new_node_grace);

        let Some(last_ms) = last_heartbeat_ms else {
            return Decision::Idle;
        };

        let silence_sec = (now_ms - last_ms) / 1000;
        let offline = silence_sec >= self.cfg.offline_threshold_sec as i64;

        // Правило «нода мигает»: эпизоды тишины длиннее flap_gap_sec, но короче
        // порога офлайна. Именно такие обрывы не видит правило node_offline.
        if silence_sec >= flap_gap_sec {
            if !track.hiccup_active {
                track.hiccup_active = true;
                track.transitions.push_back(now);
                while let Some(front) = track.transitions.front() {
                    if now.duration_since(*front) > flap_window {
                        track.transitions.pop_front();
                    } else {
                        break;
                    }
                }
                if track.transitions.len() < flap_threshold {
                    track.flap_alerted = false;
                }
                if track.transitions.len() >= flap_threshold && !track.flap_alerted && !new_node {
                    track.flap_alerted = true;
                    let count = track.transitions.len() as i64;
                    return Decision::Fire {
                        kind: AlertKind::NodeFlapping,
                        node_id,
                        hostname: hostname.to_string(),
                        env: env.to_string(),
                        duration_sec: count,
                        detail: None,
                    };
                }
            }
        } else if silence_sec * 2 < flap_gap_sec {
            track.hiccup_active = false;
        }

        if offline {
            track.ok_since = None;
            let since = *track.offline_since.get_or_insert(now);
            let offline_for = now.duration_since(since).as_secs() as i64;

            // Эскалация: нода лежит дольше часа — отдельное сообщение,
            // чтобы 10-минутный алерт не потерялся в потоке.
            let silence = silence_sec.max(offline_for);
            if track.alerted
                && !track.long_alerted
                && !new_node
                && silence >= self.cfg.offline_long_sec.max(600) as i64
            {
                track.long_alerted = true;
                return Decision::Fire {
                    kind: AlertKind::NodeOfflineLong,
                    node_id,
                    hostname: hostname.to_string(),
                    env: env.to_string(),
                    duration_sec: silence,
                    detail: None,
                };
            }

            if track.alerted || new_node {
                return Decision::Idle;
            }
            // Порог уже выдержан фактическим молчанием heartbeat-а.
            if throttled(track, &AlertKind::NodeOffline, now, throttle_sec) {
                return Decision::Idle;
            }
            track.alerted = true;
            track.last_sent.insert(AlertKind::NodeOffline.as_str(), now);
            return Decision::Fire {
                kind: AlertKind::NodeOffline,
                node_id,
                hostname: hostname.to_string(),
                env: env.to_string(),
                duration_sec: silence_sec.max(offline_for),
                detail: None,
            };
        }

        // Heartbeat свежий.
        // Молчание закончилось: длину простоя считаем ДО сброса отметки, иначе
        // в письме о возврате окажется время стабильности (grace), а не то,
        // сколько машина реально лежала.
        let downtime = track
            .offline_since
            .map(|t| now.duration_since(t).as_secs() as i64)
            .unwrap_or(0);
        track.offline_since = None;
        if !track.alerted {
            return Decision::Idle;
        }

        let ok_since = *track.ok_since.get_or_insert(now);
        let stable_for = now.duration_since(ok_since).as_secs();
        if stable_for < self.cfg.recovery_grace_sec {
            return Decision::Idle;
        }

        track.alerted = false;
        track.long_alerted = false;
        track.ok_since = None;
        Decision::Fire {
            kind: AlertKind::NodeRecovered,
            node_id,
            hostname: hostname.to_string(),
            env: env.to_string(),
            duration_sec: downtime.max(stable_for as i64),
            detail: None,
        }
    }

    /// Правило CPU: держится выше порога дольше `cpu_hold_sec`.
    ///
    /// Состояние копим сами (хранилище метрик отдаёт только последнее значение),
    /// поэтому после рестарта api отсчёт начинается заново — это осознанно.
    pub fn observe_cpu(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        cpu_pct: Option<f64>,
    ) -> Decision {
        self.observe_cpu_at(node_id, hostname, env, cpu_pct, Instant::now())
    }

    fn observe_cpu_at(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        cpu_pct: Option<f64>,
        now: Instant,
    ) -> Decision {
        let Some(cpu) = cpu_pct else {
            return Decision::Idle;
        };
        let hold = Duration::from_secs(self.cfg.cpu_hold_sec.max(60));
        let threshold = self.cfg.cpu_threshold_pct;
        let reset = self.cfg.cpu_reset_pct.min(threshold - 1.0);

        if cpu >= threshold {
            let track = self.cpu.entry(node_id).or_insert(CpuTrack {
                high_since: now,
                alerted: false,
            });
            if track.alerted {
                return Decision::Idle;
            }
            let held = now.duration_since(track.high_since);
            if held >= hold {
                track.alerted = true;
                return Decision::Fire {
                    kind: AlertKind::NodeCpuHigh,
                    node_id,
                    hostname: hostname.to_string(),
                    env: env.to_string(),
                    duration_sec: held.as_secs() as i64,
                    detail: None,
                };
            }
        } else if cpu < reset {
            // нагрузка спала — сбрасываем накопление
            self.cpu.remove(&node_id);
        }

        Decision::Idle
    }

    /// Правило диска: раздел заполнен выше порога дольше `disk_hold_sec`.
    pub fn observe_disk(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        disks: &[(String, f64)],
    ) -> Option<Decision> {
        self.observe_disk_at(node_id, hostname, env, disks, Instant::now())
    }

    fn observe_disk_at(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        disks: &[(String, f64)],
        now: Instant,
    ) -> Option<Decision> {
        let hold = Duration::from_secs(self.cfg.disk_hold_sec.max(60));
        let threshold = self.cfg.disk_threshold_pct;
        let reset = self.cfg.disk_reset_pct.min(threshold - 1.0);
        let mut fire = None;

        for (mount, pct) in disks {
            let key = (node_id, mount.clone());
            if *pct >= threshold {
                let track = self.disks.entry(key).or_insert(CpuTrack {
                    high_since: now,
                    alerted: false,
                });
                if track.alerted {
                    continue;
                }
                let held = now.duration_since(track.high_since);
                if held >= hold {
                    track.alerted = true;
                    fire = Some(Decision::Fire {
                        kind: AlertKind::NodeDiskHigh,
                        node_id,
                        hostname: hostname.to_string(),
                        env: env.to_string(),
                        duration_sec: held.as_secs() as i64,
                        detail: Some(format!("{mount}: {}", pct.round())),
                    });
                }
            } else if *pct < reset {
                self.disks.remove(&key);
            }
        }

        fire
    }

    /// Правило перезапусков: uptime уменьшился → нода перезапускалась.
    ///
    /// Это единственный сигнал, который ловит короткие мигания (10–48 с):
    /// тишина такого размера неотличима от штатного интервала heartbeat-а.
    pub fn observe_restarts(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        uptime_sec: Option<f64>,
    ) -> Decision {
        self.observe_restarts_at(node_id, hostname, env, uptime_sec, Instant::now())
    }

    fn observe_restarts_at(
        &mut self,
        node_id: Uuid,
        hostname: &str,
        env: &str,
        uptime_sec: Option<f64>,
        now: Instant,
    ) -> Decision {
        let Some(uptime) = uptime_sec else {
            return Decision::Idle;
        };
        let window = Duration::from_secs(self.cfg.flap_window_sec);
        let threshold = self.cfg.flap_threshold.max(2);

        let track = match self.restarts.get_mut(&node_id) {
            Some(t) => t,
            None => {
                self.restarts.insert(
                    node_id,
                    RestartTrack {
                        last_uptime: uptime,
                        count: 0,
                        window_start: now,
                        alerted: false,
                    },
                );
                return Decision::Idle;
            }
        };

        // Перезапуск: аптайм упал существенно (не путаем с округлением).
        let restarted = uptime + 5.0 < track.last_uptime;
        track.last_uptime = uptime;
        if !restarted {
            return Decision::Idle;
        }

        if now.duration_since(track.window_start) > window {
            track.count = 0;
            track.window_start = now;
            track.alerted = false;
        }
        track.count += 1;
        let count = track.count;
        if track.alerted || u64::from(count) < threshold {
            return Decision::Idle;
        }
        track.alerted = true;
        Decision::Fire {
            kind: AlertKind::NodeFlapping,
            node_id,
            hostname: hostname.to_string(),
            env: env.to_string(),
            duration_sec: count as i64,
            detail: Some(format!("перезапусков за окно: {count}")),
        }
    }

    /// Затравка состояния из PG после старта процесса.
    ///
    /// Без неё правило не видит ноды, которые молчат с прошлого запуска:
    /// хранилище метрик живёт в памяти и после рестарта пустое.
    pub fn seed(&mut self, node_id: Uuid, already_alerted: bool) {
        let now = Instant::now();
        let grace = Duration::from_secs(self.cfg.new_node_grace_sec);
        let track = self
            .nodes
            .entry(node_id)
            .or_insert_with(|| NodeTrack::new(now));
        // нода нам известна давно — грейс «новой ноды» на неё не действует
        track.first_seen = now.checked_sub(grace).unwrap_or(now);
        track.alerted = already_alerted;
        if already_alerted {
            track.offline_since = Some(now);
        }
    }

    /// Уже отправляли алерт по этой ноде (и отбоя не было).
    pub fn is_alerted(&self, node_id: &Uuid) -> bool {
        self.nodes.get(node_id).map(|t| t.alerted).unwrap_or(false)
    }

    /// Убирает состояние по нодам, которых больше нет в реестре.
    pub fn retain_nodes(&mut self, alive: &[Uuid]) {
        self.nodes.retain(|id, _| alive.contains(id));
    }
}

/// Отправка в Telegram. Ошибки не содержат токена.
pub async fn send_telegram(
    client: &reqwest::Client,
    api_base: &str,
    token: &str,
    chat_id: &str,
    text: &str,
) -> Result<(), String> {
    let url = format!("{}/bot{token}/sendMessage", api_base.trim_end_matches('/'));
    let response = client
        .post(&url)
        .json(&serde_json::json!({
            "chat_id": chat_id,
            "text": text,
            "disable_web_page_preview": true,
        }))
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| format!("telegram request failed: {e}"))?;

    if !response.status().is_success() {
        let code = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        let short: String = body.chars().take(200).collect();
        return Err(format!("telegram http {code}: {short}"));
    }

    Ok(())
}

/// Что ответил каждый канал. `None` — канал не выбран в конфиге.
#[derive(Debug, Default, Clone, Copy)]
pub struct NotifyReport {
    pub telegram: Option<bool>,
    pub email: Option<bool>,
}

impl NotifyReport {
    /// Хотя бы один канал принял сообщение.
    pub fn delivered(&self) -> bool {
        self.telegram == Some(true) || self.email == Some(true)
    }

    /// Каналы, которые пытались доставить (для ответа админ-ручки).
    pub fn as_json(&self) -> serde_json::Value {
        serde_json::json!({
            "telegram": self.telegram,
            "email": self.email,
            "delivered": self.delivered(),
        })
    }
}

/// Чей это личный env: `custompersonal<uuid>` (как в базе) или
/// `personal<uuid>` (как ноду видит админка). UUID приходит без дефисов,
/// поэтому собираем его обратно и только потом парсим.
pub fn personal_owner(env: &str) -> Option<Uuid> {
    let raw = env
        .strip_prefix("custompersonal")
        .or_else(|| env.strip_prefix("personal"))?;
    if raw.len() != 32 || !raw.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let dashed = format!(
        "{}-{}-{}-{}-{}",
        &raw[0..8],
        &raw[8..12],
        &raw[12..16],
        &raw[16..20],
        &raw[20..32]
    );
    Uuid::parse_str(&dashed).ok()
}

/// Отправка в конкретный чат — для алертов по личным нодам: они уходят
/// владельцу, а не в наш общий чат.
pub async fn send_to_telegram_chat(
    cfg: &AlertsConfig,
    client: &reqwest::Client,
    chat_id: &str,
    text: &str,
) -> bool {
    if !cfg.telegram_enabled {
        return false;
    }
    let Some(token) = cfg.telegram_bot_token.as_deref() else {
        return false;
    };
    match send_telegram(client, &cfg.telegram_api_base, token, chat_id, text).await {
        Ok(()) => true,
        Err(e) => {
            tracing::error!("alerts: telegram delivery to {chat_id} failed: {e}");
            false
        }
    }
}

/// Тема письма постоянна для одного хоста: почтовый клиент собирает алерты
/// по этому хосту в один тред, а само правило (офлайн / вернулась / мигает)
/// остаётся в теле. IP в теме смысла не имеет — их и так видно в тексте.
pub fn email_subject(hostname: &str) -> String {
    format!("[FRKN] {}", hostname.trim())
}

/// Subject with the state: `[FRKN] ee.frkn.org — офлайн`. The subject used to
/// be host-only so every alert of one node landed in a single thread, but then
/// the mailbox list said nothing and the message had to be opened to see what
/// happened. The cost is one thread per (node, state) instead of per node —
/// `References` still points at the per-host root, so clients that thread on
/// headers keep them next to each other.
pub fn email_subject_state(hostname: &str, emoji: &str, state: &str) -> String {
    let host = hostname.trim();
    let state = state.trim();
    let emoji = emoji.trim();
    match (emoji.is_empty(), state.is_empty()) {
        (false, false) => format!("[FRKN] {emoji} {host} — {state}"),
        (false, true) => format!("[FRKN] {emoji} {host}"),
        (true, false) => format!("[FRKN] {host} — {state}"),
        (true, true) => email_subject(host),
    }
}

/// Хост, безопасный для заголовков письма: только буквы, цифры, точка, дефис
/// и подчёркивание. Всё остальное выбрасываем, чтобы не собрать битый заголовок.
fn header_token(hostname: &str) -> String {
    let token: String = hostname
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-' || *c == '_')
        .collect();
    if token.is_empty() {
        "unknown".to_string()
    } else {
        token
    }
}

/// Корень треда для хоста: один и тот же у всех его алертов, поэтому клиенты,
/// которые смотрят на `References`, тоже собирают их вместе.
fn thread_root(hostname: &str) -> String {
    format!("<frkn-alerts-{}@frkn.org>", header_token(hostname))
}

/// Отправка во все настроенные каналы сразу: телеграм и почта независимы,
/// алерт уходит в каждый, который есть в конфиге.
pub async fn notify(
    cfg: &AlertsConfig,
    client: &reqwest::Client,
    subject: &str,
    host: &str,
    text: &str,
) -> bool {
    notify_report(cfg, client, subject, host, text)
        .await
        .delivered()
}

/// То же, но с результатом по каждому каналу — для админской «проверить
/// алерты» ручки, чтобы было видно, что именно не дошло.
pub async fn notify_report(
    cfg: &AlertsConfig,
    client: &reqwest::Client,
    subject: &str,
    host: &str,
    text: &str,
) -> NotifyReport {
    let mut report = NotifyReport::default();

    if cfg.telegram_ready() {
        let token = cfg.telegram_bot_token.as_deref().unwrap_or_default();
        let chat = cfg.telegram_chat_id.as_deref().unwrap_or_default();
        match send_telegram(client, &cfg.telegram_api_base, token, chat, text).await {
            Ok(()) => report.telegram = Some(true),
            Err(e) => {
                tracing::error!("alerts: telegram delivery failed: {e}");
                report.telegram = Some(false);
            }
        }
    }

    if let Some(email) = cfg.email.as_ref().filter(|e| e.enabled) {
        match send_email(email, subject, host, text).await {
            Ok(()) => report.email = Some(true),
            Err(e) => {
                tracing::error!("alerts: email delivery failed: {e}");
                report.email = Some(false);
            }
        }
    }

    report
}

// ---------------------------------------------------------------------------------------------
// Exit-health alerts (группы выходов ru/ai/gov/…)
//
// События приходят из watchdog'ов на нодах (они видят туннели и exit IP), а
// почтовый канал и дедупликация живут здесь: SMTP-креденшелов на нодах нет.
// Контракт: нода сообщает текущее состояние группы, api решает, писать ли
// письмо. Переход шлётся сразу, повтор того же состояния — не чаще
// `exit_reminder_sec`, поэтому тик watchdog'а (10 с) письма не размножает.
// ---------------------------------------------------------------------------------------------

/// Состояние группы выходов, как его видит watchdog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitEvent {
    /// Все выходы группы мертвы: трафик группы заблокирован (fail-closed).
    Dead,
    /// Primary мёртв, secondary везёт трафик.
    Degraded,
    /// Группа вернулась к нормальному выходу.
    Recovered,
}

impl ExitEvent {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "exit_dead" | "dead" => Some(Self::Dead),
            "exit_degraded" | "degraded" => Some(Self::Degraded),
            "exit_recovered" | "recovered" => Some(Self::Recovered),
            _ => None,
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Dead => "exit_dead",
            Self::Degraded => "exit_degraded",
            Self::Recovered => "exit_recovered",
        }
    }

    pub fn emoji(&self) -> &'static str {
        match self {
            Self::Dead => "⛔",
            Self::Degraded => "🟡",
            Self::Recovered => "🟢",
        }
    }

    pub fn label_ru(&self) -> &'static str {
        match self {
            Self::Dead => "выход мёртв",
            Self::Degraded => "выход деградировал",
            Self::Recovered => "выход восстановлен",
        }
    }
}

/// Одна проба выхода в сообщении ноды.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ExitProbe {
    #[serde(default)]
    pub iface: String,
    /// `primary` | `secondary`.
    #[serde(default)]
    pub role: String,
    /// Какой exit IP ждали (из /etc/frkn/<group>-exit.conf).
    #[serde(default)]
    pub expected_ip: String,
    /// Что реально ответил эхо-сервис; `None`/пусто — ответа не было.
    #[serde(default)]
    pub observed_ip: Option<String>,
    #[serde(default)]
    pub alive: bool,
    #[serde(default)]
    pub handshake_age_sec: Option<i64>,
}

/// Что решила дедупликация.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitDecision {
    /// Письмо уходит; `reminder` — это повтор по всё ещё мёртвой группе.
    Send { reminder: bool },
    /// Молчим, причина в тексте ответа ручки.
    Suppress(&'static str),
}

#[derive(Debug, Clone)]
struct ExitTrack {
    /// Что watchdog прислал последним (не то, о чём мы написали).
    observed: ExitEvent,
    /// Когда это наблюдаемое состояние началось по часам watchdog'а.
    observed_since: DateTime<Utc>,
    /// Состояние, о котором ушло письмо. `None` — письма ещё не было.
    emailed: Option<ExitEvent>,
    /// Когда ушло последнее письмо (UTC: переживает сид из БД).
    sent_at: DateTime<Utc>,
    /// Начало текущего эпизода (для «мертва N мин»).
    episode_start: DateTime<Utc>,
    /// Сколько писем ушло в этом эпизоде — индекс лестницы повторов.
    sent: u64,
}

/// Правила, по которым exit-событие превращается в письмо.
///
/// `dwell_sec` — сколько состояние должно продержаться, чтобы о нём вообще
/// стоило писать: выход, который падает на 20 секунд и возвращается, — это шум
/// переподнятия туннеля, а не авария. `ladder` — интервалы напоминаний по
/// всё ещё мёртвой группе (1 ч → 6 ч → 12 ч → 24 ч → раз в сутки).
#[derive(Debug, Clone, Copy)]
pub struct ExitPolicy<'a> {
    pub dwell_sec: u64,
    pub reminder_sec: u64,
    pub ladder: &'a [u64],
}

impl<'a> ExitPolicy<'a> {
    fn interval_for(&self, sent: u64) -> u64 {
        if self.ladder.is_empty() {
            return self.reminder_sec;
        }
        let idx = sent.saturating_sub(1) as usize;
        self.ladder[idx.min(self.ladder.len() - 1)]
    }
}

/// Состояние дедупликации по паре (группа, нода). В памяти процесса; после
/// рестарта подтягивается из `alert_events` (см. `seed`), чтобы письмо не
/// ушло заново только из-за перезапуска api.
#[derive(Debug, Default)]
pub struct ExitDedupe {
    map: HashMap<(String, String), ExitTrack>,
    /// Потолок числа пар: групп и нод мало, но карта не должна расти вечно.
    cap: usize,
}

impl ExitDedupe {
    pub fn new() -> Self {
        Self {
            map: HashMap::new(),
            cap: 256,
        }
    }

    pub fn contains(&self, group: &str, node: &str) -> bool {
        self.map
            .contains_key(&(group.to_string(), node.to_string()))
    }

    /// Восстановить состояние из истории: api перезапустился посреди аварии.
    pub fn seed(&mut self, group: &str, node: &str, event: ExitEvent, sent_at: DateTime<Utc>) {
        let emailed = match event {
            ExitEvent::Recovered => None,
            _ => Some(event),
        };
        self.map.insert(
            (group.to_string(), node.to_string()),
            ExitTrack {
                observed: event,
                observed_since: sent_at,
                emailed,
                sent_at,
                episode_start: sent_at,
                sent: 1,
            },
        );
    }

    /// Одно событие от watchdog'а → одно решение.
    ///
    /// `duration_sec` — сколько это состояние длится по мнению watchdog'а: именно
    /// оно, а не наш собственный таймер, решает, прошёл ли dwell (watchdog
    /// присылает событие каждые 10 секунд и знает начало). `critical` снимает
    /// dwell: трафик группы уже некуда везти, и молчать об этом нельзя.
    #[allow(clippy::too_many_arguments)]
    pub fn decide(
        &mut self,
        group: &str,
        node: &str,
        event: ExitEvent,
        duration_sec: i64,
        policy: &ExitPolicy,
        critical: bool,
        now: DateTime<Utc>,
    ) -> ExitDecision {
        let key = (group.to_string(), node.to_string());
        let age = duration_sec.clamp(0, 30 * 86_400) as u64;
        let started = now - chrono::Duration::seconds(age as i64);
        // `critical` — авария, о которой нельзя молчать даже при коротком dwell:
        // в группе не осталось ни одного живого выхода, трафик группы всё ещё
        // льётся в мёртвый интерфейс, или группа мертва дольше двух часов.
        let ripe = critical || age >= policy.dwell_sec;

        let Some(track) = self.map.get(&key).cloned() else {
            // «Восстановилось» без открытого эпизода — это не новость и не
            // повод для письма (в том числе сразу после рестарта api).
            if event == ExitEvent::Recovered {
                return ExitDecision::Suppress("nothing-to-recover");
            }
            let emailed = if ripe { Some(event) } else { None };
            self.store(
                key,
                ExitTrack {
                    observed: event,
                    observed_since: started,
                    emailed,
                    sent_at: now,
                    episode_start: started,
                    sent: if ripe { 1 } else { 0 },
                },
            );
            return if ripe {
                ExitDecision::Send { reminder: false }
            } else {
                ExitDecision::Suppress("flap")
            };
        };

        let mut track = track;

        if track.observed != event {
            track.observed = event;
            track.observed_since = started;

            if event == ExitEvent::Recovered {
                // Отбой пишем только если об аварии сообщали: флап, который
                // письма не породил, не должен породить и «всё хорошо».
                //
                // Проверять мало `is_none()`: после отправленного отбоя в
                // `emailed` лежит Some(Recovered) — эпизод уже закрыт. Живой
                // случай (adn-99999-nl01, gov, 19.12.2026): одно падение на
                // 165 с объявили, отбой отправили, а дальше выход мигал по
                // 10-20 с — и на каждый флап уходило новое «всё хорошо»,
                // восемь штук за час. Отбой уместен только пока письмом
                // объявлена именно АВАРИЯ.
                if !matches!(
                    track.emailed,
                    Some(ExitEvent::Dead) | Some(ExitEvent::Degraded)
                ) {
                    self.store(key, track);
                    return ExitDecision::Suppress("nothing-to-recover");
                }
                track.emailed = Some(ExitEvent::Recovered);
                track.sent_at = now;
                track.sent = 1;
                track.episode_start = started;
                self.store(key, track);
                return ExitDecision::Send { reminder: false };
            }

            // Ухудшение или смена состояния: письмо, если состояние уже
            // продержалось dwell.
            if !ripe {
                self.store(key, track);
                return ExitDecision::Suppress("flap");
            }
            track.emailed = Some(event);
            track.sent_at = now;
            track.sent = 1;
            track.episode_start = started;
            self.store(key, track);
            return ExitDecision::Send { reminder: false };
        }

        // То же состояние, что и в прошлый раз.
        if track.emailed == Some(event) {
            if event == ExitEvent::Recovered {
                // «Всё хорошо» второй раз подряд — не новость.
                self.store(key, track);
                return ExitDecision::Suppress("repeat");
            }
            let wait = policy.interval_for(track.sent);
            if ((now - track.sent_at).num_seconds().max(0) as u64) < wait {
                self.store(key, track);
                return ExitDecision::Suppress("repeat");
            }
            track.sent += 1;
            track.sent_at = now;
            self.store(key, track);
            return ExitDecision::Send { reminder: true };
        }

        // Состояние то же, но письма ещё не было — ждали dwell.
        if ripe {
            track.emailed = Some(event);
            track.sent_at = now;
            track.sent = 1;
            track.episode_start = started;
            self.store(key, track);
            return ExitDecision::Send { reminder: false };
        }
        self.store(key, track);
        ExitDecision::Suppress("flap")
    }

    /// Сколько длится текущий эпизод — для строки «мертва N мин» на отбое.
    pub fn episode_secs(&self, group: &str, node: &str, now: DateTime<Utc>) -> Option<i64> {
        self.map
            .get(&(group.to_string(), node.to_string()))
            .map(|t| (now - t.episode_start).num_seconds().max(0))
    }

    /// Доставка не удалась (SMTP лежит, канал отвалился): следующее событие
    /// должно попробовать снова сразу, а не через полный интервал напоминания.
    /// Эпизод при этом не начинается заново.
    pub fn delivery_failed(&mut self, group: &str, node: &str, _reminder_sec: u64) {
        if let Some(track) = self.map.get_mut(&(group.to_string(), node.to_string())) {
            // Письма не было: следующий тик попробует снова.
            track.emailed = None;
            track.sent = 0;
        }
    }

    fn store(&mut self, key: (String, String), track: ExitTrack) {
        if self.map.len() >= self.cap && !self.map.contains_key(&key) {
            // Самая старая пара уходит: она всё равно напишет переход заново.
            if let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, t)| t.sent_at)
                .map(|(k, _)| k.clone())
            {
                self.map.remove(&oldest);
            }
        }
        self.map.insert(key, track);
    }
}

/// Тело письма по группе выходов: что именно проверяли, что ждали, что
/// увидели и сколько это длится. Первые строки читаются в превью.
pub fn format_exit_message(
    event: ExitEvent,
    group: &str,
    node: &str,
    table: Option<u16>,
    probes: &[ExitProbe],
    duration_sec: i64,
    detail: Option<&str>,
    active_iface: Option<&str>,
) -> String {
    let table = table.map(|t| format!(", таблица {t}")).unwrap_or_default();
    let head = match event {
        ExitEvent::Dead => format!(
            "⛔ Группа {group}: все выходы мертвы — трафик группы заблокирован\nнода: {node}{table}"
        ),
        ExitEvent::Degraded => {
            format!("🟡 Группа {group}: primary мёртв, трафик несёт secondary\nнода: {node}{table}")
        }
        ExitEvent::Recovered => format!(
            "🟢 Группа {group}: выход вернулся{}\nнода: {node}{table}",
            active_iface
                .filter(|i| !i.is_empty())
                .map(|i| format!(" ({i})"))
                .unwrap_or_default()
        ),
    };

    let duration = match event {
        ExitEvent::Recovered => format!("лежала: {}", human_duration(duration_sec)),
        _ => format!("длится: {}", human_duration(duration_sec)),
    };

    let mut body = String::new();
    if !probes.is_empty() {
        body.push_str("\nпробы (bind на интерфейс, сверка exit IP):");
        for p in probes {
            let role = if p.role.is_empty() {
                String::new()
            } else {
                format!(" {}", p.role)
            };
            let seen = p
                .observed_ip
                .as_deref()
                .filter(|ip| !ip.trim().is_empty())
                .unwrap_or("нет ответа");
            let hs = p
                .handshake_age_sec
                .map(|a| {
                    if a >= 999999 {
                        ", handshake: нет".to_string()
                    } else {
                        format!(", handshake {a}s")
                    }
                })
                .unwrap_or_default();
            body.push_str(&format!(
                "\n  • {}{role} — ожидали {}, получили {} — {}{hs}",
                if p.iface.is_empty() { "?" } else { &p.iface },
                if p.expected_ip.is_empty() {
                    "?"
                } else {
                    &p.expected_ip
                },
                seen,
                if p.alive { "ok" } else { "DEAD" },
            ));
        }
        body.push('\n');
    }

    let detail = detail
        .map(|d| d.trim())
        .filter(|d| !d.is_empty())
        .map(|d| format!("\n{d}\n"))
        .unwrap_or_default();

    format!(
        "{head}\n{duration} · {}\n{body}{detail}\nвремя: {}",
        match event {
            ExitEvent::Dead => "fail-closed: пакеты получают ICMP unreachable, не уходят с IP ноды",
            ExitEvent::Degraded => "пользователи едут через резервный выход (другая страна/ДЦ)",
            ExitEvent::Recovered => "primary снова отвечает ожидаемым exit IP",
        },
        Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
    )
}

/// Отправка по SMTP (`[alerts.email]`). Тема — первая строка сообщения,
/// тело — весь текст: алерт остаётся читаемым в превью и в поиске.
/// SMTP-транспорт из конфига: один и тот же для алертов и для сводок.
fn smtp_transport(
    cfg: &AlertEmailConfig,
) -> Result<lettre::AsyncSmtpTransport<lettre::Tokio1Executor>, String> {
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, Tokio1Executor};

    let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());
    Ok(match cfg.tls.trim().to_ascii_lowercase().as_str() {
        "tls" | "ssl" | "implicit" => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.smtp_host)
            .map_err(|e| format!("bad smtp host: {e}"))?
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
        "none" | "plain" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.smtp_host)
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.smtp_host)
            .map_err(|e| format!("bad smtp host: {e}"))?
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
    })
}

/// HTML-письмо с текстовым фолбэком: сводки читаются с телефона, и таблицы в
/// HTML выглядят заметно лучше выровненного текста.
pub async fn send_email_html(
    cfg: &AlertEmailConfig,
    subject: &str,
    text: &str,
    html: &str,
) -> Result<(), String> {
    use lettre::message::MultiPart;
    use lettre::{AsyncTransport, Message};

    if cfg.to.is_empty() {
        return Err("no recipients in [alerts.email] to".to_string());
    }

    let mut builder = Message::builder()
        .from(
            cfg.from
                .parse()
                .map_err(|e| format!("bad from address: {e}"))?,
        )
        .subject(subject.to_string());
    for to in &cfg.to {
        builder = builder.to(to.parse().map_err(|e| format!("bad to address: {e}"))?);
    }

    let message = builder
        .multipart(MultiPart::alternative_plain_html(
            text.to_string(),
            format!(
                "<html><body style=\"margin:0;padding:18px;background:#fff\">{html}</body></html>"
            ),
        ))
        .map_err(|e| format!("cannot build message: {e}"))?;

    smtp_transport(cfg)?
        .send(message)
        .await
        .map(|response| {
            // Ответ провайдера на DATA (`250 2.0.0 Ok: queued as <id>`) —
            // единственное подтверждение, что письмо принято, а не просто
            // «сокет открылся». В журнал, чтобы доставку можно было доказать.
            tracing::info!(
                "alerts: email accepted by {}: {} {}",
                cfg.smtp_host,
                response.code(),
                response.first_line().unwrap_or_default()
            );
        })
        .map_err(|e| format!("smtp send failed: {e}"))
}

pub async fn send_email(
    cfg: &AlertEmailConfig,
    subject: &str,
    host: &str,
    text: &str,
) -> Result<(), String> {
    use lettre::message::header::ContentType;
    use lettre::transport::smtp::authentication::Credentials;
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};

    if cfg.to.is_empty() {
        return Err("no recipients in [alerts.email] to".to_string());
    }

    let mut builder = Message::builder()
        .from(
            cfg.from
                .parse()
                .map_err(|e| format!("bad from address: {e}"))?,
        )
        .subject(subject.to_string())
        // Same root for every alert of this host: clients that thread on
        // References (Apple Mail, Thunderbird) group them even if they ignore
        // the subject.
        .references(thread_root(host));
    for to in &cfg.to {
        builder = builder.to(to.parse().map_err(|e| format!("bad to address: {e}"))?);
    }
    let message = builder
        .header(ContentType::TEXT_PLAIN)
        .body(text.to_string())
        .map_err(|e| format!("cannot build message: {e}"))?;

    let creds = Credentials::new(cfg.username.clone(), cfg.password.clone());
    let transport = match cfg.tls.trim().to_ascii_lowercase().as_str() {
        "tls" | "ssl" | "implicit" => AsyncSmtpTransport::<Tokio1Executor>::relay(&cfg.smtp_host)
            .map_err(|e| format!("bad smtp host: {e}"))?
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
        "none" | "plain" => AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&cfg.smtp_host)
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
        _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&cfg.smtp_host)
            .map_err(|e| format!("bad smtp host: {e}"))?
            .port(cfg.smtp_port)
            .credentials(creds)
            .build(),
    };

    transport
        .send(message)
        .await
        .map(|response| {
            // Ответ провайдера на DATA — доказательство приёма письма (в
            // журнале рядом с `delivered=true`), а не только успешный коннект.
            tracing::info!(
                "alerts: email accepted by {}: {} {}",
                cfg.smtp_host,
                response.code(),
                response.first_line().unwrap_or_default()
            );
        })
        .map_err(|e| format!("smtp send failed: {e}"))
}

/// Telegram message text (no IP list — for legacy callers and tests).
pub fn format_message(kind: &AlertKind, hostname: &str, env: &str, duration_sec: i64) -> String {
    format_message_full(kind, hostname, env, &[], duration_sec, None)
}

/// Message text. The first line is the node's entry IPs: a hostname alone does
/// not tell the on-call person where the route disappeared, while the IP does.
/// An empty list keeps the old format.
pub fn format_message_full(
    kind: &AlertKind,
    hostname: &str,
    env: &str,
    node_ips: &[String],
    duration_sec: i64,
    detail: Option<&str>,
) -> String {
    let extra = detail.map(|d| format!("\n{d}")).unwrap_or_default();
    let human = human_duration(duration_sec);
    let ips = if node_ips.is_empty() {
        String::new()
    } else {
        format!("{}\n", node_ips.join(", "))
    };
    match kind {
        AlertKind::NodeOffline => format!(
            "{ips}🔴 Нода офлайн\n{hostname} ({env})\nмолчит: {human}\n\
             что значит: карточки/слоты на этой машине клиентам недоступны\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::NodeRecovered => format!(
            "{ips}🟢 Нода снова онлайн\n{hostname} ({env})\nпростой: {human}\n\
             что значит: слоты на машине снова доступны\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::NodeOfflineLong => format!(
            "{ips}🚨 Нода лежит больше часа\n{hostname} ({env})\nмолчит: {human}\n\
             что значит: слоты на машине недоступны, клиенты не подключаются\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::NodeDiskHigh => format!(
            "{ips}💾 Диск почти полон\n{hostname} ({env}){extra}\nдержится: {human}\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::NodeCpuHigh => format!(
            "{ips}🔥 Высокая нагрузка CPU\n{hostname} ({env})\nдержится: {human}\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::ShardFillHigh => format!(
            "{ips}📦 Шард на пределе адресов\n{hostname} ({env}){extra}\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
        AlertKind::NodeFlapping => format!(
            "{ips}🟠 Нода мигает\n{hostname} ({env})\n{duration_sec} перехода за окно\nвремя: {}",
            Utc::now().format("%Y-%m-%d %H:%M:%S UTC")
        ),
    }
}

pub fn human_duration(sec: i64) -> String {
    let sec = sec.max(0);
    let (h, m) = (sec / 3600, (sec % 3600) / 60);
    if h > 0 {
        format!("{h} ч {m} мин")
    } else if m > 0 {
        format!("{m} мин")
    } else {
        format!("{sec} с")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_fill_fires_once_and_resets() {
        let mut engine = AlertsEngine::new(cfg());
        let title = Some("Standard NL".to_string());

        // below the threshold (85%) — silence
        assert!(engine
            .observe_shard_fill("0001", title.clone(), 180, 227)
            .is_none());

        // above — fires once, with the human name and the numbers
        match engine.observe_shard_fill("0001", title.clone(), 195, 227) {
            Some(Decision::Fire {
                kind,
                hostname,
                env,
                detail,
                ..
            }) => {
                assert_eq!(kind, AlertKind::ShardFillHigh);
                assert_eq!(hostname, "Standard NL");
                assert_eq!(env, "0001");
                assert!(detail.unwrap_or_default().contains("195"));
            }
            other => panic!("expected a fire, got {other:?}"),
        }
        // same episode — no repeat
        assert!(engine
            .observe_shard_fill("0001", title.clone(), 200, 227)
            .is_none());
        // dropped below the reset threshold — the episode is over
        assert!(engine.observe_shard_fill("0001", title, 100, 227).is_none());
        // and it can fire again
        assert!(engine.observe_shard_fill("0001", None, 200, 227).is_some());

        // an empty budget is not an alert
        assert!(engine.observe_shard_fill("0002", None, 0, 0).is_none());
    }

    fn cfg() -> AlertsConfig {
        AlertsConfig {
            enabled: true,
            telegram_bot_token: Some("t".into()),
            telegram_chat_id: Some("c".into()),
            offline_threshold_sec: 600,
            recovery_grace_sec: 120,
            new_node_grace_sec: 0,
            throttle_sec: 1800,
            exit_reminder_sec: default_exit_reminder(),
            exit_dwell_sec: default_exit_dwell(),
            exit_no_exit_sec: default_exit_no_exit(),
            exit_critical_sec: default_exit_critical(),
            offline_long_sec: 3600,
            disk_threshold_pct: 90.0,
            disk_hold_sec: 900,
            disk_reset_pct: 85.0,
            watchcat_switch_throttle_sec: 120,
            watchcat_intercept_throttle_sec: 1800,
            watchcat_no_healthy_throttle_sec: 600,
            shard_fill_pct: 85.0,
            shard_fill_reset_pct: 75.0,
            cpu_threshold_pct: 85.0,
            cpu_hold_sec: 600,
            cpu_reset_pct: 70.0,
            flap_gap_sec: 120,
            flap_window_sec: 3600,
            flap_threshold: 3,
            telegram_api_base: default_api_base(),
            quiet_env_prefixes: default_quiet_env_prefixes(),
            envs: Vec::new(),
            throttle_schedule_sec: default_throttle_schedule(),
            telegram_enabled: true,
            email: None,
        }
    }

    #[test]
    fn personal_envs_are_quiet_by_default() {
        let cfg = cfg();
        // A customer's own machine: logged, never pushed.
        assert!(cfg.is_quiet_env("custompersonal72483aa3a63d4e929e0f06fb49bbd8bb"));
        assert!(cfg.is_quiet_env("personal72483aa3a63d4e929e0f06fb49bbd8bb"));
        // Our machines still wake us up.
        assert!(!cfg.is_quiet_env("dev"));
        assert!(!cfg.is_quiet_env("gaming"));
        assert!(!cfg.is_quiet_env("premium-prem02-1"));
        assert!(!cfg.is_quiet_env("custompremium-prem-nl-01"));
    }

    #[test]
    fn alert_allowlist_keeps_the_product_and_drops_the_rest() {
        let mut cfg = cfg();
        cfg.envs = vec![
            "0001".into(),
            "0002".into(),
            "super-duper".into(),
            "bs0001".into(),
            "premium".into(),
            "custompremium".into(),
        ];
        // Product: core shards and premium slots.
        assert!(cfg.env_allowed("0001"));
        assert!(cfg.env_allowed("0002"));
        assert!(cfg.env_allowed("super-duper"));
        assert!(cfg.env_allowed("bs0001"));
        assert!(cfg.env_allowed("premium0014"));
        assert!(cfg.env_allowed("premium-prem-nl-03"));
        assert!(cfg.env_allowed("custompremium26a248937b30"));
        // Not product: personal machines, test shards, dev, gaming.
        assert!(!cfg.env_allowed("custompersonal0c2a703a70174c3eb78052004488bcbe"));
        assert!(!cfg.env_allowed("personal72483aa3a63d4e929e0f06fb49bbd8bb"));
        assert!(!cfg.env_allowed("dev"));
        assert!(!cfg.env_allowed("gaming"));
        assert!(!cfg.env_allowed("9999"));
        assert!(!cfg.env_allowed("99999"));
        // Empty allowlist = old behaviour.
        cfg.envs = vec![];
        assert!(cfg.env_allowed("gaming"));
        // An empty prefix must not match everything.
        cfg.envs = vec!["".into()];
        assert!(!cfg.env_allowed("gaming"));
    }

    #[test]
    fn repeat_ladder_walks_from_an_hour_to_a_day() {
        let cfg = cfg();
        // Sent counts: 1st repeat an hour after the first alert, then 6h, 12h,
        // and 24h forever after, so a node that stays down stops shouting.
        assert_eq!(cfg.repeat_interval_sec(0), 3600);
        assert_eq!(cfg.repeat_interval_sec(1), 3600);
        assert_eq!(cfg.repeat_interval_sec(2), 21600);
        assert_eq!(cfg.repeat_interval_sec(3), 43200);
        assert_eq!(cfg.repeat_interval_sec(4), 86400);
        assert_eq!(cfg.repeat_interval_sec(9), 86400);
    }

    #[test]
    fn quiet_prefixes_are_configurable() {
        let mut cfg = cfg();
        cfg.quiet_env_prefixes = vec!["custompremium".into()];
        assert!(!cfg.is_quiet_env("custompersonal72483aa3a63d4e929e0f06fb49bbd8bb"));
        assert!(cfg.is_quiet_env("custompremium-a65e52c6af0e"));

        // An empty list turns the filter off entirely: every env pushes.
        cfg.quiet_env_prefixes = vec![];
        assert!(!cfg.is_quiet_env("custompersonal72483aa3a63d4e929e0f06fb49bbd8bb"));
        // An empty prefix must not match everything.
        cfg.quiet_env_prefixes = vec!["".into()];
        assert!(!cfg.is_quiet_env("dev"));
    }

    #[test]
    fn email_is_an_independent_channel() {
        let mut cfg = cfg();
        // Telegram alone is enough to deliver.
        assert!(cfg.can_deliver());
        assert!(!cfg.email_ready());

        cfg.email = Some(AlertEmailConfig {
            enabled: true,
            smtp_host: "smtp.yandex.ru".into(),
            smtp_port: 587,
            username: "ops@frkn.org".into(),
            password: "secret".into(),
            from: "FRKN <pigeon@frkn.org>".into(),
            to: vec![],
            tls: "starttls".into(),
        });
        assert!(!cfg.email_ready(), "no recipients means no email channel");
        assert!(cfg.can_deliver(), "telegram still works");

        cfg.email.as_mut().unwrap().to = vec!["ops@frkn.org".into()];
        assert!(cfg.email_ready());

        // Email alone is enough too: removing telegram must not disable alerts.
        cfg.telegram_bot_token = None;
        cfg.telegram_chat_id = None;
        assert!(!cfg.telegram_ready());
        assert!(cfg.can_deliver());

        // Neither channel — nothing to deliver.
        cfg.email = None;
        assert!(!cfg.can_deliver());
    }

    #[test]
    fn personal_owner_comes_from_the_env_name() {
        let sub = "72483aa3-a63d-4e92-9e0f-06fb49bbd8bb";
        assert_eq!(
            personal_owner("custompersonal72483aa3a63d4e929e0f06fb49bbd8bb"),
            Some(Uuid::parse_str(sub).unwrap())
        );
        // The admin node list drops the `custom` prefix.
        assert_eq!(
            personal_owner("personal72483aa3a63d4e929e0f06fb49bbd8bb"),
            Some(Uuid::parse_str(sub).unwrap())
        );
        // Ours and the malformed ones are not owners.
        assert_eq!(personal_owner("dev"), None);
        assert_eq!(personal_owner("premium-prem02-1"), None);
        assert_eq!(personal_owner("custompersonal-not-a-uuid"), None);
        assert_eq!(personal_owner("personal"), None);
    }

    #[test]
    fn channels_have_independent_toggles() {
        let mut cfg = cfg();
        assert!(cfg.telegram_ready());

        // Turning telegram off must not need the token removed.
        cfg.telegram_enabled = false;
        assert!(!cfg.telegram_ready());
        assert!(cfg.telegram_bot_token.is_some());
        assert!(!cfg.can_deliver(), "nothing else is configured yet");

        cfg.email = Some(AlertEmailConfig {
            enabled: true,
            smtp_host: "smtp.yandex.ru".into(),
            smtp_port: 587,
            username: "ops@frkn.org".into(),
            password: "secret".into(),
            from: "FRKN <pigeon@frkn.org>".into(),
            to: vec!["ops@frkn.org".into()],
            tls: "starttls".into(),
        });
        // Email alone keeps alerts alive while telegram is switched off.
        assert!(cfg.can_deliver());
        assert!(cfg.email_ready());

        // Both toggles can be off independently of the credentials.
        cfg.email.as_mut().unwrap().enabled = false;
        assert!(!cfg.email_ready());
        assert!(!cfg.can_deliver());
        assert!(
            cfg.email.is_some(),
            "disabled is not the same as unconfigured"
        );
    }

    #[test]
    fn mail_subject_carries_the_state() {
        assert_eq!(
            email_subject_state("ee.frkn.org", "🔴", "офлайн"),
            "[FRKN] 🔴 ee.frkn.org — офлайн"
        );
        assert_eq!(
            email_subject_state("  ee.frkn.org ", " 🟢 ", " снова онлайн "),
            "[FRKN] 🟢 ee.frkn.org — снова онлайн"
        );
        // Empty pieces degrade, never leaving a dangling dash or double space.
        assert_eq!(
            email_subject_state("ee.frkn.org", "", "офлайн"),
            "[FRKN] ee.frkn.org — офлайн"
        );
        assert_eq!(
            email_subject_state("ee.frkn.org", "🔴", ""),
            "[FRKN] 🔴 ee.frkn.org"
        );
        assert_eq!(
            email_subject_state("ee.frkn.org", "", ""),
            "[FRKN] ee.frkn.org"
        );
        assert_eq!(AlertKind::NodeOffline.emoji(), "🔴");
        assert_eq!(AlertKind::NodeRecovered.emoji(), "🟢");
        assert_eq!(AlertKind::NodeOffline.label_ru(), "офлайн");
        assert_eq!(AlertKind::NodeRecovered.label_ru(), "снова онлайн");
    }

    #[test]
    fn mail_subject_is_stable_per_host() {
        // The subject carries the host, not the rule: that is what makes a
        // mail client group every alert of one node into a single thread.
        assert_eq!(email_subject("ee.frkn.org"), "[FRKN] ee.frkn.org");
        assert_eq!(email_subject("  vdska  "), "[FRKN] vdska");
        assert_eq!(
            email_subject("ee.frkn.org"),
            email_subject("ee.frkn.org"),
            "same host must always produce the same subject"
        );
        assert_ne!(email_subject("ee.frkn.org"), email_subject("nl2.frkn.org"));
    }

    #[test]
    fn mail_thread_root_stays_inside_headers() {
        assert_eq!(
            thread_root("ee.frkn.org"),
            "<frkn-alerts-ee.frkn.org@frkn.org>"
        );
        // Nothing that could break a header survives the filter.
        assert_eq!(
            thread_root("bad host <script>"),
            "<frkn-alerts-badhostscript@frkn.org>"
        );
        assert_eq!(thread_root(""), "<frkn-alerts-unknown@frkn.org>");
    }

    #[test]
    fn notify_report_counts_channels_separately() {
        let none = NotifyReport::default();
        assert!(!none.delivered());
        assert_eq!(none.as_json()["telegram"], serde_json::Value::Null);

        let telegram_only = NotifyReport {
            telegram: Some(true),
            email: None,
        };
        assert!(telegram_only.delivered());

        let email_failed = NotifyReport {
            telegram: None,
            email: Some(false),
        };
        assert!(
            !email_failed.delivered(),
            "a failed channel is not delivery"
        );

        let both = NotifyReport {
            telegram: Some(false),
            email: Some(true),
        };
        assert!(both.delivered(), "one working channel is enough");
    }

    fn cfg_with_new_node_grace() -> AlertsConfig {
        AlertsConfig {
            new_node_grace_sec: 600,
            ..cfg()
        }
    }

    fn node() -> Uuid {
        Uuid::nil()
    }

    #[test]
    fn alerts_only_after_threshold_and_once() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;

        // свежий heartbeat
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        // 5 минут молчания — рано
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 300_000), now),
            Decision::Idle
        );
        // 11 минут — сработало
        match e.observe(node(), "n1", "ru", Some(now - 660_000), now) {
            Decision::Fire { kind, .. } => assert_eq!(kind, AlertKind::NodeOffline),
            other => panic!("ожидали offline, получили {other:?}"),
        }
        // повторно не шлём
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 700_000), now),
            Decision::Idle
        );
    }

    #[test]
    fn new_node_is_not_alerted() {
        let mut e = AlertsEngine::new(cfg_with_new_node_grace());
        let now = 1_700_000_000_000i64;
        // нода только что появилась и сразу молчит 20 минут — молчим
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 1_200_000), now),
            Decision::Idle
        );
    }

    #[test]
    fn node_without_heartbeat_is_silent() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;
        assert_eq!(e.observe(node(), "n1", "ru", None, now), Decision::Idle);
    }

    #[test]
    fn recovery_needs_hysteresis() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;
        e.observe(node(), "n1", "ru", Some(now - 900_000), now); // fired
                                                                 // первый свежий heartbeat — ещё не отбой
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
    }

    #[test]
    fn restarts_detected_by_uptime_drop() {
        let mut e = AlertsEngine::new(cfg());
        let base = std::time::Instant::now();
        let step = |e: &mut AlertsEngine, up: f64, secs: u64| {
            e.observe_restarts_at(
                node(),
                "n1",
                "ru",
                Some(up),
                base + Duration::from_secs(secs),
            )
        };

        assert_eq!(step(&mut e, 1000.0, 0), Decision::Idle); // первое наблюдение
        assert_eq!(step(&mut e, 1030.0, 30), Decision::Idle); // растёт — всё хорошо
                                                              // 1-й перезапуск
        assert_eq!(step(&mut e, 5.0, 60), Decision::Idle);
        assert_eq!(step(&mut e, 40.0, 100), Decision::Idle);
        // 2-й перезапуск
        assert_eq!(step(&mut e, 3.0, 120), Decision::Idle);
        assert_eq!(step(&mut e, 30.0, 150), Decision::Idle);
        // 3-й перезапуск → алерт
        match step(&mut e, 2.0, 180) {
            Decision::Fire {
                kind, duration_sec, ..
            } => {
                assert_eq!(kind, AlertKind::NodeFlapping);
                assert_eq!(duration_sec, 3);
            }
            other => panic!("ожидали node_flapping по перезапускам, получили {other:?}"),
        }
        // повторно не шлём
        assert_eq!(step(&mut e, 20.0, 210), Decision::Idle);
    }

    #[test]
    fn long_offline_escalates_once() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;
        let hour_ago = Some(now - 3_700_000);
        // первое срабатывание — обычный офлайн
        match e.observe(node(), "n1", "ru", hour_ago, now) {
            Decision::Fire { kind, .. } => assert_eq!(kind, AlertKind::NodeOffline),
            other => panic!("ожидали node_offline, получили {other:?}"),
        }
        // следующий тик — эскалация «больше часа»
        match e.observe(node(), "n1", "ru", Some(now - 3_730_000), now) {
            Decision::Fire {
                kind, duration_sec, ..
            } => {
                assert_eq!(kind, AlertKind::NodeOfflineLong);
                assert!(duration_sec >= 3600);
            }
            other => panic!("ожидали node_offline_long, получили {other:?}"),
        }
        // повторно не шлём
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 3_760_000), now),
            Decision::Idle
        );
    }

    #[test]
    fn disk_fires_after_hold_with_mount_in_detail() {
        let mut e = AlertsEngine::new(cfg());
        let base = std::time::Instant::now();
        let disks = vec![("/".to_string(), 93.0), ("/opt".to_string(), 40.0)];
        // первый тик — только начинаем отсчёт
        assert!(e
            .observe_disk_at(node(), "n1", "ru", &disks, base)
            .is_none());
        // 15 минут — алерт, в уточнении раздел и процент
        match e.observe_disk_at(node(), "n1", "ru", &disks, base + Duration::from_secs(901)) {
            Some(Decision::Fire { kind, detail, .. }) => {
                assert_eq!(kind, AlertKind::NodeDiskHigh);
                assert_eq!(detail.as_deref(), Some("/: 93"));
            }
            other => panic!("ожидали node_disk_high, получили {other:?}"),
        }
        // повторно не шлём
        assert!(e
            .observe_disk_at(node(), "n1", "ru", &disks, base + Duration::from_secs(1200))
            .is_none());
    }

    #[test]
    fn disk_below_threshold_stays_quiet() {
        let mut e = AlertsEngine::new(cfg());
        let base = std::time::Instant::now();
        let disks = vec![("/".to_string(), 88.0)];
        assert!(e
            .observe_disk_at(node(), "n1", "ru", &disks, base + Duration::from_secs(3600))
            .is_none());
    }

    #[test]
    fn cpu_high_needs_full_hold_window() {
        let mut e = AlertsEngine::new(cfg());
        let base = std::time::Instant::now();
        // всплеск 3 минуты — не алертим
        for m in 0..3 {
            assert_eq!(
                e.observe_cpu_at(
                    node(),
                    "n1",
                    "ru",
                    Some(92.0),
                    base + Duration::from_secs(60 * m)
                ),
                Decision::Idle
            );
        }
        // спокойно 10 минут выше порога — алерт ровно один
        let mut fired = 0;
        for m in 3..=13 {
            if let Decision::Fire { kind, .. } = e.observe_cpu_at(
                node(),
                "n1",
                "ru",
                Some(92.0),
                base + Duration::from_secs(60 * m),
            ) {
                assert_eq!(kind, AlertKind::NodeCpuHigh);
                fired += 1;
            }
        }
        assert_eq!(fired, 1, "алерт должен быть ровно один");
        // повторно не шлём, пока нагрузка не спадёт
        assert_eq!(
            e.observe_cpu_at(
                node(),
                "n1",
                "ru",
                Some(95.0),
                base + Duration::from_secs(60 * 20)
            ),
            Decision::Idle
        );
    }

    #[test]
    fn cpu_drop_below_hysteresis_resets_accumulation() {
        let mut e = AlertsEngine::new(cfg());
        let base = std::time::Instant::now();
        assert_eq!(
            e.observe_cpu_at(node(), "n1", "ru", Some(90.0), base),
            Decision::Idle
        );
        // на 6-й минуте просадка ниже гистерезиса — накопление сбрасывается
        assert_eq!(
            e.observe_cpu_at(
                node(),
                "n1",
                "ru",
                Some(50.0),
                base + Duration::from_secs(360)
            ),
            Decision::Idle
        );
        // ещё 9 минут выше порога — до 10 не дотянули
        let mut fired = false;
        for m in 7..=15 {
            if let Decision::Fire { .. } = e.observe_cpu_at(
                node(),
                "n1",
                "ru",
                Some(90.0),
                base + Duration::from_secs(60 * m),
            ) {
                fired = true;
            }
        }
        assert!(!fired, "после сброса окно должно считаться заново");
    }

    #[test]
    fn flapping_counts_silence_episodes() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;
        // три эпизода тишины по 150с (> flap_gap 120с), между ними свежие heartbeat
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 150_000), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 150_000), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        match e.observe(node(), "n1", "ru", Some(now - 150_000), now) {
            Decision::Fire { kind, .. } => assert_eq!(kind, AlertKind::NodeFlapping),
            other => panic!("ожидали node_flapping, получили {other:?}"),
        }
        // дальше молчим, пока окно не очистится
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 150_000), now),
            Decision::Idle
        );
    }

    #[test]
    fn single_short_glitch_does_not_trigger_flapping() {
        let mut e = AlertsEngine::new(cfg());
        let now = 1_700_000_000_000i64;
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
        // один короткий обрыв 40 секунд — ниже и порога офлайна, и flap_gap
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now - 40_000), now),
            Decision::Idle
        );
        assert_eq!(
            e.observe(node(), "n1", "ru", Some(now), now),
            Decision::Idle
        );
    }

    #[test]
    fn messages_start_with_node_ips() {
        let ips = vec!["164.215.97.99".to_string(), "185.224.208.199".to_string()];
        let text = format_message_full(
            &AlertKind::NodeRecovered,
            "vdska",
            "personal",
            &ips,
            120,
            None,
        );
        assert!(
            text.starts_with("164.215.97.99, 185.224.208.199\n🟢 Нода снова онлайн\n"),
            "IP must be the first line: {text}"
        );
        assert!(text.contains("vdska (personal)"));
    }

    #[test]
    fn duration_is_human() {
        assert_eq!(human_duration(45), "45 с");
        assert_eq!(human_duration(600), "10 мин");
        assert_eq!(human_duration(3720), "1 ч 2 мин");
    }

    fn probe(iface: &str, role: &str, expect: &str, seen: Option<&str>, alive: bool) -> ExitProbe {
        ExitProbe {
            iface: iface.into(),
            role: role.into(),
            expected_ip: expect.into(),
            observed_ip: seen.map(Into::into),
            alive,
            handshake_age_sec: Some(if alive { 12 } else { 999999 }),
        }
    }

    fn exit_policy() -> ExitPolicy<'static> {
        ExitPolicy {
            dwell_sec: 600,
            reminder_sec: 1800,
            ladder: &[3600, 21_600, 43_200, 86_400],
        }
    }

    #[test]
    fn exit_dedupe_keeps_short_flaps_in_the_log() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();

        // Выход упал на 20 секунд: это переподнятие туннеля, а не авария.
        assert_eq!(
            d.decide(
                "gov",
                "sh-0001-nl01",
                ExitEvent::Dead,
                20,
                &policy,
                false,
                t0
            ),
            ExitDecision::Suppress("flap")
        );
        // Вернулся через 20 секунд — письма об аварии не было, отбоя тоже нет.
        assert_eq!(
            d.decide(
                "gov",
                "sh-0001-nl01",
                ExitEvent::Recovered,
                20,
                &policy,
                false,
                t0 + chrono::Duration::seconds(20)
            ),
            ExitDecision::Suppress("nothing-to-recover")
        );
        // И снова упал на 20 секунд — по-прежнему тишина.
        assert_eq!(
            d.decide(
                "gov",
                "sh-0001-nl01",
                ExitEvent::Dead,
                20,
                &policy,
                false,
                t0 + chrono::Duration::seconds(40)
            ),
            ExitDecision::Suppress("flap")
        );
    }

    #[test]
    fn exit_dedupe_fires_after_dwell_and_reminds_on_the_ladder() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();

        // Десять минут мёртвой группы — вот это уже письмо.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Dead,
                600,
                &policy,
                false,
                t0
            ),
            ExitDecision::Send { reminder: false }
        );
        // Тик watchdog'а через 10 секунд — тишина.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Dead,
                610,
                &policy,
                false,
                t0 + chrono::Duration::seconds(10)
            ),
            ExitDecision::Suppress("repeat")
        );
        // Час спустя — первое напоминание.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Dead,
                4200,
                &policy,
                false,
                t0 + chrono::Duration::seconds(3601)
            ),
            ExitDecision::Send { reminder: true }
        );
        // Через два часа — ещё нет (следующая ступень 6 ч).
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Dead,
                7800,
                &policy,
                false,
                t0 + chrono::Duration::seconds(7200)
            ),
            ExitDecision::Suppress("repeat")
        );
        // Через семь часов — вторая ступень.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Dead,
                25_200,
                &policy,
                false,
                t0 + chrono::Duration::seconds(25_201)
            ),
            ExitDecision::Send { reminder: true }
        );
    }

    #[test]
    fn exit_dedupe_recovery_only_after_an_emailed_outage() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();

        assert_eq!(
            d.decide(
                "ai",
                "sh-0001-nl01",
                ExitEvent::Dead,
                900,
                &policy,
                false,
                t0
            ),
            ExitDecision::Send { reminder: false }
        );
        // Отбой — сразу: об аварии писали, о возврате надо написать тоже.
        assert_eq!(
            d.decide(
                "ai",
                "sh-0001-nl01",
                ExitEvent::Recovered,
                30,
                &policy,
                false,
                t0 + chrono::Duration::seconds(930)
            ),
            ExitDecision::Send { reminder: false }
        );
        // «Всё хорошо» второй раз подряд — не новость.
        assert_eq!(
            d.decide(
                "ai",
                "sh-0001-nl01",
                ExitEvent::Recovered,
                40,
                &policy,
                false,
                t0 + chrono::Duration::seconds(940)
            ),
            ExitDecision::Suppress("repeat")
        );
    }

    /// Обратная сторона предыдущего теста: отбой НАСТОЯЩЕЙ аварии не должен
    /// потеряться, если между объявлением и возвратом выход успел мигнуть.
    #[test]
    fn exit_dedupe_still_reports_recovery_of_an_announced_outage() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();

        // Авария объявлена.
        assert_eq!(
            d.decide("ru", "sh-0001-nl02", ExitEvent::Dead, 900, &policy, false, t0),
            ExitDecision::Send { reminder: false }
        );
        // Ухудшение короче dwell: письма нет, но и объявленная авария не забыта.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Degraded,
                20,
                &policy,
                false,
                t0 + chrono::Duration::seconds(950)
            ),
            ExitDecision::Suppress("flap")
        );
        // Реальный возврат: владелец обязан узнать, что группа снова жива.
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Recovered,
                30,
                &policy,
                false,
                t0 + chrono::Duration::seconds(990)
            ),
            ExitDecision::Send { reminder: false }
        );
    }

    /// Регресс: один настоящий эпизод аварии + флапы после него не должны
    /// давать письмо «всё хорошо» на каждый флап.
    ///
    /// Живой случай (adn-99999-nl01, gov, 19.12.2026): одно падение на 165 с
    /// (critical — у gov единственный выход), затем выход мигал по 10-20 с, и
    /// API отправил восемь exit_recovered за час. Причина: в ветке `!ripe`
    /// `emailed` сохранял отметку о прошлом эпизоде, поэтому следующий отбой
    /// считал, что «об аварии писали».
    #[test]
    fn exit_dedupe_does_not_report_a_recovery_for_every_flap() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();

        // Одно настоящее падение: 165 с без живого выхода — письмо.
        assert_eq!(
            d.decide("gov", "adn-99999-nl01", ExitEvent::Dead, 165, &policy, true, t0),
            ExitDecision::Send { reminder: false }
        );
        // Отбой после настоящей аварии — одно письмо.
        let t1 = t0 + chrono::Duration::seconds(180);
        assert_eq!(
            d.decide("gov", "adn-99999-nl01", ExitEvent::Recovered, 19, &policy, false, t1),
            ExitDecision::Send { reminder: false }
        );

        // Дальше шквал флапов по 10-20 с: каждое падение короче dwell,
        // поэтому об аварии не пишем и об отбое тоже не пишем.
        for i in 0..6 {
            let dead_at = t1 + chrono::Duration::seconds(60 * (i + 1));
            assert_eq!(
                d.decide("gov", "adn-99999-nl01", ExitEvent::Dead, 10, &policy, false, dead_at),
                ExitDecision::Suppress("flap"),
                "флап #{i}: падение короче dwell не должно порождать письмо"
            );
            assert_eq!(
                d.decide(
                    "gov",
                    "adn-99999-nl01",
                    ExitEvent::Recovered,
                    19,
                    &policy,
                    false,
                    dead_at + chrono::Duration::seconds(19)
                ),
                ExitDecision::Suppress("nothing-to-recover"),
                "флап #{i}: отбой без объявленной аварии не должен писаться"
            );
        }
    }

    #[test]
    fn exit_dedupe_critical_bypasses_the_dwell() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();
        // Живых выходов нет уже две минуты: молчать нельзя, хотя dwell 10 минут.
        assert_eq!(
            d.decide(
                "gov",
                "sh-0001-nl01",
                ExitEvent::Dead,
                120,
                &policy,
                true,
                t0
            ),
            ExitDecision::Send { reminder: false }
        );
    }

    #[test]
    fn exit_dedupe_is_per_group_and_node() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();
        // Отбой без открытого эпизода (рестарт api, неудачный деплой) — молчим.
        assert_eq!(
            d.decide(
                "gov",
                "sh-0001-nl01",
                ExitEvent::Recovered,
                20,
                &policy,
                false,
                t0
            ),
            ExitDecision::Suppress("nothing-to-recover")
        );
        // Та же группа на другой ноде — отдельное состояние.
        assert!(matches!(
            d.decide(
                "ru",
                "sh-0001-nl01",
                ExitEvent::Degraded,
                900,
                &policy,
                false,
                t0
            ),
            ExitDecision::Send { .. }
        ));
        assert!(matches!(
            d.decide(
                "ru",
                "sh-0001-nl02",
                ExitEvent::Degraded,
                900,
                &policy,
                false,
                t0
            ),
            ExitDecision::Send { .. }
        ));
        // Ужесточение degraded -> dead на той же паре — письмо.
        assert!(matches!(
            d.decide(
                "ru",
                "sh-0001-nl01",
                ExitEvent::Dead,
                900,
                &policy,
                false,
                t0 + chrono::Duration::seconds(20)
            ),
            ExitDecision::Send { .. }
        ));
    }

    #[test]
    fn failed_delivery_is_retried_on_the_next_report() {
        let mut d = ExitDedupe::new();
        let policy = exit_policy();
        let t0 = Utc::now();
        assert!(matches!(
            d.decide(
                "ru",
                "sh-0001-nl01",
                ExitEvent::Dead,
                900,
                &policy,
                false,
                t0
            ),
            ExitDecision::Send { .. }
        ));
        // SMTP отказал: следующее событие (через тик) должно снова попытаться.
        d.delivery_failed("ru", "sh-0001-nl01", 1800);
        assert_eq!(
            d.decide(
                "ru",
                "sh-0001-nl01",
                ExitEvent::Dead,
                910,
                &policy,
                false,
                t0 + chrono::Duration::seconds(10)
            ),
            ExitDecision::Send { reminder: false }
        );
    }

    #[test]
    fn exit_message_carries_group_node_probes_and_duration() {
        let probes = vec![
            probe("wg-ru-ufo", "primary", "171.22.134.156", None, false),
            probe("wg-ru-aeza", "secondary", "171.22.130.17", None, false),
        ];
        let text = format_exit_message(
            ExitEvent::Dead,
            "ru",
            "sh-0001-nl02",
            Some(200),
            &probes,
            42,
            Some("both exits dead"),
            None,
        );
        assert!(
            text.starts_with("⛔ Группа ru: все выходы мертвы"),
            "{text}"
        );
        assert!(text.contains("нода: sh-0001-nl02, таблица 200"), "{text}");
        assert!(
            text.contains("wg-ru-ufo primary — ожидали 171.22.134.156, получили нет ответа — DEAD"),
            "{text}"
        );
        assert!(
            text.contains("wg-ru-aeza secondary — ожидали 171.22.130.17"),
            "{text}"
        );
        assert!(text.contains("длится: 42 с"), "{text}");
        assert!(text.contains("both exits dead"), "{text}");

        let recovered = format_exit_message(
            ExitEvent::Recovered,
            "ru",
            "sh-0001-nl02",
            Some(200),
            &[probe(
                "wg-ru-ufo",
                "primary",
                "171.22.134.156",
                Some("171.22.134.156"),
                true,
            )],
            3720,
            None,
            Some("wg-ru-ufo"),
        );
        assert!(recovered.starts_with("🟢 Группа ru: выход вернулся (wg-ru-ufo)"));
        assert!(recovered.contains("лежала: 1 ч 2 мин"), "{recovered}");
    }

    #[test]
    fn exit_subject_says_what_happened() {
        let subject = email_subject_state(
            "sh-0001-nl01",
            ExitEvent::Degraded.emoji(),
            &format!("группа ai: {}", ExitEvent::Degraded.label_ru()),
        );
        assert_eq!(
            subject,
            "[FRKN] 🟡 sh-0001-nl01 — группа ai: выход деградировал"
        );
        assert_eq!(ExitEvent::parse("exit_dead"), Some(ExitEvent::Dead));
        assert_eq!(ExitEvent::parse("recovered"), Some(ExitEvent::Recovered));
        assert_eq!(ExitEvent::parse("Exit_Degraded"), Some(ExitEvent::Degraded));
        assert_eq!(ExitEvent::parse("nope"), None);
    }
}
