#!/usr/bin/env bash
# CI owns the disposable cluster, default StorageClass and preloaded images.
set -Eeuo pipefail

context=kind-registryproxy
[[ ${CI:-} == true ]] || { echo "CI only" >&2; exit 1; }
cd "$(dirname "$0")/../.."
chart=charts/registryproxy
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

k() { kubectl --context "$context" --namespace "$ns" "$@"; }
h() { helm --kube-context "$context" --namespace "$ns" "$@"; }

identity() {
  k get "$1" -o 'jsonpath={.metadata.uid} {.spec.selector} {.spec.clusterIP} {.spec.ports} {.spec.serviceName} {.spec.volumeName}{"\n"}'
}

snapshot() {
  identity "$workload/$name"
  identity "service/$name"
  case "$mode" in
    local) identity "pvc/$name" ;;
    ha) identity "service/$name-headless" ;;
  esac
}

# Kind runs on one node, so the client can share the ReadWriteOnce cache.
client() {
  local pod=$1 command=$2
  k create -f - <<YAML
apiVersion: v1
kind: Pod
metadata:
  name: $pod
spec:
  restartPolicy: Never
  automountServiceAccountToken: false
  securityContext:
    runAsNonRoot: true
    runAsUser: 65532
    fsGroup: 65532
    seccompProfile: {type: RuntimeDefault}
  containers:
    - name: client
      image: busybox:1.37.0
      imagePullPolicy: Never
      securityContext:
        allowPrivilegeEscalation: false
        capabilities: {drop: ["ALL"]}
      command: ["sh", "-ec"]
      args:
        - |
          # Rollout completion can precede Service routing updates.
          expect_http() {
            url="http://$name:3000\$1"
            for attempt in 1 2 3; do
              echo "GET \$url (attempt \$attempt)"
              if response=\$(wget -T 2 -S -O /dev/null "\$url" 2>&1); then
                [ "\$2" = 200 ] && return 0
                echo "Expected HTTP \$2, got a successful response"
                return 1
              fi
              echo "\$response"
              case "\$response" in
                *" 401 "*) [ "\$2" = 401 ] && return 0; return 1 ;;
                *" 503 "*) ;;
                *"HTTP/"*) return 1 ;;
              esac
              [ "\$attempt" = 3 ] || sleep 1
            done
            return 1
          }
          $command
      volumeMounts:
        - {name: data, mountPath: /cache}
  volumes:
    - name: data
      $volume
YAML
  # A failed client never reaches Succeeded. Wait for either exit status.
  local exit_code='{.status.containerStatuses[0].state.terminated.exitCode}'
  if ! k wait "pod/$pod" --for="jsonpath=$exit_code" --timeout=40s ||
      [[ $(k get "pod/$pod" -o "jsonpath=$exit_code") != 0 ]]; then
    k logs "$pod" || true
    k get endpointslices -l "kubernetes.io/service-name=$name" -o yaml
    return 1
  fi
}

smoke() {
  local phase=$1
  local probes
  probes=$(k get "$workload/$name" -o jsonpath='{.spec.template.spec.containers[0].livenessProbe.httpGet.path} {.spec.template.spec.containers[0].readinessProbe.httpGet.path}')
  [[ $probes == '/healthz /readyz' ]]
  if [[ $mode == ha ]]; then
    # The peer answers unknown paths with HTTP 404. An unrelated client must
    # reach the public listener on the same pod IP and time out on the peer port.
    local peer="$name-1.$name-headless"
    k exec "$name-0" -c peer-check -- sh -ec \
      "wget -T 5 -S -O /dev/null http://$peer:8081/ 2>&1 | grep -q '404'"
    local request="printf 'GET /readyz HTTP/1.0\\r\\n\\r\\n'"
    check="$request | nc -w 5 $peer 3000 | grep -q '200 OK' && ! $request | nc -w 3 $peer 8081"
  fi
  client "$phase" "expect_http /healthz 200 && expect_http /readyz 200 && $check"
}

