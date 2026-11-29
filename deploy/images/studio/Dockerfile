# The database studio (Tabularis web, Apache-2.0, https://github.com/TabularisDB/tabularis):
# the official image pinned in deploy/stack/images.toml (role "studio") with its operating
# system packages upgraded, a Java runtime (the Dameng driver is a Java program) and every
# Tabularis database driver we may ship (plugins.toml, written by refresh.py; each file checked
# against its SHA-256). It runs as the official
# image's user (10001) and keeps everything of its own in /data.
ARG BASE

FROM python:3-slim AS drivers
ARG TARGETARCH
COPY plugins.toml fetch.py /src/
RUN case "$TARGETARCH" in amd64) p=linux-x64 ;; arm64) p=linux-arm64 ;; *) echo "unknown $TARGETARCH" >&2; exit 1 ;; esac \
    && python3 /src/fetch.py /src/plugins.toml "$p" /out

FROM ${BASE}
USER root
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends upgrade \
    && DEBIAN_FRONTEND=noninteractive apt-get -y --no-install-recommends install default-jre-headless \
    && rm -rf /var/lib/apt/lists/*
COPY --from=drivers /out /usr/lib/builtpanel-studio/plugins
COPY entrypoint.sh /usr/local/bin/builtpanel-studio
RUN chmod 0755 /usr/local/bin/builtpanel-studio \
    && mkdir -p /usr/share/doc/builtpanel-studio \
    && mv /usr/lib/builtpanel-studio/plugins/THIRD-PARTY.md /usr/share/doc/builtpanel-studio/
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/builtpanel-studio"]
CMD ["web"]
LABEL org.opencontainers.image.title="Built Panel database studio (Tabularis web)" \
      org.opencontainers.image.description="The official Tabularis web image with its OS packages upgraded and the Tabularis database drivers bundled" \
      org.opencontainers.image.licenses="Apache-2.0"
