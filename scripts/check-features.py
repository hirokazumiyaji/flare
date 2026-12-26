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

native_tls = {"openssl-sys", "native-tls"}
sdk = {"firestore", "gcloud-sdk", "prost-types", "tonic", "rustls"} | native_tls
check_graph("default", sdk)
check_graph("minimal", sdk | {"rustyline"}, "--no-default-features")
check_graph(
    "emulator", native_tls, "--features", "emulator", "--target", "x86_64-unknown-linux-gnu"
)
