"""Run the real transaction tests against a disposable lab database."""

import os
import subprocess

from lab import Lab


if __name__ == "__main__":
    with Lab() as lab:
        subprocess.run(
            ["cargo", "test", "--lib", "--locked", "--features", "ha-integration",
             "cache::ha::", "--", "--test-threads=1", "--nocapture"],
            env=dict(os.environ, HA_TEST_DIRECT_URL=lab.direct_url,
                     HA_TEST_POOL_URL=lab.database_url),
            check=True,
        )
