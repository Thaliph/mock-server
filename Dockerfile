# syntax=docker/dockerfile:1
# Two images (spec §10), both distroless, non-root by default, no shell:
#   - `mimic` (default target): mimic-sidecar, mimic-controller, mimic-load and the static mimic-trust.
#   - `mimic-init` (--target init): mimic-init plus nft, iptables-restore and ip6tables-restore
#     (nft backend) and the libraries they load. The pod runs it as UID 0 with NET_ADMIN/NET_RAW.
# Base images are pinned by digest; Dependabot keeps them current.
ARG RUST_IMAGE=rust:1.99.1-trixie@sha256:931c2c0531a8b143e044f0f3914dfe802f15bb3d1955f0b657e9359327ac2ffc
# Runtime base inside the 14-day cooldown: it is the first digest with the libc6 fix 2.41-12+deb13u6
# (CVE-2026-136270, HIGH, #713); security bumps of distroless may skip the cooldown.
ARG RUNTIME_IMAGE=gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd

FROM ${RUST_IMAGE} AS build
ARG TARGETARCH
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY vendor vendor
# The target cache below is shared by every local build on the daemon, and cargo's freshness check
# compares mtimes only. COPY keeps the checkout's mtimes, which may be older than artifacts that
# another source tree left in the cache, so cargo would reuse them. The build therefore touches the
# sources to the build time before cargo runs (#496): the workspace crates are recompiled by every
# build that runs this step, the registry dependencies are not. Only crates/ and vendor/ are touched: the root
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
    find crates vendor -type f -exec touch {} +; \
    cargo build --release --locked --bin mimic-sidecar --bin mimic-controller --bin mimic-load --bin mimic-init; \
    cargo build --release --locked --target "$triple" --package mimic-trust --bin mimic-trust; \
    mkdir /out /out-init; \
    cp target/release/mimic-sidecar target/release/mimic-controller target/release/mimic-load /out/; \
    cp "target/$triple/release/mimic-trust" /out/; \
    cp target/release/mimic-init /out-init/

# The empty directories of the `mimic` image for local mode (spec §7.12, DCP-03): a new named
# volume mounted on one of them takes its owner and mode.
FROM ${RUST_IMAGE} AS dirs
RUN install -d -m 0755 /dirs/var /dirs/var/lib /dirs/var/lib/mimic \
    && install -d -o 1337 -g 65532 -m 0755 /dirs/mimic \
    && install -d -o 65532 -g 65532 -m 0700 /dirs/var/lib/mimic/state \
    && install -d -o 65532 -g 65532 -m 0750 /dirs/var/lib/mimic/shared

# nft (netns redirection, spec §7.12) and the iptables user space with the nft backend, and every
# shared library they load at run time (the libraries of the binaries and of the xtables
# extensions). Copied into the init image, not into the default one. Each package of a copied file
# gets its dpkg stanza and md5sums in status.d (the distroless form): without them the image scan
# and the SBOM do not see it (DCP-03). The base already has /etc/protocols (netbase).
FROM ${RUST_IMAGE} AS netfilter
RUN apt-get update \
    && apt-get install -y --no-install-recommends iptables nftables \
    && rm -rf /var/lib/apt/lists/*
RUN set -eux; \
    root=/rootfs; \
    multiarch="$(gcc -print-multiarch)"; \
    xtables="/usr/lib/$multiarch/xtables"; \
    mkdir -p "$root/usr/sbin" "$root$xtables"; \
    cp /usr/sbin/xtables-nft-multi /usr/sbin/nft "$root/usr/sbin/"; \
    ln -s xtables-nft-multi "$root/usr/sbin/iptables-restore"; \
    ln -s xtables-nft-multi "$root/usr/sbin/ip6tables-restore"; \
    cp "$xtables"/*.so "$root$xtables/"; \
    for file in /usr/sbin/xtables-nft-multi /usr/sbin/nft "$xtables"/*.so; do \
      ldd "$file" | awk '/=>/ { print $3 }'; \
    done | sort -u | while read -r lib; do \
      case "$lib" in */libc.so.6 | */libm.so.6 | */libgcc_s.so.1) ;; \
        *) dir="$root$(readlink -f "$(dirname "$lib")")"; mkdir -p "$dir"; cp -L "$lib" "$dir/" ;; \
      esac; \
    done; \
    test -e "$root/usr/sbin/xtables-nft-multi"; \
    status="$root/var/lib/dpkg/status.d"; \
    find "$root" -type f | sed "s|^$root||" >/tmp/files; \
    while read -r file; do \
      real="$(readlink -f "$file")"; \
      dpkg -S "$real" || dpkg -S "${real#/usr}"; \
    done </tmp/files >/tmp/owners; \
    mkdir -p "$status"; \
    cut -d: -f1 /tmp/owners | sort -u | tee /tmp/packages; \
    while read -r package; do \
      dpkg-query -s "$package" >"$status/$package"; \
      cp "$(dpkg-query --control-path "$package" md5sums)" "$status/$package.md5sums"; \
    done </tmp/packages

# The binaries of the release archive of a virtual machine (spec §7.11, #586): mimic-sidecar and
# mimic-init for the musl target, static as mimic-trust is. No image build needs this stage:
# scripts/build-external-archive.sh exports it with --target external and adds the units.
# ring compiles C code: musl-gcc (musl-tools) compiles it against the musl headers.
FROM ${RUST_IMAGE} AS external-build
ARG TARGETARCH
RUN apt-get update \
    && apt-get install -y --no-install-recommends musl-tools \
    && rm -rf /var/lib/apt/lists/*
ENV CC_x86_64_unknown_linux_musl=musl-gcc \
    CC_aarch64_unknown_linux_musl=musl-gcc
WORKDIR /src
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates crates
COPY vendor vendor
RUN --mount=type=cache,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eux; \
    case "$TARGETARCH" in \
      amd64) triple=x86_64-unknown-linux-musl ;; \
      arm64) triple=aarch64-unknown-linux-musl ;; \
      *) echo "unsupported TARGETARCH '$TARGETARCH'" >&2; exit 1 ;; \
    esac; \
    rustup target add "$triple"; \
    find crates vendor -type f -exec touch {} +; \
    cargo build --release --locked --target "$triple" --bin mimic-sidecar --bin mimic-init; \
    mkdir /out; \
    cp "target/$triple/release/mimic-sidecar" "target/$triple/release/mimic-init" /out/

FROM scratch AS external
COPY --from=external-build /out/ /

FROM ${RUNTIME_IMAGE} AS init
COPY --from=netfilter /rootfs/ /
COPY --from=build /out-init/mimic-init /usr/local/bin/mimic-init
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mimic-init"]

# Default target, last so that a plain `docker build` produces it.
FROM ${RUNTIME_IMAGE} AS app
COPY --from=build /out/ /usr/local/bin/
COPY --from=dirs /dirs/ /
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/mimic-controller"]
