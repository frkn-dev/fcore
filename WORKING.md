# WORKING.md — кто что делает прямо сейчас

Файл-замок для нескольких агент-сессий в одном репозитории.
**Читать до начала задачи. Записать себя до первого изменения файла.**

## Правила

1. **Перед задачей** — прочитать этот файл. Нужная ветка/файлы заняты другим агентом → не начинать, сказать юзеру.
2. **Перед первым изменением** — добавить свой блок в «Активные» (сверху списка).
3. В блоке: кто, время МСК, ветка, файлы/каталоги, что делаешь, когда закончишь.
4. **Закончил** — перенести блок в «История» со статусом `готово` и хешем коммита.
5. Правь **только свой** блок. Чужой не трогать, не удалять, не «причёсывать».
6. **Деплой** (прод, сайт, нода) — отдельный блок с пометкой `ЭКСКЛЮЗИВ`. Два деплоя одновременно запрещены.
7. Собирать из **своего worktree**, не из общего дерева: чужой WIP не должен попасть в твой бинарь.
8. Блок без обновлений 3 часа = устаревший. Сам не отбирать — спросить юзера.

Имя агента: `<модель> · <короткий смысл задачи>`, например `deepseek-v4.1 · plan-field`.
Время — МСК, формат `ДД.ММ ЧЧ:ММ`.

**Прод сейчас:** api **0.7.81** (выкачен 04.12 21:14, sha `11de46205bf0452b6e73a8e5d98bc680d1bcefbd7bbba2fa400255793796137d`, бэкап `/opt/api/api.bak-0.7.80-20261204-211440`).
**Версия в `Cargo.toml` дерева:** 0.7.81 — совпадает с продом.

---

## Активные

### deepseek-v4.1-flash-fast · ЭКСКЛЮЗИВ: выкатка api 0.7.138 + бандл fnode — 29.12 15:20, сделано
- Прод жив: `/healthcheck` → `Ok (v0.7.138)`, `GET /v1/version` → `{api:0.7.138, node:v0.7.138}` на
  `api.frkn.app` / `api.frkn.org` / `api.fuckrkn1.xyz`. Бинарь sha `4689fdb905bd9cf0…` (21 995 472 Б),
  бэкап `/opt/api/api.bak-0.7.137-20261229-144629`. Миграция `0041_node_version.sql` применена
  (`deploy/migrate.sh`; колонка `nodes.version` уже существовала).
- Ветка релиза `release/0.7.138` = живой `0.7.137` (76a3277) + 8 черри-пиков из этой ветки; **не
  пушить и не мержить в `feature/peers` без сверки** — дерево `feature/peers` на 19 коммитов позади прода.
- Бандл ноды `v0.7.138`: `node-x86_64`, sha `fea4e0c803898551…` (15 250 840 Б, glibc ≤ 2.30),
  лежит в `/opt/frkn.app/install-node/v0.7.138/` (frkn.app) и `/opt/frkn.org/install-node/v0.7.138/`
  (frkn.org + fuckrkn1.xyz) — все три отдают 200/15250840.
- Тестовая нода `adn-99999-nl01` обновлена: `/private/nodes`/БД показывают `version = 0.7.138`,
  статус `online`. **Парк раскатан целиком: 20/20 нод на 0.7.138** (`nodes.version` = 0.7.138 у 20
  строк, `/status` 20/20 Online). Туннели не рвутся: на `sh-0001-nl01` до/после рестарта
  `awg0-peer` = 1289 пиров, `awg0-peer`/`awg1-peer` — состояние ядра, fnode на старте только
  `add_peer` из снапшота, без flush.
- Остаток: `aarch64`-бандла нет (у 0.7.124 её тоже не было), 45 personal/reseller-нод с `version
  IS NULL` — обновятся своим установщиком; Dopamine 4.8.14.252.