release() {
  local timeout=90s
  # Both HA replicas can drain for 45s each before their replacements become ready.
  if [[ $mode == ha && $1 == upgrade ]]; then
    timeout=3m
  fi
  h "$1" "$mode" "$chart" "${args[@]}" --set "proxy.logFilter=$2" --wait --timeout "$timeout"
  k rollout status "$workload/$name" --timeout="$timeout"
  local filter
  filter=$(k get "$workload/$name" -o jsonpath='{.spec.template.spec.containers[0].env[?(@.name=="RUST_LOG")].value}')
  [[ $filter == "$2" ]]
}

check_claim() {
  k wait "pvc/$name" --for=jsonpath='{.status.phase}'=Bound --timeout=10s
  local claim
  claim=$(k get "deployment/$name" -o jsonpath='{.spec.template.spec.volumes[?(@.name=="cache")].persistentVolumeClaim.claimName}')
  [[ $claim == "$name" ]]
  identity "pvc/$name" > "$tmp/current"
  diff -u "$tmp/claim" "$tmp/current"
}

for mode in none local ha; do
  ns="upgrade-$mode"
  name="$mode-registryproxy"
  echo "Testing chart configuration upgrade ($mode)"
  k create namespace "$ns"
  k label namespace "$ns" pod-security.kubernetes.io/enforce=restricted
  trap 'k get pods,svc,pvc; k get events --sort-by=.metadata.creationTimestamp | tail -20' ERR

  workload=deployment
  volume='emptyDir: {}'
  check=true
  common=(--set image.registry=,image.repository=registryproxy,image.tag=test,image.pullPolicy=Never
        --set "cache.mode=$mode,networkPolicy.enabled=true,existingSecret=runtime")
  args=("${common[@]}")
  secret=(--from-literal=AWS_EC2_METADATA_DISABLED=true)
  case "$mode" in
    none)
      k create secret generic proxy-auth --from-literal=username=reader --from-literal=password=dummy
      k create secret generic upstream-auth --from-literal='registries.json={"example.org":{"username":"test","password":"dummy"}}'
      k create secret generic bridge-auth --from-literal='credentials.json={"mirror":{"username":"test","password":"dummy"}}'
      args+=(-f "$chart/examples/authentication.yaml" -f "$chart/examples/bridge.yaml")
      check="expect_http /v2/ 401"
      ;;
    local)
      volume="persistentVolumeClaim: {claimName: $name}"
      check="grep -Fx $ns /cache/marker"
      args+=(--set cache.local.persistence.create=true,cache.local.persistence.size=64Mi,cache.local.persistence.keep=true)
      ;;
    ha)
      workload=statefulset
      cat > "$tmp/peer.yaml" <<'YAML'
sidecars:
  - name: peer-check
    image: busybox:1.37.0
    imagePullPolicy: Never
    # Handle SIGTERM as PID 1 so the test helper releases the pod immediately.
    command: ["sh", "-c"]
    args:
      - |
        sleep 3600 &
        child=$!
        trap 'kill "$child"; exit 0' TERM
        wait "$child"
    securityContext:
      allowPrivilegeEscalation: false
      readOnlyRootFilesystem: true
      capabilities:
        drop: ["ALL"]
YAML
      args+=(-f "$tmp/peer.yaml")
      secret+=(--from-literal=DATABASE_URL=postgres://test:test@postgres.invalid:5432/cache
               --from-literal=AWS_ACCESS_KEY_ID=dummy --from-literal=AWS_SECRET_ACCESS_KEY=dummy)
      args+=(--set cache.ha.s3.bucket=smoke-test,cache.ha.s3.region=us-east-1,cache.ha.s3.endpoint=https://s3.invalid)
      ;;
  esac
  k create secret generic runtime "${secret[@]}"
  release install info
  if [[ $mode == local ]]; then
    identity "pvc/$name" > "$tmp/claim"
    check_claim
    client seed "echo $ns > /cache/marker"
  fi
  smoke before
  snapshot > "$tmp/before"
  release upgrade debug
  smoke after
  snapshot > "$tmp/after"
  diff -u "$tmp/before" "$tmp/after"
  k get networkpolicy -o name | grep -q .

  if [[ $mode == local ]]; then
    h uninstall "$mode" --wait --timeout 90s
    identity "pvc/$name" > "$tmp/retained"
    diff -u "$tmp/claim" "$tmp/retained"
    args=("${common[@]}" --set "cache.local.existingClaim=$name")
    release install info
    check_claim
    smoke reused
  fi
  trap - ERR
done
