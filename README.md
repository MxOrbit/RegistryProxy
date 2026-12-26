# RegistryProxy

[![Dockerhub](https://img.shields.io/docker/pulls/mmx233/registry-proxy)](https://hub.docker.com/repository/docker/mmx233/registry-proxy)

自托管的轻量 Docker Registry 镜像代理服务，使用 Rust 编写。

## 快速开始

### Docker Run

```bash
docker run -d \
  --name registry-proxy \
  --restart unless-stopped \
  -p 3000:3000 \
  -e MODE=single \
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
| `ROUTES`     | -                        | 自定义路由表 JSON，`MODE=route` 时生效          |
| `CACHE_MODE` | 自动 | `none` 关闭缓存，`local` 使用本地缓存，`ha` 共享 PostgreSQL 和 S3 |
| `CACHE_DIR` | - | local 持久目录或 ha 独占临时目录。未指定 CACHE_MODE 时，设置此项即启用 local |
| `CACHE_TEMP_MAX_SIZE` | - | 同时下载的临时文件预留上限，如 `10Gi` |
| `CACHE_TEMP_MIN_FREE` | - | 接纳下载后磁盘至少保留的可用空间，如 `2Gi` |
| `CACHE_GC_THRESHOLD` | -                | 按容量回收的水位，如 `90%:95%`、`80Gi:100Gi`    |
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
`ns` 只能是 Docker Hub（`docker.io`）、`UPSTREAM` 或路由表中的 registry，其他值返回 `403`，避免被当作开放代理。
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

## 内容缓存

启用缓存后，代理按 SHA-256 缓存 Blob、Manifest 和 Index。按 Tag 拉取时每次访问上游，有匹配的 `Docker-Content-Digest` 时异步保存对应版本。Manifest 原文最多缓冲 8 MiB，每个进程同时最多缓冲 8 份。超限时直接转发。

按摘要请求已完成的对象时，代理可以响应 GET、HEAD 和单段字节范围，Manifest 还需匹配客户端的 `Accept`。越界范围返回 416。未命中的 HEAD、Range 请求，以及多段范围和条件请求均转发上游。同一 Blob 的并发冷请求共享一次下载，晚加入的客户端可立即从头读取。

缓存按类型和 digest 在上游和客户端之间共享，缓存命中时会跳过上游鉴权。使用 local 时，撤销凭据或缩小账号权限后，请停止代理，清空 `CACHE_DIR/sha256/` 和 `CACHE_DIR/manifests/sha256/`，再重启代理，避免先前缓存的内容继续被访问。

```bash
docker run -d \
  --name registry-proxy \
  -p 3000:3000 \
  -v registry-cache:/cache \
  -e CACHE_DIR=/cache \
  -e CACHE_GC_THRESHOLD=80%:85% \
  -e CACHE_TTL=30d \
  mmx233/registry-proxy:latest
```

每进程最多同时填充 128 个 Blob，达到上限后仍可加入已有下载，其他请求直接透传。已接纳的下载在所有客户端断开后仍会完成。代理在校验长度和摘要后才交付最后一个字节，校验失败时客户端需要重试。两个临时空间限制可独立设置，按声明长度预留，同时扣除尚未写入的预留量。超限或长度未知的请求直接透传，空间恢复后新请求自动参与缓存。

### 本地目录

两种回收可以单独或同时开启，都不开启时缓存不会自动清理：

- `CACHE_GC_THRESHOLD`：写作 `低水位:高水位`，只写一个值时两者相同。用量超过高水位时，从最久未访问的对象开始删除，直到不超过低水位。百分比表示缓存目录所在磁盘的使用率，同一磁盘上的其他数据也会计入；大小（如 `100Gi`，支持 `Ki`/`Mi`/`Gi`/`Ti`）表示缓存本身的总大小。
- `CACHE_TTL`：超过这段时间未被访问的对象会被删除。

时长写作整数加 `s`/`m`/`h`/`d`。回收每隔 `CACHE_GC_INTERVAL` 检查一次，所以水位是软上限。如果删除全部可回收对象后磁盘使用率仍高于高水位，代理会暂停写入缓存，只透传请求，直到使用率回落。

注意：

- 一个缓存目录只能给一个实例使用，启动时会清空其中的 `tmp/`。在 Kubernetes 中用 PVC 时，请使用 `Recreate` 部署策略，并设置 `fsGroup: 65532`，让容器用户可以写入。
- 容器以 `65532:65532` 运行。上面的命名卷会继承镜像中 `/cache` 的属主，可以直接使用；改用 bind mount 时，宿主机目录需要对该用户可写。
- `CACHE_DIR` 下的 `sha256/`、`manifests/sha256/` 和 `tmp/` 必须位于同一文件系统，不要单独挂载这两个子目录。
- 缓存命中时不会校验文件内容。如果缓存文件损坏，删除相应类型目录下对应的文件即可。

### HA 配置

每个副本独占一个可写的 `CACHE_DIR`，与其他副本共用以下配置。所有副本连接同一个 PostgreSQL 读写端点，支持直连和 PgBouncer transaction 模式（包括 `max_prepared_statements=0`）。启动或重连时自动核对 `registryproxy` schema，迁移账号需要建 schema 和表的权限。数据库不可用、版本或校验和错误时保留普通代理服务。

| 变量 | 默认值 | 用途 |
|---|---|---|
| `DATABASE_URL` | 必填 | PostgreSQL URL，通过 Secret 注入 |
| `S3_BUCKET`、`S3_REGION` | 必填 | 已建桶、区域 |
| `S3_ENDPOINT` | 按区域选择 | S3 兼容服务的 HTTP(S) origin |
| `S3_PATH_STYLE` | `false` | 兼容服务需要路径寻址时设为 `true` |
| `S3_PREFIX` | `registryproxy/v1/` | 本缓存域独占的对象前缀 |
| `CACHE_RECONCILE_INTERVAL` | `24h` | 孤儿对象和未完成分片的巡检间隔 |
| `INTERNAL_PORT` | `8081` | 仅供副本之间读取在途 Blob |
| `ADVERTISE_ADDR` | 每副本必填 | 其他副本可直接访问的 HTTP origin，例如 `http://proxy-0.proxy-internal:8081` |

健康时，各副本通过数据库租约合并同一层的冷拉取。持有者将数据写入临时目录，其他副本通过独立的内部 HTTP 端口读取，S3 上传与客户端读取并行。只有通过完整性校验且已上传的对象才会发布。请仅允许同组副本访问内部端口，使用相同的上游、认证和回收配置。

共享依赖故障时，受影响的请求在发出响应头前尽力回源，恢复后自动重试缓存。传输中断时请重新拉取。Tag 始终回源。HA 下撤销权限时应停止整个缓存域，切换到新的数据库和 S3 前缀，验证旧对象不可命中再开放入口。

HA 只接受字节水位，容量按有效对象的正文大小计算。每个副本使用 SDK 默认凭据链，支持工作负载身份或通过 Secret 提供 `AWS_ACCESS_KEY_ID`、`AWS_SECRET_ACCESS_KEY` 和可选的 `AWS_SESSION_TOKEN`。

每个副本保留至多 8192 条元数据，默认 60 秒后重新查库，访问时间每 30 秒按 UUID 合并写回，短 TTL 会缩短这两个周期。进程退出或数据库故障时最近的触达可能丢失。过期或超过水位的对象先从有效容量扣除，默认 10 分钟后删除实际数据。宽限期内其他副本仍可能命中旧代对象，HEAD 也可能短暂返回已失效元数据。

应用会在专用前缀内巡检超过 24 小时的孤儿和未完成上传。需允许列举对象、列举桶内未完成分片、读写和删除专属前缀下的对象、分片上传及中止。为兼容部分端点的分片列表行为，应用分页读取桶级上传列表，再严格筛选前缀、路径、UUID 和引用。建议使用独占桶。无需另行配置生命周期策略。

## 健康检查

`GET /healthz` 返回 `ok`，不需要认证。镜像内没有 shell，请使用编排平台的 HTTP 健康检查，而不是在容器内执行命令。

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
cargo test
```