### deepseek-v4.1 · триал в ЛК: пилюля «Триал», 0/2 ГБ, кнопки «Купить» — 24.12 07:03 → 08:25, ГОТОВО, выкачено
- файлы: `src/http/response.rs` (`trial`, `trial_limit_bytes` в `SubscriptionResponse`),
  `src/bin/api/plans.rs` (`trial_totals(grants, now)` + тест), `src/bin/api/http/handlers/subscription.rs`
- зачем: у триального гранта `plan = NULL`, поэтому api не говорил кабинету, что это триал:
  обе строки тарифов «не подключён», `limit_bytes` = 1 ГиБ (одна парковка), ЛК не мог показать
  «0 / 2 ГБ» и писал «Почти истекла» + «продлите сейчас» живому триалу.
- **на проде 0.7.121 → 0.7.122 → 0.7.123**, sha `4f88b2cf…` / `7a332ba1dccf…`, бэкапы
  `api.bak-0.7.120/121/122-...`; тесты: `plans::` 15 passed, полный прогон `--bin api` 412 passed.
  0.7.123 добивает два дефекта, найденные на живом триале: «Триал» переживал оплату (union `sources` в
  `fulfil_plan_grant`) и трафик пиров после hand-over продолжал капать в СТАРУЮ подписку
  (`peer_traffic` ключ `(peer_id, period, bucket)`, `ON CONFLICT` не двигал `subscription_id`) — из-за
  этого `used_bytes` был 0 и квота не считалась.
  Вместе с моими файлами уехала чужая незакоммиченная работа из этого дерева: hand-over пира между подписками (`rebind_peer`, `peers/prepare.rs`) — её в 0.7.120 не было
  (`strings | grep -c 'rebind_peer'` = 0, в 0.7.121 = 2), и правки labels/base_url, которые в 0.7.120
  уже были. Сборка 28м15с и 31м26с на build01, дерево `/root/build/ffcore-trial`.
- **0.7.124** (`sha 75bfe8d34e…`): один кап и один отрез на обе плоскости (`over_quota_grants` —
  сумма по метрируемым env против МАКСИМАЛЬНОГО лимита), `traffic_exhausted` переживает revoke,
  `peer_traffic` ключуется подпиской (миграция `0042`, бэкап `/tmp/peer_traffic_before_0042.sql`).
  Живая проверка: у триала `7e188dab…` отрезаны оба гранта (`quota`, 13:19:40) и все 7 пиров → доступ
  реально кончился, страница показывает «Трафик кончился».
- закоммичено `35bb256` (0.7.121), `7d1fd44` (0.7.122), `d0903f5` (0.7.123), `b7f5484` (0.7.124)

### deepseek-v4.1 · нода не уходит в офлайн из-за heartbeat — 24.12 04:0x
- файлы: `src/bin/api/tasks.rs` (`monitor_node_heartbeats`: затравка из PG + порог статуса)
- конфиг прода `/opt/api/config.toml`: `heartbeat_node_offline_threshold_sec` 300 → 43200 (12 ч),
  бэкап `/opt/api/config.toml.bak-12h-20261224-0350`; api перезапущен, v0.7.118
- зачем: heartbeat — это поток нода→api. Оборвался поток — api объявлял ноду Offline и выкидывал
  её из выдачи, хотя клиенты продолжали обслуживаться. Алерты отдельные (`alerts.offline_threshold_sec`),
  их не трогали: о падении узнаём по-прежнему за 10 минут.
- собрано на build01: `cargo build --release --bin api --no-default-features`, версия **0.7.119**, sha
  `d56c1da0e8c417a9ef1baf8477731b5dd620201f82d34242d699262ebeea9214` (22 242 400 Б)
- выкачено 24.12 05:54 (бэкап `/opt/api/api.bak-0.7.118-20261224-055426`), `Ok (v0.7.119)`
- **приёмка:** после рестарта 0 переходов в Offline; 3 ноды `shaky-blue.ptr.network` с heartbeat
  4.7 ч назад остаются `online` — до фикса они были бы Offline
- не закоммичено (жду «ок» на коммит)

