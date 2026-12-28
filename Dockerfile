# syntax=docker/dockerfile:1@sha256:572cebbc2b15e6f84c077742952674889cb63cd5e9b80abdffcbe587b6f19183
# Adapted from the pinned EdgeZero RC's hardened native recipe. Build at workspace root.
FROM node:26.15.0-bookworm-slim@sha256:4a5807762790d6e489c993634938788d597859e636be4c5219f4f3690119ba2f AS node
FROM rust:1.100.1-bookworm@sha256:e8e9a26557403bec5a37ba8b0c3f57ec0992f984ade7dee820071ab418a86b85 AS builder
COPY --from=node /usr/local/ /usr/local/
WORKDIR /src
COPY . .
# AWS providers and CloudFront Geo are default-off. Forward them explicitly.
ARG NATIVE_FEATURES=""
# Optional existing build metadata input; .git never enters the build context.
ARG TRUSTED_SERVER__GIT_VERSION=""
RUN <<'SH'
set -eu
export RUSTUP_TOOLCHAIN=1.100.1 CARGO_BUILD_JOBS=2 CARGO_INCREMENTAL=0 CARGO_PROFILE_RELEASE_DEBUG=0
test "$(rustc --version | awk '{print $2}')" = 1.100.1
test "$(node --version)" = v26.15.0
test "$(awk '$1 == "nodejs" {print $2}' .tool-versions)" = 26.15.0
test "$(awk '$1 == "rust" {print $2}' .tool-versions)" = 1.100.1
grep -Eq '^channel = "1.100.1"$' rust-toolchain.toml
feature_ifs=$IFS
IFS=,
for feature in $NATIVE_FEATURES; do
  case "$feature" in
    aws-appconfig-agent|aws-secrets-manager|aws-dynamodb-ec|celld-ec|geo-cloudfront) ;;
    *) echo 'Only the declared native store, EC and Geo features are supported' >&2; exit 1 ;;
  esac
done
IFS=$feature_ifs
unset feature feature_ifs
apt-get update
apt-get install -y --no-install-recommends cmake
rm -rf /var/lib/apt/lists/*
npm --prefix crates/trusted-server-js/lib ci --no-audit --no-fund
# No host target, node_modules or prebuilt dist enters this context. build.rs
# builds and validates new bundles in Cargo's private OUT_DIR before embedding.
host=$(rustc -vV | awk '$1 == "host:" {print $2}')
set --
if test -n "$NATIVE_FEATURES"; then set -- --features "$NATIVE_FEATURES"; fi
cargo build -p trusted-server-adapter-axum --bin trusted-server-axum --release --locked --target "$host" "$@"
mkdir /out
cp "target/$host/release/trusted-server-axum" /out/app
strip --strip-debug /out/app
SH

# Retain an auditable hash list of the exact context, not host working-tree state.
RUN find . -type d \( -name target -o -name node_modules \) -prune -o -type f ! -name .tsjs-npm-ci.lock -print0 \
    | sort -z | xargs -0 sha256sum > /out/build-inputs.sha256

FROM debian:bookworm-slim@sha256:7c7b2c966bc9ee8cedfeef67e0e279108992c77681fa595db4a9d65c06ccc587 AS runtime
RUN apt-get update \
    && apt-get upgrade -y --no-install-recommends \
    && apt-get install -y --no-install-recommends ca-certificates libgcc-s1 \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /out/app /usr/local/bin/app
COPY --from=builder /out/build-inputs.sha256 /usr/local/share/ts-build-inputs.sha256
ENV EDGEZERO__ADAPTER__HOST=0.0.0.0 \
    EDGEZERO__ADAPTER__PORT=8787 \
    EDGEZERO__ADAPTER__CONFIG_DIR=/config \
    EDGEZERO__ADAPTER__DATA_DIR=/data
USER 10001:10001
EXPOSE 8787
STOPSIGNAL SIGTERM
ENTRYPOINT ["/usr/local/bin/app"]
