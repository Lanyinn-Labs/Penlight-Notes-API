# Changelog

## Unreleased

暂无未发布变更。

## 0.5.0 — 2026-12-30

- 同步上游 Sirius API Proxy 至 **1.4.0**，并将底层协议实现重构为按需引入的 Cargo Workspace 分层子 crate（`sirius-core`、`sirius-net`、`sirius-protocol`、`sirius-cache`、`sirius-global-sdk`、`sirius-master`、`sirius-internal`、`sirius-game`、`sirius-routing`、`sirius-master-pipeline`），移除未使用的服务端、Registry、Asset Dispatch 与数据库组件，并继续裁剪 Redis / Git / PostgreSQL 依赖。
- 随附 Protobuf 协议目录迁至根目录 `protocol/`（同步更新 `data/jp-client.json`、Docker 镜像与发行包布局），保留原生激奏 Arena 协议扩展与日服 `GetPlayerData` 精简逻辑。
- 继承上游 1.4.0 的多项稳定性与安全改进：非 gRPC 响应快速失败、未知 Protobuf 字段检测、Master 更新直接取自自身 `VERSION` 响应并支持连续失败退避与维护期状态区分，以及依赖安全更新。

## 0.4.2 — 2026-12-29

- 日服客户端版本更新至 1.3.0 / 1.4.0。
- 兼容日服 1.4.0 `MasterManifest.json` 新增的可选 `releaseVersion` 字段并补充安全校验与单元测试，修复 Master 自动更新校验失败问题。

## 0.4.1 — 2026-12-09

- 日服客户端版本更新至 1.2.0，并精简账号检查逻辑。
- 为内部 `crates/sirius-api-proxy` 拆分 `server` 特性，主服务默认关闭未使用的服务端依赖（`sqlx`、`redis`、`axum-server`、压缩库等），依赖树减少 84 个 Crate，并启用并行 ThinLTO 加快发布构建。
- 全面优化服务端热路径与防御性开销：API 响应改为强类型直接序列化与 `Arc<Value>` 零深拷贝共享；离线 Master 表结构改为 `OnceLock` O(1) 索引与轻量文本解析；榜线校验与缓存命中改为栈位掩码和单次遍历；精简竞技场/活动流式查询、Sirius 表缓存、配置读取与账号导出路径。
- 重构 GitHub Actions 与 Docker 构建流程：消除 `docker.yml` 重复触发 CI、增加 Dockerfile 依赖预编译缓存层、复用已通过冒烟测试的本地镜像直接推送，并拆分 Linux / Windows CI 检查。

## 0.4.0 — 2026-11-01

- 将底层协议代理库 `sirius-api-proxy` 从只读 `vendor` 结构迁移为内部维护与二次开发子包（`crates/sirius-api-proxy`），保留 Haruki Dev Team 及 Sirius Project 的原始 MIT 开源许可与归属声明，解除静态文件哈希锁定。
- 在协议层原生扩展激奏 Arena（竞技场）能力：补充 `entity/arena.proto` 与 `app/arena/arena_service.proto`，在代理路由及 `peer::Operation` 中支持 `Operation::ArenaRanking`，并提供在线榜单接口 `/{region}/arena/seasons/{season_id}/leagues/{league_id}/rankings`。
- 新增激奏 Arena 相关接口：`/{region}/arena/current`、`/{region}/arena/ranking-rewards`、`/{region}/arena/seasons`、`/{region}/arena/leagues` 及 `/{region}/arena/ranks`，支持根据当前时间判断正在进行的赛季、乐队 League 概况、段位梯次及榜单奖励档位。
- 日服 Master 资源目录新增 `arena-seasons`、`arena-leagues` 与 `arena-ranks`，自动关联 `MasterText` 解析 `name_ja`；完善 `events` 目录的日文名称解析。
- 日服客户端配置升级至 1.1.0（更新 `client_version` 及 CDN 凭据），拉取更新 Master 数据至包含激奏 Arena 与活动数据的最新快照（247 张表）。
- 按文件哈希缓存已解析的在线 Master 表，单条资源查询先按 ID 过滤并按需加载 `MasterText`，减少重复 JSON 解析与全表遍历。
- 在启动 Tokio 多线程运行时前完成环境变量默认项初始化，统一在线与离线目录查询逻辑，并补充 Master 读取告警日志。

## 0.3.2 — 2026-10-18

- 日服 Android 客户端参数更新为 1.0.6。
- 升级底层 Sirius API Proxy 至 1.3.6。

## 0.3.1 — 2026-10-06

