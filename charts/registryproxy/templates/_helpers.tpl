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