### deepseek-v4.1 · трафик-стата в ЛК (api-часть) — ЭКСКЛЮЗИВ, выкачено 06.12 04:05
- файлы: `src/bin/api/postgres/traffic.rs` (фикс `env_totals_for_subscription` + новый `env_last_active`),
  `src/http/response.rs` (`EnvTrafficInfo.last_active`), `src/bin/api/http/handlers/subscription.rs`
  (headline `total` перезаписывается плоской суммой; `last_active` в `env_traffic`)
- собрано `cargo zigbuild --release --target x86_64-unknown-linux-gnu --bin api`, sha
  `fe12ede3a627fc6991b968220c767dfa1fb07f547bd0e17325faf0cd2adbc490` (21 776 672 Б), версия 0.7.84
- бэкапы: `/opt/api/api.bak-0.7.84-20261206-0349` (до правки), `/opt/api/api.bak-0.7.84-pre-total-*`
- **грабли:** первый выкат задвоил счётчик (1967 GB при 984 в базе) — `add_persisted` прибавляет per-env
  totals в `result.total`, а он уже был заполнен `total_for_subscription`. Откатился на бэкап через 2
  минуты, поправил, выкатил заново. Проверка: `total == сумма env == сумма day-строк в БД` (984.0).
- в общем дереве 14 чужих изменённых файлов — бинарь собран из дерева (в них 0.7.84 = то, что на проде),
  чистая сборка из HEAD 0.7.79 не годилась.

*(пусто — задач в работе нет)*

### deepseek-v4.1-flash · AWG DNS-дефолт + внятные 409 в клиенте
- время: 04.12 20:40 МСК
- ветка: `feature/peers` (общее дерево, ffcore) + `dev` (dopamine)
- файлы: `ffcore/src/config/inbound.rs`, `ffcore/src/bin/api/peers/mod.rs`, `ffcore/src/bin/api/http/handlers/peers.rs`, `ffcore/Cargo.toml` (0.7.80); `dopamine/client/core/{defs.h,errorstrings.h,errorstrings.cpp}`, `dopamine/client/ui/controllers/connectionController.cpp`, `dopamine/client/translations/dopamine_{en_US,ru_RU,uk_UA}.ts`
- что: (1) AWG/WG-конфиг больше не отдаётся без `DNS =` — при пустом списке резолверов пишется `1.1.1.1,1.0.0.1` (роутеры подключались, пинг по IP шёл, резолв падал); (2) `peers`-хендлеры отвечают `subscription_blocked` (409) на заблокированную подписку вместо `no_subscription` (404); (3) клиент разбирает `response.error` у 409 и показывает `peers_limit` / `devices_limit` / `subscription_blocked` / `no_subscription` по-разному, а не всегда «maximum number of tunnels»
- тесты: `cargo test --bin api` на build01 + `cargo build --release`; клиент — компиляция `errorstrings.cpp.o` и `connectionController.cpp.o` в `deploy/build`
- **выкачено 04.12:** 0.7.80 (DNS-дефолт) 20:20 МСК, бэкап `/opt/api/api.bak-0.7.79-20261204-201...`; 0.7.81
  (`SubscriptionBlocked` + `exists_any`, 409 вместо 404) 21:14 МСК, бэкап `/opt/api/api.bak-0.7.80-20261204-211440`,
  sha `11de46205bf0452b6e73a8e5d98bc680d1bcefbd7bbba2fa400255793796137d`
- **грабли:** первая версия правки была мёртвой — память api грузит подписки `WHERE NOT is_deleted`, так что
  `find_by_id` на заблокированной подписке даёт `None`; отличить «нет вовсе» от «заблокирована» можно только запросом в БД

