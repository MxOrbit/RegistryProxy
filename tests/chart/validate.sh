#!/usr/bin/env bash
# Run with helm, kubeconform, Python 3 and PyYAML on PATH.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
chart=charts/registryproxy
export KUBE_VERSION="${KUBE_VERSION:-1.34.0}"

helm lint --strict --kube-version "$KUBE_VERSION" "$chart"
for example in "$chart"/examples/*.yaml; do
  helm lint --strict --kube-version "$KUBE_VERSION" "$chart" -f "$example"
done
python3 tests/chart/test_chart.py --output-dir "$tmp/rendered"
mv "$tmp/rendered/httproute.yaml" "$tmp/httproute.yaml"
kubeconform -strict -summary -kubernetes-version "$KUBE_VERSION" "$tmp/rendered"

# Validate HTTPRoute against the upstream standard-channel v1 schema.
curl -fsSL --retry 3 -o "$tmp/crd.yaml" \
  https://raw.githubusercontent.com/kubernetes-sigs/gateway-api/v1.3.0/config/crd/standard/gateway.networking.k8s.io_httproutes.yaml
echo "a4ecf600c7e0bfd3cdb24e6411938d9b330117a26675f303cc6d9a407cb257d1  $tmp/crd.yaml" | sha256sum -c -
python3 - "$tmp/crd.yaml" > "$tmp/httproute.json" <<'PY'
import json
import sys
import yaml

with open(sys.argv[1]) as stream:
    versions = yaml.safe_load(stream)["spec"]["versions"]
v1 = next(version for version in versions if version["name"] == "v1")
json.dump(v1["schema"]["openAPIV3Schema"], sys.stdout)
PY
kubeconform -strict -summary -schema-location "$tmp/httproute.json" "$tmp/httproute.yaml"

helm package "$chart" --destination "$tmp"
helm template packaged "$tmp"/registryproxy-*.tgz --kube-version "$KUBE_VERSION" > "$tmp/package.yaml"
kubeconform -strict -summary -kubernetes-version "$KUBE_VERSION" "$tmp/package.yaml"
