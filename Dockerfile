# The controller image (rproxy-gateway controller / certsync / crds / render).
# The binary is built beforehand in an Alpine container (static, musl): see
# .github/workflows/release.yml and scripts/build-image.sh. Multi-arch with
# buildx: dist/<TARGETARCH>/rproxy-gateway.
FROM alpine:3.24@sha256:f59abe656b692d901e184be3445e084786602108599d2a51d229c0f5a48c71bf
ARG TARGETARCH
RUN apk add --no-cache ca-certificates
COPY dist/${TARGETARCH}/rproxy-gateway /usr/local/bin/rproxy-gateway
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/rproxy-gateway"]
CMD ["controller"]
