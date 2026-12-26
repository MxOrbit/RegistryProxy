{{- define "registryproxy.fullname" -}}
{{- if contains .Chart.Name .Release.Name -}}
{{- .Release.Name -}}
{{- else -}}
{{- printf "%s-%s" .Release.Name .Chart.Name | trunc 54 | trimSuffix "-" -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.headless" -}}
{{- printf "%s-headless" (include "registryproxy.fullname" .) -}}
{{- end -}}

{{- define "registryproxy.selectorLabels" -}}
app.kubernetes.io/name: {{ .Chart.Name }}
app.kubernetes.io/instance: {{ .Release.Name | quote }}
app.kubernetes.io/component: {{ ternary "ha" "proxy" (eq .Values.cache.mode "ha") }}
{{- end -}}

{{- define "registryproxy.labels" -}}
{{ include "registryproxy.selectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" }}
{{- end -}}

{{- define "registryproxy.validateSecretName" -}}
{{- $field := index . 0 -}}
{{- $name := index . 1 -}}
{{- $subdomain := "^[a-z0-9]([-a-z0-9]*[a-z0-9])?(\\.[a-z0-9]([-a-z0-9]*[a-z0-9])?)*$" -}}
{{- if or (not (kindIs "string" $name)) (gt (len $name) 253) (not (regexMatch $subdomain $name)) -}}
  {{- fail (printf "%s must be a Kubernetes Secret name" $field) -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateBridgeSecret" -}}
{{- $existing := .existingSecret -}}
{{- with .env -}}
{{- $source := .valueFrom | default dict -}}
{{- $ref := $source.secretKeyRef -}}
{{- if or (omit . "name" "valueFrom") (omit $source "secretKeyRef") (not (kindIs "map" $ref)) -}}
  {{- fail (printf "use existingSecret or a secretKeyRef for %s" .name) -}}
{{- else -}}
  {{- include "registryproxy.validateSecretName" (list (printf "%s secretKeyRef.name" .name) $ref.name) -}}
  {{- if or (not (kindIs "string" $ref.key)) (gt (len $ref.key) 253) (not (regexMatch "^[-._a-zA-Z0-9]+$" $ref.key))
            (eq $ref.key ".") (hasPrefix ".." $ref.key) -}}
    {{- fail (printf "%s requires a valid secretKeyRef.key" .name) -}}
  {{- else if and $existing (kindIs "string" $ref.name) (eq $existing $ref.name) -}}
    {{- /* This reference identifies a key also imported by envFrom, without a cluster lookup. */ -}}
    {{- $pair := trimSuffix "_FILE" .name -}}
    {{- if has $ref.key (list $pair (printf "%s_FILE" $pair)) -}}
      {{- fail (printf "extraEnv %s conflicts with existingSecret" .name) -}}
    {{- end -}}
  {{- end -}}
  {{- if or (omit $ref "name" "key" "optional") (and (hasKey $ref "optional") (not (kindIs "bool" $ref.optional))) -}}
    {{- fail (printf "invalid secretKeyRef for %s" .name) -}}
  {{- end -}}
{{- end -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateBridgePort" -}}
{{- $port := regexFind ":[0-9]+$" (index . 1) | trimPrefix ":" -}}
{{- if and $port (gt (atoi $port) 65535) -}}
  {{- fail (printf "%s port must be between 1 and 65535" (index . 0)) -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateBridge" -}}
{{- $inputs := dict -}}
{{- if .Values.bridge -}}
  {{- $_ := set $inputs "BRIDGE_CONFIG" "bridge" -}}
{{- end -}}
{{- range .Values.extraEnv -}}
  {{- if has .name (list "BRIDGE_CONFIG" "BRIDGE_CONFIG_FILE" "BRIDGE_AUTH" "BRIDGE_AUTH_FILE") -}}
    {{- $pair := trimSuffix "_FILE" .name -}}
    {{- if hasKey $inputs $pair -}}
      {{- fail (printf "extraEnv %s conflicts with %s. Supply %s or %s_FILE only once" .name (get $inputs $pair) $pair $pair) -}}
    {{- end -}}
    {{- $_ := set $inputs $pair .name -}}
    {{- if and (hasSuffix "_FILE" .name) (hasKey . "value") -}}
      {{- if or (omit . "name" "value") (not (regexMatch "^[-a-zA-Z0-9_./]+$" .value)) -}}
        {{- fail (printf "%s requires a file path" .name) -}}
      {{- end -}}
    {{- else if and (eq .name "BRIDGE_CONFIG") (hasKey . "value") -}}
      {{- fail "use structured bridge values for inline BRIDGE_CONFIG" -}}
    {{- else -}}
      {{- include "registryproxy.validateBridgeSecret" (dict "env" . "existingSecret" $.Values.existingSecret) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- $hasAuth := or .Values.existingSecret (hasKey $inputs "BRIDGE_AUTH") -}}
{{- with .Values.bridge -}}
  {{- $units := dict "s" 1 "m" 60 "h" 3600 "d" 86400 -}}
  {{- range $key, $value := pick . "retryBudget" "cooldown" -}}
    {{- $seconds := mul (atoi (regexFind "^[0-9]+" $value)) (get $units (regexFind "[smhd]$" $value)) -}}
    {{- if gt $seconds 4294967295 -}}
      {{- fail (printf "bridge.%s exceeds 4294967295 seconds" $key) -}}
    {{- end -}}
  {{- end -}}
  {{- range $i, $group := .groups -}}
    {{- range $j, $registry := $group.registries -}}
      {{- include "registryproxy.validateBridgePort" (list (printf "bridge.groups[%d].registries[%d]" $i $j) $registry) -}}
    {{- end -}}
    {{- range $j, $endpoint := $group.endpoints -}}
      {{- $path := printf "bridge.groups[%d].endpoints[%d]" $i $j -}}
      {{- include "registryproxy.validateBridgePort" (list (printf "%s.address" $path) $endpoint.address) -}}
      {{- if and $endpoint.authRef (not $hasAuth) -}}
        {{- fail (printf "%s.authRef requires existingSecret, BRIDGE_AUTH via secretKeyRef or BRIDGE_AUTH_FILE" $path) -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}
