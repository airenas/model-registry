#########################################################################################
## docker will invoke this file from ../.. dir in order to access code
#########################################################################################
FROM --platform=$BUILDPLATFORM ghcr.io/astral-sh/uv:latest AS uv

FROM --platform=$BUILDPLATFORM rust:1.100-bookworm AS builder

ARG TARGETARCH
ARG TARGETVARIANT

COPY --from=uv /uv /uvx /bin/
RUN uv venv /opt/zig && uv pip install --python /opt/zig/bin/python ziglang cargo-zigbuild
ENV PATH="/opt/zig/bin:$PATH" \
    CARGO_ZIGBUILD_PYTHON_PATH=/opt/zig/bin/python
RUN /opt/zig/bin/python -m ziglang version

RUN rustup target add x86_64-unknown-linux-musl aarch64-unknown-linux-musl armv7-unknown-linux-musleabihf

ARG BUILD_VERSION=0.1

WORKDIR /src/

COPY ./ /src

RUN case "$TARGETARCH" in \
      amd64) T=x86_64-unknown-linux-musl ;; \
      arm64) T=aarch64-unknown-linux-musl ;; \
      arm)   T=armv7-unknown-linux-musleabihf ;; \
      *) echo "unsupported arch: $TARGETARCH" >&2; exit 1 ;; \
    esac \
 && cargo zigbuild --release --target $T \
 && cp target/$T/release/mr /mr
#########################################################################################
FROM gcr.io/distroless/cc-debian13 AS runner
#########################################################################################

WORKDIR /app

ARG BUILD_VERSION=0.1

ENV RUST_LOG=trace

COPY --from=builder /mr /app/mr

ENTRYPOINT ["/app/mr"]
CMD ["info"]