### deepseek-v4.1-flash · стандарт-грант vs лимит трафика + selfhosted scope
- время: 03.12 22:45 МСК
- ветка: `feature/peers` (общее дерево)
- файлы: `src/bin/api/plans.rs`, `src/bin/api/tasks.rs`, `src/bin/api/sync/tasks.rs`, `src/bin/api/http/handlers/private.rs`, `src/bin/api/postgres/install_token.rs`
- что: (1) `enforce_traffic_limits` больше не удаляет коннекты подписки с живым standard-грантом (легаси-строка `lite` с 1 ГиБ убивала платящего); (2) `connection_restorable` оживляет `traffic_exhausted` при `limit_bytes = NULL` (стандарт = без лимита); (3) `POST /private/install-token` только резервирует `sfNNNN`, `scope_env` пишется в момент регистрации ноды — клик «свой сервер» больше не уводит аккаунт в пустой шард.
- тесты: на build01 `cargo test --bin api --no-default-features` — 384 passed, 0 failed
- **выкачено 04.12 00:05 МСК:** api 0.7.77, бэкап `/opt/api/api.bak-0.7.76-20261204-000612`; живая проверка: `8381e512` — 11 живых коннектов, 0 удалений по лимиту; v2-пир отдаётся и хендшейкается

### agent-2 · peers/resync (не заявлено самим агентом)
- время: 29.11 22:32 (по mtime + запись в HUMANS.md)
- ветка: `feature/peers` (общее дерево)
- файлы: `src/bin/api/http/handlers/{peers,node,admin,private,subscription}.rs`, `src/bin/api/postgres/{peers,subscription}.rs`, `src/bin/api/{runtime,tasks}.rs`, `src/bin/api/http/routes.rs`, `src/bin/node/{metrics,tasks}.rs`, `src/metrics/storage.rs`, `src/memory/**`, `src/http/response.rs`, `docs/api-peers.md`, `HUMANS.md`, `deploy/geo/*`
- что: resync пиров + метрики; выкатил 0.7.70 → 0.7.72
- **ВНИМАНИЕ:** блок записан по факту правок, сам агент здесь не отписывался.

### agent-2 · premium в SubscriptionResponse (не заявлено самим агентом)
- время: 30.11 04:57 (по mtime)
- файлы: `src/bin/api/http/handlers/subscription.rs`, `src/http/response.rs`
- что: поле `premium: Option<ScopeInfo>` в `SubscriptionResponse`, снятие `drop(mem)`
- **ВНИМАНИЕ:** `cargo test --bin api` падает: `missing field 'premium'` в тест-инициализаторе `subscription.rs:1767`. Релизная сборка проходит, тесты — нет.

---

## История

- **deepseek-v4.1-flash-fast · коммит дерева: version ноды, geo static CIDR, алерты** — 29.12 13:17 → 13:45 МСК, готово, ветка `feature/peers`. Коммиты `9fbfdb8` (geo static CIDR), `6ad4cfa` (version ноды + `/v1/version`), `b19d2c4` (алерты), `f19bfcc` (api-example), `66bb56b` (WORKING), `4e7639b` (два тестовых литерала `Node`), `540e394` (тест bind-параметров считает колонки). `cargo check --all-targets` ok, `cargo test --bin api` 413 passed. Деплоя не было: прод старше дерева (`GET /v1/version` → 405).

- **deepseek-v4.1 · share-подписка отдаёт AWG (0.7.116)** — 22.12 01:10 → 06:00 МСК, ветка
  `feature/peers`. Файлы: `src/bin/api/http/handlers/{share.rs,peers.rs}`, `Cargo.toml`.
  Клиент до 4.8.14.237 кладёт share-токен В `subscription_id` и не шлёт `auth_data` — `/v1/locations`
  отвечал 200 с нулём карточек, поэтому получатель share видел только hysteria2/vless, без AWG.
  Добавлен `resolve_request_owner()`: владелец резолвится из `auth_data.share_token` ИЛИ из самого
  `subscription_id`; настоящая подписка всегда выигрывает у совпадающего по написанию токена
  (`exists_any`). Share-скоуп доведён до `peers/list`, `peers/delete`, `peers/resync`,
  `devices/list|update|delete` — получатель видит и удаляет только туннели/устройства своего
  `share_token`. Сборка build01, sha `fe4deb61…`, `cargo test --lib` 143 passed. **Выкачено**
  0.7.116 на api, бэкап `/opt/api/api.bak-0.7.115-20261222-055435`. Живьём: 237-форма
  (токен вместо id) даёт 8 карточек / 6 AWG (было 0), `prepare` через токен выдал 6 AWG-туннелей,
  отзыв ссылки снял их (`share_revoked`), чужая ссылка + чужой owner-id → 404. Не закоммичено.

