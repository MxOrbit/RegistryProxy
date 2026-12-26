{{- define "registryproxy.validatePort" -}}
{{- $port := regexFind ":[0-9]*$" . -}}
{{- if $port -}}
  {{- $number := trimPrefix ":" $port | atoi -}}
  {{- if or (lt $number 1) (gt $number 65535) }}{{ fail "Endpoint port must be between 1 and 65535" }}{{ end -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateS3" -}}
{{- range $key, $value := pick . "bucket" "region" -}}
  {{- if has $value (list "." "..") }}{{ fail (printf "Invalid cache.ha.s3.%s" $key) }}{{ end -}}
{{- end -}}
{{- with .endpoint -}}
  {{- if not (regexMatch "(?i)^https?://([a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?([.][a-z0-9]([-a-z0-9]{0,61}[a-z0-9])?)*[.]?|\\[[a-f0-9.:]*:[a-f0-9.:]*\\])(:[0-9]+)?/?$" .) -}}
    {{- fail "cache.ha.s3.endpoint must be an HTTP(S) origin without credentials" -}}
  {{- end -}}
  {{- include "registryproxy.validatePort" (trimSuffix "/" .) -}}
{{- end -}}
{{- with .prefix -}}
  {{- range $part := splitList "/" (trimSuffix "/" .) -}}
    {{- if or (has (trim $part) (list "" "." "..")) (contains "\\" $part) (regexMatch "[[:cntrl:]]" $part) -}}
      {{- fail "cache.ha.s3.prefix must be a relative object prefix without empty, dot or parent segments" -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}

{{- define "registryproxy.validateDuration" -}}
{{- $name := index . 0 -}}
{{- $value := index . 1 -}}
{{- $units := dict "s" 1 "m" 60 "h" 3600 "d" 86400 -}}
{{- $digits := regexFind "[1-9][0-9]*" $value -}}
{{- if or (not (regexMatch "^0*[1-9][0-9]*[smhd]$" $value)) (gt (len $digits) 19) (gt (int64 $digits) (div (index . 2) (get $units (regexFind "[smhd]$" $value)))) -}}
  {{- fail (printf "%s requires a positive duration within the supported range" $name) -}}
{{- end -}}
{{- end -}}

{{- /* Split into decimal chunks so unsigned byte counts can be compared without signed overflow. */ -}}
{{- define "registryproxy.byteCount" -}}
{{- $units := dict "" 1 "Ki" 1024 "Mi" 1048576 "Gi" 1073741824 "Ti" 1099511627776 -}}
{{- if not (regexMatch "^0*[1-9][0-9]*(Ki|Mi|Gi|Ti)?$" .) -}}
  {{- fail "Expected a positive byte count with an optional Ki, Mi, Gi or Ti suffix" -}}
{{- end -}}
{{- $digits := regexFind "[1-9][0-9]*" . -}}
{{- $factor := get $units (regexFind "[A-Za-z]+$" .) -}}
{{- if gt (len $digits) 20 -}}
  {{- fail "Cache size exceeds the unsigned byte range" -}}
{{- end -}}
{{- $split := int (max 0 (sub (len $digits) 6)) -}}
{{- if gt (atoi (substr 0 $split $digits)) (div 18446744073709 $factor) -}}
  {{- fail "Cache size exceeds the unsigned byte range" -}}
{{- end -}}
{{- $low := mul $factor (atoi (substr $split -1 $digits)) -}}
{{- $high := add (mul $factor (atoi (substr 0 $split $digits))) (div $low 1000000) -}}
{{- $bytes := printf "%014d%06d" $high (mod $low 1000000) -}}
{{- if gt $bytes "18446744073709551615" }}{{ fail "Cache size exceeds the unsigned byte range" }}{{ end -}}
{{- $bytes -}}
{{- end -}}

{{- define "registryproxy.validateCache" -}}
{{- if ne .mode "none" -}}
  {{- $ha := eq .mode "ha" -}}
  {{- $maxSeconds := ternary 9223372036854 9223372036854775807 $ha -}}
  {{- range $key, $env := pick .inputs "CACHE_TTL" "CACHE_GC_INTERVAL" "CACHE_RECONCILE_INTERVAL" -}}
    {{- with $env.value }}{{ include "registryproxy.validateDuration" (list $key . $maxSeconds) }}{{ end -}}
  {{- end -}}
  {{- range $key, $env := pick .inputs "CACHE_TEMP_MAX_SIZE" "CACHE_TEMP_MIN_FREE" -}}
    {{- with $env.value }}{{ $_ := include "registryproxy.byteCount" . }}{{ end -}}
  {{- end -}}
  {{- with .inputs.CACHE_GC_THRESHOLD -}}
    {{- with .value -}}
      {{- $parts := splitList ":" . -}}
      {{- if gt (len $parts) 2 }}{{ fail "CACHE_GC_THRESHOLD accepts a single limit or low:high" }}{{ end -}}
      {{- if contains "%" . -}}
        {{- if or $ha (not (regexMatch "^([0-9]+([.][0-9]*)?|[.][0-9]+)%(:([0-9]+([.][0-9]*)?|[.][0-9]+)%)?$" .)) -}}
          {{- fail "Percentage watermarks require local mode and percentages on both sides" -}}
        {{- end -}}
        {{- $low := float64 (trimSuffix "%" (first $parts)) -}}
        {{- $high := float64 (trimSuffix "%" (last $parts)) -}}
        {{- if or (gt $low $high) (gt $high 100.0) }}{{ fail "Watermarks must satisfy 0% <= low <= high <= 100%" }}{{ end -}}
      {{- else -}}
        {{- $low := include "registryproxy.byteCount" (first $parts) -}}
        {{- $high := include "registryproxy.byteCount" (last $parts) -}}
        {{- if gt $low $high }}{{ fail "CACHE_GC_THRESHOLD requires low <= high" }}{{ end -}}
        {{- if and $ha (gt $high "09223372036854775807") }}{{ fail "CACHE_GC_THRESHOLD exceeds the HA byte range" }}{{ end -}}
      {{- end -}}
    {{- end -}}
  {{- end -}}
{{- end -}}
{{- end -}}
