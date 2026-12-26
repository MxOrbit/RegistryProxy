{{- define "registryproxy.validateNetwork" -}}
{{- $svc := .Values.service -}}
{{- if and (eq $svc.type "ClusterIP") (or (ne $svc.nodePort nil) $svc.externalTrafficPolicy) -}}
  {{- fail "service.nodePort and service.externalTrafficPolicy require NodePort or LoadBalancer" -}}
{{- end -}}
{{- if and (ne $svc.type "LoadBalancer") (or $svc.loadBalancerClass $svc.loadBalancerSourceRanges (ne $svc.allocateLoadBalancerNodePorts nil)) -}}
  {{- fail "service.loadBalancerClass, loadBalancerSourceRanges and allocateLoadBalancerNodePorts require LoadBalancer" -}}
{{- end -}}
{{- if and .Values.ingress.enabled (not .Values.ingress.hosts) -}}
  {{- fail "ingress.enabled requires ingress.hosts" -}}
{{- end -}}
{{- if and .Values.httpRoute.enabled (not .Values.httpRoute.parentRefs) -}}
  {{- fail "httpRoute.enabled requires httpRoute.parentRefs" -}}
{{- end -}}

{{- $policy := .Values.networkPolicy -}}
{{- if and (not $policy.enabled) (or (ne $policy.ingressFrom nil) (ne $policy.egress nil) $policy.extraIngress) -}}
  {{- fail "Set networkPolicy.enabled=true when supplying network policy rules" -}}
{{- end -}}
{{- $ha := eq .Values.cache.mode "ha" -}}
{{- $internal := int .Values.cache.ha.internalPort -}}
{{- if $ha -}}
  {{- if not (or $policy.enabled $policy.externallyManaged) -}}
    {{- fail "HA requires networkPolicy.enabled or networkPolicy.externallyManaged" -}}
  {{- end -}}
  {{- if eq $internal (int (include "registryproxy.port" .)) -}}
    {{- fail "cache.ha.internalPort must differ from the public container port" -}}
  {{- end -}}
{{- end -}}
{{- range $i, $rule := $policy.extraIngress -}}
  {{- if not $rule.ports -}}
    {{- fail (printf "networkPolicy.extraIngress[%d] requires explicit numeric ports" $i) -}}
  {{- end -}}
  {{- range $j, $entry := $rule.ports -}}
    {{- $field := printf "networkPolicy.extraIngress[%d].ports[%d]" $i $j -}}
    {{- $start := int $entry.port -}}
    {{- $end := int (dig "endPort" $entry.port $entry) -}}
    {{- range $key, $value := pick $entry "port" "endPort" -}}
      {{- if or (kindIs "string" $value) (not (regexMatch "^[1-9][0-9]{0,4}$" (toString $value))) (gt (int $value) 65535) -}}
        {{- fail (printf "%s.%s must be a numeric port between 1 and 65535" $field $key) -}}
      {{- end -}}
    {{- end -}}
    {{- if or (lt $start 1) (lt $end $start) -}}
      {{- fail (printf "%s requires a numeric port and endPort >= port" $field) -}}
    {{- end -}}
    {{- if and $ha (le $start $internal) (ge $end $internal) -}}
      {{- fail (printf "%s must not include cache.ha.internalPort" $field) -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}
