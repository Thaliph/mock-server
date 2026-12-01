# syntax=docker/dockerfile:1
# Two images (spec §10), both distroless, non-root by default, no shell:
#   - `mimic` (default target): mimic-sidecar, mimic-controller, mimic-load and the static mimic-trust.
#   - `mimic-init` (--target init): mimic-init plus iptables-restore and ip6tables-restore
#     (nft backend) and the libraries they load. The pod runs it as UID 0 with NET_ADMIN/NET_RAW.
# Base images are pinned by digest; Dependabot keeps them current.
ARG RUST_IMAGE=rust:1.99.1-trixie@sha256:931c2c0531a8b143e044f0f3914dfe802f15bb3d1955f0b657e9359327ac2ffc
# Runtime base published 2026-11-25 (inside the 14-day cooldown): it is the only digest with the libzstd1 fix
# 1.5.7+dfsg-1+deb13u1 (CVE-2026-124851, HIGH); the cooldown tooling does not cover images (crates and npm only).
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:29ee70762214fe8190cea04ef1c0a84a8365879e047ce8f911ae5a5ab2355fa2

FROM ${RUST_IMAGE} AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
# The target cache below is shared by every local build on the daemon, and cargo's freshness check
# compares mtimes only. COPY keeps the checkout's mtimes, which may be older than artifacts that
# another source tree left in the cache, so cargo would reuse them. The build therefore touches the
# sources to the build time before cargo runs (#496): the workspace crates are recompiled by every
# build that runs this step, the registry dependencies are not. Only crates/ is touched: the root
# manifests and Cargo.lock are not sources, and touching them would recompile the dependencies too
# (cargo keys the dependencies' artifacts on version, features, profile and toolchain).
# mimic-trust runs inside arbitrary app images (spec §7.1, §10.5): it is built for the musl
# target of the image's architecture, which makes it static (no PT_INTERP, no DT_NEEDED).
# The rustup musl targets are self-contained (own crt objects and libc), so no musl toolchain
# package is needed.
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eux; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-musl ;; \
      arm64) triple=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH'" >&2; exit 1 ;; \
    esac; \
    rustup target add "$triple"; \
    find crates -type f -exec touch {} +; \
    cargo build --release --locked --bin mimic-sidecar --bin mimic-controller --bin mimic-load --bin mimic-init; \
    cargo build --release --locked --target "$triple" --package mimic-trust --bin mimic-trust; \
    mkdir /out /out-init; \
    cp target/release/mimic-sidecar target/release/mimic-controller target/release/mimic-load /out/; \
    cp "target/$triple/release/mimic-trust" /out/; \
    cp target/release/mimic-init /out-init/

# The iptables user space with the nft backend, and every shared library it loads at run time
# (the libraries of the binary and of the xtables extensions). Copied into the init image, not
# into the default one.
FROM ${RUST_IMAGE} AS netfilter
RUN apt-get update \
    && apt-get install -y --no-install-recommends iptables \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    root=/rootfs; \
    multiarch="$(gcc -print-multiarch)"; \
    xtables="/usr/lib/$multiarch/xtables"; \
    mkdir -p "$root/usr/sbin" "$root$xtables" "$root/etc"; \
    cp /usr/sbin/xtables-nft-multi "$root/usr/sbin/"; \
    cp -L /etc/protocols "$root/etc/"; \
    ln -s xtables-nft-multi "$root/usr/sbin/iptables-restore"; \
    ln -s xtables-nft-multi "$root/usr/sbin/ip6tables-restore"; \
    cp "$xtables"/*.so "$root$xtables/"; \
    for file in /usr/sbin/xtables-nft-multi "$xtables"/*.so; do \
      ldd "$file" | awk '/=>/ { print $3 }'; \
    done | sort -u | while read -r lib; do \
      case "$lib" in */libc.so.6 | */libgcc_s.so.1) ;; \
        *) dir="$root$(readlink -f "$(dirname "$lib")")"; mkdir -p "$dir"; cp -L "$lib" "$dir/" ;; \
      esac; \
    done; \
    test -e "$root/usr/sbin/xtables-nft-multi"

FROM ${RUNTIME_IMAGE} AS init
COPY --from=netfilter /rootfs/ /
COPY --from=build /out-init/mimic-init /usr/local/bin/mimic-init
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mimic-init"]

# Default target, last so that a plain `docker build` produces it.
FROM ${RUNTIME_IMAGE} AS app
COPY --from=build /out/ /usr/local/bin/
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mimic-controller"]
