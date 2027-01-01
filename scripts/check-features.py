import json
import subprocess


def check_graph(build, forbidden, *flags):
    tree = subprocess.check_output(
        ["cargo", "tree", "--locked", "--prefix", "none", "--edges", "normal", *flags],
        text=True,
    )
    packages = {line.split()[0] for line in tree.splitlines()}
    unexpected = sorted(packages & forbidden)
    if unexpected:
        raise SystemExit(f"{build} build includes {', '.join(unexpected)}")


metadata = subprocess.check_output(
    ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
)
defaults = json.loads(metadata)["packages"][0]["features"].get("default", [])
if defaults != ["cli"]:
    raise SystemExit(f"Expected cli as the only default feature, got {defaults}")

tls = {"openssl-sys", "native-tls", "rustls", "aws-lc-sys", "ring"}
grpc = {"prost", "prost-types", "tonic"}
check_graph("default", grpc | tls)
check_graph("minimal", grpc | tls | {"rustyline"}, "--no-default-features")
# The emulators speak plain HTTP on loopback, so no client needs TLS, and what
# is not gRPC goes through `src/http.rs`.
check_graph(
    "emulator",
    tls | {"reqwest"},
    "--features",
    "emulator",
    "--target",
    "x86_64-unknown-linux-gnu",
)
