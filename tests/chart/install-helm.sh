#!/usr/bin/env bash
# Install a checksum-pinned Linux amd64 Helm client in the job's private bin directory.
set -euo pipefail
case "$1" in
  3)
    version=3.19.0
    sha=a7f81ce08007091b86d8bd696eb4d86b8d0f2e1b9f6c714be62f82f96a594496
    ;;
  4)
    version=4.3.3
    sha=6cdf79e68da335e67f615c89c9ff090ff4733dbfef5ee8fd5f93ffbdd7460656
    ;;
  *) echo 'Expected Helm major version 3 or 4' >&2; exit 1 ;;
esac
mkdir -p "$RUNNER_TEMP/bin"
cd "$RUNNER_TEMP"
curl -fsSL --retry 3 "https://get.helm.sh/helm-v$version-linux-amd64.tar.gz" -o helm.tar.gz
echo "$sha  helm.tar.gz" | sha256sum -c -
tar -xzf helm.tar.gz --strip-components=1 -C bin linux-amd64/helm
echo "$RUNNER_TEMP/bin" >> "$GITHUB_PATH"
