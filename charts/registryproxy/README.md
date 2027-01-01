# RegistryProxy on Kubernetes

Use Kubernetes 1.25+ and Helm 3.14+ or Helm 4. The default Deployment streams pulls from Docker Hub through a ClusterIP Service on port 3000. Anyone who can reach it can pull anonymously.

## Install from OCI

Choose a published chart version containing the settings you use. Replace X.Y.Z with the chart version, omitting the Git tag's leading v. Run from the repository root with an example matching that version.

```sh
chart=oci://ghcr.io/mxorbit/charts/registryproxy
version=X.Y.Z
helm show values "$chart" --version "$version"
helm upgrade --install registryproxy "$chart" --version "$version" \
  --namespace registry --create-namespace
```

For a source checkout, substitute `./charts/registryproxy` and omit `--version`. The working tree uses a development chart version and a pinned application version. Release packaging maps Git tag `vX.Y.Z` to chart `X.Y.Z` and application `vX.Y.Z`. Use `-f charts/registryproxy/examples/local.yaml` to select a profile after reviewing its prerequisites. The namespace comes from the release. Create referenced Secrets and existing claims there first. The image tag defaults to `Chart.appVersion`. Set `image.digest` to pin the image independently of the chart, overriding the tag.

| Values | Workload | Prerequisites |
| --- | --- | --- |
| cache.mode=none | One Deployment replica by default | Upstream and token service access |
| [Local](examples/local.yaml) | Single Deployment replica, Recreate | Exclusive writable volume and downtime during replacement |
| [HA](examples/ha.yaml) | StatefulSet, two replicas by default | PostgreSQL, S3, peer DNS and enforced isolation |
| [Bridge](examples/bridge.yaml) | Overlay for remote forwarding | Matching remote proxies and credentials |
| [Authentication](examples/authentication.yaml) | Overlay for client and upstream credentials | TLS at the public boundary and two Secrets as written |

See [values.yaml](values.yaml) for all parameters. Override the registry separately from the repository. For a private image, set `imagePullSecrets` to a list of name references. A dedicated ServiceAccount is created by default. Set `serviceAccount.create=false` with `serviceAccount.name` to use an existing identity. RegistryProxy requires no Kubernetes API permissions.

## Storage and availability

For local caching choose either cache.local.existingClaim or cache.local.persistence.create with an explicit size. The generated PVC uses the release fullname. Read its actual name from the rendered PersistentVolumeClaim before changing names or uninstalling. A null storageClass uses cluster defaults, while an empty string requests no class. Verify UID/GID 65532 can write /cache. Startup clears the local tmp/ directory. Never share this directory between processes.

Generated claims default to keep=true, which adds helm.sh/resource-policy: keep. After uninstall, set create=false and supply the retained name via existingClaim on reinstall. With keep=false Helm removal can delete the claim and the PV reclaim policy determines the backing volume's fate. Check GitOps pruning separately. External claims, PostgreSQL and S3 require their own retention and cleanup procedures.

For HA, set `cache.ha.postgresql.urlSecretKeyRef` to a complete read/write PostgreSQL URL in a Secret. The example uses key `url` in `proxy-db`. Set `cache.ha.s3.bucket` and `cache.ha.s3.region` for an existing bucket. Use a dedicated database and bucket prefix per cache domain. Grant migration privileges and S3 read, write, list and delete access for the cache. Configure endpoint and pathStyle for compatible storage as needed. Use the AWS SDK credential chain or Secret references. Workload identity may require a projected token. Service account token automount defaults off.

All peers need identical routing, permissions and cache settings. Completed entries live in shared storage. Each pod stages downloads on its own disk-backed emptyDir. `cache.ha.emptyDir.sizeLimit` sets a volume ceiling. `cache.tempMaxSize` limits process reservations and `cache.tempMinFree` checks filesystem headroom. Budget node space for concurrent pods, logs and writable layers. Local percentage thresholds measure filesystem usage. Use byte thresholds for HA and allow for asynchronous cleanup.

Spread replicas across failure domains with affinity or topologySpreadConstraints. The example budget permits one voluntary disruption. For autoscaling omit replicaCount, set autoscaling.enabled, supply metrics and keep minReplicas at least 2 for HA. CPU utilization needs CPU requests and a metrics provider. Local mode requires a fixed single replica. Allow for a 30-second drain plus any preStop delay. HA defaults to a five-second Sleep action on Kubernetes 1.30+ with lifecycle unset. Use lifecycle: {} to disable it. The image has no shell.

