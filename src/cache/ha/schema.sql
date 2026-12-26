CREATE SCHEMA IF NOT EXISTS registryproxy;

CREATE TABLE IF NOT EXISTS registryproxy.migrations (
    version integer PRIMARY KEY,
    checksum text NOT NULL,
    applied_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE registryproxy.objects (
    object_id uuid PRIMARY KEY,
    kind text NOT NULL CHECK (kind IN ('blob', 'manifest')),
    digest text NOT NULL CHECK (digest ~ '^[0-9a-f]{64}$'),
    size_bytes bigint NOT NULL CHECK (size_bytes >= 0),
    content_type text NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    last_accessed_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    delete_after timestamptz
);

CREATE UNIQUE INDEX objects_active_key ON registryproxy.objects (kind, digest)
    WHERE delete_after IS NULL;
CREATE INDEX objects_lru ON registryproxy.objects (last_accessed_at, object_id)
    WHERE delete_after IS NULL;
CREATE INDEX objects_pending ON registryproxy.objects (delete_after, object_id)
    WHERE delete_after IS NOT NULL;

CREATE TABLE registryproxy.download_leases (
    digest text PRIMARY KEY CHECK (digest ~ '^[0-9a-f]{64}$'),
    object_id uuid UNIQUE NOT NULL,
    owner text NOT NULL,
    lease_until timestamptz NOT NULL
);

CREATE INDEX download_expiry ON registryproxy.download_leases (lease_until);

CREATE TABLE registryproxy.maintenance_leases (
    name text PRIMARY KEY,
    owner_id uuid,
    lease_until timestamptz,
    next_run_at timestamptz NOT NULL,
    next_scan_at timestamptz NOT NULL,
    object_cursor text,
    mpu_key_cursor text,
    mpu_id_cursor text,
    CHECK ((owner_id IS NULL) = (lease_until IS NULL))
);

INSERT INTO registryproxy.maintenance_leases (name, next_run_at, next_scan_at)
VALUES ('gc', clock_timestamp(), clock_timestamp());
