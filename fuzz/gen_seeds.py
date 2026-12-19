#!/usr/bin/env python3
"""Writes the seed inputs of the fuzz targets to fuzz/seeds/<target>/.

The seeds are committed; run this again only to change them (python3 fuzz/gen_seeds.py
from the repository root; it needs openssl for the certificates). The manifests of
`render` are the YAML in docs/GUIDE.md and the manifests in src/render/tests.rs, each
after a common base (namespaces, a Service, a GatewayClass, a Gateway with a listener of
each protocol and a certificate Secret).
"""

import base64
import json
import pathlib
import re
import shutil
import subprocess
import tempfile

ROOT = pathlib.Path(__file__).resolve().parent.parent
SEEDS = ROOT / "fuzz" / "seeds"


def put(target, name, data):
    d = SEEDS / target
    d.mkdir(parents=True, exist_ok=True)
    (d / name).write_bytes(data if isinstance(data, bytes) else data.encode())


def openssl(*args):
    subprocess.run(["openssl", *args], check=True, capture_output=True)


def certificates():
    """A self-signed EC certificate and key, an RSA one, and a CA bundle of both (PEM)."""
    with tempfile.TemporaryDirectory() as tmp:
        t = pathlib.Path(tmp)
        openssl("req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "3650",
                "-subj", "/CN=app.example.com", "-addext", "subjectAltName=DNS:app.example.com,DNS:*.example.com",
                "-keyout", str(t / "ec.key"), "-out", str(t / "ec.crt"))
        openssl("req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "3650", "-subj", "/CN=ca.example.com",
                "-keyout", str(t / "rsa.key"), "-out", str(t / "rsa.crt"))
        openssl("pkcs8", "-topk8", "-nocrypt", "-in", str(t / "ec.key"), "-out", str(t / "ec8.key"))
        openssl("ec", "-in", str(t / "ec.key"), "-out", str(t / "sec1.key"))
        return {p.name: p.read_bytes() for p in t.iterdir()}


def pem_seeds(c):
    def pair(name, crt, key):
        both = crt + key
        put("pem", name, bytes([round(255 * len(crt) / len(both))]) + both)

    pair("ec_pkcs8", c["ec.crt"], c["ec8.key"])
    pair("ec_sec1", c["ec.crt"], c["sec1.key"])
    pair("rsa", c["rsa.crt"], c["rsa.key"])
    put("pem", "bundle", b"\xff" + c["ec.crt"] + c["rsa.crt"])
    put("pem", "comments", b"\x80" + b"subject=CN=a\n" + c["ec.crt"] + b"\n\n# note\n" + c["ec8.key"])
    put("pem", "truncated", b"\x80" + c["ec.crt"][:200] + b"\n-----END CERTIFICATE-----\n" + c["ec8.key"])
    put("pem", "crlf", b"\x80" + c["ec.crt"].replace(b"\n", b"\r\n") + c["ec8.key"].replace(b"\n", b"\r\n"))
    put("pem", "labels", b"\x80-----BEGIN X-----\nAAAA\n-----END Y-----\n-----BEGIN PRIVATE KEY-----\n=\n-----END PRIVATE KEY-----\n")


def hostname_seeds():
    for i, names in enumerate([
        ["*.example.com", "a.example.com", "a.example.com", "*.a.example.com", "other.net"],
        ["", "foo.example.com", "*.example.com", "Foo.Example.COM"],
        ["a.example.com", "a.example.com", "*.com", "*.example.com", "a.example.com"],
        ["*.", "a.", "*..", "*.*.", "."],
        ["*.ExAmPlE.com", "x.y.example.com", "*.EXAMPLE.COM", "y.example.com"],
        ["xn--bcher-kva.example", "a.xn--bcher-kva.example", "*.xn--bcher-kva.example"],
    ]):
        put("hostname", f"names{i}", "\0".join(names))


