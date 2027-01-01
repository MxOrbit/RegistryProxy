# RegistryProxy

[![Dockerhub](https://img.shields.io/docker/pulls/mmx233/registry-proxy)](https://hub.docker.com/repository/docker/mmx233/registry-proxy)

[English](README.md) · **简体中文**

自托管的轻量 Docker Registry 镜像代理服务，使用 Rust 编写。

## 快速开始

同一个镜像通过 `MODE` 选择目标 Registry，通过 `CACHE_MODE` 选择缓存方式。默认直连目标，也可以通过 [Bridge](#bridge) 将拉取请求交给有序的远端 RegistryProxy。

| `CACHE_MODE` | 适用场景 | 存储要求 |
|---|---|---|
| `none` | 直接代理，可运行多个副本 | 无需存储，忽略 `CACHE_DIR` |
| `local` | 单实例，挂载持久卷可复用缓存 | 一个实例独占一个目录 |
| `ha` | 多副本共享已完成的缓存，建议至少两个副本 | 共用 PostgreSQL 和 S3，每个副本独占临时目录 |

省略 `CACHE_MODE` 时，设置了非空 `CACHE_DIR` 就使用 `local`，否则使用 `none`。只有 `ha` 会连接 PostgreSQL、S3 并监听内部端口。

### 使用 Docker 启动

以下示例直接代理 Docker Hub。本地缓存和双副本启动示例见[本地目录](#本地目录)和 [HA 配置](#ha-配置)。

```bash
docker run -d \
  --name registry-proxy \
  --restart unless-stopped \
  -p 3000:3000 \
  -e MODE=single \
  -e CACHE_MODE=none \
  -e UPSTREAM=registry-1.docker.io \
  mmx233/registry-proxy:latest
```

在同一台主机上通过代理拉取镜像。

```bash
docker pull localhost:3000/library/nginx:latest
```

### 自行构建

```bash
git clone https://github.com/MxOrbit/RegistryProxy.git
cd RegistryProxy
docker build -t registry-proxy .
docker run -d -p 3000:3000 registry-proxy
```

## 环境变量

| 变量           | 默认值                      | 说明                                    |
|--------------|--------------------------|---------------------------------------|
| `PORT`       | `3000`                   | 监听端口                                  |
| `MODE`       | `single`                 | `single` 单一上游 / `route` 根据子域名路由       |
| `UPSTREAM`   | `registry-1.docker.io`   | 单一模式下的上游地址                            |
| `AUTH_URL`   | `https://auth.docker.io` | Docker Hub 的 token 服务              |
| `BLOCKED_UA` | `netcraft`               | 屏蔽的 User-Agent（逗号/空格分隔）               |
| `AUTH_MODE`  | `noauth`                 | `noauth` 允许匿名访问代理 / `basic` 要求入口 Basic Auth |
| `AUTH_USER`  | -                        | 代理入口用户名（`AUTH_MODE=basic` 时必填）      |
| `AUTH_PASS`  | -                        | 代理入口密码（`AUTH_MODE=basic` 时必填）       |
| `UPSTREAM_AUTH_FILE` | -               | 上游 registry 凭据 JSON 文件路径，启动时读取一次 |
| `BRIDGE_CONFIG` / `BRIDGE_CONFIG_FILE` | - | 有序主备配置 JSON 或其文件路径，省略时直连 |
| `BRIDGE_AUTH` / `BRIDGE_AUTH_FILE` | - | 远端入口凭据 JSON 或其文件路径，按名称引用 |
| `ROUTES`     | -                        | 自定义路由表 JSON，`MODE=route` 时生效          |
| `CACHE_MODE` | 自动 | `none` 关闭缓存，`local` 使用本地缓存，`ha` 共享 PostgreSQL 和 S3 |
| `CACHE_DIR` | - | local 持久目录或 ha 独占临时目录。未指定 CACHE_MODE 时，设置此项即启用 local |
| `CACHE_TEMP_MAX_SIZE` | - | 同时下载的临时文件预留上限，如 `10Gi` |
| `CACHE_TEMP_MIN_FREE` | - | 接纳下载后磁盘至少保留的可用空间，如 `2Gi` |
| `CACHE_GC_THRESHOLD` | -                | 按容量回收的低、高水位，如 `80Gi:100Gi`，仅 local 支持 `90%:95%` |
| `CACHE_TTL`  | -                        | 按时间回收，对象最后一次访问后保留多久，如 `7d`      |
| `CACHE_GC_INTERVAL` | `5m`              | 回收检查间隔                                |
| `RUST_LOG`   | `info`                   | 日志级别，如 `debug`、`warn`                  |

## 使用方式

假设你的服务部署在 `https://docker.example.com`：

### 直接拉取

```bash
docker pull docker.example.com/library/nginx:latest
docker pull docker.example.com/stilleshan/frpc:latest
```

### 配置为镜像加速

```bash
sudo tee /etc/docker/daemon.json <<-'EOF'
{
  "registry-mirrors": ["https://docker.example.com"]
}
EOF
sudo systemctl daemon-reload
sudo systemctl restart docker
```

### 路由模式

设置 `MODE=route` 后，可通过子域名前缀路由到不同 registry：

| 子域名前缀        | 上游 Registry          |
|--------------|----------------------|
| `quay`       | quay.io              |
| `gcr`        | gcr.io               |
| `k8s-gcr`    | k8s.gcr.io           |
| `k8s`        | registry.k8s.io      |
| `ghcr`       | ghcr.io              |
| `cloudsmith` | docker.cloudsmith.io |
| `nvcr`       | nvcr.io              |

可通过 `ROUTES` 环境变量扩展路由表。

### `ns` 参数

containerd 等客户端配置镜像加速时会在请求上附带 `?ns=<registry>`，代理按它选择上游。
直连时，`ns` 只能是 Docker Hub（`docker.io`）、`UPSTREAM` 或路由表中的 registry，其他值返回 `403`。启用 Bridge 后按组匹配目标。
代理在本地处理路由参数，回源只携带各端点支持的协议参数。客户端传入未支持的查询参数时返回 `400`。

### 认证

在 `basic` 模式下，客户端使用代理账号登录，凭据只用于代理入口。未配置上游凭据的 registry 继续使用匿名回源，代理在上游要求 Bearer token 时自行匿名申请。上游返回 `401` 时，代理向客户端返回 `403`。

### 上游 Registry 凭据

```json
{
  "registry.example.com:8443": {
    "username": "pull-bot",
    "password": "replace-with-a-robot-secret",
    "trustedrealms": ["https://auth.example.com:443/"]
  },
  "registry-1.docker.io": {
    "username": "docker-user",
    "password": "replace-with-a-personal-access-token"
  }
}
```

registry 键使用 `host[:port]`，按规范化后的主机名和 HTTPS 端口精确匹配。主机名大小写等价，省略端口等同于 `:443`。通过 `ns=docker.io` 访问 Docker Hub 时，凭据键使用 `registry-1.docker.io`。`username` 和 `password` 必须是非空字符串，且不能包含控制字符，用户名也不能包含冒号。`password` 可以填写密码、PAT 或机器人账号密钥。

对于配置了凭据的 registry，代理在拉取时使用该账号交换 Bearer token，或响应同源 HTTPS registry 的 Basic 认证挑战。代理按上游、账号和仓库权限范围在内存中复用有效 token。`AUTH_MODE=noauth` 仍可启动并记录警告，此时所有能访问代理的客户端都能借用上游账号的拉取权限。请使用仅有必要仓库拉取权限的账号。

凭据可以发送到同源 HTTPS token 服务，Docker Hub 还内置允许 `https://auth.docker.io:443`。跨源 token 服务必须通过可选的 `trustedrealms` 显式授权。每项只接受 `https://host[:port]`，可带末尾 `/`。主机和有效端口必须精确匹配，配置值禁止通配符、用户信息、其他路径、查询参数和片段。携带凭据的 token 请求只跟随同源重定向。

上游拒绝配置的凭据，或 token 服务超出信任范围时，代理返回 `403`。携带凭据的 token 请求遇到连接错误、被禁止的重定向或无效 token 响应时，代理返回 `502`。

## Bridge

先部署同版本的远端 RegistryProxy，为每个远端提供公共 HTTPS 入口，证书链须受程序内置的 Mozilla 根证书信任。远端按自己的允许列表和 `UPSTREAM_AUTH_FILE` 回源。将支持相同 Registry、具有相同访问权限的远端放入一组。首个匹配组的第一个端点优先，后续端点按声明顺序备用。只支持一层转发。

### 两副本部署

将下列内容保存为 `bridge-values.yaml`，把地址替换为远端入口的 `host[:port]`。示例中两个远端使用相同的入口 Basic 账号。匿名部署可省略 `existingSecret` 和创建 Secret 的步骤。

```yaml
replicaCount: 2
existingSecret: registryproxy-credentials
cache:
  mode: none
bridge:
  groups:
    - endpoints:
        - address: proxy-a.example.com
        - address: proxy-b.example.com
```

将远端凭据保存为仅部署者可读的 `bridge-auth.json`。省略 `authRef` 的端点使用 `default`，缺少 `default` 时匿名连接。

```json
{
  "default": {"username": "bridge", "password": "replace-with-remote-password"},
  "overseas": {"username": "reader", "password": "replace-with-second-password"}
}
```

```bash
kubectl create secret generic registryproxy-credentials --from-file=BRIDGE_AUTH=bridge-auth.json
helm upgrade --install registryproxy ./charts/registryproxy -f bridge-values.yaml
```

Chart 将 `bridge` 序列化为 `BRIDGE_CONFIG`。也可以用 `extraEnv[].valueFrom.secretKeyRef` 单独引用 `BRIDGE_AUTH`。每个输入只设置一次，检查 `existingSecret` 里通过 `envFrom` 导入的键，避免与模板或 `extraEnv` 重名。显式引用的账号必须存在。

### 环境变量和文件

将配置保存为 `bridge.json`，例如下列三组。配置和凭据可独立选择环境变量或文件，两者都在启动时读取。

```json
{
  "retryBudget": "30s",
  "cooldown": "30s",
  "groups": [
    {"endpoints": [{"address": "proxy-a.example.com"}, {"address": "proxy-b.example.com"}]},
    {"registries": ["docker.io", "ghcr.io"], "endpoints": [{"address": "proxy-c.example.com:8443", "authRef": "overseas"}]},
    {"registries": ["*"], "endpoints": [{"address": "proxy-d.example.com"}]}
  ]
}
```

使用已安装的二进制启动一个无缓存实例。以下两条命令任选一条。

```bash
CACHE_MODE=none BRIDGE_CONFIG="$(cat bridge.json)" BRIDGE_AUTH_FILE=bridge-auth.json registry-proxy
CACHE_MODE=none BRIDGE_CONFIG_FILE=bridge.json BRIDGE_AUTH_FILE=bridge-auth.json registry-proxy
```

本地按 `ns`、路由模式下的 `hubhost` 或 Host 首标签、`UPSTREAM` 的顺序确定目标。省略 `registries` 表示本地允许列表。精确列表可接纳表外的私有 Registry。`["*"]` 接纳任意合法目标，未命中时由远端决定是否支持。主机名忽略大小写，省略端口等同于 443，`docker.io` 等同于 `registry-1.docker.io`。上例访问 Docker Hub 时顺序为 A、B、C、D，访问 Quay 时为 A、B、D，表外目标只会发往 D。

客户端凭据只用于本地 `AUTH_MODE`。远端只收到对应的 Bridge 账号以及原目标、仓库和引用。请只配置可信端点，按权限分组。**匹配检查发生在本级缓存查询之前。** 通配组允许任何合法目标命中已有 digest，命中时远端无法重新鉴权。缩小权限时请同时清理或更换各级[共享缓存域](#内容缓存)。

### 切换与恢复

Bridge 按配置顺序尝试匹配的远端。**请求失败时可以切换端点，下载慢时默认只记日志。** 所有远端都不可用时，代理向客户端返回错误，不会绕过 Bridge 直连源站。

#### 请求失败时如何切换

沿用上例，拉取 Docker Hub 镜像时，第一组有 A、B 两个端点，第二组有 C。假设各端点起初都可用，A 的响应决定下一步。

| A 遇到的情况 | 下一步 | 对后续请求的影响 |
|---|---|---|
| 连接失败或远端入口出错 | 尝试 B | A 对所有 Registry 进入冷却 |
| 回源传输失败、响应头超时、源站返回 5xx 或普通 429 | 尝试 B | 仅 A 到 Docker Hub 的请求进入冷却 |
| 源站返回 429，且 `Retry-After` 有效 | 尝试 B | A 到 Docker Hub 的请求必须等到限流结束 |
| 源站返回 401、403 或 404 | 跳过 B，尝试 C | 后续请求仍可使用 A |
| A 不支持 Docker Hub | 跳过 B，尝试 C | A 到 Docker Hub 的请求进入冷却 |

各副本独立记录故障。等待期结束后，下一次实际请求会按配置顺序重新选择端点。空闲期间和健康检查都不会触发回源。

- **普通冷却**默认持续 `30s`，可用 `cooldown` 调整。只要任何匹配组还有可用端点，代理就跳过冷却中的端点。如果剩余候选都在普通冷却中，代理按原顺序尝试。
- **强制等待**优先于普通冷却。`Retry-After` 接受正整数秒或未来的 HTTP 日期，最多等待 600 秒。所有候选都受限时，代理立即返回 429，并在 `Retry-After` 中给出最短剩余秒数。

#### 下载慢时优先使用备用端点

在组内设置 `minBlobBytesPerSecond` 即可为后续 Blob GET 启用慢速切换。

| 组内设置 | 慢速阈值 | 触发后的行为 |
|---|---|---|
| 省略或设为 `0` | 256 KiB/s | 仅记录 `bridge blob slow` |
| 设为正整数，最大 `4294967295` | 指定的字节数/秒，如 `262144` 表示 256 KiB/s | 记录日志并调整后续请求的顺序 |

以 A、B 都可用且阈值设为 `262144` 为例。

1. **A 慢**。累计等待上游 15 秒仍未读到 3.75 MiB 时，该副本在一个 `cooldown` 内优先使用 B。到期后恢复 A 优先。
2. **B 也慢**。立即恢复 A 优先，并暂停调整一个 `cooldown`，避免本机带宽耗尽时反复切换。

调整仅影响同一副本、同一组、同一 Registry 的后续 Blob GET，且要求组内前两个端点都可用。Tag、Manifest 和 HEAD 仍按配置顺序请求。

#### 活跃下载断点续传

在同一组设置 `blobFailover: true` 和正数 `minBlobBytesPerSecond`，即可在前两个端点之间通过 Range 续传。默认情况下，正在下载的 Blob 沿用原连接。

续传适用于无条件的完整 Blob GET，要求原响应长度已知且无内容编码。连续两个窗口低于阈值，或单个窗口低于阈值的 10% 时，Bridge 会尝试另一个可用端点。若按当前速度预计 3 秒内可以下载完，跳过慢速试读。读取出错或空闲超时时立即尝试续传。

Bridge 从下一个尚未交付的字节开始请求，最多等 5 秒响应头，再用最多 3 秒试读约 256 KiB。备选端点必须返回范围和长度匹配的 `206`，若提供摘要也必须一致。慢速切换还要求备选端点更快。试读失败时继续使用仍可用的原连接。慢速试读间隔至少 60 秒，每次下载最多切换 3 次。客户端和缓存写入端持续读取同一条响应流。

<details>
<summary>慢速采样与日志字段</summary>

每读满阈值对应的 15 秒数据量，就开始下一次计量。代理只累计等待读取上游数据的时间，扣除客户端慢读和缓存写盘造成的暂停。

每条上游响应最多记录一次 `bridge blob slow`，包含端点、目标 Registry、样本字节数、读取等待时间和速率阈值。

</details>

#### 超时与重试

初次选择端点时，每个请求对同一地址最多尝试一次，即使其他组为该地址配置了不同凭据。

| 阶段 | 时限 | 超时后的处理 |
|---|---|---|
| 建立连接 | 5 秒 | 尝试下一个可用端点 |
| 单次等待响应头 | 15 秒，含连接时间 | 在剩余预算内尝试下一个可用端点 |
| 所有组共享的 `retryBudget` | 默认 30 秒 | 预算耗尽时返回 504 |
| 发送响应头后读取正文 | 连续空闲 60 秒 | 已启用且符合条件时尝试续传，否则由客户端重新拉取 |

`retryBudget` 和 `cooldown` 均使用正整数加 `s`、`m`、`h` 或 `d`，换算后上限为 4,294,967,295 秒。

<details>
<summary>冷却与限流记录上限</summary>

- 每个进程最多保留 4,096 条普通路由冷却记录，优先淘汰最早发生故障的记录。
- 仅由通配组接纳的目标另有 4,096 条强制等待记录。记录已满且全部有效时，新增限流会暂时覆盖同一端点上的其他表外目标。
- 本地允许列表和精确组声明的目标各自保留独立的限流窗口。

</details>

#### 启用与回切

1. 保存原部署配置和版本。
2. 先升级远端，核对远端访问源站的权限。
3. 在本地启用 Bridge。更新 Secret 后，滚动重启本地工作负载。
4. 分别拉取一个新 Tag 和一个未缓存的镜像层，验证两类请求都能回源。

**回切到直连**前，先确认本地能访问源站并具备拉取权限。然后恢复原部署配置和缓存位置，移除 Bridge 配置与凭据，滚动重启本地工作负载。

<details>
<summary>排查请求为何切换或跳过端点</summary>

设置 `RUST_LOG=info,registry_proxy=debug`，从 `bridge attempt` 查看匹配组、端点、目标 Registry 和剩余预算。

| 排查项 | 日志 |
|---|---|
| 请求结果或传输失败 | `bridge result`、`bridge transport failed` |
| 跳过整组或触发限流 | `bridge skip group`、`bridge rate limited` |
| 进入冷却、尝试冷却中的端点或恢复 | `bridge cooldown`、`bridge fail open`、`bridge recovered` |
| 活跃下载切换端点 | `bridge blob failover` |
| Blob 下载慢或调整优先顺序 | `bridge blob slow`、`bridge blob preference` |

</details>

## 内容缓存

| `CACHE_MODE` | 适用场景 | 存储方式 |
|---|---|---|
| `none` | 只转发请求 | 每个请求独立回源，Bridge 远端仍可使用自己的缓存 |
| [`local`](#本地目录) | 单实例 | 在 `CACHE_DIR` 中持久保存对象 |
| [`ha`](#ha-配置) | 多副本共享缓存 | PostgreSQL 保存元数据，S3 保存对象，每个副本独占自己的临时目录 |

省略 `CACHE_MODE` 时，设置了 `CACHE_DIR` 就启用 `local`，否则关闭缓存。

> [!WARNING]
> **共享缓存的客户端必须属于同一信任域。** 缓存按对象类型和 SHA-256 摘要区分内容。命中时会跳过上游鉴权，知道摘要的客户端可能跨仓库、跨上游读取缓存。权限不同的客户端应使用独立的代理入口和缓存存储。

### 哪些请求能命中缓存

| 请求 | 处理方式 |
|---|---|
| 按 Tag 拉取 | 每次回源。响应的 `Docker-Content-Digest` 与正文匹配时，异步保存该版本 |
| 按摘要发送 GET 或 HEAD | 可直接读取已缓存的 Blob、Manifest 或 Index。Manifest 和 Index 还需匹配客户端的 `Accept` |
| 按摘要发送单段 Range GET | 命中时返回指定范围，越界返回 416 |
| 未命中的 HEAD 或 Range、带 Range 的 HEAD、多段范围或条件请求 | 直接转发到上游 |

启用 Bridge 后，即使远端离线，本级仍可按摘要提供已缓存的对象。共享缓存依赖故障时，受影响的请求按 Bridge 主备顺序回源，依赖恢复后自动使用缓存。详见[健康检查](#健康检查)。

### 并发下载与临时空间

首次拉取同一 Blob 时，多个客户端可共享一次下载。后来加入的客户端能立即从头读取。即使所有客户端都断开，代理也会继续完成已接纳的下载。

代理校验长度和摘要后才发送最后一个字节。校验失败时，客户端需要重新拉取。

| 资源 | 限制 | 超限时的处理 |
|---|---|---|
| Blob 下载 | 每进程最多同时填充 128 个 Blob | 仍可加入已有下载，其他请求直接透传 |
| Manifest 原文 | 每份最多 8 MiB，每进程最多同时缓冲 8 份 | 直接透传 |
| `CACHE_TEMP_MAX_SIZE` | 每个实例可同时预留的临时空间总量 | 新下载直接透传 |
| `CACHE_TEMP_MIN_FREE` | 扣除尚未写入的预留量后，磁盘至少要保留的可用空间 | 新下载直接透传 |

代理按 Blob 声明的长度预留空间，长度未知时直接透传。两项临时空间限制可独立设置，省略哪项就跳过哪项检查。空间恢复后，新请求自动参与缓存。

### 本地目录

```bash
docker run -d \
  --name registry-proxy \
  -p 3000:3000 \
  -v registry-cache:/cache \
  -e CACHE_MODE=local \
  -e CACHE_DIR=/cache \
  -e CACHE_GC_THRESHOLD=80%:85% \
  -e CACHE_TTL=30d \
  mmx233/registry-proxy:latest
```

#### 目录与权限

- **单实例独占目录**。启动时会清空 `tmp/`。使用 Kubernetes PVC 时，采用 `Recreate` 部署策略并设置 `fsGroup: 65532`。
- **挂载整个缓存目录**。`sha256/`、`manifests/sha256/` 和 `tmp/` 必须位于同一文件系统，避免单独挂载子目录。
- **允许容器用户写入**。命名卷会继承镜像中 `/cache` 的属主。使用 bind mount 时，确保宿主机目录对 `65532:65532` 可写。

命中缓存时，代理直接读取文件，跳过内容校验。发现文件损坏时，删除对应类型目录下的文件即可。

#### 本地回收策略

上例同时启用两种策略。可按需选择其中一种，两项都省略时缓存会一直保留。

| 配置 | 触发条件 | 回收方式 |
|---|---|---|
| `CACHE_GC_THRESHOLD=80%:85%` | 缓存所在磁盘使用率超过 85%，包括其他数据 | 从最久未访问的对象开始删除，直到使用率降至 80% 或以下 |
| `CACHE_TTL=30d` | 对象超过 30 天未访问 | 删除该对象 |

容量水位写作 `低水位:高水位`，只填一个值时两者相同。若只想限制缓存本身的大小，可用 `80Gi:100Gi`，支持 `Ki`、`Mi`、`Gi`、`Ti`。

代理每隔 `CACHE_GC_INTERVAL`（默认 `5m`）检查一次，用量可能短暂超过高水位。时长使用整数加 `s`、`m`、`h` 或 `d`。

如果清空可回收对象后磁盘使用率仍超过高水位，代理会暂停写入缓存，直接透传请求，直到使用率回落。

### HA 配置

为每个缓存域准备一个独立的 PostgreSQL 数据库和一个专用的 S3 前缀。所有副本使用相同的上游、认证、存储和回收配置。

> [!IMPORTANT]
> **更换 S3 桶或前缀时，请一并切换数据库。** 新位置返回的 404 可能使旧数据库中的对象记录失效。

#### 部署前准备

- **PostgreSQL**。所有副本连接同一个读写端点，每个副本最多使用 8 个连接。支持直连和 PgBouncer transaction 模式，包括 `max_prepared_statements=0`。
- **数据库权限**。代理连接时会校验并自动迁移 `registryproxy` schema。账号需要创建 schema、建表和读写权限。
- **临时目录**。每个副本独占一个对 `65532:65532` 可写的 `CACHE_DIR`。启动时只清理 `tmp/` 下形如 `rp-<UUID>` 的临时文件。
- **副本间通信**。内部端口仅允许同组副本访问。`ADVERTISE_ADDR` 必须直达本副本，不能填负载均衡地址。

#### HA 环境变量

| 变量 | 默认值 | 用途 |
|---|---|---|
| `DATABASE_URL` | 必填 | PostgreSQL 连接串，格式为 `postgresql://用户:密码@主机:5432/数据库`，通过 Secret 注入 |
| `S3_BUCKET`、`S3_REGION` | 必填 | 已建桶、区域 |
| `S3_ENDPOINT` | 按区域选择 | S3 兼容服务地址，例如 `https://s3.example.com`，只填协议、主机和可选端口 |
| `S3_PATH_STYLE` | `false` | 兼容服务需要路径寻址时设为 `true` |
| `S3_PREFIX` | `registryproxy/v1/` | 相对对象前缀，省略末尾的 `/` 时自动补齐 |
| `CACHE_RECONCILE_INTERVAL` | `24h` | 孤儿对象和未完成分片的巡检间隔 |
| `INTERNAL_PORT` | `8081` | 仅读取在途 Blob，必须与公共端口 `PORT` 不同 |
| `ADVERTISE_ADDR` | 每副本必填 | 直达本副本的 HTTP 地址，如 `http://proxy-0.proxy-headless:8081`，禁止携带凭据、路径、查询参数或片段 |

#### 在一台 Docker 主机上启动两个副本

创建仅部署者可读的 `ha.env`，每行填写一项 `名称=值`。至少填写 `DATABASE_URL`、`S3_BUCKET`、`S3_REGION`，按需补充 [S3 凭据](#s3-权限)和兼容端点参数。确认容器能访问数据库和对象存储后，启动两个副本。

```bash
docker network create registry-proxy
for port in 3000 3001; do
  docker run -d --name "proxy-$port" --network registry-proxy --stop-timeout 45 \
    -p "127.0.0.1:$port:3000" --env-file ha.env \
    -e CACHE_MODE=ha -e CACHE_DIR=/cache \
    -e "ADVERTISE_ADDR=http://proxy-$port:8081" \
    mmx233/registry-proxy:latest
done
```

将反向代理指向宿主机的 `127.0.0.1:3000` 和 `127.0.0.1:3001`。

并发拉取同一个未缓存的镜像层时，持有数据库租约的副本边下载边上传到 S3。其他副本通过内部 HTTP 读取下载中的数据。对象通过完整性校验并完成上传后，所有副本都能从 S3 读取。

#### S3 权限

使用 AWS SDK 默认凭据链，可用工作负载身份，或通过 Secret 注入 `AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY` 和可选的 `AWS_SESSION_TOKEN`。以默认前缀为例，预建桶后授予以下 S3 IAM 操作。

| 资源 | 操作 | 范围 |
|---|---|---|
| `arn:aws:s3:::<bucket>` | `s3:ListBucket` | 可用 `s3:prefix` 限定为 `registryproxy/v1/` |
| `arn:aws:s3:::<bucket>` | `s3:ListBucketMultipartUploads` | 程序分页列举全桶未完成上传，再筛选前缀，建议独占桶 |
| `arn:aws:s3:::<bucket>/registryproxy/v1/*` | `s3:GetObject`、`s3:PutObject`、`s3:DeleteObject`、`s3:AbortMultipartUpload` | 读取正文和元数据、写入、删除及中止分片上传 |

#### HA 容量与回收

HA 模式下，`CACHE_GC_THRESHOLD` 只接受字节水位。以 `400Gi:500Gi` 为例，回收分两步进行。

1. **标记删除**。有效对象正文总量超过 500 GiB 时，代理从最久未访问的对象开始标记，直到降至 400 GiB。标记后立即从有效容量统计中扣除。
2. **释放空间**。至少 10 分钟后，代理才会清理对应的 S3 数据。

**按桶的实际用量监控容量。** 为检查间隔内的新增写入、待删除对象、孤儿对象和未完成上传预留空间。每批按水位回收都需要汇总有效容量，单条数据库语句超时为 2 秒。对象量大时请留意维护中断日志。

即使省略 `CACHE_TTL` 和容量水位，代理仍会清理到期租约和待删除数据。每隔 `CACHE_RECONCILE_INTERVAL`（默认 `24h`），代理还会清理前缀内超过 24 小时的孤儿对象和未完成上传，无需另配生命周期策略。

<details>
<summary>访问时间和元数据延迟如何影响回收</summary>

- 每个副本最多缓存 8,192 条元数据，默认 60 秒后重新查库。访问时间每 30 秒按 UUID 合并写回。较短的 TTL 会缩短这两个周期。
- 进程退出或数据库故障可能导致最近的访问记录丢失，使对象提前被回收。
- 其他副本可能短暂命中旧对象，HEAD 也可能返回已失效的元数据。

</details>

## Kubernetes

需要 Kubernetes 1.25 及以上版本，以及 Helm 3.14 及以上版本或 Helm 4。默认部署一个匿名访问、关闭缓存的流式代理副本。对外开放前请先限制访问范围。

```bash
helm upgrade --install registryproxy oci://ghcr.io/mxorbit/charts/registryproxy
```

版本固定和升级步骤见 [Helm Chart 指南](charts/registryproxy/README.md)。可参考[本地 PVC](charts/registryproxy/examples/local.yaml)、[HA](charts/registryproxy/examples/ha.yaml)、[Bridge](charts/registryproxy/examples/bridge.yaml) 和[认证](charts/registryproxy/examples/authentication.yaml)配置示例。HA 模式需要显式选择 NetworkPolicy 策略。

## 健康检查

镜像内没有 shell，请在公共端口使用编排平台的 HTTP 探针。

- 存活探针 `GET /healthz` 返回 `200` 和正文 `ok`。
- 就绪探针 `GET /readyz` 在公共入口可接流量时返回 `200`，排空时返回 `503`。

两项探针均无需认证。PostgreSQL 或 S3 故障时代理仍可就绪，受影响的请求在发出响应头前尽量回源，依赖恢复后自动重试缓存。传输中断时客户端需重新拉取。

HA 模式下，每个副本分别跟踪 PostgreSQL 和 S3 的读、写故障。某一路连续失败 3 次后暂停 10 秒，冷却结束后由下一次实际操作探测，探测期间其他请求跳过该操作。成功即恢复，失败再暂停 10 秒。写入暂停时仍可读取已有缓存，PostgreSQL 读取暂停时仍可使用有效的内存元数据从 S3 读取。S3 确认对象不存在时会触发元数据失效处理。已开始的下载继续按租约规则完成或清理。

排查时查找 `cache circuit opened` 和 `cache circuit recovered`，用 `circuit` 区分 `postgres_read`、`postgres_write`、`s3_read`、`s3_write`。缓存错误日志包含操作、原因和耗时。最终返回的 403 按原因在进程内累计，`registry access denied` 每种原因每分钟最多记录一次，`total` 包含限频期间的拒绝。可用 `invalid_registry_host`、`no_matching_bridge_group` 和 `target_not_allowed` 区分本地目标校验失败的原因。

静态配置错误会导致启动失败。数据库迁移版本或校验和不匹配时，程序记录错误并保留普通代理服务。排查时可临时设置 `RUST_LOG=info,registry_proxy=debug`，通过摘要或对象 UUID 核对缓存命中、合并下载、透传及清理日志。分享日志前请移除连接串、凭据和签名 URL。

## 反向代理

Nginx

```nginx
server {
    listen 443 ssl;
    server_name docker.example.com;

    ssl_certificate     /path/to/cert.pem;
    ssl_certificate_key /path/to/key.pem;

    client_max_body_size 0;
    chunked_transfer_encoding on;

    location / {
        proxy_pass http://127.0.0.1:3000;
        proxy_http_version 1.1;
        proxy_set_header Host $host;
        proxy_set_header X-Real-IP $remote_addr;
        proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        proxy_buffering off;
        proxy_request_buffering off;
    }
}
```

## 本地开发

需要 Rust 工具链（版本由 `rust-toolchain.toml` 固定）。

```bash
cargo run
cargo test --locked
```

完整的 HA 和 Bridge 测试在 Linux 上运行，需要 Docker、Python 3.11+（`psycopg[binary]` 和 `boto3`）、`openssl`、`psql`、AWS CLI 和 `crane`。以下命令会启动临时 PostgreSQL、PgBouncer 和 Garage，在回环地址上创建临时 HTTPS 端点，结束时自动清理容器及网络。

```bash
bash tests/ha/services.sh bash tests/ha/run.sh
```
