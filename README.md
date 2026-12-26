# RegistryProxy

[![Dockerhub](https://img.shields.io/docker/pulls/mmx233/registry-proxy)](https://hub.docker.com/repository/docker/mmx233/registry-proxy)

自托管的轻量 Docker Registry 镜像代理服务，使用 Rust 编写。

## 快速开始

同一个镜像通过 `MODE` 选择目标 Registry，通过 `CACHE_MODE` 选择缓存方式。默认直连目标，也可以通过 [Bridge](#bridge) 将拉取请求交给有序的远端 RegistryProxy。

| `CACHE_MODE` | 适用场景 | 存储要求 |
|---|---|---|
| `none` | 直接代理，可运行多个副本 | 无需存储，忽略 `CACHE_DIR` |
| `local` | 单实例，挂载持久卷可复用缓存 | 一个实例独占一个目录 |
| `ha` | 多副本共享已完成的缓存，建议至少两个副本 | 共用 PostgreSQL 和 S3，每个副本独占临时目录 |

省略 `CACHE_MODE` 时，设置了非空 `CACHE_DIR` 就使用 `local`，否则使用 `none`。只有 `ha` 会连接 PostgreSQL、S3 并监听内部端口。

### Docker Run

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

- 各副本独立记录故障，空闲和探针不会触发回源。连接或入口错误使整个端点冷却，源站传输失败、5xx 和普通 429 只影响该端点上的目标 Registry。源站 401、403、404 或远端不支持目标会跳到下一匹配组。没有直连兜底。
- 普通冷却默认 30 秒。所有可用候选都在普通冷却时按原顺序重试。源站 429 带正秒数或未来 HTTP 日期的 `Retry-After` 时必须等到期，最长 600 秒。全部受限时立即返回 429 和最短剩余秒数。到期后下一次真实请求按原顺序选择。
- 每个地址最多尝试一次，即使它在其他组引用不同的凭据。连接最多 5 秒，单次等响应头最多 15 秒（含连接），跨组共享 `retryBudget`，默认 30 秒，到期返回 504。两个可配时长都接受正整数加 `s`、`m`、`h` 或 `d`，换算后上限为 4,294,967,295 秒。发头后正文只设 60 秒读取空闲超时，断流由客户端重试。
- 每个进程最多保存 4,096 条普通路由冷却记录，按最近故障顺序淘汰。仅由通配组接纳的目标另有 4,096 条强制等待记录。全部有效且已满时，新增限流会暂时覆盖该端点上的其他表外目标。本地允许列表和精确组声明的目标各自保留独立的限流窗口。
- `none` 独立转发每个请求，远端可以启用自己的缓存。启用本级 local 或 ha 时，已完成 digest 在远端离线时仍可命中，Tag 仍需回源。共享缓存依赖故障时通过同一主备顺序回源，恢复后自动使用缓存。

升级前保存原配置和版本。先升级远端并核对源站权限，再为本地启用 Bridge，分别拉取一个新 Tag 和一个未缓存的层。更新 Secret 后滚动重启本地工作负载。排查时设置 `RUST_LOG=info,registry_proxy=debug`，按 `bridge attempt` 的组、端点和剩余预算查看 `bridge result`、`bridge skip group`、`bridge cooldown`、`bridge fail open` 和 `bridge recovered`。回切前核对本地直连权限和可达性，恢复原部署配置和缓存位置，移除 Bridge 输入后滚动重启。

## 内容缓存

启用缓存后，代理按 SHA-256 缓存 Blob、Manifest 和 Index。按 Tag 拉取时每次访问上游，有匹配的 `Docker-Content-Digest` 时异步保存对应版本。Manifest 原文最多缓冲 8 MiB，每个进程同时最多缓冲 8 份。超限时直接转发。

按摘要请求已完成的对象时，代理可以响应 GET、HEAD 和单段字节范围，Manifest 还需匹配客户端的 `Accept`。越界范围返回 416。未命中的 HEAD、Range 请求，以及多段范围和条件请求均转发上游。同一 Blob 的并发冷请求共享一次下载，晚加入的客户端可立即从头读取。

**共享缓存的客户端必须属于同一信任域。** 缓存只按类型和 digest 区分对象。能访问代理的客户端只要知道摘要，就可能跨仓库、跨上游读取已缓存的内容，命中时会跳过上游鉴权。权限边界不同的客户端应使用独立的代理入口和缓存存储。

每进程最多同时填充 128 个 Blob，达到上限后仍可加入已有下载，其他请求直接透传。已接纳的下载在所有客户端断开后仍会完成。代理在校验长度和摘要后才交付最后一个字节，校验失败时客户端需要重试。

`CACHE_TEMP_MAX_SIZE` 限制每个实例同时预留的临时空间，`CACHE_TEMP_MIN_FREE` 要求扣除尚未写入的预留量后仍有足够的磁盘空间。两项可独立设置，省略时跳过对应检查。Blob 按声明长度预留，超限或长度未知时直接透传，空间恢复后新请求自动参与缓存。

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

两种回收可以单独或同时开启，都不开启时缓存不会自动清理：

- `CACHE_GC_THRESHOLD`：写作 `低水位:高水位`，只写一个值时两者相同。用量超过高水位时，从最久未访问的对象开始删除，直到不超过低水位。百分比表示缓存目录所在磁盘的使用率，同一磁盘上的其他数据也会计入；大小（如 `100Gi`，支持 `Ki`/`Mi`/`Gi`/`Ti`）表示缓存本身的总大小。
- `CACHE_TTL`：超过这段时间未被访问的对象会被删除。

时长写作整数加 `s`/`m`/`h`/`d`。回收每隔 `CACHE_GC_INTERVAL` 检查一次，所以水位是软上限。如果删除全部可回收对象后磁盘使用率仍高于高水位，代理会暂停写入缓存，只透传请求，直到使用率回落。

注意：

- 一个缓存目录只能给一个实例使用，启动时会清空其中的 `tmp/`。在 Kubernetes 中用 PVC 时，请使用 `Recreate` 部署策略，并设置 `fsGroup: 65532`，让容器用户可以写入。
- 容器以 `65532:65532` 运行。上面的命名卷会继承镜像中 `/cache` 的属主，可以直接使用；改用 bind mount 时，宿主机目录需要对该用户可写。
- `CACHE_DIR` 下的 `sha256/`、`manifests/sha256/` 和 `tmp/` 必须位于同一文件系统，不要单独挂载这些子目录。
- 缓存命中时不会校验文件内容。如果缓存文件损坏，删除相应类型目录下对应的文件即可。

### HA 配置

为每个缓存域准备一个独立的 PostgreSQL 数据库和一个专用的 S3 前缀。所有副本使用相同的上游、认证、存储和回收配置。每个副本的 `CACHE_DIR` 需对 `65532:65532` 可写，启动时只清理 `tmp/` 下形如 `rp-<UUID>` 的临时文件。

数据库与桶、前缀是一组配置。更换桶或前缀时请一并切换数据库，否则新位置的 404 可能使旧对象记录失效。所有副本连接同一个 PostgreSQL 读写端点，支持直连和 PgBouncer transaction 模式（包括 `max_prepared_statements=0`）。每个副本最多使用 8 个数据库连接。程序在建立连接时校验并自动迁移固定的 `registryproxy` schema，数据库账号需要建 schema、建表和读写权限。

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

例如，在同一台 Docker 主机上启动两个副本。先在权限受限的 `ha.env` 中按 `名称=值` 每行一项填写 `DATABASE_URL`、`S3_BUCKET`、`S3_REGION` 和所需的 S3 凭据或兼容端点参数。确保容器能访问这些服务。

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

将反向代理指向宿主机的 `127.0.0.1:3000` 和 `127.0.0.1:3001`。内部端口只允许同组副本访问，`ADVERTISE_ADDR` 必须指向各自的容器，不能填负载均衡地址。并发冷拉取同一层时，持有数据库租约的副本边下载边上传 S3，其他副本通过内部 HTTP 读取在途数据。只有通过完整性校验且已上传的对象才会发布。

#### S3 权限

使用 AWS SDK 默认凭据链，可用工作负载身份，或通过 Secret 注入 `AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY` 和可选的 `AWS_SESSION_TOKEN`。以默认前缀为例，预建桶后授予以下 S3 IAM 操作。

| 资源 | 操作 | 范围 |
|---|---|---|
| `arn:aws:s3:::<bucket>` | `s3:ListBucket` | 可用 `s3:prefix` 限定为 `registryproxy/v1/` |
| `arn:aws:s3:::<bucket>` | `s3:ListBucketMultipartUploads` | 程序分页列举全桶未完成上传，再筛选前缀，建议独占桶 |
| `arn:aws:s3:::<bucket>/registryproxy/v1/*` | `s3:GetObject`、`s3:PutObject`、`s3:DeleteObject`、`s3:AbortMultipartUpload` | 读取正文和元数据、写入、删除及中止分片上传 |

#### HA 容量与回收

`CACHE_GC_THRESHOLD` 只接受字节水位，例如 `400Gi:500Gi`。有效对象正文总量超过 500 GiB 时，按最近访问时间从旧到新回收到 400 GiB。对象标记删除后立即从统计中扣除，至少 10 分钟后才会清理 S3 数据。每批按水位回收都需要汇总有效容量，单条数据库语句的超时为 2 秒。对象量大时请关注维护中断日志和实际桶用量。请为检查间隔内的新增写入、待删除对象、孤儿和未完成上传预留空间，按桶实际用量监控容量。

每个副本保留至多 8192 条元数据，默认 60 秒后重新查库，访问时间每 30 秒按 UUID 合并写回，短 TTL 会缩短这两个周期。进程退出或数据库故障可能丢失最近的访问记录，导致提前回收。其他副本可能短暂命中旧对象，HEAD 也可能返回已失效的元数据。

即使省略 TTL 和水位，程序仍会清理到期租约和待删除数据，并按 `CACHE_RECONCILE_INTERVAL` 巡检前缀内超过 24 小时的孤儿对象和未完成上传。无需另配生命周期策略。

## Kubernetes 部署

从 GHCR 安装或升级 Helm Chart。默认使用最新稳定版 Chart，运行单副本 Deployment，`cache.mode=none`。

```bash
helm upgrade --install registryproxy oci://ghcr.io/mxorbit/charts/registryproxy
```

指定版本时加上 `--version X.Y.Z`。Chart 版本对应去掉 `v` 前缀的 Git 标签，默认拉取 `mmx233/registry-proxy:vX.Y.Z`。可通过 `image.repository` 和 `image.tag` 覆盖镜像。

使用本地缓存时，必须指定已有的独占可写 PVC。将 `registry-cache` 替换为 PVC 名称，Chart 使用单副本和 `Recreate` 策略。

```bash
helm upgrade --install registryproxy oci://ghcr.io/mxorbit/charts/registryproxy \
  --set cache.mode=local --set cache.local.existingClaim=registry-cache
```

部署 HA 时，在目标命名空间预建 Secret `registryproxy-credentials`，键名使用 `DATABASE_URL` 和所需的 AWS 凭据变量名。将以下内容保存为 `ha-values.yaml`，按实际情况替换桶名和区域。

```yaml
replicaCount: 2
existingSecret: registryproxy-credentials
cache:
  mode: ha
  ha:
    bucket: example-registry-cache
    region: us-east-1
    sizeLimit: 12Gi
networkPolicy:
  enabled: true
extraEnv:
  - name: CACHE_TEMP_MAX_SIZE
    value: "10Gi"
  - name: CACHE_TEMP_MIN_FREE
    value: "2Gi"
```

```bash
helm upgrade --install registryproxy-ha oci://ghcr.io/mxorbit/charts/registryproxy -f ha-values.yaml
```

- S3 兼容服务可设置 `cache.ha.endpoint`、`cache.ha.pathStyle` 和 `cache.ha.prefix`。通过 `extraEnv` 补充上游、认证模式和回收策略等配置，凭据通过 `existingSecret` 注入。
- HA 使用 StatefulSet，默认两个副本，每个 Pod 独占一个 `emptyDir`。`cache.ha.sizeLimit` 限制卷大小，应用的临时空间预留需另设。扩缩容时修改 `replicaCount` 后重新执行升级命令。
- 公共 Service 只暴露 `service.port`。Chart 使用 Pod 名、Headless Service 和 `cache.ha.internalPort` 生成各自的 `ADVERTISE_ADDR`，排空期间仍发布内部地址。
- `networkPolicy.enabled` 默认关闭，内部接口信任可达的客户端，未启用时请通过部署网络限制访问。示例允许公共端口和探针流量，内部端口只放行同命名空间、同一 release 的 HA Pod。部署后确认网络插件执行了策略，并从组内、组外分别验证内部端口的连通性和隔离效果。

## 健康检查

镜像内没有 shell，请在公共端口使用编排平台的 HTTP 探针。

- 存活探针 `GET /healthz` 返回 `200` 和正文 `ok`。
- 就绪探针 `GET /readyz` 在公共入口可接流量时返回 `200`，排空时返回 `503`。

两项探针均无需认证。PostgreSQL 或 S3 故障时代理仍可就绪，受影响的请求在发出响应头前尽量回源，依赖恢复后自动重试缓存。传输中断时客户端需重新拉取。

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
