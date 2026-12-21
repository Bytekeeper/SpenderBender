FROM alpine:3
RUN apk add --no-cache openssh-client-default && adduser -D -u 1000 tunnel && install -d -o tunnel -m 700 /key
COPY --chmod=755 tunnel.sh /usr/local/bin/
USER tunnel
VOLUME /key
ENTRYPOINT ["tunnel.sh"]
