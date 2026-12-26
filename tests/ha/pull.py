"""T72. Pull two OCI images through three HA replicas with fresh crane clients."""

import json
from pathlib import Path
import subprocess
from tempfile import TemporaryDirectory
from urllib.parse import urlsplit

if __package__:
    from .http_matrix import published
    from .lab import Lab
    from .registry import CONFIG, LAYER, MANIFEST, digest, tar_layer
else:
    from http_matrix import published
    from lab import Lab
    from registry import CONFIG, LAYER, MANIFEST, digest, tar_layer


INDEX = "application/vnd.oci.image.index.v1+json"


def read_blob(layout, descriptor, media_type):
    identifier = descriptor["digest"]
    assert descriptor["mediaType"] == media_type, descriptor
    algorithm, checksum = identifier.split(":")
    assert algorithm == "sha256" and len(checksum) == 64, identifier
    body = (layout / "blobs" / algorithm / checksum).read_bytes()
    assert len(body) == descriptor["size"], (descriptor, len(body))
    assert digest(body) == identifier, (identifier, digest(body))
    return body


def verify(layout, expected_manifest, layers):
    assert json.loads((layout / "oci-layout").read_bytes())["imageLayoutVersion"] == "1.0.0"
    index_body = (layout / "index.json").read_bytes()
    index = json.loads(index_body)
    assert index["schemaVersion"] == 2 and index["mediaType"] == INDEX, index
    [descriptor] = index["manifests"]
    assert descriptor["digest"] == expected_manifest, (descriptor, expected_manifest)
    manifest_body = read_blob(layout, descriptor, MANIFEST)
    manifest = json.loads(manifest_body)
    assert manifest["schemaVersion"] == 2 and manifest["mediaType"] == MANIFEST, manifest
    config_body = read_blob(layout, manifest["config"], CONFIG)
    config = json.loads(config_body)
    assert config["rootfs"] == {"type": "layers", "diff_ids": list(map(digest, layers))}, config
    for item, expected in zip(manifest["layers"], layers, strict=True):
        layer = read_blob(layout, item, LAYER)
        assert layer == expected, item
    return index_body, manifest_body, config_body


def run():
    if not __debug__:
        raise RuntimeError("T72 requires Python assertions enabled")
    with Lab() as lab:
        registry = lab.registry
        first, second = (f"{registry.prefix}/{name}" for name in ("one", "two"))
        shared = tar_layer("base", registry.prefix.encode() * 32768)
        shared_id = digest(shared)
        layers_one = [shared, tar_layer("version", b"one")]
        layers_two = [shared, tar_layer("version", b"two")]
        image_one = registry.add_image(first, "latest", layers_one)
        image_two = registry.add_image(second, "latest", layers_two)
        assert image_one != image_two
        owner, peer, reader = (lab.start() for _ in range(3))
        indexes = {}
        blobs = {}

        def pull(process, repository, expected_manifest, layers):
            reference = f"{urlsplit(process.url).netloc}/{repository}:latest"
            tag_path = f"/v2/{repository}/manifests/latest"
            before = registry.count("GET", tag_path)
            with TemporaryDirectory(prefix="rp-crane-") as directory:
                layout = Path(directory) / "oci"
                subprocess.run(
                    ["crane", "pull", "--insecure", "--format=oci", reference, str(layout)],
                    check=True, timeout=60,
                )
                index, manifest, config = verify(layout, expected_manifest, layers)
            after = registry.count("GET", tag_path)
            assert after == before + 1, (reference, before, after)
            index_info = (len(index), digest(index))
            previous_index = indexes.setdefault(expected_manifest, index_info)
            assert previous_index == index_info, (reference, previous_index, index_info)
            published(lab, "manifest", manifest)
            for body in [*layers, config]:
                identifier = digest(body)
                object_id = published(lab, "blob", body)
                original = blobs.setdefault(identifier, object_id)
                assert original == object_id, (identifier, original, object_id)
            gets = {
                identifier: sum(registry.count("GET", f"/v2/{repo}/blobs/{identifier}")
                                for repo in (first, second))
                for identifier in blobs
            }
            assert all(count == 1 for count in gets.values()), (reference, gets)
            print(f"pid={process.pid} {reference} tag_GET={after} index={index_info} "
                  f"manifest={expected_manifest} config={digest(config)} "
                  f"layers={list(map(digest, layers))} shared_GET={gets[shared_id]}", flush=True)

        pull(owner, first, image_one, layers_one)
        pull(peer, second, image_two, layers_two)
        owner.restart()
        pull(reader, first, image_one, layers_one)
        pull(owner, second, image_two, layers_two)
        moved = registry.add_image(first, "latest", layers_two)
        assert moved == image_two
        pull(reader, first, image_two, layers_two)
    print("PASS T72 three replicas, two images, owner restart and tag update")


if __name__ == "__main__":
    run()
