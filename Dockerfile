# The historian server alone, in a small image: docs/user/server.md ("In a container").
#
#   docker build -t vajradb .
#   docker run -p 8650:8650 -v vajradb-data:/data vajradb
#
# By default the server is compiled here. Releases instead put in the binary from their own
# archives, so the image runs exactly the released binary and builds in seconds, for every
# architecture without emulation (that path has no RUN step):
#
#   docker buildx build --build-arg BINARY=prebuilt --build-context binaries=DIR \
#     --platform linux/amd64,linux/arm64 .
#
# where DIR holds amd64/ and arm64/, each with vajradb-server and an empty data/ directory.

ARG BINARY=build

FROM docker.io/library/rust:1.98-trixie AS build
# libclang for bindgen, which Vortex's custom-labels crate runs at build time.
RUN apt-get update && apt-get install -y --no-install-recommends libclang-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p vajradb-server \
    && strip -o /vajradb-server target/release/vajradb-server
# The volume's mount point; owned by the server's user below, so a new volume is too.
RUN mkdir /data

FROM scratch AS prebuilt
ARG TARGETARCH
COPY --from=binaries ${TARGETARCH}/ /

# Whichever of the two BINARY names; only that stage is built.
FROM ${BINARY} AS binary

# glibc, libgcc and CA certificates, no shell; the same Debian release as the build stage.
FROM gcr.io/distroless/cc-debian13:nonroot
LABEL org.opencontainers.image.source=https://github.com/vajradb/vajradb \
      org.opencontainers.image.licenses=Apache-2.0
COPY --from=binary /vajradb-server /usr/local/bin/vajradb-server
COPY --from=binary --chown=65532:65532 /data /data
USER 65532:65532
VOLUME /data
EXPOSE 8650
# Every address in the container, so a published port reaches it: on any network other
# machines share, add --tokens (and --tls-cert, --tls-key). See docs/user/server.md.
# Arguments after the image name are added to these; a later --dir or --listen wins.
ENTRYPOINT ["/usr/local/bin/vajradb-server", "--dir", "/data", "--listen", "0.0.0.0:8650"]
