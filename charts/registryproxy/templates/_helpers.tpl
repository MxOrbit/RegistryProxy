{{- define "registryproxy.name" -}}
{{- default .Chart.Name .Values.nameOverride -}}
{{- end -}}

{{- /* Reserve nine characters for the headless suffix. */ -}}
{{- define "registryproxy.fullname" -}}
{{- $name := include "registryproxy.name" . -}}
{{- if .Values.fullnameOverride -}}
  {{- .Values.fullnameOverride -}}
{{- else if contains $name .Release.Name -}}
  {{- .Release.Name -}}
{{- else -}}
  {{- printf "%s-%s" .Release.Name $name | trunc 54 | trimAll "-" -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.headless" -}}
{{- printf "%s-headless" (include "registryproxy.fullname" .) -}}
{{- end -}}

{{- define "registryproxy.serviceAccount" -}}
{{- $default := ternary (include "registryproxy.fullname" .) "default" .Values.serviceAccount.create -}}
{{- default $default .Values.serviceAccount.name -}}
{{- end -}}

{{- define "registryproxy.selectorLabels" -}}
app.kubernetes.io/name: {{ include "registryproxy.name" . | quote }}
app.kubernetes.io/instance: {{ .Release.Name | quote }}
app.kubernetes.io/component: {{ ternary "ha" "proxy" (eq .Values.cache.mode "ha") }}
{{- end -}}

{{- define "registryproxy.labels" -}}
{{ include "registryproxy.selectorLabels" . }}
app.kubernetes.io/managed-by: {{ .Release.Service | quote }}
app.kubernetes.io/version: {{ .Chart.AppVersion | replace "+" "_" | trunc 63 | trimAll "._-" | quote }}
helm.sh/chart: {{ printf "%s-%s" .Chart.Name .Chart.Version | replace "+" "_" | trunc 63 | trimAll "._-" | quote }}
{{- end -}}

{{- define "registryproxy.metadata" -}}
{{- $root := .root -}}
{{- $labels := include "registryproxy.labels" $root | fromYaml -}}
{{- $annotations := mergeOverwrite (dict) $root.Values.commonAnnotations (.annotations | default dict) -}}
name: {{ .name | default (include "registryproxy.fullname" $root) | quote }}
namespace: {{ $root.Release.Namespace | quote }}
labels:
  {{- merge $labels (.labels | default dict) $root.Values.commonLabels | toYaml | nindent 2 }}
{{- with $annotations }}
annotations:
  {{- toYaml . | nindent 2 }}
{{- end }}
{{- end -}}

{{- define "registryproxy.image" -}}
{{- $image := .Values.image -}}
{{- with $image.registry }}{{ trimSuffix "/" . }}/{{ end -}}
{{- $image.repository -}}
{{- if $image.digest -}}
  @{{ $image.digest }}
{{- else -}}
  :{{ default .Chart.AppVersion (toString $image.tag) }}
{{- end -}}
{{- end -}}

{{- define "registryproxy.port" -}}
{{- .Values.containerPort | int -}}
{{- end -}}

{{- define "registryproxy.kind" -}}
{{- ternary "StatefulSet" "Deployment" (eq .Values.cache.mode "ha") -}}
{{- end -}}
