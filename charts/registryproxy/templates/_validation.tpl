{{- define "registryproxy.validate" -}}
{{- include "registryproxy.validateNetwork" . -}}
{{- include "registryproxy.validateWorkload" . -}}
{{- include "registryproxy.validateInputs" . -}}
{{- end -}}

{{- define "registryproxy.validateWorkload" -}}
{{- $v := .Values -}}
{{- if not (regexMatch "^[a-z]([-a-z0-9]*[a-z0-9])?$" (include "registryproxy.fullname" .)) -}}
  {{- fail "Set fullnameOverride to a valid Service name starting with a letter" -}}
{{- end -}}
{{- $selector := include "registryproxy.selectorLabels" . | fromYaml -}}
{{- range $labels := list $v.commonLabels $v.podLabels $v.service.labels $v.ingress.labels $v.httpRoute.labels $v.cache.local.persistence.labels -}}
  {{- range $key, $value := $labels -}}
    {{- if and (hasKey $selector $key) (ne (get $selector $key) $value) -}}
      {{- fail (printf "Label %s conflicts with the workload selector" $key) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- $strategy := $v.deployment.strategy -}}
{{- $update := $v.statefulSet.updateStrategy -}}
{{- $ha := eq $v.cache.mode "ha" -}}
{{- if or (and $ha $strategy) (and (not $ha) $update) -}}
  {{- fail "Use statefulSet.updateStrategy for ha and deployment.strategy for none or local" -}}
{{- end -}}
{{- if and (or (eq $v.cache.mode "local") (eq $strategy.type "Recreate")) (hasKey $strategy "rollingUpdate") -}}
  {{- fail "Recreate deployments cannot set deployment.strategy.rollingUpdate" -}}
{{- end -}}
{{- if and (eq $update.type "OnDelete") (hasKey $update "rollingUpdate") -}}
  {{- fail "OnDelete cannot be combined with statefulSet.updateStrategy.rollingUpdate" -}}
{{- end -}}
{{- if and (ne $v.cache.mode "local") (or $v.cache.local.existingClaim $v.cache.local.persistence.create) -}}
  {{- fail "A local PVC requires cache.mode=local" -}}
{{- end -}}
{{- $s3 := $v.cache.ha.s3 -}}
{{- $s3Configured := or $s3.bucket $s3.region $s3.endpoint $s3.pathStyle $s3.accessKeyIdSecretKeyRef $s3.secretAccessKeySecretKeyRef $s3.sessionTokenSecretKeyRef -}}
{{- if and (not $ha) (or $s3Configured $v.cache.ha.emptyDir.sizeLimit $v.cache.ha.postgresql.urlSecretKeyRef $v.cache.ha.reconcileInterval) -}}
  {{- fail "Shared storage settings require cache.mode=ha" -}}
{{- end -}}
{{- if and (eq $v.cache.mode "none") (or $v.cache.ttl $v.cache.gcInterval $v.cache.gcThreshold $v.cache.tempMaxSize $v.cache.tempMinFree) -}}
  {{- fail "Cache budgets and garbage collection require cache.mode=local or ha" -}}
{{- end -}}
{{- $sleep := 0 -}}
{{- if and (eq $v.lifecycle nil) $ha (semverCompare ">=1.30-0" .Capabilities.KubeVersion.Version) -}}
  {{- $sleep = 5 -}}
{{- else if $v.lifecycle -}}
  {{- with $v.lifecycle.preStop -}}
    {{- with .sleep }}{{ $sleep = int .seconds }}{{ end -}}
  {{- end -}}
{{- end -}}
{{- if lt (int $v.terminationGracePeriodSeconds) (add 30 $sleep) -}}
  {{- fail "terminationGracePeriodSeconds must allow 30 seconds for draining plus any preStop sleep" -}}
{{- end -}}
{{- range $probe := list $v.startupProbe $v.livenessProbe -}}
  {{- if ne (int $probe.successThreshold) 1 -}}
    {{- fail "startupProbe and livenessProbe require successThreshold=1" -}}
  {{- end -}}
{{- end -}}
{{- if $v.autoscaling.enabled -}}
  {{- if ne $v.replicaCount nil -}}
    {{- fail "Omit replicaCount when autoscaling.enabled is true" -}}
  {{- end -}}
  {{- if gt (int $v.autoscaling.minReplicas) (int $v.autoscaling.maxReplicas) -}}
    {{- fail "autoscaling.minReplicas must not exceed autoscaling.maxReplicas" -}}
  {{- end -}}
  {{- range $metric := $v.autoscaling.metrics -}}
    {{- if and (eq $metric.type "Resource") (eq $metric.resource.target.type "Utilization") -}}
      {{- range $container := prepend $v.sidecars (dict "resources" $v.resources) -}}
        {{- if not (get (default dict (default dict $container.resources).requests) $metric.resource.name) -}}
          {{- fail "Utilization metrics require matching resources.requests on every container" -}}
        {{- end -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- $containers := dict .Chart.Name true -}}
{{- range concat $v.initContainers $v.sidecars -}}
  {{- if hasKey $containers .name }}{{ fail "Container names must be unique" }}{{ end -}}
  {{- $_ := set $containers .name true -}}
{{- end -}}
{{- $volumes := dict -}}
{{- $paths := dict -}}
{{- if ne $v.cache.mode "none" -}}
  {{- $_ := set $volumes "cache" true -}}
  {{- $_ := set $paths "/cache" true -}}
{{- end -}}
{{- range include "registryproxy.files" . | fromYaml -}}
  {{- $_ := set $volumes .volume true -}}
  {{- $_ := set $paths .path true -}}
{{- end -}}
{{- range $v.extraVolumes -}}
  {{- if hasKey $volumes .name }}{{ fail "extraVolumes contains a duplicate volume name" }}{{ end -}}
  {{- $_ := set $volumes .name true -}}
{{- end -}}
{{- range $v.extraVolumeMounts -}}
  {{- if not (hasKey $volumes .name) }}{{ fail "extraVolumeMounts references an undefined volume" }}{{ end -}}
  {{- if hasKey $paths (clean .mountPath) }}{{ fail "extraVolumeMounts contains a duplicate mount path" }}{{ end -}}
  {{- $_ := set $paths (clean .mountPath) true -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateInputs" -}}
{{- $v := .Values -}}
{{- $inputs := dict -}}
{{- $managed := include "registryproxy.env" . | fromYamlArray -}}
{{- $reserved := list "PORT" "CACHE_MODE" "CACHE_DIR" "ADVERTISE_ADDR" "POD_NAME" "INTERNAL_PORT" "S3_BUCKET" "S3_REGION" "S3_ENDPOINT" "S3_PATH_STYLE" "S3_PREFIX" -}}
{{- range $v.extraEnv -}}
  {{- if has .name $reserved }}{{ fail (printf "extraEnv cannot override chart-managed %s" .name) }}{{ end -}}
  {{- if and (eq .name "BRIDGE_CONFIG") (hasKey . "value") }}{{ fail "Use bridge.groups for inline BRIDGE_CONFIG" }}{{ end -}}
{{- end -}}
{{- $sources := dict -}}
{{- if $v.existingSecret }}{{ $_ := set $sources $v.existingSecret true }}{{ end -}}
{{- $imported := not (empty $v.existingSecret) -}}
{{- range $v.extraEnvFrom -}}
  {{- if not .prefix -}}
    {{- $imported = true -}}
    {{- with .secretRef -}}
      {{- if hasKey $sources .name }}{{ fail "Secret imported more than once via envFrom" }}{{ end -}}
      {{- $_ := set $sources .name true -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- range $name, $file := include "registryproxy.files" . | fromYaml -}}
  {{- if and (hasKey $sources $file.ref.name) (has $file.ref.key (list $name (trimSuffix "_FILE" $name))) -}}
    {{- fail (printf "%s conflicts with a Secret key imported via envFrom" $name) -}}
  {{- end -}}
{{- end -}}
{{- range $managed -}}
  {{- if and (ne .name "ADVERTISE_ADDR") (contains "$(" (default "" .value)) -}}
    {{- fail (printf "Variable expansion is not supported in structured %s settings" .name) -}}
  {{- end -}}
{{- end -}}
{{- range concat $managed $v.extraEnv -}}
  {{- $name := .name -}}
  {{- if has $name (list "BRIDGE_AUTH_FILE" "BRIDGE_CONFIG_FILE") -}}
    {{- $name = trimSuffix "_FILE" $name -}}
  {{- end -}}
  {{- if and (has $name (list "BRIDGE_CONFIG" "BRIDGE_AUTH" "DATABASE_URL")) (not (or .value .valueFrom)) -}}
    {{- fail (printf "%s requires a nonempty input" $name) -}}
  {{- end -}}
  {{- if hasKey $inputs $name -}}
    {{- fail (printf "Multiple sources for %s. Set each input only once" $name) -}}
  {{- end -}}
  {{- $_ := set $inputs $name . -}}
  {{- with .valueFrom -}}
    {{- with .secretKeyRef -}}
      {{- if and (hasKey $sources .name) (or (eq .key $name) (and (has $name (list "BRIDGE_CONFIG" "BRIDGE_AUTH")) (eq .key (printf "%s_FILE" $name)))) -}}
        {{- fail (printf "%s is already imported via envFrom" $name) -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- $auth := get $inputs "AUTH_MODE" | default dict -}}
{{- if and (or $v.auth.usernameSecretKeyRef $v.auth.passwordSecretKeyRef) (ne $v.auth.mode "basic") -}}
  {{- fail "Set auth.mode=basic when configuring usernameSecretKeyRef or passwordSecretKeyRef" -}}
{{- end -}}
{{- if eq (lower (default "" $auth.value)) "basic" -}}
  {{- range $name := list "AUTH_USER" "AUTH_PASS" -}}
    {{- $entry := default dict (get $inputs $name) -}}
    {{- if not (or $entry.value $entry.valueFrom (and $imported (not $entry))) -}}
      {{- fail (printf "Basic authentication requires a nonempty %s source" $name) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- if eq $v.cache.mode "ha" -}}
  {{- if not (or $inputs.DATABASE_URL $imported) -}}
    {{- fail "HA requires cache.ha.postgresql.urlSecretKeyRef or a DATABASE_URL environment source" -}}
  {{- end -}}
  {{- if and (not $imported) (or $inputs.AWS_ACCESS_KEY_ID $inputs.AWS_SECRET_ACCESS_KEY $inputs.AWS_SESSION_TOKEN) (not (and $inputs.AWS_ACCESS_KEY_ID $inputs.AWS_SECRET_ACCESS_KEY)) -}}
    {{- fail "Static AWS credentials require both access key ID and secret access key" -}}
  {{- end -}}
  {{- include "registryproxy.validateS3" $v.cache.ha.s3 -}}
{{- end -}}
{{- include "registryproxy.validateCache" (dict "mode" $v.cache.mode "inputs" $inputs) -}}
{{- with $v.proxy.authUrl -}}
  {{- if not (regexMatch "^https?://[^/@?#[:space:]]+(/[^?#[:space:]]*)?$" .) -}}
    {{- fail "proxy.authUrl must be an HTTP(S) URL without credentials, query or fragment" -}}
  {{- end -}}
  {{- include "registryproxy.validatePort" (regexFind "^https?://[^/]+" .) -}}
{{- end -}}
{{- $prefixes := dict -}}
{{- range $prefix, $host := $v.proxy.routes -}}
  {{- if hasKey $prefixes (lower $prefix) }}{{ fail "proxy.routes contains duplicate case-insensitive prefixes" }}{{ end -}}
  {{- $_ := set $prefixes (lower $prefix) true -}}
{{- end -}}
{{- range $host := append (values $v.proxy.routes) $v.proxy.upstream -}}
  {{- include "registryproxy.validatePort" $host -}}
{{- end -}}
{{- with $v.bridge -}}
  {{- range $key, $value := pick . "retryBudget" "cooldown" -}}
    {{- include "registryproxy.validateDuration" (list $key $value 4294967295) -}}
  {{- end -}}
  {{- range $i, $group := .groups -}}
    {{- range $group.registries }}{{ include "registryproxy.validatePort" . }}{{ end -}}
    {{- range $j, $endpoint := $group.endpoints -}}
      {{- include "registryproxy.validatePort" $endpoint.address -}}
      {{- if and $endpoint.authRef (not (or $imported $inputs.BRIDGE_AUTH)) -}}
        {{- fail (printf "bridge.groups[%d].endpoints[%d].authRef requires a Bridge credential source" $i $j) -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}