def validate_seeds():
    for i, e in enumerate([
        "Host(`app.example.com`) && PathPrefix(`/api`)",
        "(Host(`a`) || Host(`b`)) && !Method(`POST`)",
        "HostRegexp(`^[a-z]+\\.example\\.com$`) || HeaderRegexp(`X-A`, `^v[0-9]+$`)",
        "ClientIP(`10.0.0.0/8`, `::1`, `[::ffff:1.2.3.4]/128`) && Query(`a`, `b`) && Header(`X-B`, `c`)",
        "PathRegexp(\"^/v[12]/\") && QueryRegexp(`q`, `.*`) && Path(`/x`, `/y`)",
        "!!!(Host(`a`))",
    ]):
        put("validate", f"expression{i}", b"\x00" + e.encode())
    for i, r in enumerate(["^/a(/.*)$", "(?i)foo|bar{2,5}", "\\p{Greek}+", "[[:alpha:]]{1,1000}"]):
        put("validate", f"regex{i}", b"\x01" + r.encode())
    put("validate", "header_name", b"\x02X-Forwarded-For")
    put("validate", "header_value", b"\x03text/html; charset=utf-8")
    for i, m in enumerate([
        {"headers": {"request": {"set": {"X-A": "1"}, "add": {"X-C": "2"}, "remove": ["X-B"]}, "frame_deny": True, "hsts": {"max_age": 60}}},
        {"replace_path_regex": {"regex": "^/a(/.*)$", "replacement": "${1}"}},
        {"redirect_regex": {"regex": "^/(.*)", "replacement": "/x", "status": 308}},
        {"redirect_scheme": {"scheme": "https", "port": 443, "status": 301}},
        {"cors": {"allow_origins": ["https://*.bar.com"], "allow_methods": ["GET"], "max_age": 60, "allow_credentials": True}},
        {"ip_allow": {"source_range": ["10.0.0.0/8", "::1"]}},
        {"replace_host": {"host": "a.example:8080"}},
        {"strip_prefix": {"prefixes": ["/api"]}},
        {"add_prefix": {"prefix": "/x"}},
        {"retry": {"attempts": 2, "initial_interval": "100ms", "status": ["502-504"]}},
        {"circuit_breaker": {"failure_percent": 50, "window": "10s", "recovery": "10s"}},
        {"rate_limit": {"average": 10, "burst": 20, "period": "1s", "source": "ip"}},
        {"forward_auth": {"service": "s", "path": "/auth", "protocol": "grpc", "client_request": True,
                          "allow_status": [200], "response_headers": ["*"], "forward_body": {"max_bytes": 1024}}},
        {"mirror": {"service": "s", "fraction": {"numerator": 1, "denominator": 3}}},
        {"geoip": {"deny_countries": ["JP"], "allow_asns": [64512], "unknown": "deny"}},
        {"compress": {"min_bytes": 1024}},
        {"respond": {"status": 503, "body": "down"}},
        {"errors": {"status": ["500-599"], "service": "e", "query": "/{status}.html"}},
        {"basic_auth": {"users_file": "/etc/users", "realm": "r"}},
        {"oidc": {"issuer": "https://id.example.com", "client_id": "c"}},
        {"crowdsec": {"mode": "stream"}},
    ]):
        put("validate", f"middleware{i}", b"\x04" + json.dumps(m).encode())


def traefik_seeds():
    for i, m in enumerate([
        {"headers": {"stsSeconds": 300, "frameDeny": True, "customRequestHeaders": {"X-A": "1", "X-B": ""},
                     "accessControlAllowOriginList": ["https://a.example.com"], "accessControlAllowMethods": ["GET"]}},
        {"basicAuth": {"secret": "users", "realm": "r", "removeHeader": True}},
        {"redirectScheme": {"scheme": "https", "permanent": True, "port": "8443"}},
        {"redirectRegex": {"regex": "^http://(.*)", "replacement": "https://${1}", "permanent": False}},
        {"stripPrefix": {"prefixes": ["/api", "/v1"]}},
        {"stripPrefixRegex": {"regex": ["/[a-z]+"]}},
        {"addPrefix": {"prefix": "/x"}},
        {"replacePath": {"path": "/y"}},
        {"replacePathRegex": {"regex": "^/a/(.*)", "replacement": "/b/$1"}},
        {"chain": {"middlewares": [{"name": "a"}, {"name": "b", "namespace": "other"}, {"name": "c@kubernetescrd"}]}},
        {"ipAllowList": {"sourceRange": ["10.0.0.0/8", "fd00::/8"], "ipStrategy": {"depth": 1}}},
        {"ipWhiteList": {"sourceRange": ["127.0.0.1/32"]}},
        {"rateLimit": {"average": 100, "burst": 50, "period": "1m", "sourceCriterion": {"requestHeaderName": "X-User"}}},
        {"inFlightReq": {"amount": 10}},
        {"retry": {"attempts": 4, "initialInterval": "100ms"}},
        {"compress": {"excludedContentTypes": ["text/event-stream"], "minResponseBodyBytes": 1024}},
        {"buffering": {"maxRequestBodyBytes": 2000000}},
        {"forwardAuth": {"address": "http://auth.default.svc:8080/verify", "trustForwardHeader": True,
                         "authResponseHeaders": ["X-User"], "authRequestHeaders": ["Cookie"]}},
        {"errors": {"status": ["500-599", "404"], "service": {"name": "errs", "port": 80}, "query": "/{status}.html"}},
        {"circuitBreaker": {"expression": "NetworkErrorRatio() > 0.5 || LatencyAtQuantileMS(50.0) > 100",
                            "checkPeriod": "10s", "fallbackDuration": "30s", "recoveryDuration": "10s"}},
        {"contentType": {"autoDetect": False}},
        {"passTLSClientCert": {"pem": True}},
        {"plugin": {"bouncer": {"enabled": True, "crowdsecMode": "stream", "forwardedHeadersTrustedIPs": ["10.0.0.0/8"]}}},
        {"headers": {"customResponseHeaders": {"Server": ""}, "sslRedirect": True}, "compress": {}},
    ]):
        put("traefik_middleware", f"middleware{i}", json.dumps(m))


