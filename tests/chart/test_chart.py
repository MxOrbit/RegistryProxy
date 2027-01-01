"""Offline Helm regression matrix. Requires Python 3, PyYAML and Helm."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import yaml

ROOT = Path(__file__).resolve().parents[2]
CHART = Path("charts/registryproxy")
OUTPUT = None
KUBE_VERSION = os.environ.get("KUBE_VERSION", "1.34.0")
REF = {"name": "credentials", "key": "data"}
LOCAL = {"mode": "local", "local": {"existingClaim": "disk"}}
HA = {"mode": "ha", "ha": {"s3": {"bucket": "objects", "region": "us-east-1"}}}
POLICY = {"enabled": True}
CLUSTER = {"cache": HA, "existingSecret": "credentials", "networkPolicy": POLICY}
BRIDGE = {"groups": [{"endpoints": [{"address": "a.example.org"},
                                     {"address": "b.example.org"}]}]}


def render(values, chart=ROOT / CHART, version=KUBE_VERSION):
    return subprocess.run(
        ["helm", "template", "edge", str(chart), "--namespace", "mirror",
         "--kube-version", version, "--api-versions", "gateway.networking.k8s.io/v1",
         "-f", "-"], input=json.dumps(values), capture_output=True, text=True)


def one(items, **fields):
    matches = [item for item in items if all(item.get(k) == v for k, v in fields.items())]
    if len(matches) != 1:
        raise AssertionError(f"expected one {fields}, found {len(matches)}")
    return matches[0]


class Chart(unittest.TestCase):
    def check(self, name, values, version=KUBE_VERSION):
        result = render(values, version=version)
        self.assertEqual(result.returncode, 0, f"{name}: {result.stderr}")
        docs = list(filter(None, yaml.safe_load_all(result.stdout)))
        for doc in docs:
            self.assertEqual(doc["metadata"]["namespace"], "mirror")
        kind = "StatefulSet" if values.get("cache", {}).get("mode") == "ha" else "Deployment"
        self.assertEqual(sum(d["kind"] in ("Deployment", "StatefulSet") for d in docs), 1)
        spec = one(docs, kind=kind)["spec"]
        template = spec["template"]
        selector = spec["selector"]["matchLabels"]
        self.assertTrue(selector and selector.items() <= template["metadata"]["labels"].items())
        pod = template["spec"]
        container = pod["containers"][0]
        env = {e["name"]: e for e in container["env"]}
        self.assertEqual(len(env), len(container["env"]))
        self.assertEqual(env["CACHE_MODE"]["value"], values.get("cache", {}).get("mode", "none"))
        port = one(container["ports"], name="http")["containerPort"]
        self.assertEqual(env["PORT"]["value"], str(port))
        public = one([d["spec"] for d in docs if d["kind"] == "Service"
                      and d["spec"].get("clusterIP") != "None"])
        self.assertEqual(public["selector"], selector)
        self.assertEqual(len(public["ports"]), 1)
        self.assertEqual(public["ports"][0]["targetPort"], "http")
        if OUTPUT:
            for route, filename in [(False, name + ".yaml"), (True, "httproute.yaml")]:
                group = [d for d in docs if (d["kind"] == "HTTPRoute") == route]
                if group:
                    with (OUTPUT / filename).open("a" if route else "w") as stream:
                        yaml.safe_dump_all(group, stream, explicit_start=True)
        return docs, spec, pod, container, env

    def test_defaults(self):
        docs, spec, pod, app, env = self.check("default", {})
        self.assertCountEqual([d["kind"] for d in docs], ["Service", "Deployment", "ServiceAccount"])
        service = one(docs, kind="Service")["spec"]
        self.assertEqual(service.get("type", "ClusterIP"), "ClusterIP")
        self.assertEqual(service["ports"][0]["port"], 3000)
        self.assertEqual(env["PORT"]["value"], "3000")
        self.assertEqual(spec["replicas"], 1)
        self.assertNotIn("lifecycle", app)
        self.assertNotIn("fsGroup", pod["securityContext"])
        self.assertTrue(pod["securityContext"]["runAsNonRoot"])
        self.assertTrue(app["securityContext"]["readOnlyRootFilesystem"])
        self.assertFalse(app["securityContext"]["allowPrivilegeEscalation"])
        for key, path in [("startupProbe", "/healthz"), ("readinessProbe", "/readyz"),
                          ("livenessProbe", "/healthz")]:
            self.assertEqual(app[key]["httpGet"], {"path": path, "port": "http"})
            self.assertNotIn("enabled", app[key])
        for token in (False, True):
            resources, _, pod, _, _ = self.check(f"token-{token}", {"automountServiceAccountToken": token})
            account = one(resources, kind="ServiceAccount")
            self.assertIs(account["automountServiceAccountToken"], token)
            self.assertIs(pod["automountServiceAccountToken"], token)
            self.assertEqual(pod["serviceAccountName"], account["metadata"]["name"])

    def test_local(self):
        docs, spec, pod, _, _ = self.check("existing", {"cache": LOCAL})
        self.assertEqual(spec["strategy"], {"type": "Recreate"})
        self.assertEqual(pod["securityContext"]["fsGroup"], 65532)
        self.assertEqual(one(pod["volumes"], name="cache")["persistentVolumeClaim"]["claimName"], "disk")
        self.assertFalse(any(d["kind"] == "PersistentVolumeClaim" for d in docs))
        for index, storage in enumerate([None, "", "fast"]):
            persistence = {"create": True, "size": "50Gi", "storageClass": storage, "keep": index != 2}
            docs, _, pod, _, _ = self.check(f"claim-{index}", {
                "cache": {"mode": "local", "local": {"persistence": persistence}}})
            claim = one(docs, kind="PersistentVolumeClaim")
            self.assertEqual(claim["spec"]["resources"]["requests"]["storage"], "50Gi")
            self.assertEqual(claim["spec"]["accessModes"], ["ReadWriteOnce"])
            self.assertEqual(claim["spec"].get("storageClassName"), storage)
            self.assertEqual(claim["metadata"].get("annotations", {}).get("helm.sh/resource-policy"),
                             "keep" if persistence["keep"] else None)
            self.assertEqual(one(pod["volumes"], name="cache")["persistentVolumeClaim"]["claimName"],
                             claim["metadata"]["name"])

    def test_ha(self):
        docs, spec, pod, app, env = self.check("ha", {
            "cache": {"mode": "ha", "ha": {**HA["ha"], "postgresql": {"urlSecretKeyRef": REF},
                                           "emptyDir": {"sizeLimit": "12Gi"}, "internalPort": 9090}},
            "service": {"port": 80}, "containerPort": 3000,
            "networkPolicy": {"enabled": True, "egress": []}})
        self.assertEqual(spec["replicas"], 2)
        self.assertEqual(env["PORT"]["value"], "3000")
        if int(KUBE_VERSION.split(".")[1]) >= 30:
            self.assertEqual(app["lifecycle"]["preStop"]["sleep"]["seconds"], 5)
        else:
            self.assertNotIn("lifecycle", app)
        self.assertEqual(env["DATABASE_URL"]["valueFrom"]["secretKeyRef"], REF)
        self.assertEqual(env["INTERNAL_PORT"]["value"], "9090")
        self.assertEqual(one(app["ports"], name="internal")["containerPort"], 9090)
        self.assertEqual(one(pod["volumes"], name="cache")["emptyDir"]["sizeLimit"], "12Gi")
        head = one([d for d in docs if d["kind"] == "Service" and d["spec"].get("clusterIP") == "None"])
        self.assertEqual(head["metadata"]["name"], spec["serviceName"])
        self.assertTrue(head["spec"]["publishNotReadyAddresses"])
        self.assertEqual(head["spec"]["ports"][0]["port"], 9090)
        policy = one(docs, kind="NetworkPolicy")["spec"]
        selector = spec["selector"]
        self.assertEqual(policy["podSelector"], selector)
        self.assertEqual(len(policy["ingress"]), 2)
        self.assertEqual(len(policy["egress"]), 1)
        for direction, key in [("ingress", "from"), ("egress", "to")]:
            rules = policy[direction]
            self.assertTrue(all(rule.get("ports") for rule in rules))
            peer = one([r for r in rules if any(p["port"] == 9090 for p in r["ports"])])
            self.assertEqual(peer[key], [{"podSelector": selector}])
        self.assertEqual(one([r for r in policy["ingress"] if "from" not in r])["ports"][0]["port"], 3000)
        external = {**CLUSTER, "networkPolicy": {"externallyManaged": True}}
        docs, _, _, app, _ = self.check("external", external, "1.29.0")
        self.assertNotIn("lifecycle", app)
        self.assertFalse(any(d["kind"] == "NetworkPolicy" for d in docs))
        self.assertNotIn("lifecycle", self.check("disabled", {**CLUSTER, "lifecycle": {}})[3])

    def test_scheduling(self):
        scheduling = {"nodeSelector": {"disk": "ssd"}, "priorityClassName": "high",
                      "runtimeClassName": "sandbox", "tolerations": [{"key": "edge", "operator": "Exists"}],
                      "affinity": {"nodeAffinity": {"preferredDuringSchedulingIgnoredDuringExecution": [
                          {"weight": 1, "preference": {"matchExpressions": [
                              {"key": "disk", "operator": "Exists"}]}}]}},
                      "topologySpreadConstraints": [{"maxSkew": 1, "topologyKey": "zone",
                                                     "whenUnsatisfiable": "ScheduleAnyway"}]}
        metric = {"type": "Resource", "resource": {"name": "cpu", "target": {
            "type": "Utilization", "averageUtilization": 70}}}
        for mode, base in [("none", {}), ("ha", CLUSTER)]:
            docs, spec, pod, _, _ = self.check("scale-" + mode, {
                **base, **scheduling, "resources": {"requests": {"cpu": "100m"}},
                "autoscaling": {"enabled": True, "metrics": [metric]},
                "podDisruptionBudget": {"enabled": True}})
            for key, value in scheduling.items():
                self.assertEqual(pod[key], value)
            self.assertNotIn("replicas", spec)
            hpa = one(docs, kind="HorizontalPodAutoscaler")["spec"]
            self.assertEqual(hpa["metrics"], [metric])
            self.assertEqual(hpa["scaleTargetRef"]["kind"], "Deployment" if mode == "none" else "StatefulSet")
            budget = one(docs, kind="PodDisruptionBudget")["spec"]
            self.assertEqual(budget["selector"], spec["selector"])
            self.assertEqual(budget["maxUnavailable"], 1)

    def test_publish(self):
        host = "mirror.example.org"
        parents = [{"name": "gateway", "namespace": "infra"}]
        docs, _, _, _, env = self.check("publish", {
            "service": {"type": "NodePort", "port": 80, "nodePort": 31000},
            "containerPort": 3000,
            "ingress": {"enabled": True, "hosts": [{"host": host, "paths": [
                {"path": "/", "pathType": "Prefix"}]}]},
            "httpRoute": {"enabled": True, "parentRefs": parents, "hostnames": [host],
                          "timeouts": {"request": "300s"}}})
        service = one(docs, kind="Service")
        self.assertEqual(service["spec"]["ports"][0]["nodePort"], 31000)
        self.assertEqual(env["PORT"]["value"], "3000")
        route = one(docs, kind="HTTPRoute")
        self.assertEqual(route["apiVersion"], "gateway.networking.k8s.io/v1")
        self.assertEqual(route["spec"]["parentRefs"], parents)
        rule = one(route["spec"]["rules"])
        self.assertEqual(rule["timeouts"]["request"], "300s")
        backend = one(rule["backendRefs"])
        self.assertEqual((backend["name"], backend["port"]), (service["metadata"]["name"], 80))
        path = one(one(one(docs, kind="Ingress")["spec"]["rules"], host=host)["http"]["paths"])
        self.assertEqual(path["backend"]["service"]["name"], backend["name"])
        for label, sources in [("open", None), ("closed", []), ("limited", [{"podSelector": {}}])]:
            docs = self.check(label, {"networkPolicy": {"enabled": True, "ingressFrom": sources}})[0]
            rules = one(docs, kind="NetworkPolicy")["spec"].get("ingress") or []
            if sources == []:
                self.assertEqual(rules, [])
            else:
                self.assertEqual(one(rules).get("from"), sources)

    def test_inputs(self):
        _, _, pod, app, env = self.check("inputs", {
            "auth": {"mode": "basic", "usernameSecretKeyRef": REF, "passwordSecretKeyRef": REF},
            "proxy": {"mode": "route", "routes": {"private": "registry.example.org"}},
            "bridge": BRIDGE, "bridgeAuthSecretKeyRef": REF, "upstreamAuthSecretKeyRef": REF})
        for key in ("AUTH_USER", "AUTH_PASS"):
            self.assertEqual(env[key]["valueFrom"]["secretKeyRef"], REF)
        self.assertEqual(env["AUTH_MODE"]["value"], "basic")
        self.assertEqual(json.loads(env["ROUTES"]["value"]), {"private": "registry.example.org"})
        self.assertEqual(json.loads(env["BRIDGE_CONFIG"]["value"]), BRIDGE)
        for rate in (0, 262144):
            group = {**BRIDGE["groups"][0], "minBlobBytesPerSecond": rate, "blobFailover": bool(rate)}
            bridge = {"groups": [group]}
            settings = self.check(f"blob-rate-{rate}", {"bridge": bridge})[4]
            self.assertEqual(json.loads(settings["BRIDGE_CONFIG"]["value"]), bridge)
        for key in ("UPSTREAM_AUTH_FILE", "BRIDGE_AUTH_FILE"):
            path = Path(env[key]["value"])
            mount = one([m for m in app["volumeMounts"] if Path(m["mountPath"]) in path.parents])
            self.assertTrue(mount["readOnly"])
            secret = one(pod["volumes"], name=mount["name"])["secret"]
            self.assertEqual(secret["secretName"], REF["name"])
            self.assertEqual(one(secret["items"], key=REF["key"])["path"], path.name)
        env = self.check("bridge-file", {"bridgeConfigSecretKeyRef": REF})[4]
        self.assertIn("BRIDGE_CONFIG_FILE", env)
        self.assertNotIn("BRIDGE_CONFIG", env)
        credentials = {"default": {"username": "bridge", "password": "dummy"}}
        for key, value in [("AUTH_PASS", "dummy"), ("BRIDGE_AUTH", json.dumps(credentials))]:
            env = self.check("plaintext-" + key, {"extraEnv": [{"name": key, "value": value}]})[4]
            self.assertEqual(env[key]["value"], value)

    def test_ha_credentials(self):
        db = {"name": "db", "key": "dsn"}
        s3 = {**HA["ha"]["s3"], "endpoint": "https://s3.example.org:9000", "pathStyle": True,
              "accessKeyIdSecretKeyRef": {"name": "aws", "key": "user"},
              "secretAccessKeySecretKeyRef": {"name": "aws", "key": "password"},
              "sessionTokenSecretKeyRef": {"name": "token", "key": "session"}}
        values = {"cache": {"mode": "ha", "ttl": "10d", "gcThreshold": "1Gi:1024Mi",
                            "ha": {"s3": s3, "postgresql": {"urlSecretKeyRef": db},
                                   "reconcileInterval": "12h"}},
                  "networkPolicy": POLICY, "statefulSet": {"updateStrategy": {"type": "OnDelete"}}}
        _, spec, _, _, env = self.check("ha-secrets", values)
        self.assertEqual(spec["updateStrategy"]["type"], "OnDelete")
        self.assertEqual(env["S3_ENDPOINT"]["value"], s3["endpoint"])
        self.assertEqual(env["S3_PATH_STYLE"]["value"], "true")
        self.assertEqual(env["CACHE_RECONCILE_INTERVAL"]["value"], "12h")
        self.assertEqual(env["DATABASE_URL"]["valueFrom"]["secretKeyRef"], db)
        for name, key in [("AWS_ACCESS_KEY_ID", "accessKeyIdSecretKeyRef"),
                          ("AWS_SECRET_ACCESS_KEY", "secretAccessKeySecretKeyRef"),
                          ("AWS_SESSION_TOKEN", "sessionTokenSecretKeyRef")]:
            self.assertEqual(env[name]["valueFrom"]["secretKeyRef"], s3[key])

    def test_extensions(self):
        digest = "sha256:" + "a" * 64
        helper = {"name": "helper", "image": "example.org/helper:1"}
        volume = {"name": "scratch", "emptyDir": {}}
        mount = {"name": "scratch", "mountPath": "/scratch"}
        source = {"configMapRef": {"name": "settings"}}
        docs, _, pod, app, env = self.check("extensions", {
            "image": {"registry": "example.org", "repository": "proxy", "digest": digest, "tag": "ignored"},
            "serviceAccount": {"create": False, "name": "shared"},
            "existingSecret": "shared-env", "extraEnvFrom": [source],
            "extraVolumes": [volume], "extraVolumeMounts": [mount],
            "initContainers": [{**helper, "name": "setup"}], "sidecars": [helper],
            "readinessProbe": {"enabled": False}, "service": {"port": 8080}})
        self.assertEqual(app["image"], "example.org/proxy@" + digest)
        self.assertEqual(env["PORT"]["value"], "3000")
        self.assertNotIn("readinessProbe", app)
        self.assertEqual(pod["serviceAccountName"], "shared")
        self.assertFalse(any(d["kind"] == "ServiceAccount" for d in docs))
        self.assertIn(volume, pod["volumes"])
        self.assertIn(mount, app["volumeMounts"])
        self.assertIn(helper, pod["containers"])
        self.assertEqual(pod["initContainers"][0]["name"], "setup")
        self.assertCountEqual(app["envFrom"], [{"secretRef": {"name": "shared-env"}}, source])

    def test_overrides(self):
        values = {
            "fullnameOverride": "pull-through", "nameOverride": "mirror",
            "cache": {**LOCAL, "ttl": "7d", "gcThreshold": "0%:95.5%", "tempMaxSize": "8Gi"},
            "service": {"type": "LoadBalancer", "allocateLoadBalancerNodePorts": False,
                        "annotations": {"example.com/test": "on"}},
            "podDisruptionBudget": {"enabled": True, "minAvailable": 0},
            "networkPolicy": {"enabled": True, "extraIngress": [{"ports": [{"port": 9999}]}]},
            "podAnnotations": {"revision": "1"}, "commonAnnotations": {"owner": "ops"},
            "imagePullSecrets": [{"name": "pull-secret"}],
        }
        docs, spec, pod, _, env = self.check("overrides", values)
        self.assertEqual(one(docs, kind="Service")["metadata"]["name"], "pull-through")
        self.assertFalse(one(docs, kind="Service")["spec"]["allocateLoadBalancerNodePorts"])
        self.assertEqual(one(docs, kind="PodDisruptionBudget")["spec"]["minAvailable"], 0)
        self.assertEqual(spec["template"]["metadata"]["annotations"], {"revision": "1", "owner": "ops"})
        self.assertEqual(env["CACHE_GC_THRESHOLD"]["value"], "0%:95.5%")
        self.assertEqual(pod["imagePullSecrets"], values["imagePullSecrets"])
        self.assertEqual(render(values).stdout, render(values).stdout)

    def test_examples(self):
        for example in sorted((ROOT / CHART / "examples").glob("*.yaml")):
            with self.subTest(example=example):
                self.check("example-" + example.stem, yaml.safe_load(example.read_text()))

    def test_plaintext_warning(self):
        sample = {**CLUSTER, "existingSecret": "", "extraEnv": [
            {"name": "DATABASE_URL", "value": "postgresql://demo:dummy@postgres.invalid/cache"},
            {"name": "AWS_ACCESS_KEY_ID", "value": "example"},
            {"name": "AWS_SECRET_ACCESS_KEY", "value": "dummy"}]}
        result = render(sample)
        self.assertEqual(result.returncode, 0, result.stderr)
        warnings = [line for line in result.stdout.splitlines() if "WARNING" in line]
        self.assertEqual(len(warnings), 3)
        self.assertNotIn("dummy", "".join(warnings) + result.stderr)

        # NOTES.txt is omitted from normal helm template output.
        with tempfile.TemporaryDirectory() as tmp:
            chart = Path(tmp) / "chart"
            shutil.copytree(ROOT / CHART, chart)
            notes = chart / "templates/NOTES.txt"
            probe = chart / "templates/warning.yaml"
            probe.write_text("apiVersion: v1\nkind: ConfigMap\nmetadata:\n  name: warning\ndata:\n  notes: |-\n"
                             + "{{- include \"registryproxy.testNotes\" . | nindent 4 }}\n"
                             + '{{- define "registryproxy.testNotes" -}}' + notes.read_text() + "{{- end }}")
            result = render({"extraEnv": [{"name": "AUTH_PASS", "value": "dummy"}]}, chart)
            self.assertEqual(result.returncode, 0, result.stderr)
            warning = one(list(filter(None, yaml.safe_load_all(result.stdout))),
                          kind="ConfigMap")["data"]["notes"]
            self.assertRegex(warning.lower(), "warn|plaintext|sensitive")
            self.assertNotIn("dummy", warning)

    def test_invalid(self):
        cases = {
            "mode": {"cache": {"mode": "unknown"}},
            "unknown setting": {"replicas": 2},
            "auth URL expansion": {"proxy": {"authUrl": "https://auth.example/$(AUTH_PASS)"}},
            "empty auth": {"auth": {"mode": "basic"}, "extraEnv": [
                {"name": "AUTH_PASS", "value": ""}, {"name": "AUTH_USER"}]},
            "route aliases": {"proxy": {"routes": {"X": "a.example", "x": "b.example"}}},
            "bridge import": {"existingSecret": "creds",
                              "bridgeAuthSecretKeyRef": {"name": "creds", "key": "BRIDGE_AUTH"}},
            "short drain": {**CLUSTER, "terminationGracePeriodSeconds": 2},
            "malformed HPA": {"autoscaling": {"enabled": True, "metrics": [{"type": "Resource"}]}},
            "wrong strategy": {"cache": LOCAL, "deployment": {"strategy": {"type": "RollingUpdate"}}},
            "mixed units": {"cache": {**LOCAL, "gcThreshold": "10Gi:90%"}},
            "oversized threshold": {**CLUSTER, "cache": {**HA, "gcThreshold": "9223372036854775808"}},
            "reversed threshold": {"cache": {**LOCAL, "gcThreshold": "1Gi:512Mi"}},
            "invalid prefix": {**CLUSTER, "cache": {"mode": "ha", "ha": {
                "s3": {**HA["ha"]["s3"], "prefix": "../cache"}}}},
            "HA env threshold": {**CLUSTER, "extraEnv": [{"name": "CACHE_GC_THRESHOLD", "value": "90%"}]},
            "bad AWS pair": {**CLUSTER, "existingSecret": "", "cache": {"mode": "ha", "ha": {
                "postgresql": {"urlSecretKeyRef": REF}, "s3": {**HA["ha"]["s3"], "accessKeyIdSecretKeyRef": REF}}}},
            "duplicate mount": {"cache": LOCAL, "extraVolumeMounts": [{"name": "cache", "mountPath": "/cache"}]},
            "missing claim": {"cache": {"mode": "local"}},
            "missing size": {"cache": {"mode": "local", "local": {"persistence": {"create": True}}}},
            "two claims": {"cache": {"mode": "local", "local": {"existingClaim": "disk",
                           "persistence": {"create": True, "size": "1Gi"}}}},
            "local scale": {"cache": LOCAL, "replicaCount": 2},
            "local hpa": {"cache": LOCAL, "autoscaling": {"enabled": True, "metrics": [{"type": "Pods"}]}},
            "inactive policy": {"networkPolicy": {"ingressFrom": []}},
            "missing policy": {"cache": HA, "existingSecret": "credentials"},
            "missing db": {"cache": HA, "networkPolicy": POLICY},
            "collision": {**CLUSTER, "containerPort": 8081},
            "endpoint": {**CLUSTER, "cache": {"mode": "ha", "ha": {
                "s3": {**HA["ha"]["s3"], "endpoint": "https://user:pass@example.org"}}}},
            "ha percent": {**CLUSTER, "cache": {**HA, "gcThreshold": "80%"}},
            "budget": {"podDisruptionBudget": {"enabled": True, "minAvailable": 1, "maxUnavailable": 1}},
            "no metrics": {"autoscaling": {"enabled": True}},
            "nodePort": {"service": {"nodePort": 31000}},
            "ingress": {"ingress": {"enabled": True}},
            "route": {"httpRoute": {"enabled": True}},
            "reserved": {"extraEnv": [{"name": "PORT", "value": "80"}]},
            "duplicate": {"extraEnv": [{"name": "CUSTOM", "value": "x"}] * 2},
            "auth conflict": {"auth": {"mode": "basic"}, "extraEnv": [{"name": "AUTH_MODE", "value": "basic"}]},
            "bridge conflict": {"bridge": BRIDGE, "bridgeConfigSecretKeyRef": REF},
            "empty bridge": {"bridge": {"groups": []}},
            "negative blob rate": {"bridge": {"groups": [
                {**BRIDGE["groups"][0], "minBlobBytesPerSecond": -1}]}},
            "overflowing blob rate": {"bridge": {"groups": [
                {**BRIDGE["groups"][0], "minBlobBytesPerSecond": 4294967296}]}},
            "bridge url": {"bridge": {"groups": [{"endpoints": [{"address": "https://example.org"}]}]}},
            "digest": {"image": {"digest": "sha256:bad"}},
            "selector": {"podLabels": {"app.kubernetes.io/instance": "other"}},
        }
        for ports in [[], [{"port": "internal"}], [{"port": 8081}], [{"port": 8000, "endPort": 8100}]]:
            cases[str(ports)] = {**CLUSTER, "networkPolicy": {"enabled": True, "extraIngress": [{"ports": ports}]}}
        for name, values in cases.items():
            with self.subTest(name=name):
                result = render(values)
                self.assertNotEqual(result.returncode, 0)
                self.assertRegex(result.stderr.lower(), r"schema|execution error|invalid values|error calling fail")

    def test_stable_identifiers(self):
        def identities(docs):
            return {
                (doc["kind"], doc["metadata"]["name"]): (
                    doc["spec"]["selector"], doc["spec"].get("serviceName"),
                    doc["spec"].get("clusterIP"))
                for doc in docs if doc["kind"] in ("Deployment", "StatefulSet", "Service")
            }

        for mode, values in [("none", {}), ("local", {"cache": LOCAL}), ("ha", CLUSTER)]:
            with self.subTest(mode=mode):
                original = self.check(f"stable-{mode}", values)[0]
                changed = self.check(f"changed-{mode}", {
                    **values, "image": {"tag": "canary"}, "service": {"port": 8080},
                    "commonLabels": {"team": "edge"}, "podLabels": {"track": "canary"}})[0]
                self.assertEqual(identities(original), identities(changed))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output-dir", type=Path)
    OUTPUT = parser.parse_args().output_dir
    if OUTPUT:
        OUTPUT.mkdir(parents=True, exist_ok=True)
        (OUTPUT / "httproute.yaml").unlink(missing_ok=True)
    unittest.main(argv=[__file__], verbosity=2)