- 增加 `ournotes-account@1` 账号导出接口与导出工具，供离线组队计算器导入。
- 日服 Android 客户端参数更新为 1.0.5，沿用已核对的 1.0.4 协议、CDN 认证和 Master key/IV。
- 已知限制：账号查询和导出仍受官方 Whoami 返回 HTTP 404 影响，尚未恢复；本次发布未修改账号认证流程。

## 0.3.0 — 2026-10-05

- 上游固定为未修改的 Sirius 1.3.3，日服使用完整 1.0.4 协议和原生编解码，恢复客户端更新后的在线查询。
- 增加当前日服活动查询及当前/指定活动档线 API，支持默认或自定义档位、排名开关判断、观测时间和响应完整度。
- 保持缺失名次为 null、真实零分为 0；缓存命中和失败不改变观测时间，保留并发合并、旧数据退避与容量保护。
- 适配官方维护、区域网络故障及玩家不存在错误；接入 Master 版本刷新、HTTP/2 保活和公开请求合并。
- Master 下载默认尝试 3 次，使用 250 ms 倍增退避；显式配置仍优先。
- 提供日服当前服装和已解锁服装的账号子资源，健康状态显示官方应用错误码。
- 拆分活动模块，增加统一开发检查、提交模板及 Conventional Commit 检查，CI 复用同一验证流程。

## 0.2.5

- 增加日服资源快照接口，供资源更新器检测资源版本及下载目录。
- 资源快照沿用现有 API Key 配置：留空时免认证，设置后使用相同密钥校验。

## 0.2.4

- 减少账号子资源查询对完整玩家数据的重复复制，并将大型 Master JSON 解析和目录整理移出异步工作线程。
- 合并资源目录的重复处理，减少日文文本 ID 匹配时的临时字符串分配。
- API Key 使用恒定时间比较，补充前缀、后缀及数字文本 ID 的回归检查。

## 0.2.3

- 修复在线日服资源目录对 `MasterText` 的多余依赖；无名称字段的资源和空表现在可独立读取。

## 0.2.2

- 适配日服 Android 客户端 1.0.3，更新内置 Master 表结构及 APK 来源摘要；只接受经验证的 1.0.3 元数据。
- 安卓版本监测改为只读，移除自动改配置、候选文档和草稿 PR 的遗留入口。
- 核对 1.0.3 的 CDN 认证与 Master key/IV，验证在线请求及 Master 更新；本地存档格式尚未单独验证。

## 0.2.1

- 日服关闭时跳过客户端和后台任务初始化；新镜像可从不兼容的配置缓存回退到自带有效配置。

- 客户端版本、协议路径、CDN 认证和 Master key/IV 集中到 data/jp-client.json，启动时从运行时 JSON 读取；Docker 启动时拉取最新配置并保留有效缓存。部署环境保留个人认证和服务参数。
- main 合并后自动发布预编译 Docker 镜像，Compose 默认使用 :main，通过一条拉取并重建命令更新。

- 破坏性重构为单份 .env：统一 PENLIGHT_* 命名，移除旧环境变量、.env.local 和原始 Sirius 配置入口。
- 账号路径直接启用日服，Master 使用 local/download/sync 模式，启动校验下载凭据及互斥数据来源。
- 安卓版本检测自动准备构建默认版本变更，工作流刷新默认分支基线、恢复候选 PR 并关闭已完成候选。

- 精简内部实现：复用上游查询类型、统一榜线错误、合并缓存锁及 Master 后台任务管理，保留现有 API 和配置功能。
- 健康状态展示底层客户端最近通信及独立 Master 更新状态，保留兼容字段。
- 公开玩家资料保留原始响应，增加等级、卡片日文名称和 UTC 时间摘要。
- 增加可配置的接口并发、请求速率、突发额度及总超时保护。

## 0.2.0

- 提供 Master 单次更新命令、后台更新配置示例和只读任务状态接口。
- 检测日服 Google Play 安卓版本变化，自动准备适配说明和草稿 PR。
- 增加版本检测测试及 CI 检查，更新 Docker 和二进制包中的配置、工具与文档。

## 0.1.0

- 日服现有账号的应用状态、公告、公开玩家资料、账号数据和排行查询。
- Master 快照校验、资源列表和详情、日文文本解析。
- 活动榜线缓存、请求合并、旧数据标记及统一错误响应。
- 按 MIT 许可嵌入 Sirius API Proxy，保留原始版权及完整许可。
- Linux/Windows CI、三平台二进制打包和 GHCR 镜像发布工作流。

当前活动 ID 1 已开放但关闭总分排名，实际总分档线待官方开放后验证；国际服在线接口尚未接入。
