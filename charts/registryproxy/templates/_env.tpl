{{- /* Map file variables to individual Secret keys. Only the selected keys are mounted. */ -}}
{{- define "registryproxy.files" -}}
{{- $files := dict -}}
{{- range $name, $ref := dict "UPSTREAM_AUTH_FILE" .Values.upstreamAuthSecretKeyRef "BRIDGE_CONFIG_FILE" .Values.bridgeConfigSecretKeyRef "BRIDGE_AUTH_FILE" .Values.bridgeAuthSecretKeyRef -}}
  {{- if $ref -}}
    {{- $volume := $name | lower | replace "_" "-" -}}
    {{- $_ := set $files $name (dict "ref" $ref "volume" $volume "path" (printf "/etc/registryproxy/%s" $volume)) -}}
  {{- end -}}
{{- end -}}
{{- toYaml $files -}}
{{- end -}}

{{- define "registryproxy.env" -}}
{{- $v := .Values -}}
{{- $cache := $v.cache -}}
{{- $proxy := $v.proxy -}}
{{- $settings := dict "MODE" $proxy.mode "UPSTREAM" $proxy.upstream "AUTH_URL" $proxy.authUrl "RUST_LOG" $proxy.logFilter "AUTH_MODE" $v.auth.mode -}}
{{- $refs := dict "AUTH_USER" $v.auth.usernameSecretKeyRef "AUTH_PASS" $v.auth.passwordSecretKeyRef -}}
{{- with $proxy.routes }}{{ $_ := set $settings "ROUTES" (mustToJson .) }}{{ end -}}
{{- with $proxy.blockedUserAgents }}{{ $_ := set $settings "BLOCKED_UA" (join "," .) }}{{ end -}}
{{- with $v.bridge }}{{ $_ := set $settings "BRIDGE_CONFIG" (mustToJson .) }}{{ end -}}
{{- range $name, $file := include "registryproxy.files" . | fromYaml -}}
  {{- $_ := set $settings $name (printf "%s/config.json" $file.path) -}}
{{- end -}}
- name: PORT
  value: {{ include "registryproxy.port" . | quote }}
- name: CACHE_MODE
  value: {{ $cache.mode | quote }}
{{- if ne $cache.mode "none" }}
- name: CACHE_DIR
  value: /cache
  {{- $_ := set $settings "CACHE_TEMP_MAX_SIZE" $cache.tempMaxSize }}
  {{- $_ := set $settings "CACHE_TEMP_MIN_FREE" $cache.tempMinFree }}
  {{- $_ := set $settings "CACHE_GC_THRESHOLD" $cache.gcThreshold }}
  {{- $_ := set $settings "CACHE_GC_INTERVAL" $cache.gcInterval }}
  {{- $_ := set $settings "CACHE_TTL" $cache.ttl }}
{{- end }}
{{- if eq $cache.mode "ha" }}
  {{- $ha := $cache.ha }}
  {{- $s3 := $ha.s3 }}
  {{- $_ := set $settings "CACHE_RECONCILE_INTERVAL" $ha.reconcileInterval }}
  {{- $_ := set $settings "S3_ENDPOINT" $s3.endpoint }}
  {{- $_ := set $refs "DATABASE_URL" $ha.postgresql.urlSecretKeyRef }}
  {{- $_ := set $refs "AWS_ACCESS_KEY_ID" $s3.accessKeyIdSecretKeyRef }}
  {{- $_ := set $refs "AWS_SECRET_ACCESS_KEY" $s3.secretAccessKeySecretKeyRef }}
  {{- $_ := set $refs "AWS_SESSION_TOKEN" $s3.sessionTokenSecretKeyRef }}
- name: POD_NAME
  valueFrom:
    fieldRef:
      fieldPath: metadata.name
- name: INTERNAL_PORT
  value: {{ $ha.internalPort | quote }}
- name: ADVERTISE_ADDR
  value: "http://$(POD_NAME).{{ include "registryproxy.headless" . }}:{{ $ha.internalPort }}"
- name: S3_BUCKET
  value: {{ $s3.bucket | quote }}
- name: S3_REGION
  value: {{ $s3.region | quote }}
- name: S3_PATH_STYLE
  value: {{ $s3.pathStyle | quote }}
- name: S3_PREFIX
  value: {{ $s3.prefix | quote }}
{{- end }}
{{- range $name, $value := $settings }}
  {{- if $value }}
- name: {{ $name }}
  value: {{ $value | quote }}
  {{- end }}
{{- end }}
{{- range $name, $ref := $refs }}
  {{- if $ref }}
- name: {{ $name }}
  valueFrom:
    secretKeyRef:
      {{- toYaml $ref | nindent 6 }}
  {{- end }}
{{- end }}
{{- end -}}

{{- define "registryproxy.warnings" -}}
{{- range .Values.extraEnv }}
  {{- if and (hasKey . "value") (has .name (list "AUTH_USER" "AUTH_PASS" "BRIDGE_AUTH" "DATABASE_URL" "AWS_ACCESS_KEY_ID" "AWS_SECRET_ACCESS_KEY" "AWS_SESSION_TOKEN")) }}
# WARNING: Inline {{ .name }} is exposed in Helm values and Pod specs. Prefer a Secret key reference.
  {{- end }}
{{- end }}
{{- end -}}