BASE = """\
apiVersion: v1
kind: Namespace
metadata: {name: default}
---
apiVersion: v1
kind: Namespace
metadata: {name: other, labels: {team: a}}
---
apiVersion: v1
kind: Service
metadata: {name: web, namespace: default}
spec:
  clusterIP: 10.96.0.10
  ports: [{name: http, port: 80, targetPort: 8080}]
---
apiVersion: discovery.k8s.io/v1
kind: EndpointSlice
metadata: {name: web-abc, namespace: default, labels: {kubernetes.io/service-name: web}}
addressType: IPv4
ports: [{name: http, port: 8080}]
endpoints:
  - addresses: [10.0.0.1]
    conditions: {ready: true}
  - addresses: [10.0.0.2]
---
apiVersion: v1
kind: Secret
metadata: {name: cert, namespace: default}
type: kubernetes.io/tls
data: {tls.crt: CRT, tls.key: KEY}
---
apiVersion: gateway.networking.k8s.io/v1
kind: GatewayClass
metadata: {name: rproxy}
spec: {controllerName: rproxy.max3584.net/gateway-controller}
---
apiVersion: gateway.networking.k8s.io/v1
kind: Gateway
metadata: {name: gw, namespace: default, generation: 1}
spec:
  gatewayClassName: rproxy
  listeners:
    - {name: http, port: 80, protocol: HTTP, allowedRoutes: {namespaces: {from: All}}}
    - name: https
      port: 443
      protocol: HTTPS
      hostname: "*.example.com"
      tls: {mode: Terminate, certificateRefs: [{name: cert}]}
    - {name: tls, port: 8443, protocol: TLS, tls: {mode: Passthrough}}
    - {name: tcp, port: 5432, protocol: TCP}
    - {name: udp, port: 53, protocol: UDP}
"""


def manifests():
    """The YAML blocks of docs/GUIDE.md and the manifests in src/render/tests.rs."""
    out = []
    guide = (ROOT / "docs" / "GUIDE.md").read_text()
    out += [("guide", m) for m in re.findall(r"```yaml\n(.*?)```", guide, re.S)]
    tests = (ROOT / "src" / "render" / "tests.rs").read_text()
    for m in re.findall(r'r#"(.*?)"#', tests, re.S):
        if "kind:" not in m:
            continue
        if "{{" in m:  # a format! string: left out when it has arguments ({}, {name}), else unescaped
            if re.search(r"\{[A-Za-z0-9_:?]*\}", m.replace("{{", "").replace("}}", "")):
                continue
            m = m.replace("{{", "{").replace("}}", "}")
        elif re.search(r"\{[A-Za-z_][A-Za-z0-9_]*\}", m):  # {name}: an argument of format!
            continue
        out.append(("test", m))
    return out


def render_seeds(c):
    base = BASE.replace("CRT", base64.b64encode(c["ec.crt"]).decode()).replace("KEY", base64.b64encode(c["ec8.key"]).decode())
    put("render", "base", base)
    seen = set()
    for i, (origin, m) in enumerate(manifests()):
        if m in seen:
            continue
        seen.add(m)
        put("render", f"{origin}{i:03}", base + "---\n" + m.lstrip("\n-"))
    # one JSON List, as kubectl get -o json writes
    put("render", "list.json", json.dumps({"apiVersion": "v1", "kind": "List", "items": [
        {"apiVersion": "gateway.networking.k8s.io/v1", "kind": "Gateway", "metadata": {"name": "gw", "namespace": "default"},
         "spec": {"gatewayClassName": "rproxy", "listeners": [{"name": "http", "port": 80, "protocol": "HTTP"}]}},
        {"apiVersion": "networking.k8s.io/v1", "kind": "Ingress", "metadata": {"name": "i", "namespace": "default",
         "annotations": {"kubernetes.io/ingress.class": "rproxy"}},
         "spec": {"rules": [{"host": "i.example.com", "http": {"paths": [
             {"path": "/", "pathType": "Prefix", "backend": {"service": {"name": "web", "port": {"number": 80}}}}]}}]}},
    ]}))


def main():
    if SEEDS.exists():
        shutil.rmtree(SEEDS)
    c = certificates()
    pem_seeds(c)
    hostname_seeds()
    validate_seeds()
    traefik_seeds()
    render_seeds(c)


if __name__ == "__main__":
    main()
