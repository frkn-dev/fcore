# Fc0re — AGENTS.md

## Прод api: только чтение, всё остальное — по разрешению

`darkmachine2.frkn.org` (`91.199.137.92`, из агентских сессий обычно через `frkn-api-jump`)
— это **живой прод `api.frkn.org`**. Любая работа на этой машине, кроме read-only,
**запрещена**, пока в текущей беседе не получено явное «да» на конкретное действие.

- **Можно:** читать файлы, конфиги и логи; `systemctl status`, `docker ps`, `psql` с `SELECT`;
  `curl` к API; `git status/log/diff`.
- **Нельзя без явного «да»:** сборка (`cargo build`, `cmake`, `make`), тесты, `apt`/`pip`/установки,
  правки любых файлов, `rsync`/`scp` в эту сторону, рестарты и перезапуски сервисов,
  миграции и вообще любые записи в БД, деплой, эксперименты.
- **Билдить на этой машине нельзя вообще** — даже «быстро проверить, компилируется ли».
  Билд-хосты: `build01` (`root@45.9.13.213`).
- **Сомневаешься, read-only это или нет — считай, что нет**, и спроси.

Общее правило по всем машинам и репозиториям: **любая работа, кроме read-only, требует
авторизации** — явного «да» владельца в текущей беседе на это конкретное действие.
Согласие на просмотр не является согласием на изменение. Выкатка, рестарты и удаление
чего-либо на серверах — всегда после отдельного «ок».


Cluster control plane for Xray/Shadowsocks/Hysteria2/Wireguard/Amnezia-Wireguard/MTproto.
Rust, **nightly toolchain**, PostgreSQL + ZeroMQ. Binaries: `api`, `node`, `auth`, `mesh`.
Architecture and features: `README.md`. Internals: `docs/ARCH.md`.

## WORKING.md — the lock between agent sessions

The repo root has `WORKING.md`: which agent is doing what right now. Several
sessions often work in the same tree, and without this file they cut each other
off — one commits another's WIP, the next rolls back production.

- **Before a task** — read `WORKING.md`. Files/branch claimed → do not start, tell the user.
- **Before the first edit** — add yourself to "Активные": who, MSK time, branch, files, what you do.
- **When done** — move the block to "История" with the commit hash.
- Never edit another agent's block. A deploy gets its own `ЭКСКЛЮЗИВ` block.
- Build from your own worktree, not the shared tree.

## HUMANS.md — work status

The repo root has `HUMANS.md`: a human-readable status file with the current branch, task, done items, next steps, and blockers.

- At task start, update `Current` (branch, task, status, date).
- At task end, add a `Done` entry (date, short description, commit hash if any) and refresh `Next`.
- Keep `Done` short: last 5–10 items; full history lives in git.
- `HUMANS.md` is "what we are doing now"; `AGENTS.md` is "how we work". Do not duplicate rules.
- Never put secrets in it: tokens, passwords, private keys.
- For cross-repo work, use the same short Task ID and link the other `HUMANS.md` files.
- If blocked, record it under `Blockers / Notes`, not only in chat.

## What to read first

| Doc | Covers |
|---|---|
| `README.md` | what the binaries do, prerequisites, build & release flow |
| `docs/ARCH.md` | module layout, task model, how api/node/auth talk |
| `docs/API.md` | HTTP API surface (`/v1/...`, `/sub/<token>`, `/private/...`) |
| `docs/PROTO.md` | api ↔ node ↔ auth protocol on the ZeroMQ bus |
| `docs/node-pool.md`, `docs/private-nodes.md` | pools, private nodes, share tokens |
| `docs/*-setup.md` | per-protocol node setup (VLESS/REALITY, Shadowsocks, VMess, SNI) |
| `deploy/migrations/README.md` | migration policy |

## Layout

- `src/bin/{api,node,auth,mesh}/` — each has its own `*-example.toml`, README and systemd unit.
- `src/proto/` — xray protobuf; `build.rs` compiles it with a vendored `protoc` (feature `xray`).
- `deploy/` — `api-deploy.sh`, `auth-deploy.sh`, `node-deploy.sh`, `migrate.sh`, `migrations/`.
- `dev/` — local helpers: `docker-compose.yml` (throwaway postgres), `*.sql`, `*.requests`, `xray-config.json`, `h2.yaml`.
- `docs/`, `experimental/`, `snapshots/` — reference material; do not treat snapshots as source.

