# The Linux image for mascc's file-access tracing tests (scripts/trace/container-test.sh): Rust to build mascc, strace
# to trace, python3 and git for the scenarios, and the Python SDK's test dependencies for the overhead measurement.
# Built once with the network; every test container runs with --network none.
FROM rust:1.93.1-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends strace python3 python3-venv git && rm -rf /var/lib/apt/lists/*
RUN python3 -m venv /opt/venv && /opt/venv/bin/pip install --no-cache-dir "grpcio==1.80.1" "grpcio-tools==1.80.1" "googleapis-common-protos>=1.63" "protobuf>=6.31.1" "pytest>=7"
