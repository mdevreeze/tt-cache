#!/usr/bin/env python3
"""Presigned S3 requests (AWS Signature Version 4 in the query string), stdlib only.

An Azure SAS works for any request on any blob; S3 has no such token: each request is signed for one method and one key.  tt-cache signs it into
the URL, so every client (curl, urllib) uses an S3 object exactly like a blob URL with a SAS, and the URL dies after EXPIRES seconds.

As a program: reads one request per line, tab separated: METHOD, key ("" = the bucket itself), query, then any `x-amz-*: value` headers the
client will send (S3 refuses unsigned ones; other headers such as If-None-Match and Range need no signature).  Prints one URL per line.
A POST (starting and committing a multipart upload) is signed in headers instead, printed behind its URL, tab separated: Cloudflare R2
documents presigned URLs for GET, HEAD, PUT and DELETE only.
Credentials and target come from the environment, never argv: TT_CACHE_S3SIGN_CRED (lib.sh's `ak=..&sk=..&st=..&rg=..`), TT_CACHE_S3SIGN_ENDPOINT,
TT_CACHE_S3SIGN_BUCKET.  Addressing is path-style (<endpoint>/<bucket>/<key>), which S3-compatible servers understand too.
The .NET task has its own copy for GET (tt-dotnet/TtCompileCache.cs, S3Url)."""
import hashlib
import hmac
import os
import sys
import time
from urllib.parse import parse_qsl, quote, urlsplit

EXPIRES = 900


def fields(cred: str) -> dict:
    return dict(f.split("=", 1) for f in cred.split("&") if "=" in f)


def presign(method, url, cred, query="", headers=(), now=None, expires=EXPIRES):
    """url: scheme://host[:port]/unescaped/path; cred: fields(); headers: "name: value" strings that must be signed"""
    return _sign(method, url, cred, query, headers, now, expires)[0]


def sign_headers(method, url, cred, query="", headers=(), now=None):
    """-> (url, the headers to add to the given ones)"""
    return _sign(method, url, cred, query, headers, now, None)


def _sign(method, url, cred, query, headers, now, expires):
    u = urlsplit(url)
    host = u.netloc.lower()
    if (u.scheme, u.port) in (("https", 443), ("http", 80)):       # clients leave the default port out of Host
        host = host.rpartition(":")[0]
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime(now))
    scope = f"{stamp[:8]}/{cred['rg']}/s3/aws4_request"
    signed = {"host": host}
    for h in headers:
        name, _, value = h.partition(":")
        signed[name.strip().lower()] = " ".join(value.split())
    q, add = parse_qsl(query, keep_blank_values=True), {}
    if expires is None:
        add = {"x-amz-content-sha256": "UNSIGNED-PAYLOAD", "x-amz-date": stamp}
        if cred.get("st"):
            add["x-amz-security-token"] = cred["st"]
        signed.update(add)
    names = ";".join(sorted(signed))
    if expires is not None:
        q += [("X-Amz-Algorithm", "AWS4-HMAC-SHA256"), ("X-Amz-Credential", f"{cred['ak']}/{scope}"), ("X-Amz-Date", stamp),
              ("X-Amz-Expires", str(expires)), ("X-Amz-SignedHeaders", names)]
        if cred.get("st"):
            q.append(("X-Amz-Security-Token", cred["st"]))
    qs = "&".join(f"{k}={v}" for k, v in sorted((quote(k, safe="-_.~"), quote(v, safe="-_.~")) for k, v in q))
    path = quote(u.path or "/", safe="/-_.~")
    canonical = "\n".join([method, path, qs, *(f"{n}:{signed[n]}" for n in sorted(signed)), "", names, "UNSIGNED-PAYLOAD"])
    to_sign = "\n".join(["AWS4-HMAC-SHA256", stamp, scope, hashlib.sha256(canonical.encode()).hexdigest()])
    key = ("AWS4" + cred["sk"]).encode()
    for part in (*scope.split("/"), to_sign):
        key = hmac.new(key, part.encode(), hashlib.sha256).digest()
    target = f"{u.scheme}://{u.netloc}{path}?{qs}"
    if expires is not None:
        return f"{target}&X-Amz-Signature={key.hex()}", {}
    add["Authorization"] = f"AWS4-HMAC-SHA256 Credential={cred['ak']}/{scope},SignedHeaders={names},Signature={key.hex()}"
    return target, add


def main():
    cred = fields(os.environ["TT_CACHE_S3SIGN_CRED"])
    base = f"{os.environ['TT_CACHE_S3SIGN_ENDPOINT']}/{os.environ['TT_CACHE_S3SIGN_BUCKET']}"
    for line in sys.stdin:
        method, key, query, *headers = line.rstrip("\n").split("\t")
        url = f"{base}/{key}" if key else base
        if method == "POST":
            url, add = sign_headers(method, url, cred, query, headers)
            print(url, *(f"{n}: {v}" for n, v in add.items()), sep="\t")
        else:
            print(presign(method, url, cred, query, headers))


if __name__ == "__main__":
    main()
