# syntax=docker/dockerfile:1
# The container `vm` of scripts/e2e-vm.sh (spec §12.50, VM-13, VM-14): static mimic-sidecar and mimic-init built
# from the source of the checkout, nftables and a Python app. A second container of it plays the metadata service. Test only, never published.
# RUST_IMAGE and BASE_IMAGE are the digest pins of ./Dockerfile and images/Dockerfile; the script passes both.
ARG RUST_IMAGE
ARG BASE_IMAGE

FROM ${RUST_IMAGE} AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
# ring compiles C for the musl target: cc-rs needs a musl compiler (musl-tools gives musl-gcc).
RUN apt-get update && apt-get install -y --no-install-recommends musl-tools && rm -rf /var/lib/apt/lists/*
# The sources are touched for the reason that ./Dockerfile gives (#496).
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eux; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-musl ;; \
      arm64) triple=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH'" >&2; exit 1 ;; \
    esac; \
    rustup target add "$triple"; \
    export CC_x86_64_unknown_linux_musl=musl-gcc CC_aarch64_unknown_linux_musl=musl-gcc; \
    find crates -type f -exec touch {} +; \
    cargo build --release --locked --target "$triple" --bin mimic-sidecar --bin mimic-init; \
    mkdir /out; \
    cp "target/$triple/release/mimic-sidecar" "target/$triple/release/mimic-init" /out/; \
    for bin in /out/*; do if readelf -ldW "$bin" | grep -E 'INTERP|NEEDED'; then echo "$bin is not static" >&2; exit 1; fi; done

FROM ${BASE_IMAGE}
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl iproute2 nftables procps \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --uid 1337 --no-create-home mimic \
    && useradd --system --uid 2000 --no-create-home app \
    && install -d -o mimic -m 0755 /var/lib/mimic \
    && install -d -m 0755 /etc/mimic /var/log/mimic
COPY --from=build /out/ /usr/local/bin/
