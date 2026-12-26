{{- define "registryproxy.pod" -}}
{{- $v := .Values -}}
{{- $local := eq $v.cache.mode "local" -}}
{{- $ha := eq $v.cache.mode "ha" -}}
{{- $files := include "registryproxy.files" . | fromYaml -}}
{{- $security := omit $v.podSecurityContext "fsGroup" -}}
{{- if ne $v.podSecurityContext.fsGroup nil -}}
  {{- $_ := set $security "fsGroup" $v.podSecurityContext.fsGroup -}}
{{- else if or $local $ha $files -}}
  {{- $_ := set $security "fsGroup" 65532 -}}
{{- end -}}
metadata:
  labels:
    {{- merge (include "registryproxy.selectorLabels" . | fromYaml) $v.podLabels $v.commonLabels | toYaml | nindent 4 }}
  {{- with mergeOverwrite (dict) $v.commonAnnotations $v.podAnnotations }}
  annotations:
    {{- toYaml . | nindent 4 }}
  {{- end }}
spec:
  serviceAccountName: {{ include "registryproxy.serviceAccount" . | quote }}
  automountServiceAccountToken: {{ $v.automountServiceAccountToken }}
  terminationGracePeriodSeconds: {{ $v.terminationGracePeriodSeconds }}
  securityContext:
    {{- toYaml $security | nindent 4 }}
  {{- range $key := list "imagePullSecrets" "nodeSelector" "affinity" "tolerations" "topologySpreadConstraints" "priorityClassName" "runtimeClassName" "initContainers" }}
    {{- with index $v $key }}
  {{- toYaml (dict $key .) | nindent 2 }}
    {{- end }}
  {{- end }}
  containers:
    - name: {{ .Chart.Name }}
      image: {{ include "registryproxy.image" . | quote }}
      imagePullPolicy: {{ $v.image.pullPolicy }}
      securityContext:
        {{- toYaml $v.securityContext | nindent 8 }}
      {{- with $v.resources }}
      resources:
        {{- toYaml . | nindent 8 }}
      {{- end }}
      {{- if $v.lifecycle }}
      lifecycle:
        {{- toYaml $v.lifecycle | nindent 8 }}
      {{- else if and (eq $v.lifecycle nil) $ha (semverCompare ">=1.30-0" .Capabilities.KubeVersion.Version) }}
      lifecycle:
        preStop:
          sleep:
            seconds: 5
      {{- end }}
      ports:
        - name: http
          containerPort: {{ include "registryproxy.port" . }}
        {{- if $ha }}
        - name: internal
          containerPort: {{ $v.cache.ha.internalPort }}
        {{- end }}
      {{- if or $v.existingSecret $v.extraEnvFrom }}
      envFrom:
        {{- with $v.existingSecret }}
        - secretRef:
            name: {{ . | quote }}
        {{- end }}
        {{- with $v.extraEnvFrom }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
      {{- end }}
      env:
        {{- include "registryproxy.env" . | nindent 8 }}
        {{- with $v.extraEnv }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
      {{- range $key := list "startupProbe" "readinessProbe" "livenessProbe" }}
        {{- $probe := index $v $key }}
        {{- if $probe.enabled }}
      {{ $key }}:
        {{- omit $probe "enabled" | toYaml | nindent 8 }}
        {{- end }}
      {{- end }}
      {{- if or $local $ha $files $v.extraVolumeMounts }}
      volumeMounts:
        {{- if or $local $ha }}
        - name: cache
          mountPath: /cache
        {{- end }}
        {{- range $files }}
        - name: {{ .volume }}
          mountPath: {{ .path }}
          readOnly: true
        {{- end }}
        {{- with $v.extraVolumeMounts }}
        {{- toYaml . | nindent 8 }}
        {{- end }}
      {{- end }}
    {{- with $v.sidecars }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- if or $local $ha $files $v.extraVolumes }}
  volumes:
    {{- if $local }}
    - name: cache
      persistentVolumeClaim:
        claimName: {{ $v.cache.local.existingClaim | default (include "registryproxy.fullname" .) | quote }}
    {{- else if $ha }}
    - name: cache
      emptyDir:
        {{- with $v.cache.ha.emptyDir.sizeLimit }}
        sizeLimit: {{ . | quote }}
        {{- else }} {}
        {{- end }}
    {{- end }}
    {{- range $files }}
    - name: {{ .volume }}
      secret:
        secretName: {{ .ref.name | quote }}
        defaultMode: 288
        items:
          - key: {{ .ref.key | quote }}
            path: config.json
    {{- end }}
    {{- with $v.extraVolumes }}
    {{- toYaml . | nindent 4 }}
    {{- end }}
  {{- end }}
{{- end -}}
