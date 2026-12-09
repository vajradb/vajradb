# The historian server and the three connectors, each in a small image of its own: the server by
# default, a connector with --target (docs/user/install.md, "Container images").
#
#   docker build -t vajradb .
#   docker build --target mqtt -t vajradb-mqtt .
#   docker build --target opcua -t vajradb-opcua .
#   docker build --target modbus -t vajradb-modbus .
#   docker run -p 8650:8650 -v vajradb-data:/data vajradb
#
# By default the programs are compiled here. Releases instead put in the binaries from their
# own archives, so each image runs exactly the released binary and builds in seconds, for every
# architecture without emulation (that path has no RUN step):
#
#   docker buildx build --build-arg BINARY=prebuilt --build-context binaries=DIR \
#     --platform linux/amd64,linux/arm64 [--target mqtt|opcua|modbus] .
#
# where DIR holds amd64/ and arm64/, each with vajradb-server, vajradb-mqtt, vajradb-opcua,
# vajradb-modbus and an empty data/ directory.

ARG BINARY=build

FROM docker.io/library/rust:1.98-trixie AS build
# libclang for bindgen, which Vortex's custom-labels crate runs at build time.
RUN apt-get update && apt-get install -y --no-install-recommends libclang-dev \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
# ponytail: all four in one build, whichever image is asked for; the connectors share most
# of their dependencies with the server, so they add little to it.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    cargo build --release --locked -p vajradb-server -p vajradb-mqtt -p vajradb-opcua \
    -p vajradb-modbus \
    && for p in vajradb-server vajradb-mqtt vajradb-opcua vajradb-modbus; do \
         strip -o /$p target/release/$p; done
# The volumes' mount point; owned by the programs' user below, so a new volume is too.
RUN mkdir /data

FROM scratch AS prebuilt
ARG TARGETARCH
COPY --from=binaries ${TARGETARCH}/ /

# Whichever of the two BINARY names; only that stage is built.
FROM ${BINARY} AS binary

# glibc, libgcc and CA certificates, no shell; the same Debian release as the build stage.
# Every image runs as distroless's nonroot user, its state in a volume that user owns.
FROM gcr.io/distroless/cc-debian13:nonroot AS base
LABEL org.opencontainers.image.source=https://github.com/vajradb/vajradb \
      org.opencontainers.image.licenses=Apache-2.0
USER 65532:65532

# The MQTT connector, its buffer in the volume /buffer. Give it --broker and --server.
FROM base AS mqtt
COPY --from=binary /vajradb-mqtt /usr/local/bin/vajradb-mqtt
COPY --from=binary --chown=65532:65532 /data /buffer
VOLUME /buffer
ENTRYPOINT ["/usr/local/bin/vajradb-mqtt", "--buffer", "/buffer"]

# The OPC UA connector, its buffer (and the OPC UA client's pki/ inside it) in the volume
# /buffer, and its node list read from /config/nodes.tsv: mount a directory there, so that an
# edited file is seen on SIGHUP (docker kill -s HUP). Give it --endpoint and --server.
FROM base AS opcua
COPY --from=binary /vajradb-opcua /usr/local/bin/vajradb-opcua
COPY --from=binary --chown=65532:65532 /data /buffer
VOLUME /buffer
ENTRYPOINT ["/usr/local/bin/vajradb-opcua", "--buffer", "/buffer", "--nodes", "/config/nodes.tsv"]

# The Modbus connector, its buffer in the volume /buffer, and its register map read from
# /config/map.tsv: mount a directory there, so that an edited file is seen on SIGHUP (docker
# kill -s HUP). Give it --server; a serial line needs the device passed in (--device).
FROM base AS modbus
COPY --from=binary /vajradb-modbus /usr/local/bin/vajradb-modbus
COPY --from=binary --chown=65532:65532 /data /buffer
VOLUME /buffer
ENTRYPOINT ["/usr/local/bin/vajradb-modbus", "--buffer", "/buffer", "--map", "/config/map.tsv"]

# The server, last so that it is what a build without --target makes.
FROM base AS server
COPY --from=binary /vajradb-server /usr/local/bin/vajradb-server
COPY --from=binary --chown=65532:65532 /data /data
VOLUME /data
EXPOSE 8650
# Every address in the container, so a published port reaches it: on any network other
# machines share, add --tokens (and --tls-cert, --tls-key). See docs/user/server.md.
# Arguments after the image name are added to these; a later --dir or --listen wins.
ENTRYPOINT ["/usr/local/bin/vajradb-server", "--dir", "/data", "--listen", "0.0.0.0:8650"]