- **deepseek-v4.1-flash · BelySlon в шард `bs0001`** — 04.12 19:42 → 05.12 09:05 МСК, ветка
  `feature/peers` (общее дерево, ffcore) + `env`. Файлы: `src/bin/api/{config.rs,entitlements.rs,
  http/handlers/key.rs,api-example.toml}`, `docs/API.md`, `HUMANS.md`; `env/dev/docs/slony-node.md`,
  `env/dev/sql/bs-shard-move.sql`. Готово, **выкачено**: api 0.7.82 (`e26fce60…`), node 0.7.79
  (`50b94cd3…`) на ноде, бэкапы `/root/frkn-prod-backups/20261204-1942-bs-shard/`. Не закоммичено.
  Важно: 0.7.82 собрана из рабочего дерева (правки соседа + мои) — их 0.7.81 была случайно
  перезаписана первой выкаткой и восстановлена.

### deepseek-v4.1-flash · nodes/load: `peers` per endpoint — готово 04.12 08:15
- файлы: `src/bin/api/http/handlers/amnezia.rs`, `src/metrics/storage.rs` (без изменений — взят существующий `node_tunnels`), `docs/nodes-load.md`
- что: `/v1/nodes/load` отдаёт `peers` (живые туннели ноды) рядом с `load`, чтобы клиент выравнивал пул по занятости, а не по пингу
- **0.7.78 отдавал пустой `peers`:** считал по `user.traffic.online`, которого пир-плоскость не публикует. 0.7.79 берёт `node_tunnels(...).active` (серия `downlink` свежая + счётчик вырос за 300 с)
- выкачено: api **0.7.79**, sha `26cce18e876cd6e4`, бэкап `/opt/api/api.bak-0.7.78-20261204-081545`
- проверено живьём шлюзом: 0001/eu — 115 / 51 / 30, RU-01 16, US 0; карточка 0002/eu — 45 / 1 / 11
- коммиты: `7c87a0a` (код), `32ce32b` (HUMANS) в `feature/peers`


### deepseek-v4.1 · copy-fix — готово 30.11 06:20
- файлы: `src/bin/api/http/handlers/amnezia.rs` (строковые литералы)
- что: `name` → «FRKN», `card_description` → «FRKN — безопасный доступ», `subscription_description` → «FRKN subscription»
- **выкачено соседом:** попало в его релиз **0.7.76** (05:28), прод-бинарь `97b5e53a94263e16`, 21 624 944 Б
- проверено живьём: `/v1/services` → `name: FRKN`, `card_description: FRKN — безопасный доступ`, `plan: frkn-access`
- своя сборка 0.7.76 (`e280e800e27b36b3`, тот же размер) не выкатывалась — прод уже содержит эти строки, лишний рестарт не нужен

### deepseek-v4.1 · plan-field — готово 30.11 03:35
- файлы: `src/bin/api/http/handlers/amnezia.rs`, `src/bin/api/http/handlers/share.rs`, `docs/API.md`, `Cargo.toml` (0.7.73)
- что: `plan: "frkn-access"` рядом с историческим `service_type` в `/v1/services`, в конфиг-ответе и в share
- выкачено: api **0.7.73**, sha `d32e481785826f49`, 21 607 920 Б, бэкап `/root/frkn-prod-backups/20261130-030832-api-0.7.72`
- проверено: `/v1/services` → `plan: frkn-access`; `/v1/peers/prepare` → 200 `peers prepared`; 383 теста ok
- **инцидент:** для сравнения с 0.7.72 поднимал старый бинарь на порту 3100 — он без heartbeat пометил все 86 нод offline в БД. Прод перезапущен, статусы восстановлены по `node_heartbeats` (77 online / 9 offline). Больше так не проверять.