### Autoscaling

Allow up to eight database connections per HA replica. Size the database for the upper bound and leave room for maintenance. This example targets CPU utilization for a workload with a single container.

```yaml
resources:
  requests:
    cpu: 250m
    memory: 256Mi
autoscaling:
  enabled: true
  minReplicas: 2
  maxReplicas: 5
  metrics:
    - type: Resource
      resource:
        name: cpu
        target: {type: Utilization, averageUtilization: 70}
  behavior:
    scaleDown:
      stabilizationWindowSeconds: 300
```

**Plan the first HPA handoff.** Helm removes `spec.replicas` when you first enable autoscaling. Kubernetes can reset the count to one until the HPA reconciles, even with a higher minimum. For continuous multi-replica availability, enable HPA on initial install or prepare a parallel release with its own cache domain and isolation. Wait for its required replicas and metrics before switching traffic. A PDB governs voluntary evictions and cannot prevent a controller from scaling down.

## Network boundaries

HA requires either networkPolicy.enabled or networkPolicy.externallyManaged. For external management install equivalent isolation first. The internal HTTP listener trusts callers. Allow only same-release HA pods in the namespace to reach internalPort (8081 by default). Restrict who can create pods with matching labels. Verify connections from a peer and denial from an unrelated pod with a policy-enforcing CNI. Review other additive allow policies.

The public Service carries HTTP only. The headless Service publishes peer addresses during drain. With Istio sidecars keep the internal port classified as **TCP** on the headless Service and check peer connectivity under mesh mTLS. Never route it through a public Gateway. The HA example assumes an ingress namespace named ingress. Adjust ingressFrom for actual clients and probe sources. null permits all public sources and [] removes the public allow rule. When setting egress, include DNS, registry redirects, token services, Bridge endpoints, PostgreSQL and S3 as applicable.

Terminate TLS at an Ingress or an existing Gateway with a v1 HTTPRoute controller. Preserve Host, Authorization and streaming responses across the root path. Allow enough time for large pulls. The Service port and container listener default to 3000 independently. Set `service.port=80` to expose HTTP on port 80 while retaining the unprivileged container listener.

Choose an Ingress controller through `ingress.className`, add hosts under `ingress.hosts` and reference certificates through `ingress.tls`. The default path is `/` with type `Prefix`. The following HTTPRoute uses an existing Gateway with a TLS listener and permission to attach routes from the release namespace. The Gateway API standard CRDs and a supporting controller must already be installed.

```yaml
httpRoute:
  enabled: true
  parentRefs:
    - name: public
      namespace: ingress
      sectionName: https
  hostnames: [registry.example.com]
  timeouts:
    request: 0s
```

## Credentials and Bridge

The authentication example reads raw username and password keys from proxy-auth. For upstream-auth, the registries.json key contains a JSON object like this with real pull-only credentials substituted privately.

```json
{"registry-1.docker.io":{"username":"reader","password":"replace-me"}}
```

Client Basic authentication gates access to the proxy. Every admitted client can use the configured upstream account's repository permissions. With noauth this includes anonymous callers. Digest hits bypass upstream authorization. Keep separate trust domains on separate endpoints and caches. Clear or switch cache domains when narrowing access.

The Bridge example expects bridge-auth key credentials.json containing a named account such as the following.

```json
{"mirror":{"username":"reader","password":"replace-me"}}
```

Use same-version HTTPS peers with equivalent access and publicly trusted certificates. The first matching group takes priority. Failover shares a retry budget across endpoints. Only one forwarding hop is supported. When no peer succeeds, requests fail. Remove Bridge configuration and roll pods to restore direct access.

Each `bridge.groups[]` entry can set `minBlobBytesPerSecond` to an integer from 0 to 4294967295. Omit it or use `0` to preserve endpoint order on slow transfers. A positive value such as `262144` enables a 256 KiB/s threshold over 15 seconds of upstream read wait. When both leading peers are eligible, a slow first peer gives the second priority for subsequent blob GETs to that registry on the same replica for one `cooldown`. If both are slow, the original order holds for another cooldown. Active streams keep their source by default.

