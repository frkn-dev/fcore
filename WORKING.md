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

**Прод сейчас:** api **0.7.72** (бинарь 30.11 01:55, sha `25951725cd3128b4`, бэкап `/root/frkn-prod-backups/20261130-015527-api-0.7.71`).
**Версия в `Cargo.toml` дерева:** 0.7.73 — поднята под следующую сборку, ещё не выкачена.

---

## Активные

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


