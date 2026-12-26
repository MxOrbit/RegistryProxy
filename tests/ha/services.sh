#!/usr/bin/env bash
set +x
set -euo pipefail

if (( $# == 0 )); then
    echo "Usage: bash tests/ha/services.sh <command...>" >&2
    exit 2
fi

for tool in docker openssl psql aws; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done

network="rp-ha-$(openssl rand -hex 8)"
pg="$network-pg"
pool="$network-pool"
garage="$network-garage"

cleanup() {
    docker rm -fv "$pool" "$pg" "$garage" >/dev/null 2>&1 || true
    docker network rm "$network" >/dev/null
}

wait_for() {
    local container=$1 deadline=$((SECONDS + 45))
    shift
    until "$@" >/dev/null 2>&1; do
        if (( SECONDS >= deadline )) || [[ $(docker inspect -f '{{.State.Running}}' "$container") != true ]]; then
            echo "$container failed to become ready" >&2
            return 1
        fi
        sleep 1
    done
}

check_pg() {
    PGPASSWORD="$password" PGCONNECT_TIMEOUT=2 PGSSLMODE=disable \
        psql -Xw -h 127.0.0.1 -p "${1##*:}" -U rp_lab -d registryproxy -c "$2"
}

docker network create "$network" >/dev/null
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

password=$(openssl rand -hex 24)
AWS_ACCESS_KEY_ID="GK$(openssl rand -hex 12)"
AWS_SECRET_ACCESS_KEY=$(openssl rand -hex 32)
rpc_secret=$(openssl rand -hex 32)
if [[ ${GITHUB_ACTIONS:-} == true ]]; then
    printf '::add-mask::%s\n' "$password" "$AWS_ACCESS_KEY_ID" "$AWS_SECRET_ACCESS_KEY" "$rpc_secret"
fi

POSTGRES_PASSWORD="$password" docker run -d --name "$pg" --network "$network" --network-alias pg \
    -p 127.0.0.1::5432 -e POSTGRES_USER=rp_lab -e POSTGRES_PASSWORD -e POSTGRES_DB=registryproxy \
    -e POSTGRES_INITDB_ARGS=--auth-host=scram-sha-256 docker.io/library/postgres:17.7-bookworm \
    postgres -c max_connections=256 -c shared_preload_libraries=pg_stat_statements >/dev/null
pg_addr=$(docker port "$pg" 5432/tcp)
wait_for "$pg" check_pg "$pg_addr" 'SELECT 1'
docker exec -i "$pg" psql -X -v ON_ERROR_STOP=1 -U rp_lab -d registryproxy <<'SQL'
CREATE EXTENSION pg_stat_statements;
\connect postgres
CREATE EXTENSION pg_stat_statements;
\connect template1
CREATE EXTENSION pg_stat_statements;
SQL

POSTGRES_PASSWORD="$password" docker run -d --name "$pool" --network "$network" \
    -p 127.0.0.1::6432 --user 1001:1001 -e POSTGRES_PASSWORD --entrypoint /bin/sh \
    docker.io/edoburu/pgbouncer:v1.24.1-p1 -ec '
umask 077
echo "\"rp_lab\" \"$POSTGRES_PASSWORD\"" > /tmp/users.txt
cat > /tmp/pgbouncer.ini <<INI
[databases]
* = host=pg port=5432
[pgbouncer]
listen_addr = 0.0.0.0
listen_port = 6432
unix_socket_dir = /tmp
auth_type = scram-sha-256
auth_file = /tmp/users.txt
admin_users = rp_lab
pool_mode = transaction
max_prepared_statements = 0
server_round_robin = 1
max_client_conn = 512
default_pool_size = 32
max_user_connections = 192
INI
exec pgbouncer /tmp/pgbouncer.ini
' >/dev/null
pool_addr=$(docker port "$pool" 6432/tcp)
wait_for "$pool" check_pg "$pool_addr" 'SELECT 1 FROM pg_stat_statements LIMIT 1'
export DIRECT_DATABASE_URL="postgresql://rp_lab:$password@$pg_addr/registryproxy?sslmode=disable"
export DATABASE_URL="postgresql://rp_lab:$password@$pool_addr/registryproxy?sslmode=disable"

export S3_BUCKET="$network" S3_REGION=garage AWS_REGION=garage S3_PATH_STYLE=true
export AWS_ACCESS_KEY_ID AWS_SECRET_ACCESS_KEY AWS_EC2_METADATA_DISABLED=true
unset AWS_SESSION_TOKEN
GARAGE_RPC_SECRET="$rpc_secret" GARAGE_DEFAULT_ACCESS_KEY="$AWS_ACCESS_KEY_ID" \
GARAGE_DEFAULT_SECRET_KEY="$AWS_SECRET_ACCESS_KEY" GARAGE_DEFAULT_BUCKET="$S3_BUCKET" \
    docker create --name "$garage" --network "$network" -p 127.0.0.1::3900 \
        -e RUST_LOG=warn -e GARAGE_CONFIG_FILE=/garage.toml -e GARAGE_RPC_SECRET -e GARAGE_DEFAULT_BUCKET \
        -e GARAGE_DEFAULT_ACCESS_KEY -e GARAGE_DEFAULT_SECRET_KEY \
        --entrypoint /garage docker.io/dxflrs/garage:v2.6.0 server --single-node --default-bucket >/dev/null
docker cp "$(dirname "$0")/garage.toml" "$garage:/garage.toml"
docker start "$garage" >/dev/null
wait_for "$garage" docker exec "$garage" /garage health -q
garage_addr=$(docker port "$garage" 3900/tcp)
export S3_ENDPOINT="http://$garage_addr"
wait_for "$garage" env AWS_MAX_ATTEMPTS=1 aws --endpoint-url "$S3_ENDPOINT" \
    --cli-connect-timeout 2 --cli-read-timeout 3 s3api head-bucket --bucket "$S3_BUCKET"

"$@"
