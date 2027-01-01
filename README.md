# RegistryProxy

[![Dockerhub](https://img.shields.io/docker/pulls/mmx233/registry-proxy)](https://hub.docker.com/repository/docker/mmx233/registry-proxy)

**English** · [简体中文](README.zh-CN.md)

RegistryProxy is a lightweight, self-hosted Docker registry proxy written in Rust. Use it to mirror Docker Hub, route pulls to multiple registries, or share a cache across replicas.

## Quick start

Run a Docker Hub mirror on port 3000. This example streams each pull directly from Docker Hub and accepts anonymous requests.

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

Pull an image through the proxy from the same host.

```bash
docker pull localhost:3000/library/nginx:latest
```

Use `MODE` to select the upstream registry and `CACHE_MODE` to choose where to store image content. To send pulls through an ordered list of remote RegistryProxy instances, configure [Bridge](#bridge).

| `CACHE_MODE` | When to use it | Storage |
|---|---|---|
| `none` | Stream pulls through one or more replicas | No storage required. The proxy ignores `CACHE_DIR`. |
| [`local`](#local-cache) | Reuse downloads on one instance | One dedicated directory on a persistent volume |
| [`ha`](#ha-configuration) | Share completed objects across replicas, preferably two or more | Shared PostgreSQL and S3, plus a private temporary directory per replica |

If you omit `CACHE_MODE`, a nonempty `CACHE_DIR` enables `local`. Otherwise the proxy uses `none`. Only `ha` connects to PostgreSQL and S3 and opens an internal port.

### Build from source

```bash
git clone https://github.com/MxOrbit/RegistryProxy.git
cd RegistryProxy
docker build -t registry-proxy .
docker run -d -p 3000:3000 registry-proxy
```

## Environment variables

| Variable | Default | Purpose |
|---|---|---|
| `PORT` | `3000` | Public HTTP port |
| `MODE` | `single` | Use one upstream (`single`) or select registries by subdomain (`route`) |
| `UPSTREAM` | `registry-1.docker.io` | Default upstream registry |
| `AUTH_URL` | `https://auth.docker.io` | Docker Hub token service |
| `BLOCKED_UA` | `netcraft` | Comma- or space-separated list of blocked user agents |
| `AUTH_MODE` | `noauth` | Allow anonymous clients (`noauth`) or require HTTP Basic authentication (`basic`) |
| `AUTH_USER` | — | Proxy username, required for `basic` |
| `AUTH_PASS` | — | Proxy password, required for `basic` |
| `UPSTREAM_AUTH_FILE` | — | Path to the [registry credentials](#upstream-registry-credentials) JSON file, read at startup |
| `BRIDGE_CONFIG` / `BRIDGE_CONFIG_FILE` | — | Ordered [Bridge](#bridge) groups as JSON or a file path. Omit both for direct access. |
| `BRIDGE_AUTH` / `BRIDGE_AUTH_FILE` | — | Named credentials for remote proxies as JSON or a file path |
| `ROUTES` | — | Custom JSON routing table for `MODE=route` |
| `CACHE_MODE` | Automatic | `none`, `local`, or `ha` |
| `CACHE_DIR` | — | Persistent directory for `local` or private temporary directory for `ha` |
| `CACHE_TEMP_MAX_SIZE` | — | Maximum space reserved for concurrent downloads, e.g. `10Gi` |
| `CACHE_TEMP_MIN_FREE` | — | Free space to keep after reserving a download, e.g. `2Gi` |
| `CACHE_GC_THRESHOLD` | — | Low and high watermarks, e.g. `80Gi:100Gi`. Only `local` accepts percentages such as `90%:95%`. |
| `CACHE_TTL` | — | Retention period since the last access, e.g. `7d` |
| `CACHE_GC_INTERVAL` | `5m` | Time between garbage collection checks |
| `RUST_LOG` | `info` | Log level, e.g. `debug` or `warn` |

## Using the proxy

These examples assume the proxy is available at `https://docker.example.com`.

### Pull by image name

Prefix the repository with the proxy hostname. Include `library/` for official Docker Hub images.

```bash
docker pull docker.example.com/library/nginx:latest
docker pull docker.example.com/stilleshan/frpc:latest
```

### Configure a Docker registry mirror

Add the proxy to `registry-mirrors` in `/etc/docker/daemon.json` and restart Docker. If the file already contains settings, merge the entry into the existing JSON. The following commands replace the file.

```bash
sudo tee /etc/docker/daemon.json <<-'EOF'
{
  "registry-mirrors": ["https://docker.example.com"]
}
EOF
sudo systemctl daemon-reload
sudo systemctl restart docker
```

### Route by subdomain

Set `MODE=route` to select a registry by the first label of the proxy hostname. For example, `ghcr.docker.example.com` routes pulls to `ghcr.io`. Use `ROUTES` to extend the built-in table.

| Subdomain | Upstream registry |
|--------------|----------------------|
| `quay`       | quay.io              |
| `gcr`        | gcr.io               |
| `k8s-gcr`    | k8s.gcr.io           |
| `k8s`        | registry.k8s.io      |
| `ghcr`       | ghcr.io              |
| `cloudsmith` | docker.cloudsmith.io |
| `nvcr`       | nvcr.io              |

### Select a registry with `ns`

Clients such as containerd can append `?ns=<registry>` to mirror requests. In direct mode, the proxy accepts Docker Hub (`docker.io`), `UPSTREAM`, and registries in the routing table. Other targets return `403`. With Bridge enabled, the target must match a group.

The proxy handles routing parameters locally and forwards only protocol parameters supported by the requested endpoint. Unsupported query parameters return `400`.

### Client authentication

With `AUTH_MODE=basic`, clients log in to the proxy using `AUTH_USER` and `AUTH_PASS`. These credentials apply only to the proxy. For registries without configured credentials, the proxy pulls anonymously and requests an anonymous Bearer token when challenged. An upstream `401` becomes a client-facing `403`.

### Upstream registry credentials

Set `UPSTREAM_AUTH_FILE` to the path of a JSON file like this one.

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

- **Registry keys** use `host[:port]`. Matching ignores hostname case and treats an omitted port as `443`. Use `registry-1.docker.io` for Docker Hub, including requests with `ns=docker.io`.
- **Credentials** require nonempty `username` and `password` strings without control characters. Usernames cannot contain a colon. The password can be a password, personal access token, or robot account secret.
- **Token services** on the same HTTPS origin are trusted by default. Docker Hub also trusts `https://auth.docker.io:443`. List any other trusted origins in `trustedrealms`.

Each trusted realm must match the exact host and effective port. Use `https://host[:port]` with an optional trailing slash. Wildcards, user information, other paths, queries, and fragments are invalid. Token requests carrying credentials follow only same-origin redirects.

The proxy uses the configured account to obtain a Bearer token or answer a same-origin HTTPS Basic challenge. It reuses valid tokens in memory by upstream, account, and repository scope.

> [!WARNING]
> With `AUTH_MODE=noauth`, anyone who can reach the proxy can pull with its upstream permissions. The proxy logs a warning at startup. Grant the account pull access only to the repositories clients need.

Rejected credentials and untrusted token services return `403`. Connection failures, disallowed redirects, and invalid token responses during authenticated token requests return `502`.

## Bridge

Bridge forwards pulls through one hop of remote RegistryProxy instances. Deploy the same version on each remote and expose an HTTPS endpoint with a certificate chain trusted by the bundled Mozilla roots. Each remote uses its own registry allowlist and `UPSTREAM_AUTH_FILE`.

Group endpoints that support the same registries and have equivalent permissions. The first endpoint in the first matching group takes priority. The remaining endpoints serve as backups in declaration order.

### Deploy two replicas with Helm

Save the following as `bridge-values.yaml` and replace the addresses with your remote endpoints (`host[:port]`). Both endpoints use the same Basic credentials here. For anonymous access, omit `existingSecret` and skip Secret creation.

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

Save the remote credentials in `bridge-auth.json` and restrict read access to the deployer. Endpoints without `authRef` use `default` if present, or connect anonymously. Every explicit `authRef` must name an existing account.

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

The chart serializes `bridge` into `BRIDGE_CONFIG`. You can also supply `BRIDGE_AUTH` through `extraEnv[].valueFrom.secretKeyRef`. Define each input once. Check keys imported from `existingSecret` via `envFrom` for duplicates in the chart templates or `extraEnv`.

### Configure Bridge with environment variables or files

Save this three-group example as `bridge.json`. Choose inline JSON or a file independently for configuration and credentials. The proxy reads both at startup.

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

With the binary installed, use either command to start a proxy without a local cache.

```bash
CACHE_MODE=none BRIDGE_CONFIG="$(cat bridge.json)" BRIDGE_AUTH_FILE=bridge-auth.json registry-proxy
CACHE_MODE=none BRIDGE_CONFIG_FILE=bridge.json BRIDGE_AUTH_FILE=bridge-auth.json registry-proxy
```

The proxy selects the target from `ns` first, then `hubhost` or the first Host label in route mode, then `UPSTREAM`. Hostnames are case-insensitive, the default port is 443, and `docker.io` matches `registry-1.docker.io`.

| Group's `registries` setting | Targets |
|---|---|
| Omitted | Registries on the local allowlist |
| Explicit list | Named registries, including private ones outside the local allowlist |
| `["*"]` | Any valid target. On a cache miss, the remote decides whether it supports the target. |

In this example, Docker Hub pulls try A → B → C → D. Quay pulls try A → B → D. Only D receives requests for targets outside both the allowlist and the explicit list.

Client credentials stay at the local proxy. Each remote receives its Bridge credentials and the original registry, repository, and reference. Use trusted endpoints and group them by access rights.

**Group matching happens before the local cache lookup.** A wildcard group lets any valid target hit a cached digest without another authorization check at the remote. When narrowing access, clear or replace the [shared cache](#content-cache) at each level.

### Failover and recovery

Bridge tries matching endpoints in configuration order. **A failed request can move to another endpoint. A slow download only produces a log entry by default.** If all remotes fail, the proxy returns an error to the client. It never falls back to a direct connection to the registry.

#### How failures affect routing

Consider a Docker Hub pull in the example above. A and B are in the first group, and C is in the second. Assume all endpoints are initially available.

| What happens at A | Next attempt | Effect on later requests |
|---|---|---|
| Connection failure or remote proxy endpoint error | B | A enters cooldown for all registries |
| Upstream transport failure, response header timeout, upstream 5xx, or 429 without a valid `Retry-After` | B | Only the route from A to Docker Hub enters cooldown |
| Upstream 429 with a valid `Retry-After` | B | The route from A to Docker Hub must wait until the limit expires |
| Upstream 401, 403, or 404 | Skip B and try C | A remains eligible |
| A does not support Docker Hub | Skip B and try C | The route from A to Docker Hub enters cooldown |

Each replica tracks failures independently. When a wait expires, the next real request selects endpoints in configuration order. Idle time and health probes never trigger upstream requests.

- **Ordinary cooldown** lasts `30s` by default. Set `cooldown` to change it. If any matching group has an available endpoint, Bridge skips cooling endpoints. If all remaining candidates are cooling, Bridge tries them in their original order.
- **Rate limits** take precedence over ordinary cooldown. Bridge honors a positive number of seconds or a future HTTP date in `Retry-After`, capped at 600 seconds. If every candidate is rate-limited, Bridge immediately returns 429 with the shortest remaining wait in seconds in `Retry-After`.

#### Prefer a backup for slow blob downloads

Set `minBlobBytesPerSecond` on a group to adjust the order of subsequent blob GET requests.

| Setting | Threshold | Action |
|---|---|---|
| Omitted or `0` | 256 KiB/s | Log `bridge blob slow` only |
| Positive integer up to `4294967295` | Bytes per second, e.g. `262144` for 256 KiB/s | Log the event and adjust endpoint priority |

With both A and B available and the threshold set to `262144`, the following rules apply.

1. **A is slow.** If the proxy spends 15 seconds waiting for upstream reads and receives less than 3.75 MiB, this replica prefers B for one `cooldown` period. A then takes priority again.
2. **B is also slow.** The replica immediately restores A as the first choice and suspends adjustments for one `cooldown` period. This avoids repeated switches when local bandwidth is saturated.

Only the first two endpoints can swap places, and both must be available. The change applies to subsequent blob GETs for the same group and registry on this replica. Tag, manifest, and HEAD requests follow the configured order.

#### Resume an active blob download

Set `blobFailover: true` and a positive `minBlobBytesPerSecond` in the same group to enable Range requests between the first two endpoints. By default, an active download stays on its original endpoint.

For an unconditional full blob GET with a known length and identity encoding, Bridge tries the other eligible endpoint after two consecutive slow windows, or after one window below 10% of the threshold. It skips the probe if the remaining bytes should take three seconds or less. A read error or idle timeout triggers an immediate resume attempt.

Bridge requests the suffix starting at the next undelivered byte. It allows five seconds for headers and three seconds to sample up to roughly 256 KiB. The alternate must return a matching `206` with the expected range, length and digest (if supplied). For a slow stream it must also be faster. If the probe fails, Bridge continues the original stream while it is usable. Slow probes are spaced at least 60 seconds apart, with at most three switches per download. The client and cache writer keep the same response.

<details>
<summary>How the proxy measures read speed</summary>

Each time the proxy receives 15 seconds' worth of data at the threshold rate, it starts a new sample. Only time spent waiting for upstream reads counts. Pauses caused by slow clients or cache writes are excluded.

Each upstream response produces at most one `bridge blob slow` entry with the endpoint, registry, bytes sampled, read wait time, and rate threshold.

</details>

#### Timeouts and retries

During initial endpoint selection, Bridge tries a given address at most once, even if another group specifies different credentials for it.

| Stage | Limit | On timeout |
|---|---|---|
| Connect | 5 seconds | Try the next eligible endpoint |
| Wait for response headers | 15 seconds per attempt, including connection time | Try the next eligible endpoint within the remaining budget |
| Shared `retryBudget` across all groups | 30 seconds by default | Return 504 |
| Read the body after sending headers | 60 seconds of inactivity | Attempt resume when enabled and eligible. Otherwise the client must retry. |

Set `retryBudget` and `cooldown` to a positive integer followed by `s`, `m`, `h`, or `d`. The maximum is 4,294,967,295 seconds after conversion.

<details>
<summary>Cooldown and rate limit tracking</summary>

- Each process keeps up to 4,096 ordinary route cooldown records, evicting the oldest failures first.
- Targets accepted only by wildcard groups share a separate pool of 4,096 mandatory wait records. If all slots hold active limits, a new limit temporarily covers other wildcard-only targets on the same endpoint.
- Targets on the local allowlist or in explicit groups retain independent rate limit windows.

</details>

#### Enable Bridge or return to direct access

1. Save the current deployment configuration and version.
2. Upgrade the remotes first and verify their permissions at the upstream registries.
3. Enable Bridge locally. Roll out a restart of the local workload after updating the Secret.
4. Pull a new tag and an uncached layer to verify both requests reach the upstream registry.

**To return to direct access**, verify local connectivity and pull permissions first. Restore the original deployment configuration and cache location, remove the Bridge configuration and credentials, and restart the local workload with a rolling update.

<details>
<summary>Trace endpoint selection</summary>

Set `RUST_LOG=info,registry_proxy=debug`. Start with `bridge attempt` to find the group, endpoint, registry, and remaining budget.

| What to check | Log entries |
|---|---|
| Response or transport failure | `bridge result`, `bridge transport failed` |
| Skipped group or rate limit | `bridge skip group`, `bridge rate limited` |
| Cooldown, retry during cooldown, or recovery | `bridge cooldown`, `bridge fail open`, `bridge recovered` |
| Active download moved to another endpoint | `bridge blob failover` |
| Slow blob read or priority change | `bridge blob slow`, `bridge blob preference` |

</details>

## Content cache

With `CACHE_MODE=none`, each request goes upstream independently. Remote Bridge endpoints can still use their own caches. Choose a [local cache](#local-cache) for a single instance or [HA](#ha-configuration) to share completed objects across replicas.

> [!WARNING]
> **All clients sharing a cache must belong to the same trust domain.** Cache keys contain only the object type and SHA-256 digest. A cache hit skips upstream authorization, so a client that knows a digest may read cached content across repositories and registries. Use separate proxy endpoints and storage for clients with different access rights.

### Which requests can use the cache?

| Request | Behavior |
|---|---|
| Pull by tag | Always contact the upstream. If `Docker-Content-Digest` matches the body, save that version asynchronously. |
| GET or HEAD by digest | Serve a cached blob, manifest, or index. Manifests and indexes must also match the client's `Accept` header. |
| GET by digest with a single byte range | Serve the requested range on a hit. Return 416 for an unsatisfiable range. |
| HEAD or range miss, HEAD with a range, multiple ranges, or conditional request | Forward the request upstream. |

With Bridge enabled, the local proxy can serve cached digests even when the remotes are offline. If shared storage fails, affected requests follow the usual Bridge failover order. The proxy resumes caching automatically when storage recovers. See [Health checks](#health-checks).

### Concurrent downloads and temporary space

Clients pulling the same uncached blob can share a single download. Late arrivals can start reading from the beginning immediately. Once admitted, a download continues even if every client disconnects.

The proxy verifies the length and digest before sending the last byte. Clients must retry if verification fails.

| Resource | Limit | When exceeded |
|---|---|---|
| Blob downloads | 128 concurrent cache fills per process | Clients can still join existing downloads. Other requests bypass the cache. |
| Manifest bodies | 8 MiB each, up to 8 buffered per process | Stream directly from upstream |
| `CACHE_TEMP_MAX_SIZE` | Total temporary space reserved per instance | New downloads bypass the cache |
| `CACHE_TEMP_MIN_FREE` | Free disk space after accounting for outstanding reservations | New downloads bypass the cache |

The proxy reserves the declared blob length. Blobs with unknown lengths bypass the cache. Set either temporary space limit independently or omit it to skip that check. New requests can fill the cache again as soon as space becomes available.

### Local cache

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

#### Directory layout and permissions

- **Dedicate the directory to one instance.** The proxy clears `tmp/` at startup. For a Kubernetes PVC, use the `Recreate` strategy and set `fsGroup: 65532`.
- **Mount the entire cache directory.** Keep `sha256/`, `manifests/sha256/`, and `tmp/` on the same filesystem. Avoid separate mounts for these subdirectories.
- **Allow writes by the container user.** Named volumes inherit ownership from `/cache` in the image. For a bind mount, grant `65532:65532` write access to the host directory.

The proxy reads cache hits without rechecking the file contents. To remove a corrupt object, delete its file from the corresponding type directory.

#### Local garbage collection

The example enables both policies. You can use either one independently. Omitting both disables automatic eviction.

| Setting | Trigger | Action |
|---|---|---|
| `CACHE_GC_THRESHOLD=80%:85%` | Disk usage exceeds 85%, including other data on that disk | Delete the least recently accessed objects until usage falls to 80% or below |
| `CACHE_TTL=30d` | An object has gone 30 days without access | Delete the object |

Specify watermarks as `low:high`. A single value sets both. To cap the cache itself, use byte sizes such as `80Gi:100Gi`. Supported suffixes are `Ki`, `Mi`, `Gi`, and `Ti`.

The proxy checks every `CACHE_GC_INTERVAL` (default `5m`), so usage can temporarily exceed the high watermark. Specify durations as an integer followed by `s`, `m`, `h`, or `d`.

If disk usage still exceeds the high watermark after all eligible objects have been removed, the proxy pauses cache writes and forwards requests until usage drops.

### HA configuration

Give each cache its own PostgreSQL database and dedicated S3 prefix. Configure all replicas with the same upstreams, authentication, storage, and eviction policies.

> [!IMPORTANT]
> **Switch databases when changing the S3 bucket or prefix.** A 404 from the new location can invalidate records for objects in the old location.

#### Prerequisites

- **PostgreSQL**. Connect all replicas to the same read/write endpoint. Each replica uses up to eight connections. Direct connections and PgBouncer transaction pooling are supported, including `max_prepared_statements=0`.
- **Database permissions**. The proxy checks and migrates the `registryproxy` schema when it connects. Grant permission to create schemas and tables and to read and write data.
- **Temporary storage**. Give each replica its own `CACHE_DIR` writable by `65532:65532`. On startup, HA mode removes only temporary files named `rp-<UUID>` under `tmp/`.
- **Replica networking**. Restrict the internal port to replicas in the same group. Set `ADVERTISE_ADDR` to an address that reaches the individual replica directly, bypassing any load balancer.

#### HA environment variables

| Variable | Default | Purpose |
|---|---|---|
| `DATABASE_URL` | Required | Supply `postgresql://user:password@host:5432/database` through a Secret |
| `S3_BUCKET`, `S3_REGION` | Required | Existing bucket and its region |
| `S3_ENDPOINT` | Regional endpoint | S3-compatible service URL such as `https://s3.example.com`. Include only the scheme, host, and optional port. |
| `S3_PATH_STYLE` | `false` | Set to `true` for services that require path-style addressing |
| `S3_PREFIX` | `registryproxy/v1/` | Relative object prefix. The proxy adds a trailing slash if needed. |
| `CACHE_RECONCILE_INTERVAL` | `24h` | Interval between scans for orphaned objects and incomplete multipart uploads |
| `INTERNAL_PORT` | `8081` | Serves in-progress blobs to peers. Must differ from `PORT`. |
| `ADVERTISE_ADDR` | Required per replica | Direct HTTP address such as `http://proxy-0.proxy-headless:8081`. Omit credentials, paths, queries, and fragments. |

#### Run two replicas on one Docker host

Create a private `ha.env` file with one `NAME=value` per line. Include `DATABASE_URL`, `S3_BUCKET`, `S3_REGION`, and any required [S3 credentials](#s3-permissions) or custom endpoint settings. Verify that the containers can reach PostgreSQL and S3.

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

Point your reverse proxy at `127.0.0.1:3000` and `127.0.0.1:3001` on the host.

When several clients pull the same uncached layer, the replica holding the database lease streams the download to S3. Other replicas read the in-progress data over internal HTTP. All replicas can read the object from S3 once the upload and integrity checks succeed.

#### S3 permissions

The proxy uses the AWS SDK default credential chain. Use workload identity or inject `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, and optionally `AWS_SESSION_TOKEN` through a Secret. Create the bucket first, then grant these permissions for the default prefix.

| Resource | Actions | Scope |
|---|---|---|
| `arn:aws:s3:::<bucket>` | `s3:ListBucket` | You can restrict `s3:prefix` to `registryproxy/v1/`. |
| `arn:aws:s3:::<bucket>` | `s3:ListBucketMultipartUploads` | The proxy lists incomplete uploads across the bucket before filtering by prefix. Prefer a dedicated bucket. |
| `arn:aws:s3:::<bucket>/registryproxy/v1/*` | `s3:GetObject`, `s3:PutObject`, `s3:DeleteObject`, `s3:AbortMultipartUpload` | Read data and metadata, write and delete objects, and abort multipart uploads. |

#### HA capacity and garbage collection

In HA mode, `CACHE_GC_THRESHOLD` accepts only byte sizes. With `400Gi:500Gi`, eviction happens in two stages.

1. **Mark objects for deletion.** When active object bodies exceed 500 GiB, the proxy marks the least recently accessed objects until the total falls to 400 GiB. Marked objects immediately stop counting toward the total.
2. **Reclaim space.** The proxy waits at least 10 minutes before deleting the data from S3.

**Monitor actual bucket usage.** Allow space for writes between checks, pending deletions, orphaned objects, and incomplete uploads. Each eviction batch sums the active object sizes. Database statements time out after two seconds, so watch for interrupted maintenance in the logs as the object count grows.

Even without a TTL or watermarks, the proxy cleans up expired leases and pending deletions. Every `CACHE_RECONCILE_INTERVAL` (default `24h`), it also removes orphaned objects and incomplete uploads older than 24 hours under the prefix. This cleanup requires no separate lifecycle policy.

<details>
<summary>How metadata and access times affect eviction</summary>

- Each replica caches up to 8,192 metadata entries. By default, it refreshes entries from PostgreSQL after 60 seconds and batches access-time updates by UUID every 30 seconds. Short TTLs reduce both intervals.
- A process exit or database failure can lose recent access records and cause early eviction.
- Other replicas may briefly serve stale objects, and HEAD requests may return outdated metadata.

</details>

## Kubernetes

Use Kubernetes 1.25+ and Helm 3.14+ or Helm 4. The default release runs one streaming proxy without authentication or caching. Restrict access before publishing it.

```bash
helm upgrade --install registryproxy oci://ghcr.io/mxorbit/charts/registryproxy
```

See the [chart guide](charts/registryproxy/README.md) for version pinning, upgrades and [local PVC](charts/registryproxy/examples/local.yaml), [HA](charts/registryproxy/examples/ha.yaml), [Bridge](charts/registryproxy/examples/bridge.yaml) and [authentication](charts/registryproxy/examples/authentication.yaml) examples. HA requires an explicit NetworkPolicy choice.

## Health checks

Use HTTP probes on the public port. The container image has no shell. Both endpoints allow unauthenticated requests.

| Probe | Response |
|---|---|
| `GET /healthz` | `200` with the body `ok` |
| `GET /readyz` | `200` when the public endpoint can accept traffic, `503` while draining |

The proxy can stay ready during PostgreSQL or S3 outages. When possible, it falls back to upstream requests before sending response headers and resumes caching automatically after recovery. Clients must retry interrupted streams.

### HA storage failures

Each replica tracks reads and writes separately for PostgreSQL and S3. Three consecutive failures pause that operation for 10 seconds. The next real operation tests recovery while concurrent requests skip it. Success resumes normal operation. Another failure starts a new 10-second pause.

- Cached reads can continue while writes are paused.
- During a PostgreSQL read outage, valid in-memory metadata can still serve reads from S3. If S3 confirms an object is missing, the proxy invalidates its metadata.
- Downloads already in progress complete or are cleaned up under the lease rules.

### Troubleshooting

| Symptom | What to check |
|---|---|
| Cache operations pause or resume | Look for `cache circuit opened` and `cache circuit recovered`. The `circuit` field identifies `postgres_read`, `postgres_write`, `s3_read`, or `s3_write`. Cache errors include the operation, cause, and duration. |
| Requests return 403 | Check `registry access denied` for `invalid_registry_host`, `no_matching_bridge_group`, or `target_not_allowed`. Each process logs each reason at most once per minute. The `total` count includes suppressed events. |
| Startup fails | Check the static configuration. A database migration version or checksum mismatch is logged and the proxy continues serving ordinary requests. |

For cache hits, shared downloads, bypasses, and cleanup, temporarily set `RUST_LOG=info,registry_proxy=debug` and follow the digest or object UUID. Remove connection strings, credentials, and signed URLs before sharing logs.

## Reverse proxy

This Nginx configuration terminates TLS and streams requests and responses without buffering.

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

## Local development

Use the Rust toolchain pinned in `rust-toolchain.toml`.

```bash
cargo run
cargo test --locked
```

The full HA and Bridge suites run on Linux and require Docker, Python 3.11+ with `psycopg[binary]` and `boto3`, `openssl`, `psql`, the AWS CLI, and `crane`.

The test script starts temporary PostgreSQL, PgBouncer, and Garage services, creates HTTPS endpoints on loopback, and cleans up the containers and network when it exits.

```bash
bash tests/ha/services.sh bash tests/ha/run.sh
```
