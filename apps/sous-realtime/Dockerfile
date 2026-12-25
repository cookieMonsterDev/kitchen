# syntax=docker/dockerfile:1
# Build from the repository root:
#   docker build -f apps/sous-realtime/Dockerfile -t sous-realtime .
# The load generator of the benchmarks is the target `bench`.

# Runs on the build machine and cross-compiles, because emulated Rust builds are slow.
FROM --platform=${BUILDPLATFORM} rust:1.100.1-slim-trixie@sha256:bdf548b9314415469f081d13981d641e7720fb716ca288af2006993cdf8fd819 AS toolchain
ARG TARGETARCH
RUN case "${TARGETARCH}" in \
        amd64) gcc=x86-64-linux-gnu target=x86_64-unknown-linux-gnu ;; \
        arm64) gcc=aarch64-linux-gnu target=aarch64-unknown-linux-gnu ;; \
        *) echo "unsupported architecture ${TARGETARCH}" >&2; exit 1 ;; \
    esac \
    && apt-get update \
    && apt-get install -y --no-install-recommends "gcc-${gcc}" "libc6-dev-${TARGETARCH}-cross" \
    && rustup target add "${target}" \
    && echo "${target}" > /rust-target
WORKDIR /src
COPY . .
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc

FROM toolchain AS server
ARG TARGETARCH
# Cargo goes by the times of files, so a cache is only for one checkout of the sources. Builds of
# several checkouts on one machine need a name for each.
ARG CHECKOUT
# The slow optimizations are only worth it for the image of this app, not for the workspace.
ENV CARGO_PROFILE_RELEASE_LTO=fat \
    CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=sous-realtime-target-${TARGETARCH}${CHECKOUT} \
    cargo build --release --locked -p sous-realtime --target "$(cat /rust-target)" \
    && cp "target/$(cat /rust-target)/release/sous-realtime" /sous-realtime

FROM toolchain AS load
ARG TARGETARCH
ARG CHECKOUT
# Cargo gives the file of a benchmark a new name for each version, and prints it on stderr.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,id=sous-realtime-bench-target-${TARGETARCH}${CHECKOUT} \
    cargo bench --no-run --locked -p sous-realtime --bench load \
        --target "$(cat /rust-target)" 2> /build.log \
        || { cat /build.log >&2; exit 1; } \
    && cp "$(sed -n 's/^ *Executable .*(\(.*\))$/\1/p' /build.log)" /load

# Has the C library of the same Debian release, the certificates of public authorities and a
# user without rights, but no shell or package manager.
FROM gcr.io/distroless/cc-debian13:nonroot@sha256:147226966a55b5d45e282d5c504872f2b0abcc2ef2a3a7eba44f8e175f872bdd AS runtime

FROM runtime AS bench
COPY --from=load /load /usr/local/bin/
ENTRYPOINT ["load"]

FROM runtime
LABEL org.opencontainers.image.title="sous-realtime" \
      org.opencontainers.image.source="https://github.com/cookieMonsterDev/kitchen" \
      org.opencontainers.image.licenses="MIT"
COPY --from=server /sous-realtime /usr/local/bin/
EXPOSE 8080
HEALTHCHECK --interval=10s --timeout=5s --start-period=30s CMD ["sous-realtime", "healthcheck"]
ENTRYPOINT ["sous-realtime"]