## Build & test

```bash
cargo build --release --bin api  --no-default-features
cargo build --release --bin auth --no-default-features
cargo build --release --bin node --features xray,wireguard,amnezia-wg

cargo test --lib
```

- Feature flags are load-bearing: `api`/`auth` build **without** default features, `node` needs `xray,wireguard,amnezia-wg`. A plain `cargo build` is not the release build.
- **Build the linux binaries on the build host (`build01`, 45.9.13.213), never on the api host and never on a mac.** The api host is x86_64 linux, so a mac build lands there as an arm64/macOS binary and systemd dies with `Exec format error` — that took production down for ~1.5 min. Compiling on the api host itself steals its CPU from live traffic. Path on the host: `/root/build/ffcore` → `target/release/api`.
  - `ssh build01` works (alias in `~/.ssh/config`). A **non-interactive ssh does not source the profile**, so every remote build needs `export PATH=/root/.cargo/bin:$PATH` or `cargo: command not found` — and the script then silently reports the *previous* `target/release/api` and its sha256, which looks like a successful build of the new code. Check the sha changes, or check `Cargo.toml` version on the host, before deploying.
- A locally built `target/release/api` (macOS arm64) is for tests only; before any deploy check `file <binary>` says `ELF 64-bit LSB … x86-64`.
- CI (`rust.yml`, `release.yml`) is `workflow_dispatch`-only and runs on the self-hosted build server. The normal path is `frkn-services`'s `deploy/server-release.sh`, not GitHub Actions.
- Version lives in `Cargo.toml` and is bumped on the feature branch.

## Migrations & DB

- SQL lives in `deploy/migrations/`, applied in filename order by `deploy/migrate.sh`.
- Migrations run **at deploy time, never at api startup**: run `migrate.sh` *before* installing/restarting `api` — the new binary may read new columns unconditionally.
- Local DB: `docker compose -f dev/docker-compose.yml up -d` (postgres on 127.0.0.1:5432, data in `dev/data/`).

## Git

- Work on `feature/<name>`; never commit straight to `main`.
- No merge into `main` without the word "мержим" from the user. `--no-ff` only.
- Commit and push only on explicit request. Do not commit `target/`, local snapshots, or real configs with secrets.

## Deploy & safety

1. **No prod actions without explicit permission** — ssh to hosts, config changes, service restarts, migrations, binary uploads.
2. Release: tag pushed first, then from the `frkn-services` checkout
   `BUILD_HOST=root@us.frkn.org ./deploy/server-release.sh fcore <tag>`.
   fcore builds take ~45 min; if the local ssh times out, look at `/opt/build/out/<tag>/fcore/` on the build server and finish `gh release create` manually.
3. Install on a host from the published release: `sudo ./deploy/api-deploy.sh vX.Y.Z` (`auth-deploy.sh`, `node-deploy.sh` same shape).
4. Real `config.toml` files stay on the hosts; only `*-example.toml` is committed.

## Pitfalls

- Node metrics live **in memory**: restarting `api` resets the 24h/7d charts (they refill from scratch).
- One config = one server: each node has its own keys (AWG pubkey / REALITY), so "one card with failover" is only possible inside a pool.
- Share tokens: `share_tokens.node_id` is nullable — an env-wide token serves every online node of the env via `/sub/<token>`, and `/v1/config` for it returns one node's config plus `node_ips` of the pool.
- In `/v1/services` keep the naming format `Устройство (NL4)` / `Устройство (Finland)`; ` · ` prefix stays reserved for the protocol suffix.
- `panic = "abort"` and LTO in release profile — backtraces in release builds are useless, debug with a dev build.

## Style

- Code comments and commit messages are written in **English**; Russian comments in the code you touch get translated as part of that change (user-facing docs/HUMANS.md stay Russian).
- Minimal diffs, idiomatic Rust matching the surrounding module, no speculative abstraction.
- Public API changes: update `docs/API.md` and the endpoint list in the sibling repo that consumes it.
- If behaviour described here changes, update this file.

## Sibling repos

| Repo | Why it matters |
|---|---|
| `../frkn-services` | holds `deploy/server-release.sh` (build server) and the payment/marketing services |
| `../frkn.org` | site + cabinet consuming `/private/...`; subscription pages |
| `../dopamine` | client that imports `/sub/<token>` configs |
| `../env` | live server configs, node inventory, cross-repo index |
