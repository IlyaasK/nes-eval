# Egress proxy: the only route out of the internal oracle network. tinyproxy
# with a default-deny filter: CONNECT is allowed only to the hosts in
# allowlist.txt (model APIs). Everything else, including plain HTTP and
# direct external DNS from the task container, is blocked.
FROM alpine:3.20
RUN apk add --no-cache tinyproxy \
    && mkdir -p /run/tinyproxy /var/log/tinyproxy \
    && chown -R tinyproxy:tinyproxy /run/tinyproxy /var/log/tinyproxy
COPY tinyproxy.conf /etc/tinyproxy/tinyproxy.conf
COPY allowlist.txt /etc/tinyproxy/allowlist.txt
USER tinyproxy
EXPOSE 8888
CMD ["tinyproxy", "-d", "-c", "/etc/tinyproxy/tinyproxy.conf"]
