# The validated static artifact is the only application content in this image.
FROM caddy:2.11.9-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
# Port 8080 needs no privileged file capability. Leaving the base image's
# capability on the binary prevents exec when the runtime drops all capabilities.
RUN apk add --no-cache 'busybox>=1.37.0-r35' 'busybox-binsh>=1.37.0-r35' 'ssl_client>=1.37.0-r35' 'libcrypto3>=3.5.10-r0' 'libssl3>=3.5.10-r0' && setcap -r /usr/bin/caddy
COPY Caddyfile /etc/caddy/Caddyfile
COPY public/ /srv/
USER 10001:10001
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=5s --retries=3 CMD wget -q --spider http://127.0.0.1:8080/ || exit 1
