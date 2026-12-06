#===========================================================
# Dockerfile which patches the musl target
# with mimalloc to enable better performance.
# Based on this post: https://users.rust-lang.org/t/static-linking-for-rust-without-glibc-scratch-image/112279/5
# Inlined the build images into this one file which will
# increase build times but i like the simplicity and we wnot
# do many builds/releases either way so it should be fine :>
#
# Two images come out of this file:
#   docker build --target bridge -t tmservers-bridge .   # the bridge alone (default)
#   docker build --target aio -t tmservers-aio .         # bridge + patched Trackmania server
#===========================================================

# Where the aio image takes the server from. Defaults to the download stage below.
# Point it at an image that has the server in /server to build without Nadeo's CDN,
# e.g. --build-arg TMSERVER_IMAGE=evoesports/trackmania:latest
ARG TMSERVER_IMAGE=tmserver-download

FROM rust:1.99-alpine3.23 AS builder

# Update apk packagte list
RUN apk upgrade --no-cache

# Add build dependencies
RUN apk add --no-cache alpine-sdk cmake mold samurai make protoc protobuf-dev musl-dev curl perl

# Add musl build target for Intel/AMD linux
RUN rustup target add x86_64-unknown-linux-musl

# Add script and patch
COPY docker/build.sh docker/mimalloc.diff /tmp/

# Make script executable
RUN chmod +x /tmp/build.sh

# Run script to build mimalloc and patch default allocator to use mimalloc
RUN /tmp/build.sh

# Export environment variable to override default memory allocator
ENV LD_PRELOAD=/usr/lib/libmimalloc.so

# Set workspace directory
WORKDIR /app

# Copy over the entire source code
COPY . ./

# Fetch dependencies if they change.
RUN set -x && cargo fetch

# Run the release build for package cmdb.
RUN cargo build -p tm-server-bridge --release --features="docker" --target x86_64-unknown-linux-musl

# Move binary up to root level directory for easy access
RUN mv /app/target/x86_64-unknown-linux-musl/release/tm-server-bridge /tm-server-bridge

# Strip the binary to reduce its size
RUN strip -s /tm-server-bridge


FROM alpine:3.23 AS setup

# Create the user and group files to run the binary as an unprivileged user.
# Same ids as the trackmania user of the server images, so both can write a shared UserData volume.
RUN apk add --no-cache ca-certificates && mkdir /user && \
    echo 'trackmania:x:9999:9999:trackmania:/:' > /user/passwd && \
    echo 'trackmania:x:9999:' > /user/group

############################
# Trackmania server (aio)
############################
FROM debian:trixie-slim AS tmserver-download
ARG TMSERVER_URL=https://nadeo-download.cdn.ubi.com/trackmania/TrackmaniaServer_Latest.zip
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl unzip \
    && curl -fsSL --retry 5 -o /tmp/server.zip "${TMSERVER_URL}" \
    && mkdir /server \
    && unzip -q /tmp/server.zip -d /server \
    && rm /tmp/server.zip

FROM ${TMSERVER_IMAGE} AS tmserver-source

# Removes the ~7 MB map size limit. Fails the build if a new server build moved the patched code.
FROM python:3.12-slim-trixie AS tmserver
COPY --from=tmserver-source /server /server
COPY docker/patch_tm_maxmapsize.py /tools/
RUN set -eux \
    && rm -rf /server/TrackmaniaServer.exe /server/RemoteControlExamples \
    && python3 -I /tools/patch_tm_maxmapsize.py /server/TrackmaniaServer -o /tmp/TrackmaniaServer \
    && install -m 755 /tmp/TrackmaniaServer /server/TrackmaniaServer \
    && cp -a /server/UserData /server/UserData.default
# UserData.default: what the bridge copies into an empty UserData mount.

# The few glibc libraries the server links against, tini, certificates and the user.
FROM debian:trixie-slim AS aio-rootfs
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates tini
COPY --from=tmserver /server/TrackmaniaServer /tmp/TrackmaniaServer
RUN set -eux \
    && mkdir -p /rootfs/etc/ssl/certs /rootfs/usr/bin /rootfs/tmp \
    && chmod 1777 /rootfs/tmp \
    && for lib in $( (ldd /tmp/TrackmaniaServer; ldd /usr/bin/tini) | grep -o '/[^ ]*' | sort -u); do cp -L --parents "$lib" /rootfs/; done \
    && cp /usr/bin/tini /rootfs/usr/bin/tini \
    && cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/ \
    && echo 'trackmania:x:9999:9999:trackmania:/server:/sbin/nologin' > /rootfs/etc/passwd \
    && echo 'trackmania:x:9999:' > /rootfs/etc/group

FROM scratch AS aio
COPY --from=aio-rootfs /rootfs/ /
# The server first: it only changes when Nadeo releases a new one, so a bridge release is a small pull.
COPY --from=tmserver --chown=9999:9999 /server /server
COPY --from=builder /tm-server-bridge /usr/local/bin/tm-server-bridge
ENV TM_SERVER_MODE=embedded \
    TM_SERVER_DIR=/server \
    TM_FILES=/server/UserData
USER 9999:9999
WORKDIR /server
EXPOSE 2350/tcp 2350/udp
VOLUME /server/UserData
LABEL org.opencontainers.image.title="tmservers-aio" \
      org.opencontainers.image.description="tm-server-bridge with an embedded Trackmania server without the ~7 MB map size limit."
# -g passes signals to the whole process group, so `docker stop` reaches the server too.
ENTRYPOINT ["/usr/bin/tini", "-g", "--", "/usr/local/bin/tm-server-bridge"]

############################
# Scratch image (bridge)
############################
# Create minimal docker image
FROM scratch AS bridge

# Import user and group files from the build stage.
COPY --from=setup /user/group /user/passwd /etc/

# Import the CAcertificates from the build stage to enable HTTPS.
COPY --from=setup /etc/ssl/certs/ca-certificates.crt /etc/ssl/certs/

COPY --from=builder /tm-server-bridge /

USER 9999:9999

CMD ["/tm-server-bridge"]