Set `blobFailover: true` alongside a positive `minBlobBytesPerSecond` to resume slow or interrupted full blob downloads between the first two eligible peers in the group. The alternate must support single-range GETs and return a matching `206`. See [active blob downloads](../../README.md#resume-an-active-blob-download).

Inline bridge becomes BRIDGE_CONFIG. To store the groups privately, omit bridge and use bridgeConfigSecretKeyRef with a JSON document. The chart mounts files only for configured upstreamAuthSecretKeyRef, bridgeConfigSecretKeyRef and bridgeAuthSecretKeyRef, setting UPSTREAM_AUTH_FILE, BRIDGE_CONFIG_FILE and BRIDGE_AUTH_FILE respectively. A manually supplied file path needs its own readable volume and mount. Restart pods after rotating startup inputs.

Use one source per setting. existingSecret imports every key via envFrom. Helm cannot inspect external keys offline. Plaintext extraEnv.value is accepted **but exposes credentials in values, release history, rendered manifests and potentially CI logs**. Use valueFrom.secretKeyRef for secrets. Keep the read-only root filesystem and dropped capabilities when adding mounts or sidecars.

## Upgrades and GitOps

1. Save the previous version and values privately. Compare helm get values with the target defaults. Rebuild overrides from those defaults and use --reset-values with the reviewed file. Preserve the release name, namespace, selectors and Service identity. Check immutable StatefulSet fields before applying.
2. Use each environment variable once. Keep the database, bucket and prefix together when moving shared cache data. Configure the S3 endpoint and path style under `cache.ha.s3`. For existing local storage keep existingClaim and leave creation disabled. Choose HA network isolation explicitly before upgrading.
3. Render against the target Kubernetes version and compare workload kinds, PVC names, ports and policies. Schedule a cutover for mode changes. Stop the previous local writer before mounting its claim elsewhere. Back up shared state before migrations. Helm rollback alone cannot restore database or object data.

In GitOps pin the OCI version and image digest, reconcile Secrets and policies before workloads, and increment a non-sensitive podAnnotations revision on Secret rotation. Exclude HPA-owned replica counts from reconciliation. Check prune rules before switching storage modes. When using Argo CD, align the application and Helm release names or configure a distinct tracking label so the instance selector remains stable. A StatefulSet with `OnDelete` needs explicit pod replacement even after its template changes.

## Verify an OCI release

Run `helm pull "$chart" --version "$version"` and use the reported OCI manifest digest for verification. Substitute the digest for `sha256:...`.

```sh
cosign verify "ghcr.io/mxorbit/charts/registryproxy@sha256:..." \
  --certificate-identity "https://github.com/MxOrbit/RegistryProxy/.github/workflows/release.yml@refs/tags/v$version" \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

## Validation

Run `bash tests/chart/validate.sh` from the repository root with Helm, kubeconform, Python 3, PyYAML, curl and sha256sum. Set `KUBE_VERSION` to the Kubernetes schema version to validate. The CI cluster suite exercises rollout, restricted admission, peer isolation, uninstall and retained volume reuse.

## Observability

Use container logs and Kubernetes probes. RegistryProxy exposes no Prometheus metrics endpoint. ServiceMonitor, PodMonitor and application-specific PrometheusRule resources require a metrics source. Native resource-based HPA works with the Kubernetes metrics API.

## Troubleshooting

- **Ready but slow or uncached** — Startup and liveness use /healthz. /readyz returns 503 during drain. Both are anonymous. A ready pod can bypass failed PostgreSQL or S3 dependencies and retry caching after recovery. Check migration versions and checksums, object permissions and cache logs. Test a cold pull followed by a repeat pull through another replica. Clients must retry interrupted bodies after headers are sent.
- **Startup failure** — Inspect pod events for missing Secret keys and PVC binding. Check logs for invalid configuration, unreadable JSON or missing authRef accounts. Verify volume ownership and available disk space.
- **Peer failures** — Resolve each advertised pod address through the headless Service and check both policy directions and mesh protocol selection. Test public routing separately.
- **Unexpected 403** — An upstream 401 can surface as 403. Check the normalized registry host and repository scope. Temporarily set proxy.logFilter to info,registry_proxy=debug and redact credentials, signed URLs and connection strings before sharing logs.
